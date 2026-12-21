//! Reads directories: one at a time (`list`) or whole trees in parallel (`tree`).

use crate::index::{Big, NodeId, Own, Shared};
use crate::sys::{self, Buffer, Entry, Kind};
use bytemuck::{Pod, Zeroable};
use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// With metadata in memory the kernel serialises the work, and more than about
/// 4 threads slow each other down. When it comes from the SSD, threads mostly
/// wait, and 12 finish a whole disk 40% sooner than 4.
const THREADS: usize = 4;
const EXTRA_THREADS: usize = 8;
const JUDGE_AFTER: Duration = Duration::from_millis(1500);
/// Fraction of its time a thread computes, below which it is mostly waiting.
const MOSTLY_WAITING: f64 = 0.5;

/// Below this, a partly shared file is counted as if it were unshared.
const PRIVATE_SIZE_MIN: u64 = 128 * 1024;
/// Files at least this big are tracked individually.
pub const BIG_FILE: u64 = 32 << 20;
/// A file modified this recently may still be open and growing, which
/// FSEvents does not report until it is closed.
const HOT_SECS: i64 = 10;

#[derive(Debug, Clone)]
pub struct Child {
    pub name: Box<[u8]>,
    pub ino: u64,
    pub empty: bool,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub own: Own,
    /// `Shared::dir` is left at 0; whoever stores the listing fills it in.
    pub shared: Vec<Shared>,
    pub big: Vec<Big>,
    pub children: Vec<Child>,
    pub measured: Vec<Measured>,
    pub hot: bool,
    pub error: Option<i32>,
}

/// How much of a partly shared file is its own. Asking macOS takes around
/// 100 ms for a large fragmented database, so answers are kept.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct Measured {
    pub ino: u64,
    pub alloc: u64,
    pub private: u64,
    pub mtime: i64,
    pub at: i64,
}

pub type MeasuredFiles = FxHashMap<u64, Measured>;

#[derive(Clone, Copy)]
pub struct Known<'a> {
    pub files: &'a MeasuredFiles,
    /// Whether changed files may be measured again. Not while someone waits.
    pub refresh: bool,
}

const REFRESH_AFTER_SECS: i64 = 30 * 60;

impl Known<'_> {
    fn private(&self, path: &[u8], ino: u64, mtime: i64, alloc: u64, now: i64) -> Measured {
        match self.files.get(&ino) {
            Some(m) if m.alloc == alloc && m.mtime == mtime => *m,
            // Until measured again: whatever a file gained is its own.
            Some(m) if !self.refresh || now - m.at < REFRESH_AFTER_SECS => {
                let private = (m.private + alloc.saturating_sub(m.alloc)).min(alloc);
                Measured { alloc, private, mtime, ..*m }
            }
            _ => {
                let private = sys::private_size(path).unwrap_or(alloc).min(alloc);
                Measured { ino, alloc, private, mtime, at: now }
            }
        }
    }
}

pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(dir.len() + name.len() + 1);
    path.extend_from_slice(dir);
    if !dir.ends_with(b"/") && !dir.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

pub fn list(path: &[u8], ino: u64, dev: i32, known: Known<'_>, buf: &mut Buffer) -> Listing {
    let mut out = Listing::default();
    let now = sys::now();
    // Offsets into `shared` / `own` that still need the slow private-size call.
    let mut partly_shared: Vec<(Box<[u8]>, u64, i64, u64)> = Vec::new();

    let mut visit = |e: Entry<'_>| match e.kind {
        Kind::Dir { skip: true, .. } => {}
        Kind::Dir { empty, .. } => out.children.push(Child { name: e.name.into(), ino: e.ino, empty }),
        Kind::File { nlink, logical, alloc, clone_id, refcnt, may_share, dataless } => {
            let own = &mut out.own;
            own.files += 1;
            own.logical += logical;
            own.alloc += alloc;
            out.hot |= e.mtime > now - HOT_SECS;
            let is_shared = nlink > 1 || refcnt > 1;
            if is_shared {
                let key = if clone_id == 0 { e.ino } else { clone_id };
                out.shared.push(Shared {
                    clone: key,
                    ino: e.ino,
                    dir: 0,
                    sectors: (alloc / 512).min(u64::from(u32::MAX)) as u32,
                    nlink: nlink.max(1),
                    refcnt: refcnt.max(1),
                });
                // Growth counts the original once and its clones as free.
                if refcnt <= 1 || clone_id == e.ino {
                    own.fresh += alloc / u64::from(nlink.max(1));
                }
            } else if may_share && alloc >= PRIVATE_SIZE_MIN {
                partly_shared.push((e.name.into(), e.ino, e.mtime, alloc));
            } else {
                own.exclusive += alloc;
                own.fresh += alloc;
            }
            if alloc >= BIG_FILE || logical >= BIG_FILE {
                out.big.push(Big { name: e.name.into(), logical, alloc, mtime: e.mtime, shared: is_shared, dataless });
            }
        }
    };

    let mut result = sys::read_dir(path, dev, buf, &mut visit);
    if result.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::ENAMETOOLONG)) {
        // Deep node_modules exceed PATH_MAX; the inode path never does.
        result = sys::read_dir(format!("/.vol/{dev}/{ino}").as_bytes(), dev, buf, &mut visit);
    }
    out.error = result.err().map(|e| e.raw_os_error().unwrap_or(libc::EIO));

    for (name, e_ino, mtime, alloc) in partly_shared {
        let m = known.private(&join(path, &name), e_ino, mtime, alloc, now);
        out.own.exclusive += m.private;
        out.own.fresh += m.private;
        out.own.overlap += alloc - m.private;
        out.measured.push(m);
    }
    out
}

