//! The resident process: keeps the index current and answers questions.

use crate::account::Accounts;
use crate::alerts;
use crate::error::{Context, Error, Result};
use crate::events::{self, Inbox, Watcher};
use crate::history::History;
use crate::index::{Index, Lookup, NONE, NodeId, ROOT, Shared, UNREADABLE};
use crate::ledger::{self, Ledger};
use crate::proto::{Agents, Branch, Change, Du, DuTree, FileRow, Files, Grow, Heavy, List, Note, Phase, Place, Request, Response, Row, Session, Status, Tree};
use crate::scan::{self, Listing, Progress, Root};
use crate::spread::spread;
use crate::store::{self, JournalId};
use crate::sys;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod resume;

pub use crate::sys::VOLUME;

const SETTLE: Duration = Duration::from_secs(1);
const SAVE_EVERY: Duration = Duration::from_secs(6 * 3600);
const SAVE_SESSIONS_EVERY: Duration = Duration::from_secs(30);
const POLL_BIG_FILES_EVERY: Duration = Duration::from_secs(30);
const RELEASE_MEMORY_EVERY: Duration = Duration::from_secs(60);
/// Process background upkeep in small chunks so `in_flight` never holds
/// thousands of directories hostage while a question waits.
const TICK_CHUNK: usize = 64;
/// The same while a question or hook waits for one folder to be up to date.
const SCOPE_CHUNK: usize = 1024;
/// A question reads this many changed folders itself. When there are more, it
/// first lets others in between, and then says that it is still catching up.
const FEW: usize = 500;
/// Unread folders worth reading for one question.
const WORTH_WAITING_FOR: usize = 1000;
/// The same for a hook, which has no way to say that it is still catching up.
const WORTH_CREDITING: usize = 5000;
const QUESTION_WAITS: Duration = Duration::from_millis(400);
const BEGIN_WAITS: Duration = Duration::from_secs(2);
const END_WAITS: Duration = Duration::from_secs(20);
/// Reading everything again after macOS dropped events takes about a minute of
/// work, so it is done in slices with twice as long a pause in between.
const REREAD_CHUNK: usize = 512;
const REREAD_SLICE: Duration = Duration::from_millis(600);
/// Beyond this many, files still being written are only seen once closed.
const MOST_RECHECKS: usize = 1000;
/// Re-reading a directory this large on every event would burn CPU.
const CROWDED: usize = 5000;
const CROWDED_EVERY: Duration = Duration::from_secs(20);
const MARKER_TIMEOUT: Duration = Duration::from_millis(500);
/// While macOS is late with its events anyway.
const MARKER_TIMEOUT_WHEN_LATE: Duration = Duration::from_millis(100);
const RECHECK_FIRST: Duration = Duration::from_secs(10);
const RECHECK_MAX: Duration = Duration::from_secs(160);

pub struct Paths {
    pub dir: PathBuf,
}

impl Paths {
    /// `DSK_HOME` lets tests run apart from the real daemon.
    pub fn from_env() -> Paths {
        let dir = std::env::var_os("DSK_HOME").map(PathBuf::from).unwrap_or_else(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            home.join(sys::STATE)
        });
        Paths { dir }
    }
    pub fn socket(&self) -> PathBuf {
        self.dir.join("dsk.sock")
    }
    pub fn index(&self) -> PathBuf {
        self.dir.join("index.lz4")
    }
    pub fn alerts(&self) -> PathBuf {
        self.dir.join("alerts.json")
    }
    pub fn sessions(&self) -> PathBuf {
        self.dir.join("sessions.json")
    }
    pub fn markers(&self) -> PathBuf {
        self.dir.join("markers")
    }
    pub fn log(&self) -> PathBuf {
        self.dir.join("daemon.log")
    }
    pub fn lock(&self) -> PathBuf {
        self.dir.join("lock")
    }
}

/// Everything that needs the lock.
struct Live {
    index: Index,
    /// Directories holding files that were being written: due time and delay.
    recheck: FxHashMap<Box<[u8]>, (Instant, Duration)>,
    /// Folders to read again because macOS dropped events about them.
    unread: Unread,
    /// Those of them that were already unread when a command began. What is
    /// found there is not credited to anyone, as it can be from before.
    doubtful: Unread,
    /// Whether events from before the last command may still be on their way.
    drops_doubtful: bool,
    /// When the background thread may go on with those.
    reread_at: Instant,
    crowded_read_at: FxHashMap<NodeId, Instant>,
    big_files_polled: Instant,
    memory_released_at: Instant,
    /// Folders the background thread has taken but not applied yet. A question
    /// that covers them reads them itself instead of waiting.
    in_flight: Vec<Box<[u8]>>,
    /// Folders questions re-read since the background thread took its batch,
    /// whose own, older reading must then be thrown away.
    overtaken: FxHashSet<NodeId>,
    last_question: Instant,
    /// Whether every change from before the daemon started has been read.
    replayed: bool,
    /// What the index will be known to hold once all events until now were read.
    #[cfg(target_os = "linux")]
    next_checkpoint: Option<(Instant, crate::index::Checkpoint)>,
}

struct Engine {
    volume: Vec<u8>,
    dev: i32,
    inodes: sys::InodePaths,
    paths: Paths,
    started_at: i64,
    live: Mutex<Option<Live>>,
    /// Held by whoever reads folders without holding `live`, and by whoever
    /// renumbers them. Locked before `live`.
    reading: Mutex<()>,
    /// Locked after `live` when both are needed.
    ledger: Mutex<Ledger>,
    inbox: Arc<Inbox>,
    watcher: Mutex<Option<Watcher>>,
    progress: Mutex<Arc<Progress>>,
    loading: AtomicBool,
    stop: AtomicBool,
    /// The program to continue as once stopped.
    successor: Mutex<Option<PathBuf>>,
    /// Whether the watches are those of the program that ran before.
    inherited: bool,
    rescan: AtomicBool,
    last_answer_us: AtomicU64,
    next_marker: AtomicU64,
    /// Whether the last marker did not arrive in time.
    events_late: AtomicBool,
    stale_markers: Mutex<Vec<u64>>,
}

/// A set of folders, one bit each.
#[derive(Default)]
struct Unread {
    bits: Vec<u64>,
    count: usize,
    /// Where the background thread goes on, so it gets round to all of them
    /// even if more keep being added.
    next: usize,
}

impl Unread {
    fn add(&mut self, id: NodeId) {
        let (word, bit) = (id as usize / 64, 1 << (id % 64));
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        self.count += usize::from(self.bits[word] & bit == 0);
        self.bits[word] |= bit;
    }

    fn contains(&self, id: NodeId) -> bool {
        self.bits.get(id as usize / 64).is_some_and(|w| w & (1 << (id % 64)) != 0)
    }

    fn remove(&mut self, id: NodeId) {
        if self.contains(id) {
            self.bits[id as usize / 64] &= !(1 << (id % 64));
            self.count -= 1;
        }
    }

    fn add_all(&mut self, others: &Unread) {
        self.bits.resize(self.bits.len().max(others.bits.len()), 0);
        self.bits.iter_mut().zip(&others.bits).for_each(|(a, b)| *a |= b);
        self.count = self.bits.iter().map(|w| w.count_ones() as usize).sum();
    }

    /// Takes about `n` out, continuing where the last call stopped.
    fn take(&mut self, n: usize) -> Vec<NodeId> {
        let mut out = Vec::new();
        for _ in 0..self.bits.len() {
            if self.count == 0 || out.len() >= n {
                break;
            }
            self.next = if self.next < self.bits.len() { self.next } else { 0 };
            let word = std::mem::take(&mut self.bits[self.next]);
            out.extend((0..64).filter(|b| word & (1 << b) != 0).map(|b| (self.next * 64 + b) as NodeId));
            self.count -= word.count_ones() as usize;
            self.next += 1;
        }
        out
    }
}

/// `DSK_TRACE=1` logs where each answer's time goes.
pub fn trace(what: &str, since: Instant) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("DSK_TRACE").is_some()) {
        eprintln!("{what}: {:.1}ms", since.elapsed().as_secs_f64() * 1e3);
    }
}

static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: i32) {
    SIGNALLED.store(true, Relaxed);
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn run() -> Result<()> {
    let paths = Paths::from_env();
    let volume = std::env::var("DSK_VOLUME").unwrap_or_else(|_| VOLUME.into()).into_bytes();
    std::fs::create_dir_all(&paths.dir).context("creating the state directory")?;
    #[cfg(target_os = "linux")]
    let (inherited, guard) = resume::inherit().unzip();
    #[cfg(not(target_os = "linux"))]
    let (inherited, guard) = (None::<Arc<Inbox>>, None::<File>);
    let guard = guard.map_or_else(|| File::create(paths.lock()), Ok).context("opening the lock file")?;
    // SAFETY: valid descriptor; the lock lives as long as `guard`.
    if unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(Error::Daemon("another dsk daemon is already running".into()));
    }
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        let handler = on_signal as extern "C" fn(i32) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    sys::be_a_quiet_observer();

    let socket = paths.socket();
    // We hold the lock, so a leftover socket belongs to a dead daemon.
    if socket.exists() {
        std::fs::remove_file(&socket).context("removing the old socket")?;
    }
    let listener = UnixListener::bind(&socket).context("opening the socket")?;
    let restrict = <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600);
    std::fs::set_permissions(&socket, restrict).context("restricting the socket")?;

    let dev = sys::lstat(&volume).context("reading the volume")?.dev;
    let ledger = store::load_sessions(&paths.sessions()).unwrap_or_else(|e| {
        eprintln!("ignoring the saved sessions: {e}");
        Ledger::default()
    });
    let mut engine = Engine::new(paths, volume, dev, ledger)?;
    if let Some(inbox) = inherited {
        (engine.inbox, engine.inherited) = (inbox, true);
    }
    let engine = Arc::new(engine);
    // Started before this thread steps back, so that what it starts doesn't.
    #[cfg(target_os = "linux")]
    let (hand_over, successor) = {
        let (send, receive) = std::sync::mpsc::channel::<(PathBuf, File)>();
        let engine = Arc::clone(&engine);
        let thread = std::thread::spawn(move || match receive.recv() {
            Ok((exe, guard)) => engine.hand_over(exe, &guard, |live| engine.save_live(live, events::journal_id(engine.dev))),
            Err(_) => Ok(()),
        });
        (send, thread)
    };
    let server = Arc::clone(&engine);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let engine = Arc::clone(&server);
            std::thread::spawn(move || serve(&engine, stream));
        }
    });
    let result = engine.keep_current();
    #[cfg(target_os = "linux")]
    if let Some(exe) = lock(&engine.successor).take() {
        let lock_file = guard.try_clone().context("keeping the lock")?;
        let _ = hand_over.send((exe, lock_file));
        if let Ok(Err(e)) = successor.join() {
            eprintln!("{e}");
        }
    }
    // Only our own socket: we still hold the lock.
    let _ = std::fs::remove_file(&socket);
    drop(guard);
    result
}

