//! Saves and loads the index as one lz4-compressed file.

use crate::error::{Context, Error, Result};
use crate::history::History;
use crate::index::{Checkpoint, Big, Index, NodeId, SharedOwn};
use crate::ledger::Ledger;
use crate::scan::Measured;
use bytemuck::{Pod, Zeroable};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

const MAGIC_V2: &[u8; 8] = b"dskidx02";
const MAGIC: &[u8; 8] = b"dskidx03";
const END: u64 = 0x646e_655f_6b73_645f;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct OldName {
    offset: u32,
    len: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SavedSharedOwn {
    dir: NodeId,
    _pad: u32,
    own: SharedOwn,
}

struct Writer<W: Write>(W);

impl<W: Write> Writer<W> {
    fn pods<T: Pod>(&mut self, v: &[T]) -> std::io::Result<()> {
        self.0.write_all(&(v.len() as u64).to_le_bytes())?;
        self.0.write_all(bytemuck::cast_slice(v))
    }
    fn num(&mut self, v: u64) -> std::io::Result<()> {
        self.0.write_all(&v.to_le_bytes())
    }
}

struct Reader<R: Read>(R);

impl<R: Read> Reader<R> {
    fn num(&mut self) -> std::io::Result<u64> {
        let mut b = [0; 8];
        self.0.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn pods<T: Pod>(&mut self) -> std::io::Result<Vec<T>> {
        let len = self.num()? as usize;
        // Pre-reserve up to a bounded cap so valid loads avoid repeated copies
        // while corrupt lengths still cannot OOM.
        let mut out: Vec<T> = Vec::with_capacity(len.min(4 << 20));
        while out.len() < len {
            let from = out.len();
            out.resize(from + (len - from).min(1 << 20), T::zeroed());
            self.0.read_exact(bytemuck::cast_slice_mut(&mut out[from..]))?;
        }
        Ok(out)
    }
}

/// Identifies the FSEvents journal the index's event id belongs to.
pub type JournalId = [u8; 16];

pub fn save(index: &mut Index, journal: JournalId, path: &Path) -> Result<()> {
    index.settle_shared();
    let tmp = path.with_extension("tmp");
    let what = || format!("saving {}", path.display());
    let file = File::create(&tmp).context(what())?;
    let mut lz4 = lz4_flex::frame::FrameEncoder::new(BufWriter::with_capacity(1 << 20, file));
    write(index, journal, &mut lz4).context(what())?;
    let mut buffered = lz4.finish().map_err(std::io::Error::other).context(what())?;
    buffered.flush().context(what())?;
    drop(buffered);
    std::fs::rename(&tmp, path).context(what())
}

pub fn save_sessions(ledger: &Ledger, path: &Path) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let what = || format!("saving {}", path.display());
    std::fs::write(&tmp, serde_json::to_vec(ledger)?).context(what())?;
    std::fs::rename(&tmp, path).context(what())
}

pub fn load_sessions(path: &Path) -> Result<Ledger> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Ledger::default()),
        Err(e) => Err(e).context(format!("opening {}", path.display())),
    }
}

fn write(index: &Index, journal: JournalId, out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(MAGIC)?;
    out.write_all(&journal)?;
    let mut w = Writer(out);
    w.num(index.event_id)?;
    w.num(index.scanned_at as u64)?;
    w.num(index.dead as u64)?;
    w.pods(&index.parent)?;
    w.pods(&index.first_child)?;
    w.pods(&index.next_sibling)?;
    w.pods(&index.ino)?;
    w.pods(&index.name_end)?;
    w.pods(&index.own_logical)?;
    w.pods(&index.own_alloc)?;
    w.pods(&index.own_files)?;
    w.pods(&index.flags)?;
    w.pods(&index.names)?;
    let shared_own: Vec<SavedSharedOwn> =
        index.shared_own.iter().map(|(&dir, &own)| SavedSharedOwn { dir, _pad: 0, own }).collect();
    w.pods(&shared_own)?;
    w.pods(&index.clone_groups)?;
    w.pods(&index.clone_dirs)?;
    w.pods(&index.linked)?;
    w.pods(&index.measured.values().copied().collect::<Vec<_>>())?;
    w.num(index.big.len() as u64)?;
    for (dir, files) in &index.big {
        w.num(u64::from(*dir))?;
        w.num(files.len() as u64)?;
        for f in files {
            w.pods(&f.name)?;
            w.pods(&[f.logical, f.alloc, f.mtime as u64, u64::from(f.shared), u64::from(f.dataless)])?;
        }
    }
    w.num(index.history.changes.len() as u64)?;
    for ((at, path), bytes) in &index.history.changes {
        w.pods(path)?;
        w.pods(&[*at, *bytes])?;
    }
    w.pods(&flat(&index.history.free))?;
    w.num(END)?;
    // After the end, where versions of dsk from before swap was kept stop reading.
    w.pods(&flat(&index.history.swap))?;
    if let Some(c) = &index.checkpoint {
        w.num(c.at as u64)?;
        w.pods(&c.volumes.iter().flat_map(|(ino, generation)| [*ino, *generation]).collect::<Vec<u64>>())?;
        w.num(c.waiting.len() as u64)?;
        c.waiting.iter().try_for_each(|path| w.pods(path))?;
    }
    Ok(())
}