pub struct Root {
    pub path: Vec<u8>,
    pub parent: NodeId,
    pub name: Box<[u8]>,
    pub ino: u64,
    pub empty: bool,
}

pub struct Record {
    pub id: NodeId,
    pub parent: NodeId,
    pub name: Box<[u8]>,
    pub ino: u64,
    pub listing: Listing,
}

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
}

struct Job {
    id: NodeId,
    parent: NodeId,
    name: Box<[u8]>,
    ino: u64,
    empty: bool,
    path: Vec<u8>,
}

struct State {
    jobs: Vec<Job>,
    idle: usize,
    workers: usize,
}

struct Queue {
    state: Mutex<State>,
    wake: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// After a short trial, decides whether more threads would help, and if so
    /// counts them in before they start, so nobody finishes early.
    fn grow(&self) -> usize {
        let (started, cpu) = (Instant::now(), sys::cpu_time());
        let g = self.lock();
        let (mut g, _) =
            self.wake.wait_timeout_while(g, JUDGE_AFTER, |s| s.idle < s.workers).unwrap_or_else(PoisonError::into_inner);
        let busy = (sys::cpu_time() - cpu).as_secs_f64() / (started.elapsed().as_secs_f64() * THREADS as f64);
        if g.idle == g.workers || busy > MOSTLY_WAITING {
            return 0;
        }
        g.workers += EXTRA_THREADS;
        EXTRA_THREADS
    }
}

/// A scan's result. Ids are local: they start at 0 and a parent's id is always
/// smaller than its children's. The first `roots` ids are the roots, and only
/// their `parent` refers to a directory already in the index.
pub struct Scanned {
    pub records: Vec<Record>,
    pub roots: usize,
}

/// Scans whole trees.
pub fn tree(roots: Vec<Root>, dev: i32, known: Known<'_>, progress: &Progress) -> Scanned {
    let count = roots.len();
    let next = AtomicU32::new(count as u32);
    let jobs: Vec<Job> = roots
        .into_iter()
        .zip(0..)
        .map(|(r, id)| Job { id, parent: r.parent, name: r.name, ino: r.ino, empty: r.empty, path: r.path })
        .collect();
    let queue = Queue { state: Mutex::new(State { jobs, idle: 0, workers: THREADS }), wake: Condvar::new() };
    let records = std::thread::scope(|s| {
        let spawn = |_| s.spawn(|| work(&queue, &next, dev, known, progress));
        let mut workers: Vec<_> = (0..THREADS).map(spawn).collect();
        workers.extend((0..queue.grow()).map(spawn));
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    Scanned { records, roots: count }
}

fn work(queue: &Queue, next: &AtomicU32, dev: i32, known: Known<'_>, progress: &Progress) -> Vec<Record> {
    let mut done = Vec::new();
    let mut buf = sys::buffer();
    let mut local: Vec<Job> = Vec::new();
    loop {
        let Some(job) = local.pop() else {
            if !steal(queue, &mut local) {
                return done;
            }
            continue;
        };
        let mut listing = if job.empty { Listing::default() } else { list(&job.path, job.ino, dev, known, &mut buf) };
        progress.dirs.fetch_add(1, Relaxed);
        progress.files.fetch_add(u64::from(listing.own.files), Relaxed);
        for child in std::mem::take(&mut listing.children) {
            local.push(Job {
                id: next.fetch_add(1, Relaxed),
                parent: job.id,
                path: join(&job.path, &child.name),
                name: child.name,
                ino: child.ino,
                empty: child.empty,
            });
        }
        done.push(Record { id: job.id, parent: job.parent, name: job.name, ino: job.ino, listing });
        if local.len() > 1 {
            let mut g = queue.lock();
            if g.jobs.len() < g.workers * 4 {
                // Give away the oldest half: closest to the root, so most work.
                let half = local.len() / 2;
                g.jobs.extend(local.drain(..half));
                drop(g);
                queue.wake.notify_all();
            }
        }
    }
}

/// Refills `local` from the shared queue; false once every worker is idle.
fn steal(queue: &Queue, local: &mut Vec<Job>) -> bool {
    let mut g = queue.lock();
    g.idle += 1;
    loop {
        if !g.jobs.is_empty() {
            let take = (g.jobs.len() / g.workers).clamp(1, 64);
            let from = g.jobs.len() - take;
            local.extend(g.jobs.drain(from..));
            g.idle -= 1;
            return true;
        }
        if g.idle == g.workers {
            queue.wake.notify_all();
            return false;
        }
        g = queue.wake.wait(g).unwrap_or_else(PoisonError::into_inner);
    }
}

/// Lists many known directories in parallel using dynamic work-stealing,
/// keeping input order so one huge folder cannot stall a batch.
pub fn list_many(dirs: &[(Vec<u8>, u64)], dev: i32, known: Known<'_>) -> Vec<Listing> {
    if dirs.len() < 4 {
        let mut buf = sys::buffer();
        return dirs.iter().map(|(p, ino)| list(p, *ino, dev, known, &mut buf)).collect();
    }
    let threads = dirs.len().min(if dirs.len() >= 64 { 6 } else { THREADS });
    let next = AtomicUsize::new(0);
    let parts: Vec<Vec<(usize, Listing)>> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut buf = sys::buffer();
                    let mut local = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Relaxed);
                        if i >= dirs.len() {
                            return local;
                        }
                        let (p, ino) = &dirs[i];
                        local.push((i, list(p, *ino, dev, known, &mut buf)));
                    }
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().ok()).collect()
    });
    let mut out: Vec<Option<Listing>> = (0..dirs.len()).map(|_| None).collect();
    for part in parts {
        for (i, listing) in part {
            out[i] = Some(listing);
        }
    }
    out.into_iter().map(|l| l.unwrap_or_default()).collect()
}