fn serve(engine: &Engine, stream: UnixStream) {
    let Ok(mut out) = stream.try_clone() else { return };
    for line in BufReader::new(stream).lines().map_while(std::result::Result::ok) {
        let started = Instant::now();
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => engine.answer(request).unwrap_or_else(|e| Response::Error { message: e.to_string() }),
            Err(e) => Response::Error { message: format!("bad request: {e}") },
        };
        engine.last_answer_us.store(started.elapsed().as_micros() as u64, Relaxed);
        let Ok(mut json) = serde_json::to_string(&response) else { return };
        json.push('\n');
        if out.write_all(json.as_bytes()).is_err() {
            engine.clean_markers();
            return;
        }
        engine.clean_markers();
    }
}

/// The part of a path below a folder, or `None` if it lies elsewhere.
pub fn below<'a>(top: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
    let rest = path.strip_prefix(top.strip_suffix(b"/").unwrap_or(top))?;
    if rest.is_empty() { Some(rest) } else { rest.strip_prefix(b"/") }
}

fn show(rel: &[u8]) -> String {
    format!("/{}", String::from_utf8_lossy(rel))
}

impl Engine {
    fn new(paths: Paths, volume: Vec<u8>, dev: i32, ledger: Ledger) -> Result<Engine> {
        Ok(Engine {
            inodes: sys::InodePaths::of_volume(&volume).context("reading the volume")?,
            volume,
            dev,
            paths,
            started_at: sys::now(),
            live: Mutex::new(None),
            reading: Mutex::new(()),
            ledger: Mutex::new(ledger),
            inbox: Arc::default(),
            watcher: Mutex::new(None),
            progress: Mutex::default(),
            loading: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            successor: Mutex::default(),
            inherited: false,
            rescan: AtomicBool::new(false),
            last_answer_us: AtomicU64::new(0),
            next_marker: AtomicU64::new(1),
            events_late: AtomicBool::new(false),
            stale_markers: Mutex::default(),
        })
    }

    fn stopping(&self) -> bool {
        self.stop.load(Relaxed) || SIGNALLED.load(Relaxed)
    }

    fn absolute(&self, rel: &[u8]) -> Vec<u8> {
        if rel.is_empty() { self.volume.clone() } else { scan::join(&self.volume, rel) }
    }

    fn keep_current(&self) -> Result<()> {
        self.set_up_markers()?;
        let mut journal = events::journal_id(self.dev);
        let saved = store::load(&self.paths.index()).unwrap_or_else(|e| {
            eprintln!("ignoring the saved index: {e}");
            None
        });
        match saved {
            Some((index, id)) if Some(id) == journal => {
                self.watch(index.event_id)?;
                self.go_live(index);
                #[cfg(target_os = "linux")]
                if !self.inherited {
                    self.resume();
                }
                sys::release_memory();
            }
            other => {
                self.scan_everything(other.map(|(i, _)| i.history).unwrap_or_default())?;
                // At once, so a crash cannot cost another full scan.
                self.save(journal);
            }
        }
        sys::run_in_background();
        let mut saved_at = Instant::now();
        let mut sessions_saved_at = Instant::now();
        let mut all_read_at = Instant::now();
        while !self.stopping() {
            self.inbox.wait(SETTLE);
            std::thread::sleep(SETTLE / 2);
            let wrapped = std::mem::take(&mut self.inbox.lock().ids_wrapped);
            if self.rescan.swap(false, Relaxed) || wrapped {
                let reading = lock(&self.reading);
                let history = lock(&self.live).take().map(|l| l.index.history).unwrap_or_default();
                drop(reading);
                lock(&self.watcher).take();
                {
                    let mut inbox = self.inbox.lock();
                    let markers = std::mem::take(&mut inbox.markers);
                    *inbox = events::Pending { markers, marker_seen: inbox.marker_seen, ..events::Pending::default() };
                }
                journal = events::journal_id(self.dev);
                self.scan_everything(history)?;
                saved_at = Instant::now();
                self.save(journal);
                continue;
            }
            if events::reread_after(self.inbox.watches.missing()).is_some_and(|after| all_read_at.elapsed() >= after) {
                self.inbox.watches.forget_missing();
                self.inbox.mark_all(b"");
                all_read_at = Instant::now();
            }
            self.tick();
            if sessions_saved_at.elapsed() >= SAVE_SESSIONS_EVERY {
                self.save_sessions();
                sessions_saved_at = Instant::now();
            }
            if saved_at.elapsed() >= SAVE_EVERY {
                self.save(journal);
                saved_at = Instant::now();
            }
        }
        if lock(&self.successor).is_none() {
            self.save(journal);
        }
        Ok(())
    }

    fn watch(&self, since: u64) -> Result<()> {
        let watcher = Watcher::start(&self.volume, self.dev, since, Arc::clone(&self.inbox))?;
        *lock(&self.watcher) = Some(watcher);
        Ok(())
    }

    fn go_live(&self, index: Index) {
        let now = Instant::now();
        *lock(&self.live) = Some(Live {
            index,
            recheck: FxHashMap::default(),
            unread: Unread::default(),
            doubtful: Unread::default(),
            drops_doubtful: false,
            reread_at: now,
            crowded_read_at: FxHashMap::default(),
            big_files_polled: now,
            memory_released_at: now,
            in_flight: Vec::new(),
            overtaken: FxHashSet::default(),
            last_question: now,
            replayed: false,
            #[cfg(target_os = "linux")]
            next_checkpoint: None,
        });
    }

    fn scan_everything(&self, history: History) -> Result<()> {
        let progress = Arc::new(Progress::default());
        *lock(&self.progress) = Arc::clone(&progress);
        self.loading.store(false, Relaxed);
        // Watch first: changes made during the scan are replayed after it.
        let since = events::current_event_id();
        self.watch(since)?;
        let started = Instant::now();
        let ino = sys::lstat(&self.volume).context("reading the volume")?.ino;
        let root = Root { path: self.volume.clone(), parent: NONE, name: Box::default(), ino, empty: false };
        let nothing = scan::MeasuredFiles::default();
        let known = scan::Known { files: &nothing, refresh: true, watches: Some(&self.inbox.watches) };
        let records = scan::tree(vec![root], self.dev, known, &progress);
        // Without this, a macOS that rejects the request would look like an empty disk.
        if let Some(code) = records.records.iter().find(|r| r.id == ROOT).and_then(|r| r.listing.error) {
            return Err(std::io::Error::from_raw_os_error(code)).context("macOS would not list the disk");
        }
        let hot: Vec<NodeId> = records.records.iter().filter(|r| r.listing.hot).map(|r| r.id).collect();
        let mut index = Index::from_scan(records, since, sys::now());
        index.history = history;
        index.settle_shared();
        index.shrink_shared();
        eprintln!("scanned {} directories in {:.1}s", index.len(), started.elapsed().as_secs_f64());
        self.go_live(index);
        if let Some(live) = lock(&self.live).as_mut() {
            hot.into_iter().for_each(|id| live.recheck_later(id));
            self.sample_free(live);
        }
        sys::release_memory();
        Ok(())
    }

    fn sample_free(&self, live: &mut Live) {
        let now = sys::now();
        if live.index.history.free.last().is_some_and(|(at, _)| now - at < 60) {
            return;
        }
        if let Ok(space) = sys::space(&self.volume_path()) {
            live.index.history.sample(space.free, sys::swap_used(), now);
        }
    }

