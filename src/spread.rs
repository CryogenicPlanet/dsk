//! Picks the handful of folders that best explain a total.

use std::collections::{BTreeMap, BTreeSet};

/// Sums amounts up their folders, then picks the folders that best explain
/// the total, largest first.
pub fn by_folder<'a>(amounts: impl Iterator<Item = (&'a str, u64)>, limit: usize) -> Vec<(String, u64)> {
    let mut total: BTreeMap<&str, u64> = BTreeMap::new();
    let mut inside: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (path, bytes) in amounts.filter(|(_, b)| *b > 0) {
        let mut at = path;
        *total.entry(at).or_default() += bytes;
        while !at.is_empty() {
            let up = at.rsplit_once('/').map_or("", |(up, _)| up);
            inside.entry(up).or_default().insert(at);
            *total.entry(up).or_default() += bytes;
            at = up;
        }
    }
    if total.is_empty() {
        return Vec::new();
    }
    let weight = |p: &str| total.get(p).copied().unwrap_or(0);
    let children = |p: &str| inside.get(p).map(|c| c.iter().copied().collect()).unwrap_or_default();
    spread("", limit, &weight, &children).into_iter().map(|p| (p.to_string(), weight(p))).collect()
}

/// Descends while a folder is mostly explained by its children, and stops
/// where the space actually spreads out.
pub fn spread<T: Copy>(root: T, limit: usize, weight: &impl Fn(T) -> u64, children: &impl Fn(T) -> Vec<T>) -> Vec<T> {
    let total = weight(root);
    let floor = (total / 200).max(1);
    let mut chosen = vec![root];
    // Repeatedly open up the heaviest folder that is still worth opening.
    let mut closed: Vec<T> = Vec::new();
    let mut opened_root = false;
    while let Some(at) = (0..chosen.len()).max_by_key(|i| weight(chosen[*i])) {
        let node = chosen.swap_remove(at);
        let own = weight(node);
        let mut big: Vec<T> = children(node).into_iter().filter(|c| weight(*c) >= floor.max(own / 20)).collect();
        let explained: u64 = big.iter().map(|c| weight(*c)).sum();
        if !opened_root {
            // Naming only the folder that was asked about says nothing.
            opened_root = true;
            big.sort_by_key(|c| std::cmp::Reverse(weight(*c)));
            big.truncate(limit);
            if !big.is_empty() {
                chosen = big;
                continue;
            }
        }
        // Opening must keep most of the total visible and fit the limit.
        let fits = chosen.len() + closed.len() + big.len() <= limit;
        if explained >= own / 10 * 7 && !big.is_empty() && fits {
            chosen.extend(big);
        } else {
            closed.push(node);
        }
    }
    closed.sort_by_key(|n| std::cmp::Reverse(weight(*n)));
    closed.truncate(limit);
    closed
}
