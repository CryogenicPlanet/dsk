//! In-memory index of every directory on the volume.
//!
//! Stored as parallel arrays. Invariant: a parent's id is always smaller than
//! its children's, so one reverse pass over the arrays sums every subtree.

use crate::account::Accounts;
use crate::history::{History, Moved};
#[cfg(test)]
use crate::scan::Known;
use crate::scan::{Listing, MeasuredFiles, Scanned};
use bytemuck::{Pod, Zeroable};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;

pub type NodeId = u32;
pub const ROOT: NodeId = 0;
pub const NONE: NodeId = u32::MAX;

/// What one directory's own files add up to, excluding subdirectories.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct Own {
    /// Size the files claim to have.
    pub logical: u64,
    /// Blocks allocated, counting shared blocks every time.
    pub alloc: u64,
    /// Blocks no other file uses.
    pub exclusive: u64,
    /// Estimate of newly consumed space, used for growth: clones count as 0.
    pub fresh: u64,
    /// Blocks shared with an unknown other file after a clone was modified.
    pub overlap: u64,
    pub files: u32,
    pub _pad: u32,
}

/// Extra per-directory fields kept only for directories that hold shared files
/// or diverged-clone overlap (~19% of all directories).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct SharedOwn {
    pub exclusive: u64,
    pub fresh: u64,
    pub overlap: u64,
    /// Order-free fingerprint of the directory's shared files.
    pub print: u64,
}

/// One name of a file whose blocks are shared through clones or hardlinks.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct Shared {
    pub clone: u64,
    pub ino: u64,
    pub dir: NodeId,
    pub sectors: u32,
    pub nlink: u32,
    pub refcnt: u32,
}

/// One group of pure clones (every member has `nlink == 1`).
/// Member directory ids live in `Index::clone_dirs[start..start + len]`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct CloneGroup {
    pub clone: u64,
    pub sectors: u32,
    pub refcnt: u32,
    pub start: u32,
    pub len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Big {
    pub name: Box<[u8]>,
    pub logical: u64,
    pub alloc: u64,
    pub mtime: i64,
    pub shared: bool,
    pub dataless: bool,
}

/// Up to when the index is known to hold every change. Only used where the
/// system does not remember changes itself.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub at: i64,
    /// Generation of each btrfs subvolume, by the inode of its top folder.
    pub volumes: Vec<(u64, u64)>,
    /// Folders that were still to be read again.
    pub waiting: Vec<Box<[u8]>>,
}

pub const DEAD: u8 = 1;
pub const UNREADABLE: u8 = 2;

#[derive(Default)]
pub struct Index {
    pub parent: Vec<NodeId>,
    pub first_child: Vec<NodeId>,
    pub next_sibling: Vec<NodeId>,
    pub ino: Vec<u64>,
    /// Cumulative end offset in `names` for each directory (start is previous end, or 0 for ROOT).
    pub name_end: Vec<u32>,
    pub own_logical: Vec<u64>,
    pub own_alloc: Vec<u64>,
    pub own_files: Vec<u32>,
    pub flags: Vec<u8>,
    pub names: Vec<u8>,
    /// Sparse per-directory totals and shared fingerprint for dirs with shared/overlap files.
    pub shared_own: FxHashMap<NodeId, SharedOwn>,
    pub big: FxHashMap<NodeId, Box<[Big]>>,
    /// Pure-clone groups (`nlink == 1`), sorted by `clone`.
    pub clone_groups: Vec<CloneGroup>,
    /// Member directory ids for `clone_groups` (may contain small dead slack between compactions).
    pub clone_dirs: Vec<NodeId>,
    /// Live entries in `clone_dirs`, used to compact slack if it grows.
    pub clone_dirs_live: usize,
    /// Groups where at least one member has `nlink > 1`, sorted by `(clone, ino)`.
    pub linked: Vec<Shared>,
    /// Directories whose shared files were re-read since the last settle.
    pub shared_changes: FxHashMap<NodeId, Vec<Shared>>,
    /// Shared so that folders can be read without holding the index lock.
    pub measured: Arc<MeasuredFiles>,
    pub history: History,
    pub checkpoint: Option<Checkpoint>,
    pub dead: usize,
    /// FSEvents position this index is known to be current with.
    pub event_id: u64,
    pub scanned_at: i64,
    /// Cached totals. Patched in place, or marked dirty when sharing changed.
    pub accounts: Option<Accounts>,
    pub accounts_dirty: bool,
}

fn clone_fingerprint(clone: u64, sectors: u32, refcnt: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    (clone, sectors, refcnt).hash(&mut h);
    h.finish()
}