    fn volume_path(&self) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(&self.volume)).to_path_buf()
    }

    fn save_sessions(&self) {
        let mut ledger = lock(&self.ledger);
        ledger.forget_old(sys::now());
        if std::mem::take(&mut ledger.unsaved)
            && let Err(e) = store::save_sessions(&ledger, &self.paths.sessions())
        {
            eprintln!("{e}");
        }
    }

    /// Credits what was just found to the agent sessions behind it. If it can
    /// be `old`, only what is gone counts: nobody knows who added the rest.
    fn credit(&self, live: &mut Live, old: bool) {
        let mut changes = std::mem::take(&mut live.index.history.uncredited);
        if !live.replayed {
            // The saved index can be older than the sessions, so what it calls
            // removed may have been replaced since. `caught_up` settles those.
            changes.retain(|c| c.bytes > 0 || sys::lstat(&self.absolute(c.path.as_bytes())).is_err());
        }
        if !changes.is_empty() {
            let mut ledger = lock(&self.ledger);
            for c in changes {
                let parts = if ledger.is_moving(&c) { vec![c] } else { split_new_tree(&live.index, &ledger, c) };
                ledger.apply(parts, old || !live.replayed, sys::now());
            }
        }
    }

    fn save(&self, journal: Option<JournalId>) {
        let _reading = lock(&self.reading);
        if let Some(live) = lock(&self.live).as_mut()
            && let Err(e) = self.save_live(live, journal)
        {
            eprintln!("{e}");
        }
    }

    /// The caller holds `reading`.
    fn save_live(&self, live: &mut Live, journal: Option<JournalId>) -> Result<()> {
        self.save_sessions();
        let Some(journal) = journal else { return Ok(()) };
        #[cfg(target_os = "linux")]
        self.note_waiting(live);
        live.index.history.prune(sys::now());
        if live.index.dead > live.index.len() / 10 && live.unread.count == 0 {
            live.index.compact();
            live.doubtful = Unread::default();
            live.crowded_read_at.clear();
        }
        store::save(&mut live.index, journal, &self.paths.index())
    }

    /// Background upkeep, about once a second. Reads folders without holding
    /// the lock, so a slow one never delays a question.
    fn tick(&self) {
        self.clean_markers();
        let big_targets = {
            let mut guard = lock(&self.live);
            let Some(live) = guard.as_mut() else { return };
            self.sample_free(live);
            if live.memory_released_at.elapsed() >= RELEASE_MEMORY_EVERY {
                live.memory_released_at = Instant::now();
                sys::release_memory();
            }
            if live.big_files_polled.elapsed() >= POLL_BIG_FILES_EVERY {
                live.big_files_polled = Instant::now();
                Some(self.collect_big_targets(live, None))
            } else {
                None
            }
        };
        // Stat big files outside the lock so a slow poll never stalls a question.
        if let Some(targets) = big_targets {
            self.check_big_targets(targets);
        }

        let mut include_recheck = true;
        while !self.stopping() {
            let _reading = lock(&self.reading);
            let (event_id, history_done, more, todo) = {
                let mut guard = lock(&self.live);
                let Some(live) = guard.as_mut() else { return };
                // Before taking the folders, so it cannot run ahead of them.
                let history_done = self.inbox.lock().history_done;
                let (dirs, event_id, more) = self.take_tick_dirs(live, include_recheck);
                include_recheck = false;
                (event_id, history_done, more, self.start_reading(live, dirs, true))
            };
            self.read_folders(todo, true, false);
            if !more {
                if let Some(live) = lock(&self.live).as_mut() {
                    self.caught_up(live, event_id, history_done);
                }
                break;
            }
        }
        self.reread_some();
    }

    /// Goes on reading the folders macOS dropped events about.
    fn reread_some(&self) {
        let started = Instant::now();
        while !self.stopping() && started.elapsed() < REREAD_SLICE {
            let _reading = lock(&self.reading);
            let todo: BTreeSet<NodeId> = {
                let mut guard = lock(&self.live);
                let Some(live) = guard.as_mut() else { return };
                if live.unread.count == 0 || Instant::now() < live.reread_at {
                    return;
                }
                let taken = live.unread.take(REREAD_CHUNK);
                let todo: BTreeSet<NodeId> = taken.into_iter().filter(|id| !live.index.is_dead(*id)).collect();
                live.in_flight = todo.iter().map(|id| live.index.path(*id).into()).collect();
                live.overtaken.clear();
                todo
            };
            self.read_folders(todo, true, true);
        }
        if let Some(live) = lock(&self.live).as_mut() {
            live.reread_at = Instant::now() + started.elapsed() * 2;
        }
    }

    /// Notes which folders are about to be read without the lock, so that a
    /// question about them reads them itself instead of waiting.
    fn start_reading(&self, live: &mut Live, dirs: Vec<Box<[u8]>>, pace_crowded: bool) -> BTreeSet<NodeId> {
        live.overtaken.clear();
        live.in_flight.clone_from(&dirs);
        self.resolve(live, dirs, pace_crowded)
    }

    /// Reads folders without holding `live`, so it can take its time. The
    /// caller holds `reading`.
    fn read_folders(&self, mut todo: BTreeSet<NodeId>, refresh: bool, old: bool) {
        // Every folder is re-read at most twice, so this always ends.
        let mut done = BTreeSet::new();
        while !todo.is_empty() {
            let (batch, old, targets, measured) = {
                let mut guard = lock(&self.live);
                let Some(live) = guard.as_mut() else { return };
                // A question has read these since, and they may be unread again.
                todo.retain(|id| !live.overtaken.contains(id));
                let (batch, doubtful) = live.next_batch(&mut todo);
                // Now and not once they are read: more events may be dropped meanwhile.
                batch.iter().for_each(|id| live.unread.remove(*id));
                let targets = self.targets(live, &batch);
                (batch, old || doubtful, targets, Arc::clone(&live.index.measured))
            };
            let known = scan::Known { files: &measured, refresh, watches: Some(&self.inbox.watches) };
            let listings = scan::list_many(&targets, self.dev, known);
            let (roots, mut again) = {
                let mut guard = lock(&self.live);
                let Some(live) = guard.as_mut() else { return };
                let current: Vec<_> = batch.into_iter().zip(targets).zip(listings).filter(|((id, _), _)| !live.overtaken.contains(id)).collect();
                live.settled(current.iter().map(|((id, _), _)| *id));
                let (roots, again) = self.apply(live, current);
                self.credit(live, old);
                live.in_flight.extend(roots.iter().map(|r| self.relative_bytes(&r.path).into()));
                (roots, again)
            };
            if !roots.is_empty() {
                let scanned = scan::tree(roots, self.dev, known, &Progress::default());
                if let Some(live) = lock(&self.live).as_mut() {
                    let links = scanned.records.iter().flat_map(|r| hardlinks(&r.listing)).collect();
                    live.add(scanned);
                    self.credit(live, old);
                    again.extend(self.first_homes(live, links));
                }
            }
            again.retain(|id| done.insert(*id));
            todo.extend(again);
        }
        if let Some(live) = lock(&self.live).as_mut() {
            live.in_flight.clear();
        }
    }

    /// Every change up to an event has been read, apart from unread folders.
    fn caught_up(&self, live: &mut Live, event_id: u64, history_done: bool) {
        // After a restart, macOS reports the dropped events again from here.
        if live.unread.count == 0 {
            live.index.event_id = live.index.event_id.max(event_id);
        }
        if history_done && !live.replayed {
            live.replayed = true;
            // From before the daemon started, or it may be.
            live.doubtful.add_all(&live.unread);
            let (index, unread) = (&live.index, |path: &str| live.unread_in(path.as_bytes(), 0).is_none_or(|ids| !ids.is_empty()));
            lock(&self.ledger).check(|path, tree| match index.lookup(path.as_bytes(), |_| None) {
                _ if unread(path) => u64::MAX,
                Lookup::Found(id) if tree => index.fresh_below(id),
                Lookup::Found(id) => index.own_of(id).fresh,
                // A crowded folder waits its turn, so this may just not be read yet.
                Lookup::Above(_) if sys::lstat(&self.absolute(path.as_bytes())).is_ok() => u64::MAX,
                Lookup::Above(_) => 0,
            });
        }
        #[cfg(target_os = "linux")]
        self.move_checkpoint(live);
    }

    fn take_tick_dirs(&self, live: &mut Live, include_recheck: bool) -> (Vec<Box<[u8]>>, u64, bool) {
        let (taken, event_id, more) = {
            let mut inbox = self.inbox.lock();
            let taken: Vec<_> = inbox.dirs.extract_if(|_, _| true).take(TICK_CHUNK).collect();
            (taken, inbox.last_id, !inbox.dirs.is_empty())
        };
        let mut dirs = live.sort_out(taken);
        if include_recheck {
            let now = Instant::now();
            dirs.extend(live.recheck.iter().filter(|(_, (due, _))| *due <= now).map(|(path, _)| path.clone()));
        }
        (dirs, event_id, more)
    }

    /// Up to `limit` changed folders that matter to a scope.
    fn take_scope_dirs(&self, live: &mut Live, scope: &[u8], limit: usize) -> Vec<Box<[u8]>> {
        let taken = self.inbox.lock().dirs.extract_if(|path, _| touches(scope, path)).take(limit).collect();
        live.sort_out(taken)
    }

    /// Brings one folder, everything below it and the way down to it up to
    /// date, without keeping others waiting. Changes elsewhere are left to `tick`.
    fn read_scope(&self, scope: &[u8], at_most: Duration, most_unread: usize) {
        let started = Instant::now();
        let mut first = true;
        while started.elapsed() < at_most && !self.stopping() {
            {
                let _reading = lock(&self.reading);
                let todo = {
                    let mut guard = lock(&self.live);
                    let Some(live) = guard.as_mut() else { return };
                    let mut dirs = self.take_scope_dirs(live, scope, SCOPE_CHUNK);
                    if std::mem::take(&mut first) {
                        dirs.extend(self.unwatched_in(scope, WORTH_CREDITING).unwrap_or_default());
                        dirs.extend(live.rechecks_in(scope));
                    }
                    let mut todo = self.start_reading(live, dirs, false);
                    let mut unread = live.unread_in(scope, most_unread).unwrap_or_default();
                    unread.truncate(SCOPE_CHUNK);
                    live.in_flight.extend(unread.iter().map(|id| Box::from(live.index.path(*id))));
                    todo.extend(unread);
                    todo
                };
                if todo.is_empty() {
                    return;
                }
                self.read_folders(todo, false, false);
            }
            // The lock is not fair, so give others a chance to take it.
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Folders no event would come for. `None` if there are more than `most`.
    fn unwatched_in(&self, scope: &[u8], most: usize) -> Option<Vec<Box<[u8]>>> {
        self.inbox.watches.missing_in(&self.volume, most, |path| touches(scope, path))
    }

    /// Whether so much changed in a scope that reading it takes a while.
    fn much_changed(&self, live: &Live, scope: &[u8]) -> bool {
        let changed = self.inbox.lock().dirs.keys().filter(|path| touches(scope, path)).take(FEW + 1).count();
        changed + live.unread_in(scope, WORTH_WAITING_FOR).map_or(0, |ids| ids.len()) > FEW
    }

    /// Brings a scope up to date while someone waits, holding the lock so that
    /// nothing changes before the answer. Returns whether it is up to date.
    fn refresh(&self, live: &mut Live, scope: &[u8]) -> bool {
        let whole = scope.is_empty();
        let t = Instant::now();
        self.check_big_targets(self.collect_big_targets(live, Some(scope)));
        trace("  poll", t);
        let mut dirs = self.take_scope_dirs(live, scope, 2 * FEW);
        dirs.extend(live.take_in_flight(scope));
        let unwatched = self.unwatched_in(scope, WORTH_WAITING_FOR);
        let all_watched = unwatched.is_some();
        dirs.extend(unwatched.unwrap_or_default());
        if !whole {
            dirs.extend(live.rechecks_in(scope));
        }
        let t = Instant::now();
        let mut todo = self.resolve(live, dirs, whole);
        let unread = live.unread_in(scope, WORTH_WAITING_FOR);
        let complete = all_watched && unread.is_some() && !self.much_changed(live, scope);
        todo.extend(unread.unwrap_or_default());
        let n = todo.len();
        // Every folder is re-read at most twice, so this always ends.
        let mut done = BTreeSet::new();
        while !todo.is_empty() {
            let (batch, doubtful) = live.next_batch(&mut todo);
            batch.iter().for_each(|id| live.unread.remove(*id));
            live.settled(batch.iter().copied());
            live.overtaken.extend(&batch);
            let targets = self.targets(live, &batch);
            let measured = Arc::clone(&live.index.measured);
            let known = scan::Known { files: &measured, refresh: false, watches: Some(&self.inbox.watches) };
            let listings = scan::list_many(&targets, self.dev, known);
            let (roots, mut again) = self.apply(live, batch.into_iter().zip(targets).zip(listings).collect());
            if !roots.is_empty() {
                let scanned = scan::tree(roots, self.dev, known, &Progress::default());
                let links = scanned.records.iter().flat_map(|r| hardlinks(&r.listing)).collect();
                live.add(scanned);
                again.extend(self.first_homes(live, links));
            }
            self.credit(live, doubtful);
            again.retain(|id| done.insert(*id));
            todo.extend(again);
        }
        trace(&format!("  refresh {n} dirs"), t);
        complete
    }

    /// FSEvents stays silent while a file is open, so big ones (disk images,
    /// databases, logs) are checked directly. For a question, only those in
    /// its folder that were written to in the last hour.
    fn collect_big_targets(&self, live: &Live, scope: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<(Vec<u8>, u64)>)> {
        let active_since = if scope.is_some() { sys::now() - 3600 } else { i64::MIN };
        let scope_id = match scope {
            Some(s) if !s.is_empty() => match live.index.lookup(s, |_| None) {
                Lookup::Found(id) => Some(Some(id)),
                Lookup::Above(_) => Some(None),
            },
            _ => None,
        };
        let parent = &live.index.parent;
        let is_descendant = |mut node: NodeId, ancestor: NodeId| -> bool {
            while node > ancestor && node != NONE {
                node = parent[node as usize];
            }
            node == ancestor
        };
        let mut out = Vec::new();
        for (&dir, files) in &live.index.big {
            if !files.iter().any(|f| f.mtime > active_since) {
                continue;
            }
            if let Some(Some(top)) = scope_id
                && !is_descendant(dir, top)
                && !is_descendant(top, dir)
            {
                continue;
            }
            let rel = live.index.path(dir);
            if scope_id == Some(None) && scope.is_some_and(|s| !touches(s, &rel)) {
                continue;
            }
            let abs = self.absolute(&rel);
            let checks: Vec<(Vec<u8>, u64)> = files
                .iter()
                .filter(|f| f.mtime > active_since)
                .map(|f| (scan::join(&abs, &f.name), f.alloc))
                .collect();
            if !checks.is_empty() {
                out.push((rel, checks));
            }
        }
        out
    }

    fn check_big_targets(&self, targets: Vec<(Vec<u8>, Vec<(Vec<u8>, u64)>)>) {
        for (rel, checks) in targets {
            if checks.iter().any(|(path, alloc)| sys::lstat(path).map_or(true, |s| s.alloc != *alloc)) {
                self.inbox.mark(&rel);
            }
        }
    }

    /// Finds the indexed directories to re-read for these paths. With
    /// `pace_crowded`, huge ones that were read moments ago wait their turn.
    fn resolve(&self, live: &mut Live, dirs: Vec<Box<[u8]>>, pace_crowded: bool) -> BTreeSet<NodeId> {
        let inode_of = |rel: &[u8]| sys::lstat(&self.absolute(rel)).ok().map(|s| s.ino);
        let mut todo = BTreeSet::new();
        for path in dirs {
            let id = match live.index.lookup(&path, inode_of) {
                Lookup::Found(id) => id,
                Lookup::Above(id) => {
                    live.recheck.remove(&path);
                    id
                }
            };
            let crowded = live.index.own_files[id as usize] as usize + live.index.children(id).take(CROWDED).count() > CROWDED;
            if crowded {
                let recent = live.crowded_read_at.get(&id).is_some_and(|at| at.elapsed() < CROWDED_EVERY);
                if recent && pace_crowded && !todo.contains(&id) {
                    live.recheck.entry(path).or_insert((Instant::now() + CROWDED_EVERY, RECHECK_FIRST));
                    continue;
                }
                live.crowded_read_at.insert(id, Instant::now());
            }
            todo.insert(id);
        }
        todo
    }

    fn targets(&self, live: &Live, ids: &BTreeSet<NodeId>) -> Vec<(Vec<u8>, u64)> {
        ids.iter().map(|id| (self.absolute(&live.index.path(*id)), live.index.ino[*id as usize])).collect()
    }

    /// Stores fresh listings, parents first. Returns new directories to scan,
    /// and known ones to re-read next: parents of vanished directories (which
    /// may be gone too, hence the callers' loops) and homes of linked files.
    fn apply(&self, live: &mut Live, read: Vec<((NodeId, (Vec<u8>, u64)), Listing)>) -> (Vec<Root>, BTreeSet<NodeId>) {
        let now = sys::now();
        let mut again = BTreeSet::new();
        let mut roots = Vec::new();
        for ((id, (path, _)), listing) in read {
            if live.index.is_dead(id) {
                continue;
            }
            if matches!(listing.error, Some(libc::ENOENT | libc::ENOTDIR)) {
                if id != ROOT {
                    again.insert(live.index.parent[id as usize]);
                }
                continue;
            }
            // Without Full Disk Access, macOS hides folders that an earlier
            // daemon could read. What is known about them is still right.
            if listing.error == Some(libc::EPERM) && live.index.flags[id as usize] & UNREADABLE == 0 {
                continue;
            }
            if listing.hot {
                live.recheck_later(id);
            } else if !live.recheck.is_empty() {
                live.recheck.remove(&live.index.path(id)[..]);
            }
            let links = hardlinks(&listing);
            let print = live.index.shared_print(id);
            let new_dirs = live.index.update(id, listing, now);
            if live.index.shared_print(id) != print {
                again.extend(self.first_homes(live, links).into_iter().filter(|home| *home != id));
            }
            for dir in new_dirs {
                let path = scan::join(&path, &dir.name);
                roots.push(Root { path, parent: dir.parent, name: dir.name, ino: dir.ino, empty: dir.empty });
            }
        }
        (roots, again)
    }

    /// Folders holding the first name of these hardlinked files. Linking to a
    /// file changes its link count without an event for its own folder.
    fn first_homes(&self, live: &Live, inodes: FxHashSet<u64>) -> BTreeSet<NodeId> {
        let folders: FxHashSet<Vec<u8>> = inodes
            .into_iter()
            .filter_map(|ino| self.inodes.find(ino))
            .filter_map(|path| Some(path[..path.iter().rposition(|b| *b == b'/')?].to_vec()))
            .collect();
        folders
            .iter()
            .map(|f| below(&self.volume, f).unwrap_or(f))
            .map(|f| f.strip_prefix(b"/").unwrap_or(f))
            .filter_map(|f| match live.index.lookup(f, |_| None) {
                Lookup::Found(id) => Some(id),
                Lookup::Above(_) => None,
            })
            .collect()
    }

    fn answer(&self, request: Request) -> Result<Response> {
        match request {
            Request::Stop => {
                self.stop.store(true, Relaxed);
                self.inbox.wake();
                return Ok(Response::Ok);
            }
            #[cfg(target_os = "linux")]
            Request::Restart { exe } => {
                *lock(&self.successor) = Some(exe.into());
                self.stop.store(true, Relaxed);
                self.inbox.wake();
                return Ok(Response::Ok);
            }
            #[cfg(not(target_os = "linux"))]
            Request::Restart { .. } => return Err(Error::Daemon("this system needs a new process for that".into())),
            Request::Rescan => {
                self.rescan.store(true, Relaxed);
                self.inbox.wake();
                return Ok(Response::Ok);
            }
            Request::Seen { who } => {
                lock(&self.ledger).seen(&who, sys::now());
                return Ok(Response::Ok);
            }
            Request::Begin { who, action, targets, background } => {
                // Whatever changed before the command is not its doing.
                let received = self.read_changes(&ledger::scopes_of(&who, &targets), BEGIN_WAITS);
                let mut guard = lock(&self.live);
                if let Some(live) = guard.as_mut() {
                    self.doubt_unread(live, received);
                }
                lock(&self.ledger).begin(&who, &action, targets, background, sys::now());
                return Ok(Response::Ok);
            }
            Request::Idle { session, background } => {
                lock(&self.ledger).idle(&session, background, sys::now());
                return Ok(Response::Ok);
            }
            Request::End { session, action, note } => return Ok(self.end(&session, &action, note)),
            _ => {}
        }
        // Outside the index lock: the callback only needs the inbox.
        let t = Instant::now();
        let all_received = self.receive_all_changes();
        trace("Q receive", t);
        let scope = match &request {
            Request::List { path, .. } | Request::Tree { path, .. } | Request::Grow { path, .. } | Request::Files { path, .. } | Request::Heavy { path, .. } => {
                self.relative(path)?
            }
            Request::Du { paths, .. } => {
                let all = paths.iter().map(|p| self.relative(p)).collect::<Result<Vec<_>>>()?;
                all.into_iter().reduce(common_folder).unwrap_or_default()
            }
            _ => b"",
        };
        if lock(&self.live).as_ref().is_some_and(|live| self.much_changed(live, scope)) {
            self.read_scope(scope, QUESTION_WAITS, WORTH_WAITING_FOR);
        }
        let t = Instant::now();
        let mut guard = lock(&self.live);
        trace("Q lock", t);
        let Some(live) = guard.as_mut() else {
            let progress = lock(&self.progress);
            let phase = if self.loading.load(Relaxed) { Phase::Loading } else { Phase::Scanning };
            return Ok(Response::Busy { phase, files: progress.files.load(Relaxed), dirs: progress.dirs.load(Relaxed) });
        };
        live.last_question = Instant::now();
        let complete = self.refresh(live, scope);
        let catching_up = !complete || !all_received || !self.inbox.lock().history_done;
        Ok(match request {
            // Until it has replayed what it missed, sessions get no credit either.
            Request::Status => Response::Status(self.status(live, catching_up || !live.replayed)),
            Request::List { .. } | Request::Tree { .. } => {
                let id = self.find(live, folder(&request).unwrap_or_default())?;
                View::new(&mut live.index, "")
                    .and_then(|v| v.answer(id, &request, catching_up))
                    .ok_or_else(|| Error::Daemon("totals are missing".into()))?
            }
            Request::Heavy { path, limit } => {
                let id = self.find(live, &path)?;
                Response::Heavy(heavy(&live.index, "", id, limit))
            }
            // A script can't be told that this may be out of date.
            Request::Du { .. } if catching_up => return Err(Error::Daemon("still catching up".into())),
            Request::Du { paths, depth } => {
                let ids = paths.iter().map(|p| self.find(live, p)).collect::<Result<Vec<_>>>()?;
                Response::Du(du(&mut live.index, &ids, depth).ok_or_else(|| Error::Daemon("only du can tell".into()))?)
            }
            Request::Grow { path, seconds, limit } => Response::Grow(self.grow(live, &path, seconds, limit, catching_up)?),
            Request::Files { path, limit } => Response::Files(self.files(live, &path, limit)?),
            Request::Session { .. } | Request::Agents => about_sessions(&lock(&self.ledger), &request)?,
            Request::Rescan | Request::Restart { .. } | Request::Stop | Request::Seen { .. } | Request::Begin { .. } | Request::End { .. } | Request::Idle { .. } => Response::Ok,
        })
    }

    /// Brings these folders up to date and credits what changed in them.
    /// Returns whether every change had arrived, if it had to find out.
    fn read_changes(&self, scopes: &[String], at_most: Duration) -> Option<bool> {
        if scopes.is_empty() {
            return None;
        }
        let received = self.receive_all_changes();
        scopes.iter().for_each(|scope| self.read_scope(scope.as_bytes(), at_most, WORTH_CREDITING));
        Some(received)
    }

    /// A command begins: whatever is still unread may be from before it.
    fn doubt_unread(&self, live: &mut Live, received: Option<bool>) {
        let dropped = self.inbox.lock().dirs.extract_if(|_, deep| *deep).collect();
        let still_late = received.map_or(live.drops_doubtful, |r| !r);
        live.drops_doubtful = true;
        live.sort_out(dropped).iter().for_each(|dir| self.inbox.mark(dir));
        live.drops_doubtful = still_late;
        live.doubtful.add_all(&live.unread);
    }

    /// A command ended: reads the folders it most likely changed, so the
    /// growth is credited to it, and says so if the agent should hear about it.
    fn end(&self, session: &str, action: &str, note: bool) -> Response {
        let scopes = lock(&self.ledger).get(session).map(|s| s.scopes(action)).unwrap_or_default();
        self.read_changes(&scopes, END_WAITS);
        let check = note && lock(&self.ledger).get(session).is_some_and(ledger::Session::has_untold);
        let space = check.then(|| sys::space(&self.volume_path()).ok()).flatten();
        let alerts = check.then(|| alerts::read_or_default(&self.paths.alerts()));
        let enough = |holds| space.as_ref().zip(alerts.as_ref()).and_then(|(s, a)| a.threshold(s, holds));
        let note = lock(&self.ledger).end(session, action, enough, sys::now());
        if note.is_some() {
            // For agents whose sandbox only lets them read the saved copy.
            self.save_sessions();
        }
        match note {
            Some(n) => Response::Note(Note { added: n.added, places: places(n.places), holds: n.holds, free: space.as_ref().map_or(0, |s| s.free) }),
            None => Response::Ok,
        }
    }

    /// Returns once every change made before now is in the inbox, or false if
    /// macOS is too busy to say so in time.
    ///
    /// macOS delivers events with a short delay. Making a change of our own and
    /// waiting to hear about it proves that all earlier ones have arrived.
    fn receive_all_changes(&self) -> bool {
        let ready = {
            let inbox = self.inbox.lock();
            inbox.history_done && !inbox.markers.is_empty()
        };
        if !ready {
            return true;
        }
        let number = self.next_marker.fetch_add(1, Relaxed);
        let dir = self.paths.markers().join(number.to_string());
        let made = std::fs::create_dir(&dir).and_then(|()| File::create(dir.join("m")));
        let wait = if self.events_late.load(Relaxed) { MARKER_TIMEOUT_WHEN_LATE } else { MARKER_TIMEOUT };
        let seen = made.is_ok() && self.inbox.wait_for_marker(number, wait);
        self.events_late.store(!seen, Relaxed);
        lock(&self.stale_markers).push(number);
        seen
    }

    fn clean_markers(&self) {
        let stale = std::mem::take(&mut *lock(&self.stale_markers));
        for number in stale {
            let dir = self.paths.markers().join(number.to_string());
            let _ = std::fs::remove_file(dir.join("m")).and_then(|()| std::fs::remove_dir(&dir));
        }
    }

    /// Prepares the marker directory. Markers left by a crash are ours alone.
    fn set_up_markers(&self) -> Result<()> {
        let dir = self.paths.markers();
        if dir.exists() {
            std::fs::remove_dir_all(&dir).context("clearing old markers")?;
        }
        std::fs::create_dir_all(&dir).context("creating the marker directory")?;
        let real = sys::real_path(&dir).context("resolving the marker directory")?;
        if let Some(rel) = below(&self.volume, &real) {
            self.inbox.lock().markers = rel.into();
        }
        Ok(())
    }

    /// Path relative to the volume, from an absolute firmlink-free one.
    fn relative<'a>(&self, path: &'a str) -> Result<&'a [u8]> {
        below(&self.volume, path.as_bytes()).ok_or_else(|| Error::NotIndexed(path.into()))
    }

    fn relative_bytes<'a>(&self, path: &'a [u8]) -> &'a [u8] {
        below(&self.volume, path).unwrap_or(path)
    }

    fn find(&self, live: &Live, path: &str) -> Result<NodeId> {
        match live.index.lookup(self.relative(path)?, |_| None) {
            Lookup::Found(id) => Ok(id),
            Lookup::Above(_) => Err(Error::NotFound(path.into())),
        }
    }

    fn status(&self, live: &mut Live, catching_up: bool) -> Status {
        live.index.accounts();
        let index = &live.index;
        let unreadable = (0..index.len() as NodeId)
            .filter(|i| index.flags[*i as usize] & UNREADABLE != 0)
            .map(|i| show(&index.path(i)))
            .collect();
        let root = |f: fn(&Accounts) -> &Vec<u64>| index.accounts.as_ref().map_or(0, |a| f(a)[0]);
        Status {
            pid: std::process::id(),
            build: crate::build_time(),
            dirs: (index.len() - index.dead) as u64,
            files: root(|a| &a.files),
            scanned_at: index.scanned_at,
            started_at: self.started_at,
            memory: sys::memory(),
            catching_up,
            on_disk: root(|a| &a.on_disk),
            du: root(|a| &a.du),
            logical: root(|a| &a.logical),
            overlap: index.accounts.as_ref().map_or(0, |a| a.overlap),
            unreadable,
            unwatched: self.inbox.watches.missing(),
            last_answer_ms: self.last_answer_us.load(Relaxed) as f64 / 1000.0,
        }
    }

    fn grow(&self, live: &Live, path: &str, seconds: i64, limit: usize, catching_up: bool) -> Result<Grow> {
        let base = self.relative(path)?;
        let until = sys::now();
        let history = &live.index.history;
        let asked = until - seconds;
        let recorded_from = history.free.first().map_or(until, |(at, _)| *at);
        let since = asked.max(recorded_from);

        // Net and gross change of every folder on the way to each change.
        let mut nodes: FxHashMap<&[u8], (i64, u64)> = FxHashMap::default();
        for (dir, bytes) in history.since(asked) {
            let dir = still_there(&live.index, dir);
            let inside = base.is_empty() || dir == base || (dir.starts_with(base) && dir.get(base.len()) == Some(&b'/'));
            if !inside {
                continue;
            }
            let cuts = (base.len() + 1..dir.len()).filter(|i| dir[*i] == b'/');
            let ends = [base.len()].into_iter().chain(cuts).chain((dir.len() > base.len()).then_some(dir.len()));
            for end in ends {
                let node = nodes.entry(&dir[..end]).or_default();
                node.0 += bytes;
                node.1 += bytes.unsigned_abs();
            }
        }
        let mut children: FxHashMap<&[u8], Vec<&[u8]>> = FxHashMap::default();
        for dir in nodes.keys().filter(|d| d.len() > base.len()) {
            let cut = dir.iter().rposition(|b| *b == b'/').unwrap_or(0).max(base.len());
            children.entry(&dir[..cut]).or_default().push(dir);
        }
        let net = nodes.get(base).map_or(0, |n| n.0);
        let mut changes: Vec<Change> = if nodes.is_empty() {
            Vec::new()
        } else {
            let weight = |d: &[u8]| nodes.get(d).map_or(0, |n| n.0.unsigned_abs().max(n.1 / 4));
            let kids = |d: &[u8]| children.get(d).cloned().unwrap_or_default();
            spread(base, limit, &weight, &kids)
                .into_iter()
                .map(|d| Change { path: show(d), bytes: nodes.get(d).map_or(0, |n| n.0) })
                .filter(|c| c.bytes != 0)
                .collect()
        };
        changes.sort_by_key(|c| std::cmp::Reverse(c.bytes.unsigned_abs()));
        let free_now = sys::space(&self.volume_path()).ok().map(|s| s.free as i64);
        let free_then = history.free_at(since).map(|(_, free)| free as i64);
        let disk_change = free_then.zip(free_now).map(|(then, now)| then - now);
        let swap = sys::swap_used();
        let swap_change = history.swap_at(since).zip(swap).map(|(then, now)| now as i64 - then as i64);
        let swap_from = history.swap.first().map(|(at, _)| *at);
        Ok(Grow { path: show(base), net, changes, since, until, recorded_from, disk_change, swap, swap_change, swap_from, catching_up })
    }

    fn files(&self, live: &Live, path: &str, limit: usize) -> Result<Files> {
        let top = self.find(live, path)?;
        let index = &live.index;
        // Ids only shrink on the way up, so stop once past `top`.
        let inside = |id: NodeId| {
            std::iter::successors(Some(id), |n| Some(index.parent[*n as usize])).find(|n| *n <= top || *n == NONE) == Some(top)
        };
        let mut found: Vec<(NodeId, &crate::index::Big)> = index
            .big
            .iter()
            .filter(|(dir, _)| inside(**dir))
            .flat_map(|(dir, files)| files.iter().map(|f| (*dir, f)))
            .collect();
        found.sort_by_key(|(_, f)| std::cmp::Reverse((f.alloc, f.logical)));
        let rows = found
            .into_iter()
            .take(limit)
            .map(|(dir, f)| FileRow {
                path: show(&scan::join(&index.path(dir), &f.name)),
                alloc: f.alloc,
                logical: f.logical,
                mtime: f.mtime,
                shared: f.shared,
                cloud: f.dataless,
            })
            .collect();
        Ok(Files { rows })
    }
}

