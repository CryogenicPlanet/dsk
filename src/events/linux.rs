//! inotify: one watch per folder, set before the folder is read. The kernel
//! remembers nothing from while dsk was not running.

use super::Inbox;
use crate::daemon::below;
use crate::error::{Error, Result};
use crate::store::JournalId;
use rustc_hash::{FxHashMap, FxHashSet};
use std::ffi::{CString, c_int};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// How often to read everything again. A new hard link, or a copy that shares
/// blocks, changes what a file frees without an event for its folder. More
/// often if some folders could not be watched.
pub fn reread_after(missing: u64) -> Option<Duration> {
    Some(Duration::from_secs(if missing > 0 { 600 } else { 6 * 3600 }))
}

/// Writing alone is not reported, as on macOS: files that stay open are
/// checked again anyway, and a busy log would wake dsk for every line.
const MASK: u32 = libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_ATTRIB
    | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW | libc::IN_EXCL_UNLINK;

/// The folders being watched.
pub struct Watches {
    inotify: Option<OwnedFd>,
    /// Where each watched folder was when it was last read. After a move, the
    /// folders it left and reached are read again, and so is everything in it.
    paths: Mutex<FxHashMap<c_int, Box<[u8]>>>,
    /// Folders the kernel had no watch left for.
    unwatched: Mutex<FxHashSet<Box<[u8]>>>,
}

impl Default for Watches {
    fn default() -> Watches {
        // SAFETY: a valid descriptor is ours alone.
        let inotify = unsafe {
            let fd = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
            (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
        };
        Watches { inotify, paths: Mutex::default(), unwatched: Mutex::default() }
    }
}

impl Watches {
    /// Every change after this is reported, so the folder is to be read next.
    pub fn add(&self, path: &[u8]) {
        let Some((fd, c)) = self.inotify.as_ref().zip(CString::new(path).ok()) else { return };
        // SAFETY: valid descriptor and C string.
        let watch = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), MASK) };
        if watch >= 0 {
            self.paths.lock().unwrap_or_else(PoisonError::into_inner).insert(watch, path.into());
            let mut unwatched = self.unwatched.lock().unwrap_or_else(PoisonError::into_inner);
            if !unwatched.is_empty() {
                unwatched.remove(path);
            }
        } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSPC) {
            let mut unwatched = self.unwatched.lock().unwrap_or_else(PoisonError::into_inner);
            if unwatched.is_empty() {
                eprintln!("the limit fs.inotify.max_user_watches is reached, so some folders are read again for every question");
            }
            unwatched.insert(path.into());
        }
    }

    /// The descriptor of the watches, and a file in memory that says what each
    /// is for and which folders are still to be read.
    pub fn hand_over(&self, waiting: &[Box<[u8]>]) -> Option<(RawFd, File)> {
        if self.missing() > 0 {
            return None;
        }
        let paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        let watches = paths.iter().map(|(watch, path)| (*watch, path));
        let mut notes = Vec::new();
        for (watch, path) in watches.chain(waiting.iter().map(|path| (-1, path))) {
            notes.extend(watch.to_le_bytes());
            notes.extend((path.len() as u32).to_le_bytes());
            notes.extend(&path[..]);
        }
        // SAFETY: valid C string; a valid descriptor is ours alone.
        let mut file = unsafe {
            let fd = libc::memfd_create(c"dsk-watches".as_ptr(), libc::MFD_CLOEXEC);
            (fd >= 0).then(|| File::from_raw_fd(fd))?
        };
        file.write_all(&notes).ok()?;
        file.rewind().ok()?;
        Some((self.inotify.as_ref()?.as_raw_fd(), file))
    }

    /// How many folders could not be watched.
    pub fn missing(&self) -> u64 {
        self.unwatched.lock().unwrap_or_else(PoisonError::into_inner).len() as u64
    }

    /// Those of them that a question matters to, by a test of their path below
    /// the volume. `None` if there are more than `most`.
    pub fn missing_in(&self, volume: &[u8], most: usize, matters: impl Fn(&[u8]) -> bool) -> Option<Vec<Box<[u8]>>> {
        let mut unwatched = self.unwatched.lock().unwrap_or_else(PoisonError::into_inner);
        // Folders that were moved or deleted since are still there by their old names.
        unwatched.retain(|p| !below(volume, p).is_some_and(&matters) || crate::sys::lstat(p).is_ok());
        let found: Vec<_> = unwatched.iter().filter_map(|p| below(volume, p)).filter(|p| matters(p)).take(most + 1).map(Box::from).collect();
        (found.len() <= most).then_some(found)
    }

    /// Before everything is read again, which finds out anew.
    pub fn forget_missing(&self) {
        self.unwatched.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }
}

