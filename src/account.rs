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

use crate::index::{Index, NONE, NodeId, Own, Shared};

const THREADS: usize = 8;

#[derive(Default)]
pub struct Accounts {
    pub logical: Vec<u64>,
    /// What `/usr/bin/du` reports: hardlinks once, clones every time.
    pub du: Vec<u64>,
    pub on_disk: Vec<u64>,
    pub frees: Vec<u64>,
    pub files: Vec<u64>,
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

fn charge(members: &[Shared], parent: &[NodeId], position: &[u32]) -> Charges {
    let mut out = Charges { links: Vec::new(), duplicate: Vec::new(), freed: Vec::new() };
    let mut dirs: Vec<NodeId> = Vec::new();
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
                let mut at: Vec<NodeId> = links.iter().map(|s| s.dir).collect();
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
    out.push(members);
    out
}

impl Accounts {
    /// `index.shared` must be settled.
    pub fn compute(index: &Index) -> Accounts {
        let parent = &index.parent[..];
        let column = |f: fn(&Own) -> u64| index.own.iter().map(f).collect::<Vec<u64>>();
        let mut logical = column(|o| o.logical);
        let mut du = column(|o| o.alloc);
        let mut frees = column(|o| o.exclusive);
        let mut files = column(|o| u64::from(o.files));
        let mut on_disk = du.clone();

        let position = depth_first(parent);
        let charges: Vec<Charges> = std::thread::scope(|s| {
            let position = &position[..];
            let workers: Vec<_> = split(&index.shared, THREADS)
                .into_iter()
                .map(|part| s.spawn(move || charge(part, parent, position)))
                .collect();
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
        for column in [&mut logical, &mut du, &mut on_disk, &mut frees, &mut files] {
            sum_up(parent, column);
        }
        Accounts { logical, du, on_disk, frees, files, overlap: index.own.iter().map(|o| o.overlap).sum() }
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