/// A new tree is recorded at its top. If a session's own folder lies inside,
/// that part is credited separately.
fn split_new_tree(index: &Index, ledger: &Ledger, whole: ledger::Change) -> Vec<ledger::Change> {
    if !whole.tree || whole.bytes <= 0 {
        return vec![whole];
    }
    let mut rest = whole.bytes;
    let mut parts: Vec<ledger::Change> = Vec::new();
    for path in ledger.claimed_inside(&whole.path) {
        if let Lookup::Found(id) = index.lookup(path.as_bytes(), |_| None) {
            let bytes = (index.fresh_below(id) as i64).min(rest);
            rest -= bytes;
            parts.push(ledger::Change { path, bytes, ..whole.clone() });
        }
    }
    parts.push(ledger::Change { bytes: rest, ..whole });
    parts.retain(|c| c.bytes > 0);
    parts
}

fn places(found: Vec<(String, u64)>) -> Vec<Place> {
    found.into_iter().map(|(path, bytes)| Place { path: format!("/{path}"), bytes }).collect()
}

fn about_sessions(ledger: &Ledger, request: &Request) -> Result<Response> {
    match request {
        Request::Session { id } => {
            let (id, s) = ledger.find(id).ok_or_else(|| Error::NoSession(id.clone()))?;
            Ok(Response::Session(session(id, s)))
        }
        _ => Ok(Response::Agents(Agents { sessions: ledger.all().map(|(id, s)| session(id, s)).collect() })),
    }
}

