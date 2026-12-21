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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Big {
    pub name: Box<[u8]>,
    pub logical: u64,
    pub alloc: u64,
    pub mtime: i64,
    pub shared: bool,
    pub dataless: bool,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, Pod, Zeroable)]
pub struct Name {
    pub offset: u32,
    pub len: u32,
}

pub const DEAD: u8 = 1;
pub const UNREADABLE: u8 = 2;

#[derive(Default)]
pub struct Index {
    pub parent: Vec<NodeId>,
    pub first_child: Vec<NodeId>,
    pub next_sibling: Vec<NodeId>,
    pub ino: Vec<u64>,
    pub name: Vec<Name>,
    pub own: Vec<Own>,
    pub flags: Vec<u8>,
    pub names: Vec<u8>,
    pub big: FxHashMap<NodeId, Box<[Big]>>,
    /// Sorted by (clone, ino) once `settle_shared` has run.
    pub shared: Vec<Shared>,
    /// Directories whose shared files were re-read since the last settle.
    pub shared_changes: FxHashMap<NodeId, Vec<Shared>>,
    /// Shared so that folders can be read without holding the index lock.
    pub measured: Arc<MeasuredFiles>,
    /// Order-free fingerprint of each directory's shared files, so re-reading
    /// a directory whose shared files did not change costs nothing.
    pub shared_print: Vec<u64>,
    pub history: History,
    pub dead: usize,
    /// FSEvents position this index is known to be current with.
    pub event_id: u64,
    pub scanned_at: i64,
    /// Cached totals. Patched in place, or `None` when sharing changed.
    pub accounts: Option<Accounts>,
}