fn fingerprint(s: &Shared) -> u64 {
    if s.nlink > 1 {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        (s.clone, s.ino, s.sectors, s.nlink, s.refcnt).hash(&mut h);
        h.finish()
    } else {
        clone_fingerprint(s.clone, s.sectors, s.refcnt)
    }
}

/// Smaller folders that move count as new until their old name is re-read.
const WORTH_TRACING: u64 = 1 << 20;

/// Above this many new directories, recomputing beats patching.
const PATCH_MAX: usize = 20_000;

pub enum Lookup {
    Found(NodeId),
    /// Nearest directory above the path that is indexed.
    Above(NodeId),
}

pub struct NewDir {
    pub parent: NodeId,
    pub name: Box<[u8]>,
    pub ino: u64,
    pub empty: bool,
}

impl Index {
    /// Builds an index from a full scan of one root, avoiding intermediate
    /// `shared_changes` copies to keep peak memory low.
    pub fn from_scan(Scanned { mut records, .. }: Scanned, event_id: u64, now: i64) -> Self {
        let n = records.len();
        let mut index = Index { event_id, scanned_at: now, ..Index::default() };
        index.parent = vec![NONE; n];
        index.first_child = vec![NONE; n];
        index.next_sibling = vec![NONE; n];
        index.ino = vec![0; n];
        index.own_logical = vec![0; n];
        index.own_alloc = vec![0; n];
        index.own_files = vec![0; n];
        index.flags = vec![0; n];

        let mut by_id = vec![0u32; n];
        let mut name_bytes = 0usize;
        let mut shared_count = 0usize;
        for (pos, r) in records.iter().enumerate() {
            debug_assert!((r.id as usize) < n);
            by_id[r.id as usize] = pos as u32;
            name_bytes += r.name.len();
            shared_count += r.listing.shared.len();
        }
        index.names = Vec::with_capacity(name_bytes);
        index.name_end = Vec::with_capacity(n);
        for &pos in &by_id {
            index.names.extend_from_slice(&records[pos as usize].name);
            index.name_end.push(index.names.len() as u32);
        }
        drop(by_id);

        let mut raw_shared = Vec::with_capacity(shared_count);
        for r in records.drain(..) {
            let id = r.id;
            let i = id as usize;
            index.parent[i] = r.parent;
            index.ino[i] = r.ino;
            if r.parent != NONE {
                index.next_sibling[i] = index.first_child[r.parent as usize];
                index.first_child[r.parent as usize] = id;
            }
            let listing = r.listing;
            index.own_logical[i] = listing.own.logical;
            index.own_alloc[i] = listing.own.alloc;
            index.own_files[i] = listing.own.files;
            if !listing.measured.is_empty() {
                Arc::make_mut(&mut index.measured).extend(listing.measured.iter().map(|m| (m.ino, *m)));
            }
            index.flags[i] = if listing.error.is_some() { UNREADABLE } else { 0 };
            if !listing.big.is_empty() {
                index.big.insert(id, listing.big.into());
            }
            let print = listing.shared.iter().map(fingerprint).fold(0, u64::wrapping_add);
            if print != 0
                || listing.own.overlap != 0
                || listing.own.exclusive != listing.own.alloc
                || listing.own.fresh != listing.own.alloc
            {
                index.shared_own.insert(
                    id,
                    SharedOwn {
                        exclusive: listing.own.exclusive,
                        fresh: listing.own.fresh,
                        overlap: listing.own.overlap,
                        print,
                    },
                );
            }
            for s in listing.shared {
                raw_shared.push(Shared { dir: id, ..s });
            }
        }
        drop(records);

        if !raw_shared.is_empty() {
            raw_shared.sort_unstable_by_key(|s| (s.clone, s.ino));
            index.populate_shared_from_sorted(&raw_shared);
        }
        index
    }

    pub(crate) fn populate_shared_from_sorted(&mut self, raw: &[Shared]) {
        self.clone_groups.clear();
        self.clone_dirs.clear();
        self.clone_dirs_live = 0;
        self.linked.clear();
        if raw.is_empty() {
            return;
        }
        for group in raw.chunk_by(|a, b| a.clone == b.clone) {
            if group.iter().any(|s| s.nlink > 1) {
                self.linked.extend_from_slice(group);
            } else {
                let sectors = group.iter().map(|s| s.sectors).min().unwrap_or(0);
                let refcnt = group[0].refcnt;
                let start = self.clone_dirs.len() as u32;
                self.clone_dirs.extend(group.iter().map(|s| s.dir));
                let len = group.len() as u32;
                self.clone_groups.push(CloneGroup { clone: group[0].clone, sectors, refcnt, start, len });
            }
        }
        self.clone_dirs_live = self.clone_dirs.len();
    }

