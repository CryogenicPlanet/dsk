//! Which directories changed. Each system has a module of its own that fills
//! the inbox.

use rustc_hash::FxHashMap;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;

#[derive(Default)]
pub struct Pending {
    /// Directory path relative to the volume -> rescan everything below too.
    pub dirs: FxHashMap<Box<[u8]>, bool>,
    pub last_id: u64,
    pub history_done: bool,
    pub ids_wrapped: bool,
    /// Directory (relative to the volume) whose numbered children are markers.
    pub markers: Box<[u8]>,
    pub marker_seen: u64,
}

impl Pending {
    /// The number in `<markers>/<number>`, if the path is one.
    fn marker(&self, path: &[u8]) -> Option<u64> {
        let number = path.strip_prefix(&self.markers[..])?.strip_prefix(b"/")?;
        (!self.markers.is_empty()).then(|| std::str::from_utf8(number).ok()?.parse().ok())?
    }
}

#[derive(Default)]
pub struct Inbox {
    pub watches: Watches,
    pending: Mutex<Pending>,
    arrived: Condvar,
}

impl Inbox {
    pub fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn wait(&self, at_most: Duration) {
        let g = self.lock();
        if g.dirs.is_empty() {
            drop(self.arrived.wait_timeout(g, at_most));
        }
    }

    /// Waits for a marker's event. Events arrive in order, so every change
    /// made before the marker is then in `dirs`.
    pub fn wait_for_marker(&self, number: u64, at_most: Duration) -> bool {
        let g = self.lock();
        let (g, _) = self.arrived.wait_timeout_while(g, at_most, |p| p.marker_seen < number).unwrap_or_else(PoisonError::into_inner);
        g.marker_seen >= number
    }

    pub fn wake(&self) {
        self.arrived.notify_all();
    }

    pub fn mark(&self, dir: &[u8]) {
        let mut g = self.lock();
        if !g.dirs.contains_key(dir) {
            g.dirs.insert(dir.into(), false);
        }
    }

    /// Has everything below a folder read again.
    pub fn mark_all(&self, dir: &[u8]) {
        self.lock().dirs.insert(dir.into(), true);
    }
}
