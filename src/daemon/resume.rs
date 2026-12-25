//! Restarts on Linux, where nothing records what changes while dsk is not
//! running. In place, a new version takes over the watches of the old one.
//! Otherwise, folders whose entries changed are read first, and the rest in
//! the background, unless btrfs can tell exactly what changed.

use super::{Arc, Engine, Index, Instant, Live, NodeId, lock};
use crate::btrfs;
use crate::error::{Context, Result};
use crate::events::Inbox;
use crate::index::Checkpoint;
use crate::sys;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

/// An event takes this long at most to be noticed, with a lot to spare.
const NOTICED_AFTER: Duration = Duration::from_secs(5);
/// Clocks for file times are a little behind.
const CLOCK_MARGIN: i64 = 2;
const CHUNK: usize = 16 * 1024;
const THREADS: usize = 8;
const HANDOVER: &str = "DSK_HANDOVER";

impl Engine {
    /// The folders at the top of btrfs subvolumes, all of which have inode 256.
    fn subvolumes(&self, index: &Index) -> Vec<NodeId> {
        (0..index.len() as NodeId).filter(|id| sys::disk_order(index.ino[*id as usize]) == sys::disk_order(256) && !index.is_dead(*id)).collect()
    }

    /// Called when every change so far was read. What was true a moment ago
    /// can then be relied on.
    pub(super) fn move_checkpoint(&self, live: &mut Live) {
        if live.unread.count > 0 || !live.replayed || self.inbox.watches.missing() > 0 {
            live.next_checkpoint = None;
            return;
        }
        if live.next_checkpoint.as_ref().is_some_and(|(at, _)| at.elapsed() >= NOTICED_AFTER) {
            live.index.checkpoint = live.next_checkpoint.take().map(|(_, c)| c);
        }
        if live.next_checkpoint.is_none() {
            let index = &live.index;
            let generation = |id: &NodeId| Some((index.ino[*id as usize], btrfs::generation(&self.absolute(&index.path(*id)))?));
            let volumes = self.subvolumes(index).iter().filter_map(generation).collect();
            live.next_checkpoint = Some((Instant::now(), Checkpoint { at: sys::now(), volumes, waiting: Vec::new() }));
        }
    }

    fn waiting(&self, live: &Live) -> Vec<Box<[u8]>> {
        live.recheck.keys().cloned().chain(self.inbox.lock().dirs.keys().cloned()).collect()
    }

    /// Folders that were to be read again later. Saved with the checkpoint.
    pub(super) fn note_waiting(&self, live: &mut Live) {
        let waiting = self.waiting(live);
        if let Some(c) = &mut live.index.checkpoint {
            c.waiting = waiting;
        }
    }

    /// Finds out what changed since the index was saved.
    pub(super) fn resume(&self) {
        let started = Instant::now();
        let (count, checkpoint) = {
            let mut guard = lock(&self.live);
            let Some(live) = guard.as_mut() else { return };
            live.sort_out(vec![(Box::default(), true)]);
            (live.index.len(), live.index.checkpoint.clone())
        };
        let checkpoint = checkpoint.unwrap_or_default();
        checkpoint.waiting.iter().for_each(|dir| self.inbox.mark(dir));
        let mut changed = 0;
        for from in (0..count).step_by(CHUNK) {
            if self.stopping() {
                return;
            }
            let paths: Vec<Vec<u8>> = {
                let guard = lock(&self.live);
                let Some(live) = guard.as_ref() else { return };
                let ids = from as NodeId..count.min(from + CHUNK) as NodeId;
                ids.filter(|id| !live.index.is_dead(*id)).map(|id| live.index.path(id)).collect()
            };
            let next = AtomicUsize::new(0);
            let found: Vec<&Vec<u8>> = std::thread::scope(|s| {
                let look = || std::iter::from_fn(|| paths.get(next.fetch_add(1, Relaxed))).filter(|p| self.changed_since(p, checkpoint.at)).collect::<Vec<_>>();
                let workers: Vec<_> = (0..THREADS).map(|_| s.spawn(look)).collect();
                workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
            });
            changed += found.len();
            found.into_iter().for_each(|dir| self.inbox.mark(dir));
        }
        eprintln!("checked {count} folders in {:.1}s, {changed} changed", started.elapsed().as_secs_f64());
        self.ask_btrfs(&checkpoint);
    }