/// Answers from the saved sessions, for a sandbox that blocks the daemon but
/// lets files be read. They are at most half a minute old.
pub fn answer_saved(paths: &Paths, request: &Request) -> Result<Response> {
    let answerable = matches!(request, Request::Session { .. } | Request::Agents) && paths.sessions().exists();
    let ledger = answerable.then(|| store::load_sessions(&paths.sessions()).ok()).flatten().ok_or(Error::Sandboxed)?;
    about_sessions(&ledger, request)
}

fn session(id: &str, s: &ledger::Session) -> Session {
    const PLACES: usize = 8;
    Session {
        id: id.into(),
        agent: s.agent.clone(),
        cwd: format!("/{}", s.cwd),
        started: s.started,
        seen: s.seen,
        running: s.running(sys::now()),
        holds: s.holds(),
        certain: s.certain(),
        certain_places: places(s.certain_places(PLACES)),
        likely: s.holds() - s.certain(),
        likely_places: places(s.likely_places(PLACES)),
        unsure: s.unsure(),
        unsure_places: places(s.unsure_places(PLACES)),
        added: s.added,
        freed: s.freed,
    }
}

/// Reads totals out of an index. `prefix` goes before every path: empty when
/// the index covers the volume.
struct View<'a> {
    index: &'a Index,
    totals: &'a Accounts,
    prefix: &'a str,
}

