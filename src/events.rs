//! FSEvents: which directories changed, including while dsk was not running.

use crate::error::{Error, Result};
use crate::store::JournalId;
use rustc_hash::FxHashMap;
use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

type CFRef = *const c_void;

#[repr(C)]
struct StreamContext {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    describe: *const c_void,
}

#[repr(C)]
struct UuidBytes([u8; 16]);

type Callback = extern "C" fn(CFRef, *mut c_void, usize, *const *const c_char, *const u32, *const u64);

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreateRelativeToDevice(
        alloc: CFRef, callback: Callback, context: *const StreamContext, device: i32,
        paths: CFRef, since: u64, latency: f64, flags: u32,
    ) -> CFRef;
    fn FSEventStreamSetDispatchQueue(stream: CFRef, queue: *mut c_void);
    fn FSEventStreamStart(stream: CFRef) -> u8;
    fn FSEventStreamStop(stream: CFRef);
    fn FSEventStreamInvalidate(stream: CFRef);
    fn FSEventStreamRelease(stream: CFRef);
    fn FSEventsGetCurrentEventId() -> u64;
    fn FSEventsCopyUUIDForDevice(device: i32) -> CFRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: c_void;
    fn CFStringCreateWithCString(alloc: CFRef, s: *const c_char, encoding: u32) -> CFRef;
    fn CFArrayCreate(alloc: CFRef, values: *const CFRef, n: isize, callbacks: *const c_void) -> CFRef;
    fn CFUUIDGetUUIDBytes(uuid: CFRef) -> UuidBytes;
    fn CFRelease(v: CFRef);
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
}

const FLAG_NO_DEFER: u32 = 0x2;
const FLAG_FULL_HISTORY: u32 = 0x80;
const EVENT_MUST_SCAN_SUBDIRS: u32 = 0x1;
const EVENT_IDS_WRAPPED: u32 = 0x8;
const EVENT_HISTORY_DONE: u32 = 0x10;
/// Deliver at once: the callback only notes paths, and questions wait on it.
const LATENCY_SECS: f64 = 0.0;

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
}

pub struct Watcher {
    stream: CFRef,
    queue: *mut c_void,
    _inbox: Arc<Inbox>,
}

// SAFETY: the stream is only touched again by Drop, which needs exclusive
// ownership and may run on any thread.
unsafe impl Send for Watcher {}

extern "C" fn on_events(_: CFRef, info: *mut c_void, n: usize, paths: *const *const c_char, flags: *const u32, ids: *const u64) {
    // SAFETY: `info` points into the Arc held by `Watcher`, which outlives the
    // stream; FSEvents passes three arrays of length `n`.
    let (inbox, paths, flags, ids) = unsafe {
        (
            &*info.cast::<Inbox>(),
            std::slice::from_raw_parts(paths, n),
            std::slice::from_raw_parts(flags, n),
            std::slice::from_raw_parts(ids, n),
        )
    };
    let mut g = inbox.lock();
    for ((path, flags), id) in paths.iter().zip(flags).zip(ids) {
        if flags & EVENT_HISTORY_DONE != 0 {
            g.history_done = true;
            continue;
        }
        g.ids_wrapped |= flags & EVENT_IDS_WRAPPED != 0;
        g.last_id = g.last_id.max(*id);
        // SAFETY: valid C string for the duration of the callback.
        let path = unsafe { CStr::from_ptr(*path) }.to_bytes();
        let path = path.strip_prefix(b"/").unwrap_or(path);
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if !g.markers.is_empty() && path == &g.markers[..] {
            continue;
        }
        if let Some(n) = g.marker(path) {
            g.marker_seen = g.marker_seen.max(n);
            continue;
        }
        let deep = flags & EVENT_MUST_SCAN_SUBDIRS != 0;
        if let Some(slot) = g.dirs.get_mut(path) {
            *slot |= deep;
        } else {
            g.dirs.insert(path.into(), deep);
        }
    }
    drop(g);
    inbox.arrived.notify_all();
}

pub fn current_event_id() -> u64 {
    // SAFETY: no arguments.
    unsafe { FSEventsGetCurrentEventId() }
}

/// Changes whenever macOS discards the journal, which voids saved event ids.
pub fn journal_id(dev: i32) -> Option<JournalId> {
    // SAFETY: a non-null result is an owned CFUUID.
    unsafe {
        let uuid = FSEventsCopyUUIDForDevice(dev);
        (!uuid.is_null()).then(|| {
            let bytes = CFUUIDGetUUIDBytes(uuid).0;
            CFRelease(uuid);
            bytes
        })
    }
}

impl Watcher {
    /// Streams every change on the volume since an event id, then live ones.
    pub fn start(dev: i32, since: u64, inbox: Arc<Inbox>) -> Result<Watcher> {
        const UTF8: u32 = 0x0800_0100;
        inbox.lock().last_id = since;
        // SAFETY: objects are created, used and released here in matched
        // pairs; the callback context stays alive through `_inbox`.
        unsafe {
            let root = CFStringCreateWithCString(std::ptr::null(), c"".as_ptr(), UTF8);
            let paths = CFArrayCreate(std::ptr::null(), &root, 1, &raw const kCFTypeArrayCallBacks);
            let context = StreamContext {
                version: 0,
                info: Arc::as_ptr(&inbox).cast_mut().cast(),
                retain: std::ptr::null(),
                release: std::ptr::null(),
                describe: std::ptr::null(),
            };
            let stream = FSEventStreamCreateRelativeToDevice(
                std::ptr::null(), on_events, &context, dev, paths, since, LATENCY_SECS, FLAG_NO_DEFER | FLAG_FULL_HISTORY,
            );
            CFRelease(paths);
            CFRelease(root);
            if stream.is_null() {
                return Err(Error::Watch);
            }
            let queue = dispatch_queue_create(c"dsk.events".as_ptr(), std::ptr::null());
            FSEventStreamSetDispatchQueue(stream, queue);
            let watcher = Watcher { stream, queue, _inbox: inbox };
            if FSEventStreamStart(stream) == 0 { Err(Error::Watch) } else { Ok(watcher) }
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // SAFETY: documented teardown order; Drop runs once.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
        }
    }
}
