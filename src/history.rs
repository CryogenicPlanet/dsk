//! Where space appeared and disappeared, in time buckets.

use crate::ledger::Change;
use rustc_hash::FxHashMap;

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

#[derive(Default)]
pub struct History {
    /// (bucket start, directory path) -> net bytes.
    pub changes: FxHashMap<(i64, Box<[u8]>), i64>,
    /// Free bytes in the container over time, oldest first.
    pub free: Vec<(i64, u64)>,
    /// Bytes of swap files over time, oldest first. Begins later than `free`
    /// in an index from before dsk kept it.
    pub swap: Vec<(i64, u64)>,
    /// Changes not yet credited to agent sessions. Never saved.
    pub uncredited: Vec<Change>,
}

/// Coarser buckets with age: 5 minutes for 2 days, hourly for 30, then daily.
fn bucket(at: i64, now: i64) -> i64 {
    let width = match now - at {
        age if age <= 2 * DAY => 5 * MINUTE,
        age if age <= 30 * DAY => HOUR,
        _ => DAY,
    };
    at - at.rem_euclid(width)
}

/// The sample closest to a moment, if any.
fn closest(samples: &[(i64, u64)], at: i64) -> Option<(i64, u64)> {
    samples.iter().copied().min_by_key(|(t, _)| (t - at).abs())
}

/// A folder that came or went, and whether it is still known elsewhere.
pub struct Moved {
    pub ino: u64,
    pub elsewhere: bool,
}

impl History {
    /// `tree`: a whole folder came or went, not files directly inside it.
    pub fn record(&mut self, path: &[u8], bytes: i64, tree: Option<Moved>, now: i64) {
        let (ino, moved) = tree.as_ref().map_or((0, false), |t| (t.ino, t.elsewhere));
        let path_text = String::from_utf8_lossy(path).into_owned();
        self.uncredited.push(Change { path: path_text, bytes, tree: tree.is_some(), ino, moved });
        *self.changes.entry((bucket(now, now), path.into())).or_default() += bytes;
    }

    pub fn sample(&mut self, free: u64, swap: Option<u64>, now: i64) {
        if self.free.last().is_none_or(|(at, _)| now - at >= MINUTE) {
            self.free.push((now, free));
            self.swap.extend(swap.map(|s| (now, s)));
        }
    }

    /// Free space at the sample closest to `at`, if any.
    pub fn free_at(&self, at: i64) -> Option<(i64, u64)> {
        closest(&self.free, at)
    }

    /// Swap at the sample closest to `at`, unless it was not kept yet then.
    pub fn swap_at(&self, at: i64) -> Option<u64> {
        self.swap.first().filter(|(first, _)| *first <= at + 5 * MINUTE)?;
        closest(&self.swap, at).map(|(_, swap)| swap)
    }

    /// Net change per directory since a moment.
    pub fn since(&self, start: i64) -> FxHashMap<&[u8], i64> {
        self.changes.iter().filter(|((at, _), _)| at + 5 * MINUTE > start).fold(
            FxHashMap::default(),
            |mut sums, ((_, path), bytes)| {
                *sums.entry(&path[..]).or_default() += bytes;
                sums
            },
        )
    }

    pub fn prune(&mut self, now: i64) {
        let old = now - 180 * DAY;
        let changes = std::mem::take(&mut self.changes);
        for ((at, path), bytes) in changes.into_iter().filter(|((at, _), _)| *at > old) {
            *self.changes.entry((bucket(at, now), path)).or_default() += bytes;
        }
        self.changes.retain(|_, bytes| *bytes != 0);
        for samples in [&mut self.free, &mut self.swap] {
            let mut last = i64::MIN;
            samples.retain(|(at, _)| {
                let slot = if now - at <= 2 * DAY { *at } else { bucket(*at, now) };
                let keep = *at > old && slot != last;
                last = slot;
                keep
            });
        }
    }
}
