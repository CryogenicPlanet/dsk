//! The resident process: keeps the index current and answers questions.

use crate::account::Accounts;
use crate::alerts;
use crate::error::{Context, Error, Result};
use crate::events::{self, Inbox, Watcher};
use crate::history::History;
use crate::index::{Index, Lookup, NONE, NodeId, ROOT, UNREADABLE};
use crate::ledger::{self, Ledger};
use crate::proto::{Agents, Branch, Change, FileRow, Files, Grow, Heavy, List, Note, Phase, Place, Request, Response, Row, Session, Status, Tree};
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

pub const VOLUME: &str = "/System/Volumes/Data";

const SETTLE: Duration = Duration::from_secs(1);
const SAVE_EVERY: Duration = Duration::from_secs(6 * 3600);
const SAVE_SESSIONS_EVERY: Duration = Duration::from_secs(30);
const POLL_BIG_FILES_EVERY: Duration = Duration::from_secs(30);
const RELEASE_MEMORY_EVERY: Duration = Duration::from_secs(60);
/// Process background upkeep in small chunks so `in_flight` never holds
/// thousands of directories hostage while a question waits.
const TICK_CHUNK: usize = 64;
/// Re-reading a directory this large on every event would burn CPU.
const CROWDED: usize = 5000;
const CROWDED_EVERY: Duration = Duration::from_secs(20);
const MARKER_TIMEOUT: Duration = Duration::from_millis(500);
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
            home.join("Library/Application Support/dsk")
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
}

struct Engine {
    volume: Vec<u8>,
    dev: i32,
    inodes: sys::InodePaths,
    paths: Paths,
    started_at: i64,
    live: Mutex<Option<Live>>,
    /// Locked after `live` when both are needed.
    ledger: Mutex<Ledger>,
    inbox: Arc<Inbox>,
    watcher: Mutex<Option<Watcher>>,
    progress: Mutex<Arc<Progress>>,
    loading: AtomicBool,
    stop: AtomicBool,
    rescan: AtomicBool,
    last_answer_us: AtomicU64,
    next_marker: AtomicU64,
    stale_markers: Mutex<Vec<u64>>,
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
    let guard = File::create(paths.lock()).context("opening the lock file")?;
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
    let engine = Arc::new(Engine {
        inodes: sys::InodePaths::of_volume(&volume).context("reading the volume")?,
        volume,
        dev,
        paths,
        started_at: sys::now(),
        live: Mutex::new(None),
        ledger: Mutex::new(ledger),
        inbox: Arc::default(),
        watcher: Mutex::new(None),
        progress: Mutex::default(),
        loading: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        rescan: AtomicBool::new(false),
        last_answer_us: AtomicU64::new(0),
        next_marker: AtomicU64::new(1),
        stale_markers: Mutex::default(),
    });
    let server = Arc::clone(&engine);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let engine = Arc::clone(&server);
            std::thread::spawn(move || serve(&engine, stream));
        }
    });
    let result = engine.keep_current();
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

fn show(rel: &[u8]) -> String {
    format!("/{}", String::from_utf8_lossy(rel))
}