    /// Recomputes per-directory shared fingerprints from settled groups (used when migrating v2 indexes).
    pub(crate) fn restore_prints(&mut self) {
        for s in self.shared_own.values_mut() {
            s.print = 0;
        }
        for g in &self.clone_groups {
            let fp = clone_fingerprint(g.clone, g.sectors, g.refcnt);
            let start = g.start as usize;
            let end = start + g.len as usize;
            for &dir in &self.clone_dirs[start..end] {
                let alloc = self.own_alloc[dir as usize];
                let entry = self.shared_own.entry(dir).or_insert(SharedOwn {
                    exclusive: alloc,
                    fresh: alloc,
                    overlap: 0,
                    print: 0,
                });
                entry.print = entry.print.wrapping_add(fp);
            }
        }
        for s in &self.linked {
            let fp = fingerprint(s);
            let alloc = self.own_alloc[s.dir as usize];
            let entry = self.shared_own.entry(s.dir).or_insert(SharedOwn {
                exclusive: alloc,
                fresh: alloc,
                overlap: 0,
                print: 0,
            });
            entry.print = entry.print.wrapping_add(fp);
        }
    }

    pub fn shrink_shared(&mut self) {
        self.clone_groups.shrink_to_fit();
        self.clone_dirs.shrink_to_fit();
        self.linked.shrink_to_fit();
        self.shared_own.shrink_to_fit();
    }

    fn compact_clone_dirs(&mut self) {
        let mut new_dirs = Vec::with_capacity(self.clone_dirs_live);
        for g in &mut self.clone_groups {
            let start = g.start as usize;
            let end = start + g.len as usize;
            let new_start = new_dirs.len() as u32;
            new_dirs.extend_from_slice(&self.clone_dirs[start..end]);
            g.start = new_start;
        }
        self.clone_dirs = new_dirs;
        self.clone_dirs_live = self.clone_dirs.len();
    }

