//! Saves and loads the index as one lz4-compressed file.

use crate::error::{Context, Error, Result};
use crate::history::History;
use crate::index::{Big, Index, NodeId};
use crate::ledger::Ledger;
use crate::scan::Measured;
use bytemuck::Pod;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

const MAGIC: &[u8; 8] = b"dskidx02";
const END: u64 = 0x646e_655f_6b73_645f;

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
        // Grow while reading so a corrupt length cannot allocate everything.
        let mut out: Vec<T> = Vec::new();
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
    w.pods(&index.name)?;
    w.pods(&index.own)?;
    w.pods(&index.flags)?;
    w.pods(&index.names)?;
    w.pods(&index.shared)?;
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
    w.pods(&index.history.free.iter().flat_map(|(at, free)| [*at as u64, *free]).collect::<Vec<_>>())?;
    w.num(END)
}

pub fn load(path: &Path) -> Result<Option<(Index, JournalId)>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context(format!("opening {}", path.display())),
    };
    let lz4 = lz4_flex::frame::FrameDecoder::new(BufReader::with_capacity(1 << 20, file));
    let (mut index, journal) = read(lz4).map_err(|_| Error::BadIndex("truncated or corrupt"))?;
    validate(&index)?;
    index.restore_prints();
    Ok(Some((index, journal)))
}

fn read(mut input: impl Read) -> std::io::Result<(Index, JournalId)> {
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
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
        name: r.pods()?,
        own: r.pods()?,
        flags: r.pods()?,
        names: r.pods()?,
        shared: r.pods()?,
        measured: Arc::new(r.pods::<Measured>()?.into_iter().map(|m| (m.ino, m)).collect()),
        ..Index::default()
    };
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
    history.free = r.pods::<u64>()?.chunks_exact(2).map(|c| (c[0] as i64, c[1])).collect();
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
    let same_len = [index.first_child.len(), index.next_sibling.len(), index.ino.len(), index.name.len(), index.own.len(), index.flags.len()]
        .iter()
        .all(|l| *l == n);
    let link_ok = |id: &NodeId| *id == u32::MAX || (*id as usize) < n;
    let ok = n > 0
        && same_len
        && index.parent.iter().enumerate().skip(1).all(|(i, p)| (*p as usize) < i)
        && index.first_child.iter().all(link_ok)
        && index.next_sibling.iter().all(link_ok)
        && index.name.iter().all(|x| x.offset as usize + x.len as usize <= index.names.len())
        && index.shared.iter().all(|s| (s.dir as usize) < n)
        && index.big.keys().all(|d| (*d as usize) < n);
    if ok { Ok(()) } else { Err(Error::BadIndex("inconsistent contents")) }
}
