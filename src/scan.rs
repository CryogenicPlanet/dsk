//! Reads directories: one at a time (`list`) or whole trees in parallel (`tree`).

use crate::events::Watches;
use crate::index::{Big, NodeId, Own, Shared};
use crate::sys::{self, COPY, Buffer, Entry, Kind};
use bytemuck::{Pod, Zeroable};
use rustc_hash::FxHashMap;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Adaptive concurrency: start at 4 threads (fast startup, low contention on
/// small cached trees), ramp up in steps of 2 up to 12 when waiting on SSD or
/// scaling well, and back off when XNU spinlock contention spikes CPU per op.
const THREADS: usize = 4;
const MAX_THREADS: usize = 12;
const FIRST_SAMPLE: Duration = Duration::from_millis(150);
const SAMPLE_EVERY: Duration = Duration::from_millis(250);
/// Fraction of its time a thread computes below which more threads help.
const SCALE_UP_BUSY: f64 = 0.65;
/// Above this CPU fraction AND a 2.2x jump in CPU-per-op, XNU is spinning.
const SPIN_BUSY: f64 = 0.72;
const SPIN_CPU_RATIO: f64 = 2.2;

/// Files at least this big are tracked individually.
pub const BIG_FILE: u64 = 32 << 20;
/// A file modified this recently may still be open and growing, which
/// FSEvents does not report until it is closed.
const HOT_SECS: i64 = 10;
/// A file written this recently may hold more blocks than its size needs. macOS
/// can take those back later, and FSEvents does not report that at all.
const SPARE_SECS: i64 = 24 * 3600;
const BLOCK: u64 = 4096;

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
    /// In bytes, or with `COPY` set, what it is a copy of.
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
    /// Where folders are watched from before they are read, so that no change is
    /// missed. `None` when nothing keeps the result current.
    pub watches: Option<&'a Watches>,
}

/// Beside `COPY`: the file was there before the copies, so growth counts it.
const FIRST: u64 = 1 << 62;
/// When nobody can tell how many copies there are. Then deleting those that
/// are known is not said to free anything.
const UNKNOWN_COPIES: u32 = u32::MAX;

const REFRESH_AFTER_SECS: i64 = 30 * 60;