    #[cfg(test)]
    pub fn known(&self, refresh: bool) -> Known<'_> {
        Known { files: &self.measured, refresh, watches: None }
    }

    pub fn len(&self) -> usize {
        self.parent.len()
    }

    pub fn is_dead(&self, id: NodeId) -> bool {
        self.flags[id as usize] & DEAD != 0
    }

    pub fn name(&self, id: NodeId) -> &[u8] {
        let i = id as usize;
        let start = if i == 0 { 0 } else { self.name_end[i - 1] } as usize;
        let end = self.name_end[i] as usize;
        &self.names[start..end]
    }

    pub fn own_of(&self, id: NodeId) -> Own {
        let i = id as usize;
        let alloc = self.own_alloc[i];
        let (exclusive, fresh, overlap) = match self.shared_own.get(&id) {
            Some(s) => (s.exclusive, s.fresh, s.overlap),
            None => (alloc, alloc, 0),
        };
        Own { logical: self.own_logical[i], alloc, exclusive, fresh, overlap, files: self.own_files[i], _pad: 0 }
    }

    pub fn shared_print(&self, id: NodeId) -> u64 {
        self.shared_own.get(&id).map_or(0, |s| s.print)
    }

    pub fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let start = Some(self.first_child[id as usize]).filter(|c| *c != NONE);
        std::iter::successors(start, |c| Some(self.next_sibling[*c as usize]).filter(|n| *n != NONE))
    }

    /// Path relative to the volume root, without a leading slash.
    pub fn path(&self, id: NodeId) -> Vec<u8> {
        let mut chain: Vec<NodeId> = std::iter::successors(Some(id), |n| Some(self.parent[*n as usize]))
            .take_while(|n| *n != ROOT && *n != NONE)
            .collect();
        chain.reverse();
        chain.iter().map(|n| self.name(*n)).collect::<Vec<_>>().join(&b'/')
    }

    /// `inode_of` resolves a relative path on disk. It is only consulted when
    /// names differ, which happens with letter case and Unicode normalisation.
    pub fn lookup(&self, rel: &[u8], inode_of: impl Fn(&[u8]) -> Option<u64>) -> Lookup {
        let mut at = ROOT;
        let mut end = 0;
        for part in rel.split(|b| *b == b'/') {
            end += part.len();
            let prefix = &rel[..end];
            end += 1;
            if part.is_empty() {
                continue;
            }
            let child = self.children(at).find(|c| self.name(*c) == part).or_else(|| {
                let ino = inode_of(prefix)?;
                self.children(at).find(|c| self.ino[*c as usize] == ino)
            });
            match child {
                Some(c) => at = c,
                None => return Lookup::Above(at),
            }
        }
        Lookup::Found(at)
    }

    /// Adds scanned directories, giving them the next free ids.
    pub fn insert(&mut self, Scanned { mut records, roots }: Scanned) {
        let base = self.len();
        let count = records.len();
        for r in &mut records {
            if r.id as usize >= roots {
                r.parent += base as NodeId;
            }
            r.id += base as NodeId;
        }
        let len = base + count;
        self.parent.resize(len, NONE);
        self.first_child.resize(len, NONE);
        self.next_sibling.resize(len, NONE);
        self.ino.resize(len, 0);
        self.own_logical.resize(len, 0);
        self.own_alloc.resize(len, 0);
        self.own_files.resize(len, 0);
        self.flags.resize(len, 0);

        let mut by_id = vec![0u32; count];
        let mut name_bytes = 0usize;
        for (pos, r) in records.iter().enumerate() {
            by_id[r.id as usize - base] = pos as u32;
            name_bytes += r.name.len();
        }
        self.names.reserve(name_bytes);
        self.name_end.reserve(count);
        for &pos in &by_id {
            self.names.extend_from_slice(&records[pos as usize].name);
            self.name_end.push(self.names.len() as u32);
        }
        drop(by_id);

        if count > PATCH_MAX {
            self.accounts_dirty = true;
        }
        if let Some(a) = &mut self.accounts {
            a.invalidate_topology();
            if !self.accounts_dirty {
                a.resize(len);
            }
        }
        for r in records {
            let i = r.id as usize;
            self.parent[i] = r.parent;
            self.ino[i] = r.ino;
            if r.parent != NONE {
                self.next_sibling[i] = self.first_child[r.parent as usize];
                self.first_child[r.parent as usize] = r.id;
            }
            self.store(r.id, r.listing);
        }
        // Only now does every record have its parent in place.
        if !self.accounts_dirty && let Some(mut a) = self.accounts.take() {
            for i in base..len {
                let own = self.own_of(i as NodeId);
                a.patch(&self.parent, i as NodeId, &Own::default(), &own);
            }
            self.accounts = Some(a);
        }
    }

    fn store(&mut self, id: NodeId, listing: Listing) {
        let i = id as usize;
        self.own_logical[i] = listing.own.logical;
        self.own_alloc[i] = listing.own.alloc;
        self.own_files[i] = listing.own.files;
        if !listing.measured.is_empty() {
            Arc::make_mut(&mut self.measured).extend(listing.measured.iter().map(|m| (m.ino, *m)));
        }
        self.flags[i] = if listing.error.is_some() { UNREADABLE } else { 0 };
        if listing.big.is_empty() {
            self.big.remove(&id);
        } else {
            self.big.insert(id, listing.big.into());
        }
        let print = listing.shared.iter().map(fingerprint).fold(0, u64::wrapping_add);
        let prev_print = self.shared_print(id);
        if print != 0
            || listing.own.overlap != 0
            || listing.own.exclusive != listing.own.alloc
            || listing.own.fresh != listing.own.alloc
        {
            self.shared_own.insert(
                id,
                SharedOwn {
                    exclusive: listing.own.exclusive,
                    fresh: listing.own.fresh,
                    overlap: listing.own.overlap,
                    print,
                },
            );
        } else {
            self.shared_own.remove(&id);
        }
        if print != prev_print {
            // An empty list still matters: it retires what was there before.
            self.shared_changes.insert(id, listing.shared.into_iter().map(|s| Shared { dir: id, ..s }).collect());
            self.accounts_dirty = true;
        }
    }

    /// Replaces one directory's contents with a fresh listing. Returns the
    /// subdirectories that are new and still need scanning.
    pub fn update(&mut self, id: NodeId, mut listing: Listing, now: i64) -> Vec<NewDir> {
        let children = std::mem::take(&mut listing.children);
        let mut known: FxHashMap<&[u8], NodeId> = FxHashMap::default();
        for c in self.children(id) {
            known.insert(self.name(c), c);
        }
        let mut new = Vec::new();
        for child in children {
            match known.get(child.name.as_ref()).copied() {
                // A different inode under the same name is a different directory.
                Some(c) if self.ino[c as usize] == child.ino => {
                    known.remove(child.name.as_ref());
                }
                _ => new.push(NewDir { parent: id, name: child.name, ino: child.ino, empty: child.empty }),
            }
        }
        let gone: Vec<NodeId> = known.into_values().collect();
        for g in gone {
            self.remove(g, now);
        }
        let before = self.own_of(id);
        let grew = listing.own.fresh as i64 - before.fresh as i64;
        if grew != 0 {
            self.history.record(&self.path(id), grew, None, now);
        }
        let after = listing.own;
        self.store(id, listing);
        if !self.accounts_dirty && let Some(a) = &mut self.accounts {
            a.patch(&self.parent, id, &before, &after);
        }
        new
    }

    /// Adds freshly found subtrees and counts them as growth. Subtrees whose
    /// parent is gone, or that someone else added meanwhile, are left out.
    pub fn insert_grown(&mut self, Scanned { mut records, roots }: Scanned, now: i64) {
        records.sort_unstable_by_key(|r| r.id);
        let wanted: Vec<bool> = records[..roots]
            .iter()
            .map(|r| !self.is_dead(r.parent) && self.children(r.parent).all(|c| self.name(c) != &r.name[..]))
            .collect();
        // New local ids, dense and in the same order, for what is kept.
        let mut renumbered = vec![NONE; records.len()];
        let mut top = vec![0usize; records.len()];
        let mut fresh = vec![0u64; roots];
        let mut kept = 0;
        for (i, r) in records.iter_mut().enumerate() {
            top[i] = if i < roots { i } else { top[r.parent as usize] };
            if !wanted[top[i]] {
                continue;
            }
            // Credit each subtree once, at its top, not at every directory.
            fresh[top[i]] += r.listing.own.fresh;
            if i >= roots {
                r.parent = renumbered[r.parent as usize];
            }
            r.id = kept;
            renumbered[i] = kept;
            kept += 1;
        }
        let mut keep = renumbered.iter().map(|id| *id != NONE);
        records.retain(|_| keep.next().unwrap_or(false));
        let base = self.len() as NodeId;
        self.insert(Scanned { records, roots: wanted.iter().filter(|w| **w).count() });
        let grown: Vec<(NodeId, u64)> =
            fresh.into_iter().enumerate().filter(|(i, b)| wanted[*i] && *b != 0).map(|(i, b)| (base + renumbered[i], b)).collect();
        let elsewhere = self.known_elsewhere(&grown, base);
        for (id, bytes) in grown {
            let ino = self.ino[id as usize];
            self.history.record(&self.path(id), bytes as i64, Some(Moved { ino, elsewhere: elsewhere.contains(&ino) }), now);
        }
    }

    /// Which new folders were moved here from a place that has not been re-read
    /// yet. Looks through all folders, so only for ones worth it.
    fn known_elsewhere(&self, grown: &[(NodeId, u64)], base: NodeId) -> FxHashSet<u64> {
        let mut wanted: Vec<u64> =
            grown.iter().filter(|(_, b)| *b >= WORTH_TRACING).map(|(id, _)| self.ino[*id as usize]).collect();
        if wanted.is_empty() {
            return FxHashSet::default();
        }
        let inos = &self.ino[..base as usize];
        let mut found = FxHashSet::default();
        if wanted.len() == 1 {
            let target = wanted[0];
            if inos.iter().enumerate().any(|(i, &ino)| ino == target && !self.is_dead(i as NodeId)) {
                found.insert(target);
            }
            return found;
        }
        wanted.sort_unstable();
        wanted.dedup();
        if wanted.len() <= 8 {
            for (i, &ino) in inos.iter().enumerate() {
                if wanted.contains(&ino) && !self.is_dead(i as NodeId) {
                    found.insert(ino);
                    if found.len() == wanted.len() {
                        break;
                    }
                }
            }
            return found;
        }
        let large: FxHashSet<u64> = wanted.into_iter().collect();
        for (i, &ino) in inos.iter().enumerate() {
            if large.contains(&ino) && !self.is_dead(i as NodeId) {
                found.insert(ino);
                if found.len() == large.len() {
                    break;
                }
            }
        }
        found
    }

    /// Newly consumed space in a directory and everything below it.
    pub fn fresh_below(&self, id: NodeId) -> u64 {
        let mut stack = vec![id];
        let mut sum = 0;
        while let Some(n) = stack.pop() {
            stack.extend(self.children(n));
            sum += self.own_of(n).fresh;
        }
        sum
    }

    /// Drops a directory and everything below it.
    pub fn remove(&mut self, id: NodeId, now: i64) {
        let parent = self.parent[id as usize];
        let path = self.path(id);
        let siblings: Vec<NodeId> = self.children(parent).filter(|c| *c != id).collect();
        self.first_child[parent as usize] = siblings.first().copied().unwrap_or(NONE);
        for (i, s) in siblings.iter().enumerate() {
            self.next_sibling[*s as usize] = siblings.get(i + 1).copied().unwrap_or(NONE);
        }
        if let Some(a) = &mut self.accounts {
            a.invalidate_topology();
            if !self.accounts_dirty {
                a.detach(&self.parent, id);
            }
        }
        let mut stack = vec![id];
        let mut fresh = 0;
        while let Some(n) = stack.pop() {
            stack.extend(self.children(n));
            let i = n as usize;
            let removed_shared = self.shared_own.remove(&n);
            if let Some(s) = removed_shared {
                if !self.accounts_dirty && let Some(a) = &mut self.accounts {
                    a.overlap -= s.overlap;
                }
                if s.print != 0 {
                    self.shared_changes.insert(n, Vec::new());
                    self.accounts_dirty = true;
                }
                fresh += s.fresh;
            } else {
                fresh += self.own_alloc[i];
            }
            self.flags[i] = DEAD;
            self.own_logical[i] = 0;
            self.own_alloc[i] = 0;
            self.own_files[i] = 0;
            self.big.remove(&n);
            self.dead += 1;
        }
        if fresh != 0 {
            self.history.record(&path, -(fresh as i64), Some(Moved { ino: self.ino[id as usize], elsewhere: false }), now);
        }
    }

    /// Folds pending changes into `clone_groups`/`clone_dirs` and `linked`, keeping both sorted.
    pub fn settle_shared(&mut self) {
        if self.shared_changes.is_empty() {
            return;
        }
        let changes = std::mem::take(&mut self.shared_changes);
        enum Replaced {
            One(NodeId),
            Few([NodeId; 8], usize),
            Bits(Vec<u64>),
        }
        let replaced = if changes.len() == 1 {
            Replaced::One(*changes.keys().next().unwrap())
        } else if changes.len() <= 8 {
            let mut arr = [0; 8];
            for (i, &id) in changes.keys().enumerate() {
                arr[i] = id;
            }
            Replaced::Few(arr, changes.len())
        } else {
            let mut bits = vec![0u64; self.len().div_ceil(64)];
            for &id in changes.keys() {
                bits[id as usize / 64] |= 1u64 << (id as usize % 64);
            }
            Replaced::Bits(bits)
        };
        let is_replaced = |id: NodeId| match &replaced {
            Replaced::One(only) => id == *only,
            Replaced::Few(arr, len) => arr[..*len].contains(&id),
            Replaced::Bits(bits) => (bits[id as usize / 64] >> (id as usize % 64)) & 1 != 0,
        };
        let first_time = self.clone_groups.is_empty() && self.linked.is_empty();
        let mut fresh: Vec<Shared> = changes.into_values().flatten().collect();
        fresh.sort_unstable_by_key(|s| (s.clone, s.ino));

        if first_time {
            self.populate_shared_from_sorted(&fresh);
            return;
        }

        // Partition incoming `fresh` groups between pure clones and linked groups.
        let mut fresh_has_link = FxHashSet::default();
        let mut fresh_clones: Vec<Shared> = Vec::new();
        let mut fresh_linked: Vec<Shared> = Vec::new();
        for group in fresh.chunk_by(|a, b| a.clone == b.clone) {
            let key = group[0].clone;
            let has_link = group.iter().any(|s| s.nlink > 1);
            if has_link {
                fresh_has_link.insert(key);
                fresh_linked.extend_from_slice(group);
            } else if self.linked.binary_search_by_key(&key, |s| s.clone).is_ok() {
                fresh_linked.extend_from_slice(group);
            } else {
                fresh_clones.extend_from_slice(group);
            }
        }

        // In-place update of existing `clone_groups` + `clone_dirs`, avoiding
        // multi-megabyte reallocations on small incremental changes.
        let mut moved_to_linked: Vec<Shared> = Vec::new();
        let mut moved_gone: Vec<(u64, u64)> = Vec::new();
        let mut synth_ino = u64::MAX;

        // Build map of incoming pure-clone groups (typically very small: 0..few hundred).
        let mut fresh_clone_ranges: FxHashMap<u64, (usize, usize)> = FxHashMap::default();
        {
            let mut pos = 0;
            while pos < fresh_clones.len() {
                let key = fresh_clones[pos].clone;
                let mut end = pos + 1;
                while end < fresh_clones.len() && fresh_clones[end].clone == key {
                    end += 1;
                }
                fresh_clone_ranges.insert(key, (pos, end));
                pos = end;
            }
        }

        let mut any_dropped = false;
        for g in &mut self.clone_groups {
            let start = g.start as usize;
            let old_len = g.len as usize;

            if fresh_has_link.contains(&g.clone) {
                for &d in &self.clone_dirs[start..start + old_len] {
                    let ino = synth_ino;
                    synth_ino = synth_ino.wrapping_sub(1);
                    if is_replaced(d) {
                        moved_gone.push((g.clone, ino));
                    } else {
                        moved_to_linked.push(Shared {
                            clone: g.clone,
                            ino,
                            dir: d,
                            sectors: g.sectors,
                            nlink: 1,
                            refcnt: g.refcnt,
                        });
                    }
                }
                self.clone_dirs_live -= old_len;
                g.len = 0;
                any_dropped = true;
                continue;
            }

            let matched_range = fresh_clone_ranges.remove(&g.clone);
            let dirs = &mut self.clone_dirs[start..start + old_len];
            let mut kept = 0usize;
            for i in 0..old_len {
                if !is_replaced(dirs[i]) {
                    dirs[kept] = dirs[i];
                    kept += 1;
                }
            }
            let removed = (old_len - kept) as u32;
            if removed == 0 && matched_range.is_none() {
                continue;
            }

            let matched = matched_range.map_or(&[][..], |(s, e)| &fresh_clones[s..e]);
            let new_len = kept + matched.len();
            self.clone_dirs_live = self.clone_dirs_live - old_len + new_len;
            if new_len == 0 {
                g.len = 0;
                any_dropped = true;
                continue;
            }

            let mut sectors = if kept > 0 { g.sectors } else { u32::MAX };
            for s in matched {
                sectors = sectors.min(s.sectors);
            }
            g.sectors = sectors;
            g.refcnt = matched.first().map(|s| s.refcnt).unwrap_or_else(|| g.refcnt.saturating_sub(removed).max(1));

            if new_len <= old_len {
                for (dst, s) in self.clone_dirs[start + kept..start + new_len].iter_mut().zip(matched) {
                    *dst = s.dir;
                }
                g.len = new_len as u32;
            } else {
                let new_start = self.clone_dirs.len() as u32;
                if self.clone_dirs.capacity() - self.clone_dirs.len() < new_len {
                    self.clone_dirs.reserve_exact(new_len.max(4096));
                }
                self.clone_dirs.extend_from_within(start..start + kept);
                self.clone_dirs.extend(matched.iter().map(|s| s.dir));
                g.start = new_start;
                g.len = new_len as u32;
            }
        }

        if any_dropped {
            self.clone_groups.retain(|g| g.len > 0);
        }

        if !fresh_clone_ranges.is_empty() {
            let mut added: Vec<CloneGroup> = Vec::with_capacity(fresh_clone_ranges.len());
            let extra_dirs: usize = fresh_clone_ranges.values().map(|(s, e)| e - s).sum();
            if self.clone_dirs.capacity() - self.clone_dirs.len() < extra_dirs {
                self.clone_dirs.reserve_exact(extra_dirs.max(4096));
            }
            for (_, (s, e)) in fresh_clone_ranges {
                let slice = &fresh_clones[s..e];
                let sectors = slice.iter().map(|x| x.sectors).min().unwrap_or(0);
                let start = self.clone_dirs.len() as u32;
                self.clone_dirs.extend(slice.iter().map(|x| x.dir));
                let len = slice.len() as u32;
                self.clone_dirs_live += slice.len();
                added.push(CloneGroup { clone: slice[0].clone, sectors, refcnt: slice[0].refcnt, start, len });
            }
            added.sort_unstable_by_key(|g| g.clone);
            // In-place merge from the back: zero doubling of `clone_groups`, zero sort scratch.
            let old_len = self.clone_groups.len();
            let add_len = added.len();
            if self.clone_groups.capacity() - old_len < add_len {
                self.clone_groups.reserve_exact(add_len.max(1024));
            }
            self.clone_groups.resize(old_len + add_len, added[0]);
            let mut i = old_len;
            let mut j = add_len;
            let mut w = old_len + add_len;
            while j > 0 {
                w -= 1;
                if i > 0 && self.clone_groups[i - 1].clone > added[j - 1].clone {
                    i -= 1;
                    self.clone_groups[w] = self.clone_groups[i];
                } else {
                    j -= 1;
                    self.clone_groups[w] = added[j];
                }
            }
        }

        if self.clone_dirs.len() > 65_536 && self.clone_dirs_live * 5 < self.clone_dirs.len() * 4 {
            self.compact_clone_dirs();
        }

        // Update `linked` (only groups with hardlinks: ~5.9% of shared files).
        if !self.linked.is_empty() || !fresh_linked.is_empty() || !moved_to_linked.is_empty() {
            let mut gone = moved_gone;
            self.linked.retain(|s| {
                let stale = is_replaced(s.dir);
                if stale {
                    gone.push((s.clone, s.ino));
                }
                !stale
            });
            self.linked.extend_from_slice(&moved_to_linked);
            self.linked.extend_from_slice(&fresh_linked);
            self.linked.sort_by_key(|s| (s.clone, s.ino));
            self.recount_linked(&fresh_linked, gone);
        }
    }

    /// Deleting or adding a clone or hardlink changes the counts of its twins
    /// elsewhere, but macOS reports no change there. So carry a fresh count
    /// over to the whole group, or subtract what was seen to disappear.
    fn recount_linked(&mut self, fresh: &[Shared], mut gone: Vec<(u64, u64)>) {
        if fresh.is_empty() && gone.is_empty() {
            return;
        }
        gone.sort_unstable();
        let refcnts: FxHashMap<u64, u32> = fresh.iter().map(|s| (s.clone, s.refcnt)).collect();
        let nlinks: FxHashMap<u64, u32> = fresh.iter().map(|s| (s.ino, s.nlink)).collect();
        let groups: FxHashSet<u64> = refcnts.keys().copied().chain(gone.iter().map(|g| g.0)).collect();
        for clone in groups {
            let from = self.linked.partition_point(|s| s.clone < clone);
            let to = from + self.linked[from..].partition_point(|s| s.clone == clone);
            let group = &mut self.linked[from..to];
            let Some(before) = group.first().map(|s| s.refcnt) else { continue };
            let lost = &gone[gone.partition_point(|g| g.0 < clone)..gone.partition_point(|g| g.0 <= clone)];
            let refcnt = refcnts.get(&clone).copied().unwrap_or_else(|| {
                let inodes = lost.chunk_by(|a, b| a == b).filter(|l| group.binary_search_by_key(&l[0].1, |s| s.ino).is_err());
                before.saturating_sub(inodes.count() as u32).max(1)
            });
            for links in group.chunk_by_mut(|a, b| a.ino == b.ino) {
                let ino = links[0].ino;
                let nlink = nlinks.get(&ino).copied().unwrap_or_else(|| {
                    let removed = lost.iter().filter(|g| g.1 == ino).count() as u32;
                    links[0].nlink.saturating_sub(removed).max(1)
                });
                links.iter_mut().for_each(|s| (s.refcnt, s.nlink) = (refcnt, nlink));
            }
        }
    }

    /// Up-to-date totals for every directory.
    pub fn accounts(&mut self) -> &Accounts {
        if self.accounts.is_none() || self.accounts_dirty {
            let t = std::time::Instant::now();
            self.settle_shared();
            crate::daemon::trace("    settle", t);
            let mut accounts = self.accounts.take().unwrap_or_default();
            accounts.recompute(self);
            self.accounts_dirty = false;
            return self.accounts.insert(accounts);
        }
        self.accounts.as_ref().unwrap()
    }

    /// Reclaims dead slots. Ids change, so callers must drop any they hold.
    pub fn compact(&mut self) {
        if self.dead == 0 {
            return;
        }
        self.settle_shared();
        let mut remap = vec![NONE; self.len()];
        let live: Vec<NodeId> = (0..self.len() as NodeId).filter(|i| !self.is_dead(*i)).collect();
        for (new, old) in live.iter().enumerate() {
            remap[*old as usize] = new as NodeId;
        }
        let map = |id: NodeId| if id == NONE { NONE } else { remap[id as usize] };
        let mut names = Vec::with_capacity(self.names.len());
        let mut name_end = Vec::with_capacity(live.len());
        for &i in &live {
            names.extend_from_slice(self.name(i));
            name_end.push(names.len() as u32);
        }
        let pick = |v: &[NodeId]| live.iter().map(|i| map(v[*i as usize])).collect::<Vec<_>>();
        let (parent, first_child, next_sibling) = (pick(&self.parent), pick(&self.first_child), pick(&self.next_sibling));
        self.ino = live.iter().map(|i| self.ino[*i as usize]).collect();
        self.own_logical = live.iter().map(|i| self.own_logical[*i as usize]).collect();
        self.own_alloc = live.iter().map(|i| self.own_alloc[*i as usize]).collect();
        self.own_files = live.iter().map(|i| self.own_files[*i as usize]).collect();
        self.flags = live.iter().map(|i| self.flags[*i as usize]).collect();
        self.shared_own = std::mem::take(&mut self.shared_own).into_iter().map(|(k, v)| (map(k), v)).collect();
        self.big = std::mem::take(&mut self.big).into_iter().map(|(k, v)| (map(k), v)).collect();
        self.compact_clone_dirs();
        for d in &mut self.clone_dirs {
            *d = map(*d);
        }
        for s in &mut self.linked {
            s.dir = map(s.dir);
        }
        (self.parent, self.first_child, self.next_sibling) = (parent, first_child, next_sibling);
        (self.name_end, self.names) = (name_end, names);
        self.dead = 0;
        if let Some(a) = &mut self.accounts {
            a.invalidate_topology();
        }
        self.accounts_dirty = true;
    }
}
