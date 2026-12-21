//! Turns per-directory facts into three totals for every subtree:
//!
//! * `on_disk`: each physical block counted once within the subtree
//! * `frees`: what deleting the subtree would give back
//! * `logical`: what the files claim
//!
//! A group of files sharing blocks is charged at lowest common ancestors.
//! With the group's directories in depth-first order, subtracting the size at
//! the common ancestor of each neighbouring pair makes *every* subtree sum
//! count the group exactly once. Likewise, a group's bytes come back only to a
//! folder holding all its members, so they are credited at their common ancestor.

use crate::index::{CloneGroup, Index, NONE, NodeId, Own, Shared};

const THREADS: usize = 8;

#[derive(Default)]
pub struct Accounts {
    pub logical: Vec<u64>,
    /// What `/usr/bin/du` reports: hardlinks once, clones every time.
    pub du: Vec<u64>,
    pub on_disk: Vec<u64>,
    pub frees: Vec<u64>,
    pub files: Vec<u64>,
    /// Cached depth-first positions for `parent`; cleared when directory topology changes.
    pub dfs_pos: Vec<u32>,
    /// Root total of bytes that may be counted twice (see `Own::overlap`).
    pub overlap: u64,
}

fn sum_up(parent: &[NodeId], values: &mut [u64]) {
    for i in (1..values.len()).rev() {
        // Wrapping: duplicates may be charged above before sizes arrive.
        values[parent[i] as usize] = values[parent[i] as usize].wrapping_add(values[i]);
    }
}

/// Works because a parent's id is always smaller than its children's.
#[inline]
fn common_ancestor(parent: &[NodeId], mut a: NodeId, mut b: NodeId) -> NodeId {
    while a != b {
        if a > b {
            a = parent[a as usize];
        } else {
            b = parent[b as usize];
        }
    }
    a
}

/// Position of every directory in a depth-first walk, without walking.
fn depth_first(parent: &[NodeId]) -> Vec<u32> {
    let n = parent.len();
    let mut size = vec![1u32; n];
    for i in (1..n).rev() {
        size[parent[i] as usize] += size[i];
    }
    let mut position = vec![0u32; n];
    let mut next = vec![1u32; n];
    for i in 1..n {
        let p = parent[i] as usize;
        position[i] = position[p] + next[p];
        next[p] += size[i];
    }
    position
}

struct Charges {
    /// Extra hardlink names, which `du` also counts only once.
    links: Vec<(NodeId, u32)>,
    duplicate: Vec<(NodeId, u32)>,
    freed: Vec<(NodeId, u32)>,
}

fn charge_clones(
    groups: &[CloneGroup],
    clone_dirs: &[NodeId],
    parent: &[NodeId],
    position: &[u32],
) -> Charges {
    let mut out = Charges { links: Vec::new(), duplicate: Vec::new(), freed: Vec::new() };
    let mut dirs: Vec<NodeId> = Vec::new();
    for g in groups {
        let start = g.start as usize;
        let ds = &clone_dirs[start..start + g.len as usize];
        let sectors = g.sectors;
        match ds.len() {
            0 => continue,
            1 => {
                if g.refcnt <= 1 {
                    out.freed.push((ds[0], sectors));
                }
            }
            2 => {
                let top = common_ancestor(parent, ds[0], ds[1]);
                out.duplicate.push((top, sectors));
                if g.refcnt <= 2 {
                    out.freed.push((top, sectors));
                }
            }
            _ => {
                dirs.clear();
                dirs.extend_from_slice(ds);
                dirs.sort_unstable_by_key(|d| position[*d as usize]);
                out.duplicate.extend(dirs.windows(2).map(|w| (common_ancestor(parent, w[0], w[1]), sectors)));
                if ds.len() as u32 >= g.refcnt {
                    let top = common_ancestor(parent, dirs[0], dirs[dirs.len() - 1]);
                    out.freed.push((top, sectors));
                }
            }
        }
    }
    out
}