impl Known<'_> {
    fn private(&self, path: &[u8], ino: u64, mtime: i64, alloc: u64, now: i64) -> Measured {
        match self.files.get(&ino) {
            Some(m) if m.alloc == alloc && m.mtime == mtime && !(sys::COPIES_GO_UNNOTICED && self.refresh && now - m.at >= REFRESH_AFTER_SECS) => *m,
            // Until measured again: whatever a file gained is its own.
            Some(m) if !self.refresh || now - m.at < REFRESH_AFTER_SECS => {
                let before = if m.private & COPY == 0 { m.private } else { 0 };
                let private = (before + alloc.saturating_sub(m.alloc)).min(alloc);
                Measured { alloc, private, mtime, ..*m }
            }
            before => {
                let first = before.is_some_and(|m| m.mtime == mtime && (m.private & COPY == 0 && m.private > 0 || m.private & FIRST != 0));
                let private = match sys::private_size(path).unwrap_or(alloc) {
                    copy if copy & COPY != 0 => copy | if first { FIRST } else { 0 },
                    bytes => bytes.min(alloc),
                };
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
            let spare = alloc > logical.next_multiple_of(BLOCK);
            out.hot |= e.mtime > now - if spare { SPARE_SECS } else { HOT_SECS };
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
            } else if may_share && alloc >= sys::PRIVATE_SIZE_MIN {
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

    if let Some(watches) = known.watches {
        watches.add(path);
    }
    let mut result = sys::read_dir(path, dev, buf, &mut visit);
    if result.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::ENAMETOOLONG))
        && let Some(short) = sys::short_path(dev, ino)
    {
        result = sys::read_dir(&short, dev, buf, &mut visit);
    }
    let itself = *result.as_ref().unwrap_or(&0);
    out.own.alloc += itself;
    out.own.exclusive += itself;
    out.own.fresh += itself;
    out.error = result.err().map(|e| e.raw_os_error().unwrap_or(libc::EIO));

    for (name, e_ino, mtime, alloc) in partly_shared {
        let m = known.private(&join(path, &name), e_ino, mtime, alloc, now);
        out.measured.push(m);
        if m.private & COPY != 0 {
            out.shared.push(Shared {
                clone: m.private & !FIRST,
                ino: e_ino,
                dir: 0,
                sectors: (alloc / 512).min(u64::from(u32::MAX)) as u32,
                nlink: 1,
                refcnt: UNKNOWN_COPIES,
            });
            out.own.fresh += if m.private & FIRST != 0 { alloc } else { 0 };
            continue;
        }
        out.own.exclusive += m.private;
        out.own.fresh += m.private;
        out.own.overlap += alloc - m.private;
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

/// Orders shared jobs by ascending `ino` in a `BinaryHeap` for APFS B-tree locality.
struct MinInoJob(Job);
impl PartialEq for MinInoJob {
    fn eq(&self, other: &Self) -> bool {
        self.0.ino == other.0.ino
    }
}
impl Eq for MinInoJob {}
impl PartialOrd for MinInoJob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MinInoJob {
    fn cmp(&self, other: &Self) -> Ordering {
        sys::disk_order(other.0.ino).cmp(&sys::disk_order(self.0.ino))
    }
}

struct State {
    jobs: BinaryHeap<MinInoJob>,
    idle: usize,
    spawned: usize,
    target: usize,
    done: bool,
}

struct Queue {
    state: Mutex<State>,
    wake: Condvar,
    shared_len: AtomicUsize,
    target: AtomicUsize,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn needs_work(&self) -> bool {
        self.shared_len.load(Relaxed) < self.target.load(Relaxed) * 4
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
    let jobs: BinaryHeap<MinInoJob> = roots
        .into_iter()
        .zip(0..)
        .map(|(r, id)| MinInoJob(Job { id, parent: r.parent, name: r.name, ino: r.ino, empty: r.empty, path: r.path }))
        .collect();
    let initial_len = jobs.len();
    let queue = Queue {
        state: Mutex::new(State { jobs, idle: 0, spawned: THREADS, target: THREADS, done: false }),
        wake: Condvar::new(),
        shared_len: AtomicUsize::new(initial_len),
        target: AtomicUsize::new(THREADS),
    };
    let (queue, next) = (&queue, &next);
    let records = std::thread::scope(|s| {
        let mut workers: Vec<_> = (0..THREADS).map(|wid| s.spawn(move || work(queue, wid, next, dev, known, progress))).collect();
        let mut prev_time = Instant::now();
        let mut prev_cpu = sys::cpu_time();
        let mut prev_ops = progress.dirs.load(Relaxed) + progress.files.load(Relaxed) / 8;
        let mut base_cpu_per_op: Option<f64> = None;
        let mut wait = FIRST_SAMPLE;
        loop {
            let g = queue.lock();
            let (mut g, _) = queue.wake.wait_timeout_while(g, wait, |st| !st.done).unwrap_or_else(PoisonError::into_inner);
            if g.done {
                break;
            }
            wait = SAMPLE_EVERY;
            let now = Instant::now();
            let cpu = sys::cpu_time();
            let ops = progress.dirs.load(Relaxed) + progress.files.load(Relaxed) / 8;
            let dt = (now - prev_time).as_secs_f64().max(1e-6);
            let dcpu = (cpu.saturating_sub(prev_cpu)).as_secs_f64();
            let dops = ops.saturating_sub(prev_ops);
            prev_time = now;
            prev_cpu = cpu;
            prev_ops = ops;

            let cur = g.target;
            let busy = dcpu / (dt * cur as f64);
            let cpu_per_op = if dops >= 64 { Some(dcpu / dops as f64) } else { None };
            if let Some(cpo) = cpu_per_op {
                base_cpu_per_op = Some(match base_cpu_per_op {
                    Some(b) if cur > THREADS => b.min(cpo),
                    Some(b) => b * 0.7 + cpo * 0.3,
                    None => cpo,
                });
            }
            let ratio = cpu_per_op.zip(base_cpu_per_op).map_or(1.0, |(c, b)| if b > 0.0 { c / b } else { 1.0 });

            let mut new_target = cur;
            if cur < MAX_THREADS && busy < SCALE_UP_BUSY && ratio < SPIN_CPU_RATIO {
                new_target = (cur + 2).min(MAX_THREADS);
            } else if cur > THREADS && busy > SPIN_BUSY && ratio > SPIN_CPU_RATIO {
                new_target = (cur - 2).max(THREADS);
            }
            if new_target != cur {
                g.target = new_target;
                queue.target.store(new_target, Relaxed);
                let mut to_spawn = Vec::new();
                while g.spawned < new_target {
                    let wid = g.spawned;
                    g.spawned += 1;
                    to_spawn.push(wid);
                }
                drop(g);
                for wid in to_spawn {
                    workers.push(s.spawn(move || work(queue, wid, next, dev, known, progress)));
                }
                queue.wake.notify_all();
            }
        }
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    Scanned { records, roots: count }
}

fn work(queue: &Queue, worker_id: usize, next: &AtomicU32, dev: i32, known: Known<'_>, progress: &Progress) -> Vec<Record> {
    let mut done = Vec::new();
    let mut buf = sys::buffer();
    let mut local: Vec<Job> = Vec::new();
    let mut local_dirs = 0u64;
    let mut local_files = 0u64;
    loop {
        if worker_id >= queue.target.load(Relaxed) && !local.is_empty() {
            let mut g = queue.lock();
            g.jobs.extend(local.drain(..).map(MinInoJob));
            queue.shared_len.store(g.jobs.len(), Relaxed);
            drop(g);
            queue.wake.notify_all();
        }
        let Some(job) = local.pop() else {
            if local_dirs > 0 {
                progress.dirs.fetch_add(local_dirs, Relaxed);
                progress.files.fetch_add(local_files, Relaxed);
                local_dirs = 0;
                local_files = 0;
            }
            if !steal(queue, worker_id, &mut local) {
                return done;
            }
            continue;
        };
        let mut listing = if job.empty { Listing::default() } else { list(&job.path, job.ino, dev, known, &mut buf) };
        local_dirs += 1;
        local_files += u64::from(listing.own.files);
        if local_dirs >= 32 {
            progress.dirs.fetch_add(local_dirs, Relaxed);
            progress.files.fetch_add(local_files, Relaxed);
            local_dirs = 0;
            local_files = 0;
        }
        let mut children = std::mem::take(&mut listing.children);
        // Visit siblings in ascending inode order (LIFO pop) for APFS B-tree locality.
        if children.len() > 1 {
            children.sort_unstable_by_key(|c| std::cmp::Reverse(sys::disk_order(c.ino)));
        }
        for child in children {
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
        if local.len() > 1 && queue.needs_work() {
            let mut g = queue.lock();
            if g.jobs.len() < g.target * 4 {
                // Give away the oldest half: closest to the root, so most work.
                let half = local.len() / 2;
                g.jobs.extend(local.drain(..half).map(MinInoJob));
                queue.shared_len.store(g.jobs.len(), Relaxed);
                drop(g);
                queue.wake.notify_all();
            }
        }
    }
}

/// Refills `local` from the shared queue; false once every worker is idle.
fn steal(queue: &Queue, worker_id: usize, local: &mut Vec<Job>) -> bool {
    let mut g = queue.lock();
    g.idle += 1;
    loop {
        if g.done {
            return false;
        }
        if g.jobs.is_empty() && g.idle == g.spawned {
            g.done = true;
            queue.wake.notify_all();
            return false;
        }
        if worker_id < g.target && !g.jobs.is_empty() {
            let active = g.target.min(g.spawned).max(1);
            let take = (g.jobs.len() / active).clamp(1, 64);
            let start = local.len();
            for _ in 0..take {
                if let Some(MinInoJob(j)) = g.jobs.pop() {
                    local.push(j);
                }
            }
            // Reverse so `local.pop()` visits the smallest `ino` first.
            local[start..].reverse();
            queue.shared_len.store(g.jobs.len(), Relaxed);
            g.idle -= 1;
            return true;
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