impl<'a> View<'a> {
    fn new(index: &'a mut Index, prefix: &'a str) -> Option<View<'a>> {
        let t = Instant::now();
        index.accounts();
        trace("  accounts", t);
        let index = &*index;
        Some(View { index, totals: index.accounts.as_ref()?, prefix })
    }

    fn weight(&self, n: NodeId) -> u64 {
        self.totals.on_disk[n as usize]
    }

    fn row(&self, n: NodeId) -> Row {
        let rel = self.index.path(n);
        let i = n as usize;
        Row {
            path: if rel.is_empty() && !self.prefix.is_empty() { self.prefix.into() } else { format!("{}{}", self.prefix, show(&rel)) },
            on_disk: self.totals.on_disk[i],
            frees: self.totals.frees[i],
            logical: self.totals.logical[i],
            du: self.totals.du[i],
            files: self.totals.files[i],
        }
    }

    fn largest_children(&self, id: NodeId) -> Vec<NodeId> {
        let mut kids: Vec<NodeId> = self.index.children(id).collect();
        kids.sort_by_key(|n| std::cmp::Reverse(self.weight(*n)));
        kids
    }

    fn list(&self, id: NodeId, limit: usize, spread_out: bool) -> List {
        let nodes = if spread_out {
            spread(id, limit, &|n| self.weight(n), &|n| self.index.children(n).collect())
        } else {
            let mut kids = self.largest_children(id);
            kids.truncate(limit);
            kids
        };
        List {
            total: self.row(id),
            rows: nodes.into_iter().map(|n| self.row(n)).collect(),
            loose: self.index.own_alloc[id as usize],
            catching_up: false,
        }
    }

    /// Up to `limit` children per folder, leaving out those below `floor`.
    fn branch(&self, id: NodeId, depth: usize, limit: usize, floor: u64) -> Branch {
        let (shown, rest): (Vec<_>, Vec<_>) = match depth {
            0 => Default::default(),
            _ => self.largest_children(id).into_iter().enumerate().partition(|(i, n)| *i < limit && self.weight(*n) >= floor),
        };
        Branch {
            row: self.row(id),
            children: shown.into_iter().map(|(_, n)| self.branch(n, depth - 1, limit, floor)).collect(),
            more: rest.len() as u64,
            more_on_disk: rest.iter().map(|(_, n)| self.weight(*n)).sum(),
        }
    }

    fn answer(&self, id: NodeId, request: &Request, catching_up: bool) -> Option<Response> {
        match request {
            Request::List { limit, spread, .. } => Some(Response::List(List { catching_up, ..self.list(id, *limit, *spread) })),
            Request::Tree { depth, limit, .. } => {
                // Half a percent of the whole keeps a tree readable at any depth.
                let floor = (self.weight(id) / 200).max(1);
                Some(Response::Tree(Tree { root: self.branch(id, *depth, *limit, floor), catching_up }))
            }
            _ => None,
        }
    }
}

fn format_path(index: &Index, prefix: &str, n: NodeId) -> String {
    let rel = index.path(n);
    if rel.is_empty() && !prefix.is_empty() { prefix.into() } else { format!("{prefix}{}", show(&rel)) }
}

/// Top folders by their own files' allocated size, without needing `Accounts`.
fn heavy(index: &Index, prefix: &str, top: NodeId, limit: usize) -> Heavy {
    let mut found: Vec<(u64, NodeId)> = Vec::new();
    let mut stack = vec![top];
    while let Some(n) = stack.pop() {
        stack.extend(index.children(n));
        let alloc = index.own_alloc[n as usize];
        if alloc > 0 {
            found.push((alloc, n));
        }
    }
    if limit > 0 && found.len() > limit {
        found.select_nth_unstable_by_key(limit, |(bytes, _)| std::cmp::Reverse(*bytes));
        found[..limit].sort_unstable_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    } else if limit > 0 {
        found.sort_unstable_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    }
    let left_out = found.iter().skip(limit).map(|(bytes, _)| bytes).sum();
    let folders = found.iter().take(limit).map(|(_, n)| format_path(index, prefix, *n)).collect();
    Heavy { path: format_path(index, prefix, top), folders, left_out }
}

