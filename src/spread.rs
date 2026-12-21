//! Picks the handful of folders that best explain a total.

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