fn flat(samples: &[(i64, u64)]) -> Vec<u64> {
    samples.iter().flat_map(|(at, bytes)| [*at as u64, *bytes]).collect()
}

fn samples(flat: &[u64]) -> Vec<(i64, u64)> {
    flat.chunks_exact(2).map(|c| (c[0] as i64, c[1])).collect()
}

pub fn load(path: &Path) -> Result<Option<(Index, JournalId)>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context(format!("opening {}", path.display())),
    };
    let lz4 = lz4_flex::frame::FrameDecoder::new(BufReader::with_capacity(1 << 20, file));
    let (index, journal) = read(lz4).map_err(|_| Error::BadIndex("truncated or corrupt"))?;
    validate(&index)?;
    Ok(Some((index, journal)))
}

fn read(mut input: impl Read) -> std::io::Result<(Index, JournalId)> {
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    if &magic == MAGIC_V2 {
        return read_v2(input);
    }
    if &magic != MAGIC {
        return Err(bad());
    }
    let mut journal = [0; 16];
    input.read_exact(&mut journal)?;
    let mut r = Reader(input);
    let mut index = Index {
        event_id: r.num()?,
        scanned_at: r.num()? as i64,
        dead: r.num()? as usize,
        parent: r.pods()?,
        first_child: r.pods()?,
        next_sibling: r.pods()?,
        ino: r.pods()?,
        name_end: r.pods()?,
        own_logical: r.pods()?,
        own_alloc: r.pods()?,
        own_files: r.pods()?,
        flags: r.pods()?,
        names: r.pods()?,
        shared_own: r.pods::<SavedSharedOwn>()?.into_iter().map(|s| (s.dir, s.own)).collect(),
        clone_groups: r.pods()?,
        clone_dirs: r.pods()?,
        linked: r.pods()?,
        measured: Arc::new(r.pods::<Measured>()?.into_iter().map(|m| (m.ino, m)).collect()),
        ..Index::default()
    };
    index.clone_dirs_live = index.clone_groups.iter().map(|g| g.len as usize).sum();
    for _ in 0..r.num()? {
        let dir = r.num()? as NodeId;
        let files = (0..r.num()?).map(|_| read_big(&mut r)).collect::<std::io::Result<Vec<_>>>()?;
        index.big.insert(dir, files.into());
    }
    let mut history = History::default();
    for _ in 0..r.num()? {
        let path: Vec<u8> = r.pods()?;
        let [at, bytes] = r.pods::<i64>()?.try_into().map_err(|_| bad())?;
        history.changes.insert((at, path.into()), bytes);
    }
    history.free = samples(&r.pods()?);
    index.history = history;
    if r.num()? != END {
        return Err(bad());
    }
    let mut rest = Vec::new();
    r.0.read_to_end(&mut rest)?;
    if !rest.is_empty() {
        let mut r = Reader(&rest[..]);
        index.history.swap = samples(&r.pods()?);
        if !r.0.is_empty() {
            index.checkpoint = Some(Checkpoint {
                at: r.num()? as i64,
                volumes: r.pods::<u64>()?.chunks_exact(2).map(|c| (c[0], c[1])).collect(),
                waiting: (0..r.num()?).map(|_| r.pods::<u8>().map(Into::into)).collect::<std::io::Result<_>>()?,
            });
        }
    }
    Ok((index, journal))
}