impl Engine {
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
        while !self.stopping() {
            self.inbox.wait(SETTLE);
            std::thread::sleep(SETTLE / 2);
            let wrapped = std::mem::take(&mut self.inbox.lock().ids_wrapped);
            if self.rescan.swap(false, Relaxed) || wrapped {
                let history = lock(&self.live).take().map(|l| l.index.history).unwrap_or_default();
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
        self.save(journal);
        Ok(())
    }

    fn watch(&self, since: u64) -> Result<()> {
        let watcher = Watcher::start(self.dev, since, Arc::clone(&self.inbox))?;
        *lock(&self.watcher) = Some(watcher);
        Ok(())
    }

    fn go_live(&self, index: Index) {
        let now = Instant::now();
        *lock(&self.live) = Some(Live {
            index,
            recheck: FxHashMap::default(),
            crowded_read_at: FxHashMap::default(),
            big_files_polled: now,
            memory_released_at: now,
            in_flight: Vec::new(),
            overtaken: FxHashSet::default(),
            last_question: now,
            replayed: false,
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
        let known = scan::Known { files: &nothing, refresh: true };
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
            live.index.history.sample_free(space.free, now);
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

    /// Credits what was just found to the agent sessions behind it.
    fn credit(&self, live: &mut Live) {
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
                ledger.apply(parts, !live.replayed, sys::now());
            }
        }
    }

    fn save(&self, journal: Option<JournalId>) {
        self.save_sessions();
        let mut guard = lock(&self.live);
        let (Some(live), Some(journal)) = (guard.as_mut(), journal) else { return };
        live.index.history.prune(sys::now());
        if live.index.dead > live.index.len() / 10 {
            live.index.compact();
            live.crowded_read_at.clear();
        }
        if let Err(e) = store::save(&mut live.index, journal, &self.paths.index()) {
            eprintln!("{e}");
        }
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
            let (event_id, history_done, more, mut todo) = {
                let mut guard = lock(&self.live);
                let Some(live) = guard.as_mut() else { return };
                // Before taking the folders, so it cannot run ahead of them.
                let history_done = self.inbox.lock().history_done;
                let (dirs, event_id, more) = self.take_tick_dirs(live, include_recheck);
                include_recheck = false;
                if dirs.is_empty() {
                    self.caught_up(live, event_id, history_done);
                    return;
                }
                live.in_flight = dirs.keys().cloned().collect();
                live.overtaken.clear();
                (event_id, history_done, more, self.resolve(live, dirs, true))
            };
            // Every folder is re-read at most twice, so this always ends.
            let mut done = BTreeSet::new();
            while !todo.is_empty() {
                let (targets, measured) = {
                    let guard = lock(&self.live);
                    let Some(live) = guard.as_ref() else { return };
                    (self.targets(live, &todo), Arc::clone(&live.index.measured))
                };
                let known = scan::Known { files: &measured, refresh: true };
                let listings = scan::list_many(&targets, self.dev, known);
                let (roots, mut again) = {
                    let mut guard = lock(&self.live);
                    let Some(live) = guard.as_mut() else { return };
                    let current =
                        todo.into_iter().zip(targets).zip(listings).filter(|((id, _), _)| !live.overtaken.contains(id)).collect();
                    let (roots, again) = self.apply(live, current);
                    self.credit(live);
                    live.in_flight.extend(roots.iter().map(|r| self.relative_bytes(&r.path).into()));
                    (roots, again)
                };
                if !roots.is_empty() {
                    let scanned = scan::tree(roots, self.dev, known, &Progress::default());
                    if let Some(live) = lock(&self.live).as_mut() {
                        let links = scanned.records.iter().flat_map(|r| hardlinks(&r.listing)).collect();
                        live.add(scanned);
                        self.credit(live);
                        again.extend(self.first_homes(live, links));
                    }
                }
                again.retain(|id| done.insert(*id));
                todo = again;
            }
            if let Some(live) = lock(&self.live).as_mut() {
                live.in_flight.clear();
                if !more {
                    self.caught_up(live, event_id, history_done);
                }
            }
            if !more {
                break;
            }
        }
    }

    /// Every change up to an event has been read.
    fn caught_up(&self, live: &mut Live, event_id: u64, history_done: bool) {
        live.index.event_id = live.index.event_id.max(event_id);
        if history_done && !live.replayed {
            live.replayed = true;
            let index = &live.index;
            lock(&self.ledger).check(|path, tree| match index.lookup(path.as_bytes(), |_| None) {
                Lookup::Found(id) if tree => index.fresh_below(id),
                Lookup::Found(id) => index.own_of(id).fresh,
                // A crowded folder waits its turn, so this may just not be read yet.
                Lookup::Above(_) if sys::lstat(&self.absolute(path.as_bytes())).is_ok() => u64::MAX,
                Lookup::Above(_) => 0,
            });
        }
    }

    fn take_tick_dirs(&self, live: &Live, include_recheck: bool) -> (FxHashMap<Box<[u8]>, bool>, u64, bool) {
        let mut dirs = FxHashMap::default();
        let (event_id, more) = {
            let mut inbox = self.inbox.lock();
            let event_id = inbox.last_id;
            if inbox.dirs.len() <= TICK_CHUNK {
                dirs = std::mem::take(&mut inbox.dirs);
                (event_id, false)
            } else {
                let keys: Vec<Box<[u8]>> = inbox.dirs.keys().take(TICK_CHUNK).cloned().collect();
                for k in keys {
                    if let Some(deep) = inbox.dirs.remove(&k) {
                        dirs.insert(k, deep);
                    }
                }
                (event_id, !inbox.dirs.is_empty())
            }
        };
        if include_recheck && !live.recheck.is_empty() {
            let now = Instant::now();
            for (path, _) in live.recheck.iter().filter(|(_, (due, _))| *due <= now) {
                dirs.entry(path.clone()).or_insert(false);
            }
        }
        (dirs, event_id, more)
    }

    /// Brings one folder, everything below it and the way down to it up to
    /// date while someone waits. Changes elsewhere are left to `tick`.
    fn refresh(&self, live: &mut Live, scope: &[u8]) {
        let whole = scope.is_empty();
        let t = Instant::now();
        self.check_big_targets(self.collect_big_targets(live, Some(scope)));
        trace("  poll", t);
        let mut dirs = FxHashMap::default();
        {
            let mut inbox = self.inbox.lock();
            for (path, deep) in std::mem::take(&mut inbox.dirs) {
                if touches(scope, &path) {
                    dirs.insert(path, deep);
                } else {
                    inbox.dirs.insert(path, deep);
                }
            }
        }
        for path in live.take_in_flight(scope) {
            dirs.entry(path).or_insert(false);
        }
        if !whole {
            dirs.extend(live.recheck.keys().filter(|p| touches(scope, p)).map(|p| (p.clone(), false)));
        }
        let (t, n) = (Instant::now(), dirs.len());
        let mut todo = self.resolve(live, dirs, whole);
        // Every folder is re-read at most twice, so this always ends.
        let mut done = BTreeSet::new();
        while !todo.is_empty() {
            live.overtaken.extend(&todo);
            let targets = self.targets(live, &todo);
            let measured = Arc::clone(&live.index.measured);
            let known = scan::Known { files: &measured, refresh: false };
            let listings = scan::list_many(&targets, self.dev, known);
            let (roots, mut again) = self.apply(live, todo.into_iter().zip(targets).zip(listings).collect());
            if !roots.is_empty() {
                let scanned = scan::tree(roots, self.dev, known, &Progress::default());
                let links = scanned.records.iter().flat_map(|r| hardlinks(&r.listing)).collect();
                live.add(scanned);
                again.extend(self.first_homes(live, links));
            }
            again.retain(|id| done.insert(*id));
            todo = again;
        }
        self.credit(live);
        trace(&format!("  refresh {n} dirs"), t);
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
    fn resolve(&self, live: &mut Live, dirs: FxHashMap<Box<[u8]>, bool>, pace_crowded: bool) -> BTreeSet<NodeId> {
        let inode_of = |rel: &[u8]| sys::lstat(&self.absolute(rel)).ok().map(|s| s.ino);
        let mut todo = BTreeSet::new();
        for (path, deep) in dirs {
            let (id, exact) = match live.index.lookup(&path, inode_of) {
                Lookup::Found(id) => (id, true),
                Lookup::Above(id) => (id, false),
            };
            if deep && exact {
                let mut stack = vec![id];
                while let Some(n) = stack.pop() {
                    stack.extend(live.index.children(n));
                    todo.insert(n);
                }
                continue;
            }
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
            .filter_map(|f| f.strip_prefix(&self.volume[..]).or(Some(f)))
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
                self.read_changes(&ledger::scopes_of(&who, &targets));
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
        self.receive_all_changes();
        trace("Q receive", t);
        let t = Instant::now();
        let mut guard = lock(&self.live);
        trace("Q lock", t);
        let Some(live) = guard.as_mut() else {
            let progress = lock(&self.progress);
            let phase = if self.loading.load(Relaxed) { Phase::Loading } else { Phase::Scanning };
            return Ok(Response::Busy { phase, files: progress.files.load(Relaxed), dirs: progress.dirs.load(Relaxed) });
        };
        live.last_question = Instant::now();
        let scope = match &request {
            Request::List { path, .. } | Request::Tree { path, .. } | Request::Grow { path, .. } | Request::Files { path, .. } | Request::Heavy { path, .. } => {
                self.relative(path)?
            }
            _ => b"",
        };
        self.refresh(live, scope);
        let catching_up = !self.inbox.lock().history_done;
        Ok(match request {
            Request::Status => Response::Status(self.status(live, catching_up)),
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
            Request::Grow { path, seconds, limit } => Response::Grow(self.grow(live, &path, seconds, limit, catching_up)?),
            Request::Files { path, limit } => Response::Files(self.files(live, &path, limit)?),
            Request::Session { .. } | Request::Agents => about_sessions(&lock(&self.ledger), &request)?,
            Request::Rescan | Request::Stop | Request::Seen { .. } | Request::Begin { .. } | Request::End { .. } | Request::Idle { .. } => Response::Ok,
        })
    }

    /// Brings these folders up to date and credits what changed in them.
    fn read_changes(&self, scopes: &[String]) {
        self.receive_all_changes();
        if let Some(live) = lock(&self.live).as_mut() {
            scopes.iter().for_each(|scope| self.refresh(live, scope.as_bytes()));
        }
    }

    /// A command ended: reads the folders it most likely changed, so the
    /// growth is credited to it, and says so if the agent should hear about it.
    fn end(&self, session: &str, action: &str, note: bool) -> Response {
        let scopes = lock(&self.ledger).get(session).map(|s| s.scopes(action)).unwrap_or_default();
        self.read_changes(&scopes);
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

    /// Returns once every change made before now is in the inbox.
    ///
    /// macOS delivers events with a short delay. Making a change of our own and
    /// waiting to hear about it proves that all earlier ones have arrived.
    fn receive_all_changes(&self) {
        let ready = {
            let inbox = self.inbox.lock();
            inbox.history_done && !inbox.markers.is_empty()
        };
        if !ready {
            return;
        }
        let number = self.next_marker.fetch_add(1, Relaxed);
        let dir = self.paths.markers().join(number.to_string());
        let made = std::fs::create_dir(&dir).and_then(|()| File::create(dir.join("m")));
        if made.is_err() || !self.inbox.wait_for_marker(number, MARKER_TIMEOUT) {
            eprintln!("marker {number} was not seen; the answer may miss very recent changes");
        }
        lock(&self.stale_markers).push(number);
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
        if let Some(rel) = real.strip_prefix(&self.volume[..]).and_then(|r| r.strip_prefix(b"/")) {
            self.inbox.lock().markers = rel.into();
        }
        Ok(())
    }

    /// Path relative to the volume, from an absolute firmlink-free one.
    fn relative<'a>(&self, path: &'a str) -> Result<&'a [u8]> {
        path.as_bytes()
            .strip_prefix(&self.volume[..])
            .filter(|rest| rest.is_empty() || rest.starts_with(b"/"))
            .map(|rest| rest.strip_prefix(b"/").unwrap_or(rest))
            .ok_or_else(|| Error::NotIndexed(path.into()))
    }

    fn relative_bytes<'a>(&self, path: &'a [u8]) -> &'a [u8] {
        path.strip_prefix(&self.volume[..]).and_then(|p| p.strip_prefix(b"/")).unwrap_or(path)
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
            last_answer_ms: self.last_answer_us.load(Relaxed) as f64 / 1000.0,
        }
    }

    fn grow(&self, live: &Live, path: &str, seconds: i64, limit: usize, catching_up: bool) -> Result<Grow> {
        let base = self.relative(path)?;
        let until = sys::now();
        let history = &live.index.history;
        let asked = until - seconds;
        let since = history.free.first().map_or(until, |(at, _)| asked.max(*at));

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
        Ok(Grow { path: show(base), net, changes, since, until, disk_change, catching_up })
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
    let known = scan::Known { files: &nothing, refresh: true };
    let records = scan::tree(vec![root], st.dev, known, &Progress::default());
    if let Some(code) = records.records.iter().find(|r| r.id == ROOT).and_then(|r| r.listing.error) {
        return Err(std::io::Error::from_raw_os_error(code)).context(path);
    }
    let mut index = Index::from_scan(records, 0, sys::now());
    let prefix = path.strip_prefix(VOLUME).unwrap_or(path);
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
        let delay = self.recheck.get(&path).map_or(RECHECK_FIRST, |(_, d)| (*d * 2).min(RECHECK_MAX));
        self.recheck.insert(path, (Instant::now() + delay, delay));
    }
}