    /// Watches a folder, then tells whether its entries changed before that.
    fn changed_since(&self, rel: &[u8], at: i64) -> bool {
        let path = self.absolute(rel);
        self.inbox.watches.add(&path);
        sys::changed_at(&path).is_none_or(|changed| changed >= at - CLOCK_MARGIN)
    }

    /// Of a subvolume that btrfs can answer for, only what changed has to be
    /// read. All folders are watched by now, so nothing falls in between.
    fn ask_btrfs(&self, checkpoint: &Checkpoint) {
        let started = Instant::now();
        let volumes: Vec<(NodeId, Vec<u8>, u64)> = {
            let guard = lock(&self.live);
            let Some(live) = guard.as_ref() else { return };
            let since = |id: &NodeId| checkpoint.volumes.iter().find(|(ino, _)| *ino == live.index.ino[*id as usize]).map(|(_, g)| *g);
            self.subvolumes(&live.index).into_iter().filter_map(|id| Some((id, self.absolute(&live.index.path(id)), since(&id)?))).collect()
        };
        let known: Vec<(NodeId, Vec<u64>)> = volumes.into_iter().filter_map(|(id, path, since)| Some((id, btrfs::changed_folders(&path, since)?))).collect();
        if known.is_empty() {
            return;
        }
        let mut guard = lock(&self.live);
        let Some(live) = guard.as_mut() else { return };
        let tops = self.subvolumes(&live.index);
        let mut changed = 0;
        for (top, folders) in &known {
            // Inode numbers mean something only within the subvolume.
            let folders: rustc_hash::FxHashSet<u64> = folders.iter().map(|ino| sys::disk_order(*ino)).collect();
            let mut stack = vec![*top];
            while let Some(id) = stack.pop() {
                stack.extend(live.index.children(id).filter(|c| !tops.contains(c)));
                live.unread.remove(id);
                if folders.contains(&sys::disk_order(live.index.ino[id as usize])) {
                    changed += 1;
                    self.inbox.mark(&live.index.path(id));
                }
            }
        }
        eprintln!("btrfs listed {changed} changed folders in {} subvolumes in {:.2}s", known.len(), started.elapsed().as_secs_f64());
    }

    /// Becomes another version of dsk, which goes on with the same watches.
    /// Returns only if that fails, and then nothing is lost but time.
    pub(super) fn hand_over(&self, exe: PathBuf, guard: &File, save: impl FnOnce(&mut Live) -> Result<()>) -> Result<()> {
        let _reading = lock(&self.reading);
        // Questions are told to ask again until the new version answers them.
        self.loading.store(true, Relaxed);
        let mut live = lock(&self.live).take();
        let mut command = Command::new(exe);
        command.arg("daemon").env_remove(HANDOVER);
        // Ends the thread that reads events. What comes later waits in the kernel.
        if let Some(watcher) = lock(&self.watcher).take() {
            watcher.stop();
        }
        if let Some(live) = &mut live {
            save(live)?;
            let complete = live.unread.count == 0 && live.replayed && !self.inbox.lock().dirs.values().any(|deep| *deep);
            if complete && let Some((inotify, notes)) = self.inbox.watches.hand_over(&self.waiting(live)) {
                let keep = [inotify, notes.as_raw_fd(), guard.as_raw_fd()];
                keep.iter().for_each(|fd| sys::keep_open(*fd));
                command.env(HANDOVER, keep.map(|fd| fd.to_string()).join(","));
                std::mem::forget(notes);
            }
        }
        Err(command.exec()).context("starting the new version")
    }
}

/// What the version before this one left open: its watches, and the lock.
pub(super) fn inherit() -> Option<(Arc<Inbox>, File)> {
    let fds: Vec<RawFd> = std::env::var(HANDOVER).ok()?.split(',').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let [inotify, notes, guard] = fds[..] else { return None };
    if !fds.iter().all(|fd| *fd > 2 && sys::close_on_exec(*fd)) {
        return None;
    }
    // SAFETY: open, and left for us alone by the program that ran before.
    let (notes, guard) = unsafe { (File::from_raw_fd(notes), File::from_raw_fd(guard)) };
    Some((Arc::new(Inbox::inherited(inotify, notes)?), guard))
}