fn read_v2(mut input: impl Read) -> std::io::Result<(Index, JournalId)> {
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut journal = [0; 16];
    input.read_exact(&mut journal)?;
    let mut r = Reader(input);
    let event_id = r.num()?;
    let scanned_at = r.num()? as i64;
    let dead = r.num()? as usize;
    let parent: Vec<NodeId> = r.pods()?;
    let first_child: Vec<NodeId> = r.pods()?;
    let next_sibling: Vec<NodeId> = r.pods()?;
    let ino: Vec<u64> = r.pods()?;
    let old_names: Vec<OldName> = r.pods()?;
    let old_own: Vec<crate::index::Own> = r.pods()?;
    let flags: Vec<u8> = r.pods()?;
    let raw_names: Vec<u8> = r.pods()?;
    let shared: Vec<crate::index::Shared> = r.pods()?;
    let measured = Arc::new(r.pods::<Measured>()?.into_iter().map(|m| (m.ino, m)).collect());

    let n = parent.len();
    if old_names.len() != n || old_own.len() != n || shared.iter().any(|s| (s.dir as usize) >= n) {
        return Err(bad());
    }
    let mut names = Vec::with_capacity(raw_names.len());
    let mut name_end = Vec::with_capacity(n);
    for x in &old_names {
        let start = x.offset as usize;
        let end = start.checked_add(x.len as usize).ok_or_else(bad)?;
        if end > raw_names.len() {
            return Err(bad());
        }
        names.extend_from_slice(&raw_names[start..end]);
        name_end.push(names.len() as u32);
    }
    let mut own_logical = Vec::with_capacity(n);
    let mut own_alloc = Vec::with_capacity(n);
    let mut own_files = Vec::with_capacity(n);
    let mut shared_own = rustc_hash::FxHashMap::default();
    for (i, o) in old_own.into_iter().enumerate() {
        own_logical.push(o.logical);
        own_alloc.push(o.alloc);
        own_files.push(o.files);
        if o.overlap != 0 || o.exclusive != o.alloc || o.fresh != o.alloc {
            shared_own.insert(
                i as NodeId,
                SharedOwn { exclusive: o.exclusive, fresh: o.fresh, overlap: o.overlap, print: 0 },
            );
        }
    }

    let mut index = Index {
        event_id,
        scanned_at,
        dead,
        parent,
        first_child,
        next_sibling,
        ino,
        name_end,
        own_logical,
        own_alloc,
        own_files,
        flags,
        names,
        shared_own,
        measured,
        ..Index::default()
    };
    index.populate_shared_from_sorted(&shared);
    index.restore_prints();
    for _ in 0..r.num()? {
        let dir = r.num()? as NodeId;
        let files = (0..r.num()?).map(|_| read_big(&mut r)).collect::<std::io::Result<Vec<_>>>()?;
        index.big.insert(dir, files.into());
    }
    let mut history = History::default();
    for _ in 0..r.num()? {
        let path: Vec<u8> = r.pods()?;
        let [at, bytes] = r.pods::<i64>()?.try_into().map_err(|_| bad())?;
        history.changes.insert((at, path.into()), bytes);
    }
    history.free = samples(&r.pods()?);
    index.history = history;
    if r.num()? != END {
        return Err(bad());
    }
    Ok((index, journal))
}

fn read_big(r: &mut Reader<impl Read>) -> std::io::Result<Big> {
    let name: Vec<u8> = r.pods()?;
    let [logical, alloc, mtime, shared, dataless] =
        r.pods::<u64>()?.try_into().map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    Ok(Big { name: name.into(), logical, alloc, mtime: mtime as i64, shared: shared != 0, dataless: dataless != 0 })
}

/// The rest of the code indexes these arrays freely, so check them once here.
fn validate(index: &Index) -> Result<()> {
    let n = index.parent.len();
    let same_len = [
        index.first_child.len(),
        index.next_sibling.len(),
        index.ino.len(),
        index.name_end.len(),
        index.own_logical.len(),
        index.own_alloc.len(),
        index.own_files.len(),
        index.flags.len(),
    ]
    .iter()
    .all(|l| *l == n);
    let link_ok = |id: &NodeId| *id == u32::MAX || (*id as usize) < n;
    let names_ok = index.name_end.windows(2).all(|w| w[0] <= w[1])
        && index.name_end.last().copied().unwrap_or(0) as usize <= index.names.len();
    let clones_ok = index.clone_groups.iter().all(|g| {
        g.start as usize + g.len as usize <= index.clone_dirs.len()
    }) && index.clone_dirs.iter().all(|d| (*d as usize) < n);
    let ok = n > 0
        && same_len
        && names_ok
        && clones_ok
        && index.parent.iter().enumerate().skip(1).all(|(i, p)| (*p as usize) < i)
        && index.first_child.iter().all(link_ok)
        && index.next_sibling.iter().all(link_ok)
        && index.shared_own.keys().all(|d| (*d as usize) < n)
        && index.linked.iter().all(|s| (s.dir as usize) < n)
        && index.big.keys().all(|d| (*d as usize) < n);
    if ok { Ok(()) } else { Err(Error::BadIndex("inconsistent contents")) }
}