fn fingerprint(s: &Shared) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    (s.clone, s.ino, s.sectors, s.nlink, s.refcnt).hash(&mut h);
    h.finish()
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
    /// Builds an index from a full scan of one root.
    pub fn from_scan(scanned: Scanned, event_id: u64, now: i64) -> Self {
        let mut index = Index { event_id, scanned_at: now, ..Index::default() };
        index.insert(scanned);
        // Everything found by the first scan was already there: not growth.
        index
    }

    #[cfg(test)]
    pub fn known(&self, refresh: bool) -> Known<'_> {
        Known { files: &self.measured, refresh }
    }

    pub fn len(&self) -> usize {
        self.parent.len()
    }

    pub fn is_dead(&self, id: NodeId) -> bool {
        self.flags[id as usize] & DEAD != 0
    }

    pub fn name(&self, id: NodeId) -> &[u8] {
        let n = self.name[id as usize];
        &self.names[n.offset as usize..][..n.len as usize]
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
        for r in &mut records {
            if r.id as usize >= roots {
                r.parent += base as NodeId;
            }
            r.id += base as NodeId;
        }
        let len = base + records.len();
        self.parent.resize(len, NONE);
        self.first_child.resize(len, NONE);
        self.next_sibling.resize(len, NONE);
        self.ino.resize(len, 0);
        self.name.resize(len, Name::default());
        self.own.resize(len, Own::default());
        self.flags.resize(len, 0);
        self.shared_print.resize(len, 0);
        if len - base > PATCH_MAX {
            self.accounts = None;
        }
        if let Some(a) = &mut self.accounts {
            a.resize(len);
        }
        for r in records {
            let i = r.id as usize;
            self.parent[i] = r.parent;
            self.ino[i] = r.ino;
            self.name[i] = Name { offset: self.names.len() as u32, len: r.name.len() as u32 };
            self.names.extend_from_slice(&r.name);
            if r.parent != NONE {
                self.next_sibling[i] = self.first_child[r.parent as usize];
                self.first_child[r.parent as usize] = r.id;
            }
            self.store(r.id, r.listing);
        }
        // Only now does every record have its parent in place.
        if let Some(a) = &mut self.accounts {
            (base..len).for_each(|i| a.patch(&self.parent, i as NodeId, &Own::default(), &self.own[i]));
        }
    }

    fn store(&mut self, id: NodeId, listing: Listing) {
        let i = id as usize;
        self.own[i] = listing.own;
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
        if print != self.shared_print[i] {
            self.shared_print[i] = print;
            // An empty list still matters: it retires what was there before.
            self.shared_changes.insert(id, listing.shared.into_iter().map(|s| Shared { dir: id, ..s }).collect());
            self.accounts = None;
        }
    }

    /// Restores fingerprints after loading, when `shared` is settled.
    pub fn restore_prints(&mut self) {
        self.shared_print = vec![0; self.len()];
        for s in &self.shared {
            let print = &mut self.shared_print[s.dir as usize];
            *print = print.wrapping_add(fingerprint(s));
        }
    }

    /// Replaces one directory's contents with a fresh listing. Returns the
    /// subdirectories that are new and still need scanning.
    pub fn update(&mut self, id: NodeId, mut listing: Listing, now: i64) -> Vec<NewDir> {
        let children = std::mem::take(&mut listing.children);
        let known: FxHashMap<Box<[u8]>, NodeId> = self.children(id).map(|c| (self.name(c).into(), c)).collect();
        let mut kept = FxHashSet::default();
        let mut new = Vec::new();
        for child in children {
            match known.get(&child.name) {
                // A different inode under the same name is a different directory.
                Some(c) if self.ino[*c as usize] == child.ino => {
                    kept.insert(*c);
                }
                _ => new.push(NewDir { parent: id, name: child.name, ino: child.ino, empty: child.empty }),
            }
        }
        for gone in known.into_values().filter(|c| !kept.contains(c)) {
            self.remove(gone, now);
        }
        let i = id as usize;
        let grew = listing.own.fresh as i64 - self.own[i].fresh as i64;
        if grew != 0 {
            self.history.record(&self.path(id), grew, None, now);
        }
        let before = self.own[i];
        self.store(id, listing);
        if let Some(a) = &mut self.accounts {
            a.patch(&self.parent, id, &before, &self.own[i]);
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
        let large: FxHashSet<u64> = grown.iter().filter(|(_, b)| *b >= WORTH_TRACING).map(|(id, _)| self.ino[*id as usize]).collect();
        if large.is_empty() {
            return large;
        }
        (0..base).filter(|id| large.contains(&self.ino[*id as usize]) && !self.is_dead(*id)).map(|id| self.ino[id as usize]).collect()
    }

    /// Newly consumed space in a directory and everything below it.
    pub fn fresh_below(&self, id: NodeId) -> u64 {
        let mut stack = vec![id];
        let mut sum = 0;
        while let Some(n) = stack.pop() {
            stack.extend(self.children(n));
            sum += self.own[n as usize].fresh;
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
            a.detach(&self.parent, id);
        }
        let mut stack = vec![id];
        let mut fresh = 0;
        while let Some(n) = stack.pop() {
            stack.extend(self.children(n));
            if let Some(a) = &mut self.accounts {
                a.overlap -= self.own[n as usize].overlap;
            }
            if std::mem::take(&mut self.shared_print[n as usize]) != 0 {
                self.shared_changes.insert(n, Vec::new());
                self.accounts = None;
            }
            self.flags[n as usize] = DEAD;
            fresh += self.own[n as usize].fresh;
            self.own[n as usize] = Own::default();
            self.big.remove(&n);
            self.dead += 1;
        }
        if fresh != 0 {
            self.history.record(&path, -(fresh as i64), Some(Moved { ino: self.ino[id as usize], elsewhere: false }), now);
        }
    }

    /// Folds pending changes into `shared`, keeping it sorted.
    pub fn settle_shared(&mut self) {
        if self.shared_changes.is_empty() {
            return;
        }
        let changes = std::mem::take(&mut self.shared_changes);
        let mut replaced = vec![false; self.len()];
        for id in changes.keys() {
            replaced[*id as usize] = true;
        }
        let first_time = self.shared.is_empty();
        let mut gone: Vec<(u64, u64)> = Vec::new();
        self.shared.retain(|s| {
            let stale = replaced[s.dir as usize];
            if stale {
                gone.push((s.clone, s.ino));
            }
            !stale
        });
        let fresh: Vec<Shared> = changes.into_values().flatten().collect();
        self.shared.extend_from_slice(&fresh);
        // Stable sort is close to linear here: one long sorted run plus a tail.
        self.shared.sort_by_key(|s| (s.clone, s.ino));
        if !first_time {
            self.recount(&fresh, gone);
        }
    }

    /// Deleting or adding a clone or hardlink changes the counts of its twins
    /// elsewhere, but macOS reports no change there. So carry a fresh count
    /// over to the whole group, or subtract what was seen to disappear.
    fn recount(&mut self, fresh: &[Shared], mut gone: Vec<(u64, u64)>) {
        gone.sort_unstable();
        let refcnts: FxHashMap<u64, u32> = fresh.iter().map(|s| (s.clone, s.refcnt)).collect();
        let nlinks: FxHashMap<u64, u32> = fresh.iter().map(|s| (s.ino, s.nlink)).collect();
        let groups: FxHashSet<u64> = refcnts.keys().copied().chain(gone.iter().map(|g| g.0)).collect();
        for clone in groups {
            let from = self.shared.partition_point(|s| s.clone < clone);
            let to = from + self.shared[from..].partition_point(|s| s.clone == clone);
            let group = &mut self.shared[from..to];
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
        if self.accounts.is_none() {
            let t = std::time::Instant::now();
            self.settle_shared();
            crate::daemon::trace("    settle", t);
        }
        let fresh = self.accounts.take().unwrap_or_else(|| Accounts::compute(self));
        self.accounts.insert(fresh)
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
        let name = live
            .iter()
            .map(|i| {
                let bytes = self.name(*i);
                let n = Name { offset: names.len() as u32, len: bytes.len() as u32 };
                names.extend_from_slice(bytes);
                n
            })
            .collect();
        let pick = |v: &[NodeId]| live.iter().map(|i| map(v[*i as usize])).collect::<Vec<_>>();
        let (parent, first_child, next_sibling) = (pick(&self.parent), pick(&self.first_child), pick(&self.next_sibling));
        self.ino = live.iter().map(|i| self.ino[*i as usize]).collect();
        self.own = live.iter().map(|i| self.own[*i as usize]).collect();
        self.flags = live.iter().map(|i| self.flags[*i as usize]).collect();
        self.shared_print = live.iter().map(|i| self.shared_print[*i as usize]).collect();
        self.big = std::mem::take(&mut self.big).into_iter().map(|(k, v)| (map(k), v)).collect();
        for s in &mut self.shared {
            s.dir = map(s.dir);
        }
        (self.parent, self.first_child, self.next_sibling) = (parent, first_child, next_sibling);
        (self.name, self.names) = (name, names);
        self.dead = 0;
        self.accounts = None;
    }
}