fn charge_linked(members: &[Shared], parent: &[NodeId], position: &[u32]) -> Charges {
    let mut out = Charges { links: Vec::new(), duplicate: Vec::new(), freed: Vec::new() };
    let mut dirs: Vec<NodeId> = Vec::new();
    let mut at: Vec<NodeId> = Vec::new();
    for group in members.chunk_by(|a, b| a.clone == b.clone) {
        let sectors = group.iter().map(|s| s.sectors).min().unwrap_or(0);
        dirs.clear();
        dirs.extend(group.iter().map(|s| s.dir));
        dirs.sort_unstable_by_key(|d| position[*d as usize]);
        out.duplicate.extend(dirs.windows(2).map(|w| (common_ancestor(parent, w[0], w[1]), sectors)));

        let mut inodes = 0;
        let mut all_links_here = true;
        for links in group.chunk_by(|a, b| a.ino == b.ino) {
            inodes += 1;
            all_links_here &= links.len() as u32 >= links[0].nlink;
            if links.len() > 1 {
                at.clear();
                at.extend(links.iter().map(|s| s.dir));
                at.sort_unstable_by_key(|d| position[*d as usize]);
                out.links.extend(at.windows(2).map(|w| (common_ancestor(parent, w[0], w[1]), links[0].sectors)));
            }
        }
        if all_links_here && inodes >= group[0].refcnt {
            // First and last in depth-first order span the whole group.
            let top = common_ancestor(parent, dirs[0], dirs[dirs.len() - 1]);
            out.freed.push((top, sectors));
        }
    }
    out
}

/// Cuts the sorted members into chunks without splitting a group.
fn split(mut members: &[Shared], parts: usize) -> Vec<&[Shared]> {
    let size = members.len().div_ceil(parts).max(1);
    let mut out = Vec::with_capacity(parts);
    while members.len() > size {
        let key = members[size].clone;
        let cut = members.partition_point(|s| s.clone <= key);
        let (head, tail) = members.split_at(cut);
        out.push(head);
        members = tail;
    }
    if !members.is_empty() {
        out.push(members);
    }
    out
}