impl Inbox {
    /// Goes on with the watches of the program that ran before.
    pub fn inherited(inotify: RawFd, mut notes: File) -> Option<Inbox> {
        let mut bytes = Vec::new();
        notes.read_to_end(&mut bytes).ok()?;
        // SAFETY: an open descriptor that was left for us alone.
        let inotify = Some(unsafe { OwnedFd::from_raw_fd(inotify) });
        let mut paths = FxHashMap::default();
        let mut waiting = Vec::new();
        let mut rest = &bytes[..];
        while let Some((header, after)) = rest.split_first_chunk::<8>() {
            let [watch, len]: [i32; 2] = bytemuck::pod_read_unaligned(header);
            let (path, after) = after.split_at_checked(len as usize)?;
            if watch < 0 { waiting.push(path) } else { drop(paths.insert(watch, path.into())) }
            rest = after;
        }
        let inbox = Inbox { watches: Watches { inotify, paths: Mutex::new(paths), unwatched: Mutex::default() }, ..Inbox::default() };
        waiting.into_iter().for_each(|path| inbox.mark(path));
        Some(inbox)
    }
}

/// Reads events until dropped.
pub struct Watcher {
    stop: UnixStream,
    thread: JoinHandle<()>,
}

impl Watcher {
    /// Returns once nothing more will be put in the inbox.
    pub fn stop(self) {
        drop(self.stop);
        let _ = self.thread.join();
    }
}

/// Saved positions mean nothing here, but have to be there.
pub fn current_event_id() -> u64 {
    0
}

pub fn journal_id(_: i32) -> Option<JournalId> {
    Some(*b"linux-no-journal")
}

impl Watcher {
    pub fn start(volume: &[u8], _: i32, _: u64, inbox: Arc<Inbox>) -> Result<Watcher> {
        if inbox.watches.inotify.is_none() {
            return Err(Error::Watch);
        }
        {
            let mut g = inbox.lock();
            g.history_done = true;
            if !g.markers.is_empty() {
                inbox.watches.add(&crate::scan::join(volume, &g.markers));
            }
        }
        let (stop, stopped) = UnixStream::pair().map_err(|_| Error::Watch)?;
        let volume = volume.to_vec();
        let thread = std::thread::spawn(move || listen(&volume, &inbox, stopped));
        Ok(Watcher { stop, thread })
    }
}

fn listen(volume: &[u8], inbox: &Inbox, stopped: UnixStream) {
    let Some(inotify) = &inbox.watches.inotify else { return };
    let mut file = File::from(match inotify.try_clone() {
        Ok(fd) => fd,
        Err(e) => return eprintln!("reading changes: {e}"),
    });
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let wait = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut fds = [wait(file.as_raw_fd()), wait(stopped.as_raw_fd())];
        // SAFETY: two valid descriptors.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        // Readable once the other end is closed.
        if fds[1].revents != 0 {
            return;
        }
        if let Ok(n) = file.read(&mut buf) {
            receive(volume, inbox, &buf[..n]);
        }
    }
}

fn receive(volume: &[u8], inbox: &Inbox, mut events: &[u8]) {
    let mut paths = inbox.watches.paths.lock().unwrap_or_else(PoisonError::into_inner);
    let mut g = inbox.lock();
    // Four numbers, then as many bytes of name as the last one says.
    while let Some((header, rest)) = events.split_first_chunk::<16>() {
        let [watch, mask, _, len]: [u32; 4] = bytemuck::pod_read_unaligned(header);
        let (name, rest) = rest.split_at((len as usize).min(rest.len()));
        events = rest;
        if mask & libc::IN_Q_OVERFLOW != 0 {
            g.dirs.insert(Box::default(), true);
            continue;
        }
        if mask & libc::IN_IGNORED != 0 {
            paths.remove(&(watch as c_int));
            continue;
        }
        let Some(dir) = paths.get(&(watch as c_int)).and_then(|p| below(volume, p)) else { continue };
        if !g.markers.is_empty() && (dir == &g.markers[..] || g.marker(dir).is_some()) {
            let name = name.split(|b| *b == 0).next().unwrap_or_default();
            if let Some(n) = g.marker(&crate::scan::join(dir, name)) {
                g.marker_seen = g.marker_seen.max(n);
            }
            continue;
        }
        if !g.dirs.contains_key(dir) {
            g.dirs.insert(dir.into(), false);
        }
    }
    drop(g);
    drop(paths);
    inbox.arrived.notify_all();
}