/// The deepest folder that holds both.
fn common_folder<'a>(a: &'a [u8], b: &[u8]) -> &'a [u8] {
    let same = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let ends = |path: &[u8]| path.len() == same || path[same] == b'/';
    if ends(a) && ends(b) {
        return &a[..same];
    }
    &a[..a[..same].iter().rposition(|c| *c == b'/').unwrap_or(0)]
}

/// Above this many folders, sending them costs more than it saves.
const MOST_DU_ROWS: usize = 200_000;

/// What `du` prints for these folders, none of which is inside another.
///
/// `du` counts a hardlinked file only in the first folder where it meets it. If
/// two folders that get a line each hold the same file, the numbers depend on
/// that order, which the index doesn't know. Then the answer is `None`.
pub fn du(index: &mut Index, folders: &[NodeId], depth: usize) -> Option<Du> {
    index.accounts();
    let index = &*index;
    let totals = index.accounts.as_ref()?;
    let first = folders.iter().copied().min()?;
    let mut listed: Vec<Vec<(NodeId, String)>> = Vec::with_capacity(folders.len());
    let mut shown: FxHashSet<NodeId> = FxHashSet::default();
    for folder in folders {
        // Parents first and names backwards, then all of it reversed.
        let mut order = Vec::new();
        let mut stack = vec![(*folder, String::new(), 0)];
        while let Some((id, path, level)) = stack.pop() {
            if level < depth {
                let mut kids: Vec<NodeId> = index.children(id).collect();
                kids.sort_unstable_by_key(|k| index.name(*k));
                for kid in kids {
                    let name = std::str::from_utf8(index.name(kid)).ok()?;
                    stack.push((kid, if path.is_empty() { name.into() } else { format!("{path}/{name}") }, level + 1));
                }
            }
            shown.insert(id);
            if shown.len() > MOST_DU_ROWS {
                return None;
            }
            order.push((id, path));
        }
        order.reverse();
        listed.push(order);
    }
    // The nearest folder with a line. A parent's id is smaller than its children's.
    let line_of = |dir: NodeId| std::iter::successors(Some(dir), |n| Some(index.parent[*n as usize])).take_while(|n| *n != NONE && *n >= first).find(|n| shown.contains(n));
    let ambiguous = |links: &[Shared]| {
        let mut lines = links.iter().filter_map(|l| line_of(l.dir));
        lines.next().is_some_and(|one| lines.any(|other| other != one))
    };
    if shown.len() > 1 && index.linked.chunk_by(|a, b| a.ino == b.ino).any(|links| links.len() > 1 && ambiguous(links)) {
        return None;
    }
    let unreadable = |id: NodeId| index.flags[id as usize] & UNREADABLE != 0;
    let mut closed: Vec<Vec<String>> = vec![Vec::new(); folders.len()];
    for id in (first..index.len() as NodeId).filter(|id| unreadable(*id)) {
        let above = std::iter::successors(Some(id), |n| Some(index.parent[*n as usize])).take_while(|n| *n != NONE && *n >= first);
        let Some(at) = above.into_iter().find_map(|n| folders.iter().position(|f| *f == n)) else { continue };
        let (whole, top) = (index.path(id), index.path(folders[at]));
        let inside = whole.get(top.len()..).unwrap_or_default();
        closed[at].push(String::from_utf8(inside.strip_prefix(b"/").unwrap_or(inside).to_vec()).ok()?);
    }
    let trees = folders.iter().zip(listed).zip(closed).map(|((folder, order), unreadable_inside)| DuTree {
        total: totals.du[*folder as usize],
        rows: order.into_iter().filter(|(id, _)| !unreadable(*id)).map(|(id, path)| (path, totals.du[id as usize])).collect(),
        unreadable: unreadable_inside,
    });
    Some(Du { folders: trees.collect() })
}

/// The folder a request can be answered for without the index.
pub fn folder(request: &Request) -> Option<&str> {
    match request {
        Request::List { path, .. } | Request::Tree { path, .. } | Request::Heavy { path, .. } => Some(path),
        _ => None,
    }
}

/// Answers for one folder straight from disk, for when there is no index yet.
pub fn answer_unindexed(request: &Request) -> Result<Response> {
    let unsupported = || Error::Daemon("this needs the background index".into());
    let path = folder(request).ok_or_else(unsupported)?;
    sys::be_a_quiet_observer();
    let st = sys::lstat(path.as_bytes()).context(path)?;
    let root = Root { path: path.into(), parent: NONE, name: Box::default(), ino: st.ino, empty: false };
    let nothing = scan::MeasuredFiles::default();
    let known = scan::Known { files: &nothing, refresh: true, watches: None };
    let records = scan::tree(vec![root], st.dev, known, &Progress::default());
    if let Some(code) = records.records.iter().find(|r| r.id == ROOT).and_then(|r| r.listing.error) {
        return Err(std::io::Error::from_raw_os_error(code)).context(path);
    }
    let mut index = Index::from_scan(records, 0, sys::now());
    let prefix = sys::as_shown(path).trim_end_matches('/');
    if let Request::Heavy { limit, .. } = request {
        return Ok(Response::Heavy(heavy(&index, prefix, ROOT, *limit)));
    }
    View::new(&mut index, prefix).and_then(|v| v.answer(ROOT, request, false)).ok_or_else(unsupported)
}

/// Cuts a path in a deleted folder down to that folder. Growth inside it and
/// its later deletion then land on the same name and cancel out.
pub fn still_there<'a>(index: &Index, dir: &'a [u8]) -> &'a [u8] {
    let Lookup::Above(id) = index.lookup(dir, |_| None) else { return dir };
    let living = index.path(id).len();
    let next = if living == 0 { 0 } else { living + 1 };
    let end = dir.iter().skip(next).position(|b| *b == b'/').map_or(dir.len(), |i| next + i);
    &dir[..end]
}

fn hardlinks(listing: &Listing) -> FxHashSet<u64> {
    listing.shared.iter().filter(|s| s.nlink > 1).map(|s| s.ino).collect()
}

/// Whether a change in `dir` can matter to a question about `scope`: it lies
/// inside, or on the way down to it.
fn touches(scope: &[u8], dir: &[u8]) -> bool {
    let within = |outer: &[u8], inner: &[u8]| {
        outer.is_empty() || inner.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
    };
    within(scope, dir) || within(dir, scope)
}

impl Live {
    /// Marks everything below a folder that macOS dropped events about as
    /// unread, and returns the others.
    fn sort_out(&mut self, dirs: Vec<(Box<[u8]>, bool)>) -> Vec<Box<[u8]>> {
        for (path, _) in dirs.iter().filter(|(_, deep)| *deep) {
            let top = match self.index.lookup(path, |_| None) {
                Lookup::Found(id) => id,
                Lookup::Above(id) => {
                    if self.drops_doubtful {
                        self.doubtful.add(id);
                    }
                    continue;
                }
            };
            let before = self.unread.count;
            let mut stack = vec![top];
            while let Some(id) = stack.pop() {
                stack.extend(self.index.children(id));
                self.unread.add(id);
                if self.drops_doubtful {
                    self.doubtful.add(id);
                }
            }
            let added = self.unread.count - before;
            if added > FEW {
                eprintln!("reading {added} folders below /{} again, in case they changed unnoticed", String::from_utf8_lossy(path));
            }
        }
        // The folder itself also in case it is new.
        dirs.into_iter().map(|(path, _)| path).collect()
    }

    /// Takes the folders to read next: the doubtful ones first and by
    /// themselves, so that what is found there can be credited differently.
    fn next_batch(&self, todo: &mut BTreeSet<NodeId>) -> (BTreeSet<NodeId>, bool) {
        let (doubtful, others): (BTreeSet<_>, BTreeSet<_>) = std::mem::take(todo).into_iter().partition(|id| self.doubtful.contains(*id));
        if doubtful.is_empty() {
            return (others, false);
        }
        *todo = others;
        (doubtful, true)
    }

    /// These were read, so what changes in them from now on is new, unless
    /// more events were dropped meanwhile.
    fn settled(&mut self, ids: impl Iterator<Item = NodeId>) {
        ids.filter(|id| !self.unread.contains(*id)).collect::<Vec<_>>().into_iter().for_each(|id| self.doubtful.remove(id));
    }

    /// The unread folders in a scope and on the way down to it, unless there
    /// are too many to wait for.
    fn unread_in(&self, scope: &[u8], most: usize) -> Option<Vec<NodeId>> {
        if self.unread.count == 0 {
            return Some(Vec::new());
        }
        if scope.is_empty() && self.unread.count > most {
            return None;
        }
        let (top, below) = match self.index.lookup(scope, |_| None) {
            Lookup::Found(id) => (id, true),
            Lookup::Above(id) => (id, false),
        };
        let way_down = std::iter::successors(Some(top), |id| Some(self.index.parent[*id as usize]).filter(|p| *p != NONE)).skip(usize::from(below));
        let mut found: Vec<NodeId> = way_down.filter(|id| self.unread.contains(*id)).collect();
        let mut stack = if below { vec![top] } else { Vec::new() };
        while let Some(id) = stack.pop() {
            stack.extend(self.index.children(id));
            if self.unread.contains(id) {
                found.push(id);
                if found.len() > most {
                    return None;
                }
            }
        }
        Some(found)
    }

    fn rechecks_in(&self, scope: &[u8]) -> Vec<Box<[u8]>> {
        self.recheck.keys().filter(|path| touches(scope, path)).cloned().collect()
    }

    fn take_in_flight(&mut self, scope: &[u8]) -> Vec<Box<[u8]>> {
        let mut taken = Vec::new();
        let mut kept = Vec::new();
        for path in std::mem::take(&mut self.in_flight) {
            if touches(scope, &path) {
                taken.push(path);
            } else {
                kept.push(path);
            }
        }
        self.in_flight = kept;
        taken
    }