impl Accounts {
    /// Recomputes all totals in place, reusing existing allocations and cached
    /// `dfs_pos` when the directory tree shape has not changed.
    pub fn recompute(&mut self, index: &Index) {
        let parent = &index.parent[..];
        let n = parent.len();
        let has_shared = !index.clone_groups.is_empty() || !index.linked.is_empty();
        let need_dfs = has_shared && self.dfs_pos.len() != n;

        let mut logical = std::mem::take(&mut self.logical);
        let mut du = std::mem::take(&mut self.du);
        let mut on_disk = std::mem::take(&mut self.on_disk);
        let mut frees = std::mem::take(&mut self.frees);
        let mut files = std::mem::take(&mut self.files);
        let mut dfs_pos = std::mem::take(&mut self.dfs_pos);

        let copy_u64 = |dst: &mut Vec<u64>, src: &[u64]| {
            if dst.len() == src.len() {
                dst.copy_from_slice(src);
            } else {
                dst.clear();
                dst.extend_from_slice(src);
            }
        };

        // Overlap `depth_first` (if needed) with copying the five columns into place.
        let overlap = std::thread::scope(|s| {
            let pos_h = need_dfs.then(|| {
                s.spawn(|| {
                    dfs_pos = depth_first(parent);
                })
            });
            let c1 = s.spawn(|| {
                copy_u64(&mut logical, &index.own_logical);
                copy_u64(&mut du, &index.own_alloc);
            });
            let c2 = s.spawn(|| {
                copy_u64(&mut on_disk, &index.own_alloc);
                files.resize(n, 0);
                for (d, &f) in files.iter_mut().zip(&index.own_files) {
                    *d = u64::from(f);
                }
            });
            copy_u64(&mut frees, &index.own_alloc);
            let mut overlap = 0u64;
            for (&id, so) in &index.shared_own {
                frees[id as usize] = so.exclusive;
                overlap += so.overlap;
            }
            if let Some(h) = pos_h {
                let _ = h.join();
            }
            let _ = (c1.join(), c2.join());
            overlap
        });

        if has_shared {
            let charges: Vec<Charges> = std::thread::scope(|s| {
                let position = &dfs_pos[..];
                let mut workers = Vec::with_capacity(THREADS + 2);

                if !index.clone_groups.is_empty() {
                    let total = index.clone_groups.len();
                    let chunk = total.div_ceil(THREADS).max(1);
                    for groups in index.clone_groups.chunks(chunk) {
                        let clone_dirs = &index.clone_dirs[..];
                        workers.push(s.spawn(move || charge_clones(groups, clone_dirs, parent, position)));
                    }
                }
                if !index.linked.is_empty() {
                    let parts = if index.linked.len() > 8192 { 2 } else { 1 };
                    for part in split(&index.linked, parts) {
                        workers.push(s.spawn(move || charge_linked(part, parent, position)));
                    }
                }
                workers.into_iter().filter_map(|w| w.join().ok()).collect()
            });
            for c in charges {
                for (dir, sectors) in c.links {
                    du[dir as usize] = du[dir as usize].wrapping_sub(u64::from(sectors) * 512);
                }
                for (dir, sectors) in c.duplicate {
                    on_disk[dir as usize] = on_disk[dir as usize].wrapping_sub(u64::from(sectors) * 512);
                }
                for (dir, sectors) in c.freed {
                    frees[dir as usize] += u64::from(sectors) * 512;
                }
            }
        }

        if n > 16_384 {
            std::thread::scope(|s| {
                s.spawn(|| sum_up(parent, &mut logical));
                s.spawn(|| sum_up(parent, &mut du));
                s.spawn(|| sum_up(parent, &mut on_disk));
                s.spawn(|| sum_up(parent, &mut frees));
                sum_up(parent, &mut files);
            });
        } else {
            for column in [&mut logical, &mut du, &mut on_disk, &mut frees, &mut files] {
                sum_up(parent, column);
            }
        }
        self.logical = logical;
        self.du = du;
        self.on_disk = on_disk;
        self.frees = frees;
        self.files = files;
        self.dfs_pos = dfs_pos;
        self.overlap = overlap;
    }

    pub fn invalidate_topology(&mut self) {
        self.dfs_pos.clear();
    }

    fn columns(&mut self) -> [&mut Vec<u64>; 5] {
        [&mut self.logical, &mut self.du, &mut self.on_disk, &mut self.frees, &mut self.files]
    }

    pub fn resize(&mut self, len: usize) {
        self.columns().into_iter().for_each(|c| c.resize(len, 0));
    }

    fn add_up(&mut self, parent: &[NodeId], from: NodeId, delta: [u64; 5]) {
        let ancestors = std::iter::successors(Some(from), |n| Some(parent[*n as usize]).filter(|p| *p != NONE));
        for n in ancestors {
            for (column, d) in self.columns().into_iter().zip(delta) {
                column[n as usize] = column[n as usize].wrapping_add(d);
            }
        }
    }

    /// Applies one directory's change to it and everything above it. Correct
    /// only while the directory's shared files are unchanged.
    pub fn patch(&mut self, parent: &[NodeId], id: NodeId, before: &Own, after: &Own) {
        let d = |f: fn(&Own) -> u64| f(after).wrapping_sub(f(before));
        let alloc = d(|o| o.alloc);
        let files = d(|o| u64::from(o.files));
        self.overlap = self.overlap.wrapping_add(d(|o| o.overlap));
        self.add_up(parent, id, [d(|o| o.logical), alloc, alloc, d(|o| o.exclusive), files]);
    }

    /// Takes a subtree's totals off everything above it. Its overlap is left
    /// to the caller, who visits each directory anyway.
    pub fn detach(&mut self, parent: &[NodeId], id: NodeId) {
        let delta = self.columns().map(|c| c[id as usize].wrapping_neg());
        self.add_up(parent, parent[id as usize], delta);
    }
}