    fn add(&mut self, scanned: scan::Scanned) {
        let first = self.index.len();
        let hot: FxHashSet<u64> = scanned.records.iter().filter(|r| r.listing.hot).map(|r| r.ino).collect();
        self.index.insert_grown(scanned, sys::now());
        for id in first..self.index.len() {
            if hot.contains(&self.index.ino[id]) {
                self.recheck_later(id as NodeId);
            }
        }
    }

    fn recheck_later(&mut self, id: NodeId) {
        let path = self.index.path(id).into_boxed_slice();
        if self.recheck.len() >= MOST_RECHECKS && !self.recheck.contains_key(&path) {
            return;
        }
        let delay = self.recheck.get(&path).map_or(RECHECK_FIRST, |(_, d)| (*d * 2).min(RECHECK_MAX));
        self.recheck.insert(path, (Instant::now() + delay, delay));
    }
}

/// What happens when macOS drops events, with an engine that gets none.
#[cfg(test)]
mod dropped_events {
    use super::*;
    use std::fs;

    struct Fixture(PathBuf, Engine);

    impl Fixture {
        /// `many` empty-ish folders, and one folder `a/b`.
        fn new(name: &str, many: usize) -> Fixture {
            let dir = std::env::temp_dir().join(format!("dsk-drop-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            (0..many).for_each(|i| fs::create_dir_all(dir.join(format!("many/{i}"))).unwrap());
            fs::create_dir_all(dir.join("a/b")).unwrap();
            fs::create_dir_all(dir.join("home")).unwrap();
            let dir = dir.canonicalize().unwrap();
            let volume = dir.as_os_str().as_encoded_bytes().to_vec();
            let stat = sys::lstat(&volume).unwrap();
            let engine = Engine::new(Paths { dir: dir.join("home") }, volume.clone(), stat.dev, Ledger::default()).unwrap();
            let root = Root { path: volume, parent: NONE, name: Box::default(), ino: stat.ino, empty: false };
            let nothing = scan::MeasuredFiles::default();
            let known = scan::Known { files: &nothing, refresh: true, watches: None };
            engine.go_live(Index::from_scan(scan::tree(vec![root], stat.dev, known, &Progress::default()), 7, 1000));
            engine.inbox.lock().history_done = true;
            Fixture(dir, engine)
        }
        fn write(&self, path: &str) {
            fs::create_dir_all(self.0.join(path).parent().unwrap()).unwrap();
            fs::write(self.0.join(path), vec![1; 1 << 20]).unwrap();
        }
        fn drop_events(&self, below: &str) {
            let mut inbox = self.1.inbox.lock();
            inbox.dirs.insert(below.as_bytes().into(), true);
            inbox.last_id = 99;
        }
        /// Whether a question finds the scope up to date, and its files.
        fn ask(&self, scope: &str) -> (bool, u64) {
            let mut guard = lock(&self.1.live);
            let live = guard.as_mut().unwrap();
            let complete = self.1.refresh(live, scope.as_bytes());
            let Lookup::Found(id) = live.index.lookup(scope.as_bytes(), |_| None) else { return (complete, 0) };
            (complete, live.index.accounts().files[id as usize])
        }
        fn with<T>(&self, f: impl FnOnce(&mut Live) -> T) -> T {
            f(lock(&self.1.live).as_mut().unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_question_reads_only_its_own_folder() {
        let f = Fixture::new("scope", WORTH_WAITING_FOR + 10);
        f.write("a/b/new");
        f.write("a/c/d/new");
        f.write("many/5/new");
        f.drop_events("");
        assert_eq!(f.ask("a"), (true, 2));
        let left = f.with(|live| live.unread.count);
        assert!(left > WORTH_WAITING_FOR, "{left}");
        // Asked again, it has nothing left to read.
        assert_eq!(f.with(|live| live.unread_in(b"a", WORTH_CREDITING).unwrap().len()), 0);
        // Too much to wait for, and the answer says so.
        assert!(!f.ask("").0);
        assert_eq!(f.with(|live| live.index.event_id), 7);

        for _ in 0..100 {
            f.with(|live| live.reread_at = Instant::now());
            f.1.tick();
        }
        assert_eq!((f.with(|live| live.unread.count), f.ask("")), (0, (true, 3)));
        assert_eq!(f.with(|live| live.index.event_id), 99);
    }

    #[test]
    fn a_hook_reads_without_the_background_thread() {
        let f = Fixture::new("hook", 10);
        f.write("a/b/new");
        fs::remove_dir_all(f.0.join("many/3")).unwrap();
        f.drop_events("");
        f.1.read_scope(b"a", END_WAITS, WORTH_CREDITING);
        f.1.read_scope(b"gone/entirely", END_WAITS, WORTH_CREDITING);
        f.1.read_scope(b"many", END_WAITS, WORTH_CREDITING);
        assert_eq!(f.with(|live| (live.unread_in(b"many", WORTH_CREDITING).unwrap().len(), live.in_flight.len())), (0, 0));
        assert_eq!((f.ask("a"), f.ask("many/3")), ((true, 1), (true, 0)));
    }

    #[test]
    fn a_drop_while_reading_is_not_forgotten() {
        let f = Fixture::new("again", 5);
        f.drop_events("");
        assert!(f.ask("").0);
        f.write("a/b/new");
        f.drop_events("a");
        assert_eq!((f.ask("many").0, f.ask("a")), (true, (true, 1)));
    }

    #[test]
    fn deleted_folders_are_not_checked_forever() {
        let f = Fixture::new("recheck", 0);
        f.write("a/b/new");
        f.1.inbox.mark(b"a/b");
        assert_eq!(f.ask("a"), (true, 1));
        assert_eq!(f.with(|live| live.recheck.len()), 1);
        fs::remove_dir_all(f.0.join("a/b")).unwrap();
        f.1.inbox.mark(b"a");
        assert_eq!(f.ask("a"), (true, 0));
        assert_eq!(f.ask("a"), (true, 0));
        assert!(!f.with(|live| live.recheck.contains_key(&b"a/b"[..])));
    }

    #[test]
    fn dropped_events_do_not_stop_crediting() {
        let f = Fixture::new("credit", WORTH_CREDITING + 10);
        f.drop_events("");
        f.with(|live| live.reread_at = Instant::now() + Duration::from_secs(600));
        f.1.tick();
        assert!(f.with(|live| live.replayed && live.unread.count > 0));
        let who = ledger::Who {
            session: "s".into(),
            agent: "claude".into(),
            cwd: "a".into(),
            parent: None,
            project: Some("a".into()),
            scratch: None,
        };
        let holds = || lock(&f.1.ledger).get("s").map_or(0, ledger::Session::holds);
        // There before its command ran, whether or not it was read by then.
        f.write("a/before");
        f.write("many/5/before");
        f.1.read_scope(b"a", BEGIN_WAITS, WORTH_CREDITING);
        lock(&f.1.ledger).begin(&who, "1", vec![], false, sys::now());
        f.write("a/b/made");
        f.drop_events("");
        f.1.read_scope(b"a", END_WAITS, WORTH_CREDITING);
        assert_eq!(holds(), 1 << 20);
        // Found by the background thread: could be from any time.
        f.write("a/b/found");
        f.drop_events("");
        for _ in 0..100 {
            f.with(|live| live.reread_at = Instant::now());
            f.1.tick();
        }
        assert_eq!((f.with(|live| live.unread.count), holds()), (0, 1 << 20));
    }

    #[test]
    fn what_was_there_before_a_command_is_not_credited_to_it() {
        let f = Fixture::new("doubt", WORTH_CREDITING + 10);
        f.with(|live| live.replayed = true);
        let who = ledger::Who {
            session: "s".into(),
            agent: "claude".into(),
            cwd: "".into(),
            parent: None,
            project: Some("".into()),
            scratch: None,
        };
        let holds = || lock(&f.1.ledger).get("s").map_or(0, ledger::Session::holds);
        let begin = |received| {
            f.with(|live| f.1.doubt_unread(live, Some(received)));
            lock(&f.1.ledger).begin(&who, "1", vec![], false, sys::now());
        };
        // Too much is unread to read before the command, and one drop is not even sorted out.
        f.write("a/b/before");
        f.write("many/5/before");
        f.write("many/6/before");
        f.write("many/7/new/before");
        f.drop_events("");
        begin(true);
        f.1.inbox.mark(b"a/b");
        f.1.read_scope(b"a", END_WAITS, WORTH_CREDITING);
        f.1.read_scope(b"many/5", END_WAITS, WORTH_CREDITING);
        assert_eq!((f.ask("many/6"), f.ask("many/7"), holds()), ((true, 1), (true, 1), 0));
        // Once read, what comes next counts, dropped or not.
        f.write("a/b/made");
        f.drop_events("a");
        f.1.read_scope(b"a", END_WAITS, WORTH_CREDITING);
        f.write("many/6/made");
        f.1.inbox.mark(b"many/6");
        assert_eq!((f.ask("many/6"), holds()), ((true, 2), 2 << 20));
        // macOS was late, so a drop it reports now can be about before.
        f.write("a/b/late");
        begin(false);
        f.drop_events("a");
        assert_eq!((f.ask("a"), holds()), ((true, 3), 2 << 20));
    }

    #[test]
    fn unread_folders_are_taken_once_each() {
        let mut unread = Unread::default();
        [3, 64, 65, 700, 3].into_iter().for_each(|id| unread.add(id));
        unread.remove(65);
        unread.remove(9999);
        assert_eq!(unread.count, 3);
        let first = unread.take(1);
        unread.add(3);
        let rest: Vec<NodeId> = std::iter::from_fn(|| Some(unread.take(1)).filter(|t| !t.is_empty())).flatten().collect();
        assert_eq!((first, rest, unread.count), (vec![3], vec![64, 700, 3], 0));
    }
}
