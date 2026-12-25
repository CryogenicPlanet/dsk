//! Tests run against real APFS files, because the behaviour under test
//! (clones, hardlinks, sparse files) belongs to the filesystem.

use crate::history::History;
use crate::index::{Index, Lookup, NONE, NodeId, ROOT};
use crate::scan::{self, Progress, Root};
use crate::{store, sys};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const MB: u64 = 1 << 20;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("dsk-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Dir(path.canonicalize().unwrap())
    }
    fn file(&self, rel: &str, mb: u64) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Real, non-zero data, flushed so its blocks are allocated now.
        let mut f = fs::File::create(path).unwrap();
        f.write_all(&vec![0xA5; (mb * MB) as usize]).unwrap();
        f.sync_all().unwrap();
    }
    /// On Linux, a plain copy.
    fn clone(&self, from: &str, to: &str) {
        fs::create_dir_all(self.0.join(to).parent().unwrap()).unwrap();
        let ok = Command::new("/bin/cp").arg(if cfg!(target_os = "macos") { "-c" } else { "--reflink=never" }).arg(self.0.join(from)).arg(self.0.join(to)).status().unwrap().success();
        assert!(ok);
    }
    fn link(&self, from: &str, to: &str) {
        fs::create_dir_all(self.0.join(to).parent().unwrap()).unwrap();
        fs::hard_link(self.0.join(from), self.0.join(to)).unwrap();
    }
    fn scan(&self) -> Index {
        let bytes = self.0.as_os_str().as_bytes();
        let st = sys::lstat(bytes).unwrap();
        let root = Root { path: bytes.to_vec(), parent: NONE, name: Box::default(), ino: st.ino, empty: false };
        let nothing = scan::MeasuredFiles::default();
        let known = scan::Known { files: &nothing, refresh: true, watches: None };
        Index::from_scan(scan::tree(vec![root], st.dev, known, &Progress::default()), 7, 1000)
    }
    /// Re-reads one directory the way the daemon does.
    fn refresh(&self, index: &mut Index, rel: &str) {
        let dev = sys::lstat(self.0.as_os_str().as_bytes()).unwrap().dev;
        let id = find(index, rel);
        let abs = if rel.is_empty() { self.0.clone() } else { self.0.join(rel) };
        let listing = scan::list(abs.as_os_str().as_bytes(), 0, dev, index.known(true), &mut sys::buffer());
        let roots: Vec<Root> = index
            .update(id, listing, 2000)
            .into_iter()
            .map(|d| Root {
                path: scan::join(abs.as_os_str().as_bytes(), &d.name),
                parent: d.parent,
                name: d.name,
                ino: d.ino,
                empty: d.empty,
            })
            .collect();
        let records = scan::tree(roots, dev, index.known(true), &Progress::default());
        index.insert_grown(records, 2000);
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn find(index: &Index, rel: &str) -> NodeId {
    match index.lookup(rel.as_bytes(), |_| None) {
        Lookup::Found(id) => id,
        Lookup::Above(_) => panic!("{rel} is not indexed"),
    }
}

/// (du, on disk, frees) in MB.
fn sizes(index: &mut Index, rel: &str) -> (u64, u64, u64) {
    let i = find(index, rel) as usize;
    let a = index.accounts();
    (a.du[i] / MB, a.on_disk[i] / MB, a.frees[i] / MB)
}

/// What the real `du` says about a folder, in MB.
fn real_du(path: &Path) -> u64 {
    let unit = if cfg!(target_os = "macos") { "-m" } else { "-B1" };
    let out = Command::new("/usr/bin/du").args(["-s", unit]).arg(path).output().unwrap();
    let amount: u64 = String::from_utf8(out.stdout).unwrap().split('\t').next().unwrap().trim().parse().unwrap();
    if cfg!(target_os = "macos") { amount } else { amount / MB }
}

/// Every live directory's totals by path: order-independent, for comparing.
fn everything(index: &mut Index) -> Vec<(Vec<u8>, u64, u64, u64, u64)> {
    index.accounts();
    let a = index.accounts.as_ref().unwrap();
    let mut all: Vec<_> = (0..index.len() as NodeId)
        .filter(|i| !index.is_dead(*i))
        .map(|i| (index.path(i), a.du[i as usize], a.on_disk[i as usize], a.frees[i as usize], a.files[i as usize]))
        .collect();
    all.sort();
    all
}

#[test]
#[cfg(target_os = "macos")]
fn clones_are_counted_once_and_only_freed_together() {
    let d = Dir::new("clones");
    d.file("a/one/x", 8);
    d.clone("a/one/x", "a/two/x");
    d.clone("a/one/x", "b/x");
    let mut i = d.scan();
    assert_eq!(sizes(&mut i, ""), (24, 8, 8));
    // `a` holds two of three clones: 8 MB on disk, but deleting it frees nothing.
    assert_eq!(sizes(&mut i, "a"), (16, 8, 0));
    assert_eq!(sizes(&mut i, "a/one"), (8, 8, 0));
    assert_eq!(sizes(&mut i, "b"), (8, 8, 0));
}

#[test]
fn hardlinks_are_counted_once_and_only_freed_together() {
    let d = Dir::new("links");
    d.file("a/x", 4);
    d.link("a/x", "a/y");
    d.link("a/x", "b/x");
    d.file("c/x", 4);
    d.link("c/x", "c/deep/x");
    let mut i = d.scan();
    assert_eq!(sizes(&mut i, ""), (8, 8, 8));
    assert_eq!(sizes(&mut i, "a"), (4, 4, 0));
    assert_eq!(sizes(&mut i, "c"), (4, 4, 4));
}

#[test]
#[cfg(target_os = "macos")]
fn hardlinked_clones_free_only_when_every_link_and_clone_is_inside() {
    let d = Dir::new("both");
    d.file("in/x", 4);
    d.clone("in/x", "in/clone");
    d.link("in/clone", "out/link");
    let mut i = d.scan();
    assert_eq!(sizes(&mut i, ""), (8, 4, 4));
    assert_eq!(sizes(&mut i, "in"), (8, 4, 0));
}

#[test]
#[cfg(target_os = "macos")]
fn an_edited_clone_owns_only_the_changed_part() {
    use std::io::{Seek, SeekFrom};
    let d = Dir::new("edited");
    d.file("a/x", 8);
    d.clone("a/x", "b/x");
    let mut f = fs::OpenOptions::new().write(true).open(d.0.join("b/x")).unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.write_all(&vec![1; 2 * MB as usize]).unwrap();
    f.sync_all().unwrap();
    let mut i = d.scan();
    assert_eq!(sizes(&mut i, "b").2, 2);
    let overlap = i.accounts().overlap / MB;
    assert!(overlap >= 6, "the 6 MB still shared must be reported as uncertain, got {overlap}");
}

#[test]
fn sparse_files_do_not_inflate_disk_use() {
    let d = Dir::new("sparse");
    fs::File::create(d.0.join("disk.img")).unwrap().set_len(10 << 30).unwrap();
    let mut i = d.scan();
    assert_eq!(sizes(&mut i, ""), (0, 0, 0));
    assert_eq!(i.accounts().logical[0], 10 << 30);
    assert_eq!(i.big[&ROOT].len(), 1);
}

#[test]
fn incremental_updates_match_a_fresh_scan() {
    let d = Dir::new("incremental");
    d.file("keep/x", 2);
    d.file("gone/deep/x", 3);
    d.file("swap/old", 1);
    let mut i = d.scan();

    fs::remove_dir_all(d.0.join("gone")).unwrap();
    d.file("new/deep/er/x", 5);
    d.clone("keep/x", "new/clone");
    // Same name, different directory: must be re-read, not kept.
    fs::remove_dir_all(d.0.join("swap")).unwrap();
    d.file("swap/new", 4);
    d.refresh(&mut i, "");
    d.refresh(&mut i, "keep");
    assert_eq!(everything(&mut i), everything(&mut d.scan()));

    i.compact();
    assert_eq!(i.dead, 0);
    assert_eq!(everything(&mut i), everything(&mut d.scan()));
}

#[test]
#[cfg(target_os = "macos")]
fn growth_is_net_and_ignores_clones() {
    let d = Dir::new("growth");
    d.file("src/x", 6);
    d.file("old/x", 2);
    let mut i = d.scan();
    assert!(i.history.changes.is_empty(), "the first scan is a baseline, not growth");
    d.clone("src/x", "copy/a/b/x");
    d.file("made/x", 3);
    fs::remove_dir_all(d.0.join("old")).unwrap();
    d.refresh(&mut i, "");
    let mb = |p: &str| i.history.since(0).get(p.as_bytes()).copied().unwrap_or(0) / MB as i64;
    assert_eq!((mb("made"), mb("old"), mb("copy")), (3, -2, 0));
}

#[test]
fn save_and_load_round_trip() {
    let d = Dir::new("store");
    d.file("a/x", 2);
    d.clone("a/x", "b/x");
    let mut i = d.scan();
    i.history.record(b"a", 42, None, 1000);
    i.history.sample(99, Some(5), 1000);
    let file = d.0.join("index.lz4");
    let before = everything(&mut i);
    store::save(&mut i, [9; 16], &file).unwrap();
    let (mut back, journal) = store::load(&file).unwrap().unwrap();
    assert_eq!((journal, back.event_id), ([9; 16], 7));
    assert_eq!(everything(&mut back), before);
    assert_eq!(back.history.changes, i.history.changes);
    assert_eq!(back.history.free, vec![(1000, 99)]);
    assert_eq!(back.history.swap, vec![(1000, 5)]);

    let bytes = fs::read(&file).unwrap();
    fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
    assert!(store::load(&file).is_err(), "a truncated index must be rejected");
    assert!(store::load(Path::new("/nonexistent/index")).unwrap().is_none());
}

#[test]
fn v2_index_migrates_to_v3_with_exact_totals() {
    use bytemuck::{Pod, Zeroable};
    use std::io::{Seek, SeekFrom};

    #[repr(C)]
    #[derive(Clone, Copy, Pod, Zeroable)]
    struct V2Name {
        offset: u32,
        len: u32,
    }

    fn write_v2(index: &Index, journal: [u8; 16], path: &Path, corrupt_dir: Option<NodeId>) {
        let f = fs::File::create(path).unwrap();
        let mut out = lz4_flex::frame::FrameEncoder::new(std::io::BufWriter::new(f));
        let num = |o: &mut lz4_flex::frame::FrameEncoder<std::io::BufWriter<fs::File>>, v: u64| {
            o.write_all(&v.to_le_bytes()).unwrap();
        };
        let pods = |o: &mut lz4_flex::frame::FrameEncoder<std::io::BufWriter<fs::File>>, bytes: &[u8], len: usize| {
            o.write_all(&(len as u64).to_le_bytes()).unwrap();
            o.write_all(bytes).unwrap();
        };
        out.write_all(b"dskidx02").unwrap();
        out.write_all(&journal).unwrap();
        num(&mut out, index.event_id);
        num(&mut out, index.scanned_at as u64);
        num(&mut out, index.dead as u64);
        pods(&mut out, bytemuck::cast_slice(&index.parent), index.parent.len());
        pods(&mut out, bytemuck::cast_slice(&index.first_child), index.first_child.len());
        pods(&mut out, bytemuck::cast_slice(&index.next_sibling), index.next_sibling.len());
        pods(&mut out, bytemuck::cast_slice(&index.ino), index.ino.len());
        let old_names: Vec<V2Name> = (0..index.len())
            .map(|i| {
                let start = if i == 0 { 0 } else { index.name_end[i - 1] };
                V2Name { offset: start, len: index.name_end[i] - start }
            })
            .collect();
        pods(&mut out, bytemuck::cast_slice(&old_names), old_names.len());
        let old_own: Vec<crate::index::Own> = (0..index.len() as NodeId).map(|i| index.own_of(i)).collect();
        pods(&mut out, bytemuck::cast_slice(&old_own), old_own.len());
        pods(&mut out, bytemuck::cast_slice(&index.flags), index.flags.len());
        pods(&mut out, bytemuck::cast_slice(&index.names), index.names.len());
        // Reconstruct sorted v2 `shared` from v3 `clone_groups` + `linked`.
        let mut shared: Vec<crate::index::Shared> = index.linked.clone();
        let mut synth = 1u64 << 60;
        for g in &index.clone_groups {
            for &dir in &index.clone_dirs[g.start as usize..g.start as usize + g.len as usize] {
                synth += 1;
                shared.push(crate::index::Shared {
                    clone: g.clone,
                    ino: synth,
                    dir,
                    sectors: g.sectors,
                    nlink: 1,
                    refcnt: g.refcnt,
                });
            }
        }
        if let Some(bad_dir) = corrupt_dir {
            shared.push(crate::index::Shared { clone: 1, ino: 2, dir: bad_dir, sectors: 8, nlink: 1, refcnt: 2 });
        }
        shared.sort_unstable_by_key(|s| (s.clone, s.ino));
        pods(&mut out, bytemuck::cast_slice(&shared), shared.len());
        let measured: Vec<scan::Measured> = index.measured.values().copied().collect();
        pods(&mut out, bytemuck::cast_slice(&measured), measured.len());
        num(&mut out, index.big.len() as u64);
        for (dir, files) in &index.big {
            num(&mut out, u64::from(*dir));
            num(&mut out, files.len() as u64);
            for b in files {
                pods(&mut out, &b.name, b.name.len());
                let vals = [b.logical, b.alloc, b.mtime as u64, u64::from(b.shared), u64::from(b.dataless)];
                pods(&mut out, bytemuck::cast_slice(&vals), vals.len());
            }
        }
        num(&mut out, index.history.changes.len() as u64);
        for ((at, p), bytes) in &index.history.changes {
            pods(&mut out, p, p.len());
            let vals = [*at, *bytes];
            pods(&mut out, bytemuck::cast_slice(&vals), vals.len());
        }
        let free: Vec<u64> = index.history.free.iter().flat_map(|(at, f)| [*at as u64, *f]).collect();
        pods(&mut out, bytemuck::cast_slice(&free), free.len());
        num(&mut out, 0x646e_655f_6b73_645f);
        let mut w = out.finish().unwrap();
        w.flush().unwrap();
    }

    let d = Dir::new("v2-migrate");
    d.file("pure/a/x", 4);
    d.clone("pure/a/x", "pure/b/x");
    d.clone("pure/a/x", "other/x");
    d.file("links/a/y", 2);
    d.link("links/a/y", "links/b/y");
    d.file("both/in/z", 3);
    d.clone("both/in/z", "both/in/c");
    d.link("both/in/c", "both/out/l");
    d.file("edited/a/e", 6);
    d.clone("edited/a/e", "edited/b/e");
    let mut f = fs::OpenOptions::new().write(true).open(d.0.join("edited/b/e")).unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.write_all(&vec![2; 2 * MB as usize]).unwrap();
    f.sync_all().unwrap();
    fs::File::create(d.0.join("big.img")).unwrap().set_len(64 * MB).unwrap();
    d.file("dead_soon/f", 1);

    let mut orig = d.scan();
    // Create a dead directory slot before writing v2.
    fs::remove_dir_all(d.0.join("dead_soon")).unwrap();
    d.refresh(&mut orig, "");
    assert!(orig.dead > 0);
    orig.settle_shared();
    orig.history.record(b"pure/a", 123, None, 5000);
    orig.history.sample(777, None, 5000);
    let expected = everything(&mut orig);
    let expected_overlap = orig.accounts().overlap;

    let out_dir = Dir::new("v2-migrate-out");
    let v2_path = out_dir.0.join("index-v2.lz4");
    write_v2(&orig, [42; 16], &v2_path, None);

    // Load v2 -> verify exact totals, overlap, big, history, dead.
    let (mut migrated, journal) = store::load(&v2_path).unwrap().unwrap();
    assert_eq!((journal, migrated.event_id, migrated.dead), ([42; 16], orig.event_id, orig.dead));
    assert_eq!(everything(&mut migrated), expected);
    assert_eq!(migrated.accounts().overlap, expected_overlap);
    assert_eq!(migrated.big.len(), orig.big.len());
    assert_eq!(migrated.history.changes, orig.history.changes);
    assert_eq!(migrated.history.free, orig.history.free);

    // Save migrated index as v3, reload, and verify exact parity again.
    let v3_path = out_dir.0.join("index-v3.lz4");
    store::save(&mut migrated, journal, &v3_path).unwrap();
    let (mut reloaded, j3) = store::load(&v3_path).unwrap().unwrap();
    assert_eq!(j3, journal);
    assert_eq!(everything(&mut reloaded), expected);
    assert_eq!(reloaded.accounts().overlap, expected_overlap);

    // Incremental edits + compact on the migrated index must match a fresh scan.
    fs::remove_file(d.0.join("other/x")).unwrap();
    d.link("pure/a/x", "links/a/cloned_link");
    d.refresh(&mut reloaded, "other");
    d.refresh(&mut reloaded, "links/a");
    d.refresh(&mut reloaded, "pure/a");
    assert_eq!(everything(&mut reloaded), everything(&mut d.scan()));
    reloaded.compact();
    assert_eq!(reloaded.dead, 0);
    assert_eq!(everything(&mut reloaded), everything(&mut d.scan()));

    // Corrupt v2 file with out-of-bounds Shared::dir must return Err, not panic.
    let bad_path = out_dir.0.join("index-v2-bad.lz4");
    write_v2(&orig, [42; 16], &bad_path, Some(orig.len() as NodeId + 10));
    assert!(store::load(&bad_path).is_err());
}

#[test]
fn old_history_gets_coarser_but_keeps_its_total() {
    let mut h = History::default();
    let now = 100 * 86_400;
    for minute in 0..600 {
        h.record(b"a", 1, None, now - 5 * 86_400 + minute * 60);
    }
    let before = h.changes.len();
    h.prune(now);
    assert!(h.changes.len() < before);
    assert_eq!(h.changes.values().sum::<i64>(), 600);
}

#[test]
fn swap_is_unknown_for_the_time_before_it_was_kept() {
    let mut h = History::default();
    h.sample(100, None, 0);
    h.sample(90, Some(5), 10_000);
    h.sample(80, Some(9), 20_000);
    assert_eq!(h.swap_at(0), None);
    assert_eq!(h.swap_at(9_900), Some(5), "samples are a little apart");
    assert_eq!(h.swap_at(19_000), Some(9));
    assert_eq!(h.free_at(0), Some((0, 100)));
}

#[test]
fn growth_outside_files_is_explained() {
    const GB: i64 = 1_000_000_000;
    let g = |swap_change, catching_up| crate::proto::Grow {
        path: "/".into(), net: 12 * GB, changes: vec![], since: 0, until: 9, recorded_from: 0,
        disk_change: Some(25 * GB), swap: Some(16 * GB as u64), swap_change, swap_from: Some(5), catching_up,
    };
    let lines = |g| crate::render::beyond_files(&g).into_iter().map(|(b, t)| (b / GB, t.contains("swap"))).collect::<Vec<_>>();
    assert_eq!(lines(g(Some(11 * GB), false)), [(11, true), (2, false)]);
    assert_eq!(lines(g(Some(13 * GB), false)), [(13, true)], "nothing left to explain");
    assert_eq!(lines(g(None, false)), [(13, true)], "perhaps swap");
    assert_eq!(lines(g(Some(11 * GB), true)), [(11, true)], "files may still be missing");
}

/// Random edits, each applied incrementally on top of patched totals, must
/// always equal scanning from scratch.
#[test]
fn patched_totals_survive_random_churn() {
    let d = Dir::new("churn");
    for n in 0..6 {
        d.file(&format!("d{n}/sub/f"), 1);
    }
    let mut i = d.scan();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut roll = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for step in 0..120 {
        i.accounts();
        let (a, b) = (roll(6), roll(6));
        let (from, to) = (format!("d{a}/sub/f"), format!("d{b}/n{step}/deep/f"));
        fs::create_dir_all(d.0.join(format!("d{b}/sub"))).unwrap();
        match roll(6) {
            0 if d.0.join(&from).exists() => d.clone(&from, &to),
            1 if d.0.join(&from).exists() => d.link(&from, &to),
            2 => drop(fs::remove_dir_all(d.0.join(format!("d{b}")))),
            3 => d.file(&from, 1 + roll(3)),
            _ => d.file(&to, 1),
        }
        // Clone and link counts live on the files, so touch every directory.
        for rel in std::iter::once(String::new()).chain((0..6).map(|n| format!("d{n}"))) {
            if rel.is_empty() || d.0.join(&rel).exists() {
                d.refresh(&mut i, &rel);
            }
        }
        let below: Vec<Vec<u8>> = (0..i.len() as NodeId).filter(|n| !i.is_dead(*n)).map(|n| i.path(n)).collect();
        for rel in below {
            d.refresh(&mut i, std::str::from_utf8(&rel).unwrap());
        }
        assert_eq!(everything(&mut i), everything(&mut d.scan()), "after step {step}");
        if step % 40 == 39 {
            i.compact();
        }
    }
}

#[test]
fn the_du_column_is_what_du_says() {
    let d = Dir::new("du");
    d.file("a/x", 5);
    d.clone("a/x", "a/clone");
    d.link("a/x", "b/link");
    d.link("a/x", "b/deep/link");
    d.file("b/own", 3);
    let mut i = d.scan();
    for rel in ["", "a", "b", "b/deep"] {
        assert_eq!(sizes(&mut i, rel).0, real_du(&d.0.join(rel)), "{rel:?}");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn folders_with_spare_blocks_are_read_again() {
    use std::os::fd::AsRawFd;
    let d = Dir::new("spare");
    d.file("x", 1);
    let file = fs::File::options().write(true).open(d.0.join("x")).unwrap();
    let written = |hours: u64| file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600)).unwrap();
    let hot = || {
        let dir = d.0.as_os_str().as_bytes();
        let nothing = scan::MeasuredFiles::default();
        let known = scan::Known { files: &nothing, refresh: true, watches: None };
        scan::list(dir, 0, sys::lstat(dir).unwrap().dev, known, &mut sys::buffer()).hot
    };
    written(1);
    assert!(!hot());
    let mut more = libc::fstore_t { fst_flags: libc::F_ALLOCATEALL, fst_posmode: libc::F_PEOFPOSMODE, fst_offset: 0, fst_length: MB as i64, fst_bytesalloc: 0 };
    // SAFETY: an open file, and the struct this command takes.
    assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut more) }, 0);
    written(1);
    assert!(hot());
    written(30);
    assert!(!hot());
}

/// What `dsk --compatibility` prints, or `None` if it leaves it to `du`.
#[cfg(target_os = "macos")]
fn as_du(d: &Dir, args: &[&str]) -> Option<crate::compat::Output> {
    use crate::proto::{Request, Response};
    let args: Vec<_> = args.iter().map(Into::into).collect();
    crate::compat::answer(&crate::compat::plan(&args, false)?, |request| {
        let Request::Du { paths, depth } = request else { panic!("{request:?}") };
        let mut index = d.scan();
        let top = sys::real_path(&d.0).unwrap();
        let ids: Vec<NodeId> = paths.iter().map(|p| find(&index, p[top.len()..].trim_start_matches('/'))).collect();
        crate::daemon::du(&mut index, &ids, *depth).map(Response::Du)
    })
}

#[test]
#[cfg(target_os = "macos")]
fn compatibility_mode_prints_what_du_prints() {
    use std::os::unix::fs::PermissionsExt;
    let d = Dir::new("compat");
    d.file("t/a/deep/y", 3);
    d.file("t/a/deep/er/z", 1);
    d.clone("t/a/deep/y", "t/b/clone");
    d.file("t/b c/w", 12);
    d.file("top", 1);
    fs::write(d.0.join("t/b/small"), [1; 5000]).unwrap();
    // Both names are in one folder that gets a line, or in none that does.
    d.link("t/b c/w", "t/b c/in/w");
    std::os::unix::fs::symlink("a", d.0.join("t/link")).unwrap();
    fs::create_dir_all(d.0.join("t/shut/in")).unwrap();
    fs::set_permissions(d.0.join("t/shut"), fs::Permissions::from_mode(0)).unwrap();
    let at = |rel: &str| d.0.join(rel).to_str().unwrap().to_owned();
    let (t, a, b, link, slash, top) = (at("t"), at("t/a"), at("t/b"), at("t/link"), at("t/a/"), at("top"));
    let lines = |bytes: &[u8]| {
        let mut lines: Vec<String> = String::from_utf8(bytes.to_vec()).unwrap().lines().map(Into::into).collect();
        lines.sort();
        lines
    };
    let same: &[&[&str]] = &[
        &["-s", &t], &["-sh", &t], &["-hs", "--", &t], &["-d1", &t], &["-hd", "1", &t], &["-kd0", &t], &["-hk", "-d1", &t], &["-kh", "-d1", &t],
        &["-m", &a], &["-g", &a], &["--si", &a], &["-rP", &a], &[&a], &["-h", &slash], &["-csh", &a, &b, &top], &["-c", &b, &a], &["-x", &a],
        &["-s", &link], &["-H", &link], &["-HP", &link], &["-h", &top],
    ];
    for args in same {
        let real = Command::new("/usr/bin/du").args(*args).env_remove("BLOCKSIZE").output().unwrap();
        let ours = as_du(&d, args).unwrap_or_else(|| panic!("{args:?} was left to du"));
        assert_eq!(lines(&ours.out), lines(&real.stdout), "{args:?}");
        assert_eq!(lines(&ours.errors), lines(&real.stderr), "{args:?}");
        assert_eq!(ours.errors.is_empty(), real.status.success(), "{args:?}");
    }
    // Which line gets the hardlinked file depends on the order `du` walks in.
    let left: &[&[&str]] = &[
        &[&t], &["-a", &a], &["-A", &a], &["-l", &a], &["-L", &a], &["-n", &a], &["-I", "x", &a], &["-B", "1024", &a], &["-t", "1M", &a],
        &["-sd1", &a], &["-as", &a], &["-d", "x", &a], &["-d-1", &a], &["-z", &a], &["--max-depth=1", &a], &["-d"], &["-s", &t, &a], &["-s", &a, &a],
        &["-s", &at("nope")], &["-s", &at("t/shut")], &["-sh", "/"], &["-s", "/usr/bin"], &["-s", "/System/Volumes/Data"],
    ];
    for args in left {
        assert!(as_du(&d, args).is_none(), "{args:?}");
    }
    assert!(crate::compat::plan(&["-s".into()], true).is_none() && crate::compat::plan(&["-sk".into()], true).is_some());
    fs::set_permissions(d.0.join("t/shut"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// macOS reports no change in a file's folder when its twin elsewhere is
/// deleted, so only the folder that did change is refreshed here.
#[test]
#[cfg(target_os = "macos")]
fn counts_follow_when_a_twin_is_deleted_elsewhere() {
    let d = Dir::new("twins");
    d.file("a/x", 4);
    d.clone("a/x", "b/x");
    d.clone("a/x", "c/x");
    d.file("a/y", 2);
    d.link("a/y", "b/y");
    let mut i = d.scan();
    assert_eq!(sizes(&mut i, "a"), (6, 6, 0));
    fs::remove_file(d.0.join("b/x")).unwrap();
    fs::remove_file(d.0.join("b/y")).unwrap();
    d.refresh(&mut i, "b");
    assert_eq!(sizes(&mut i, "a"), (6, 6, 2), "y is now only here, x still has a clone in c");
    fs::remove_dir_all(d.0.join("c")).unwrap();
    d.refresh(&mut i, "");
    assert_eq!(sizes(&mut i, "a"), (6, 6, 6));
}

#[test]
fn growth_in_a_folder_that_was_deleted_again_cancels_out() {
    let d = Dir::new("gone");
    d.file("keep/x", 1);
    let mut i = d.scan();
    d.file("keep/tmp/deep/er/x", 5);
    d.refresh(&mut i, "keep");
    d.file("keep/tmp/deep/er/y", 5);
    d.refresh(&mut i, "keep/tmp/deep/er");
    fs::remove_dir_all(d.0.join("keep/tmp")).unwrap();
    d.refresh(&mut i, "keep");
    let sums = i.history.since(0).into_iter().fold(std::collections::HashMap::new(), |mut m, (dir, bytes)| {
        *m.entry(crate::daemon::still_there(&i, dir).to_vec()).or_insert(0) += bytes;
        m
    });
    assert_eq!(sums, [(b"keep/tmp".to_vec(), 0)].into());
}

#[test]
#[cfg(target_os = "macos")]
fn pure_clone_that_gains_a_hardlink_stays_exact() {
    let d = Dir::new("clone-to-link");
    d.file("a/x", 4);
    d.clone("a/x", "b/x");
    d.clone("a/x", "c/x");
    let mut i = d.scan();
    assert_eq!(sizes(&mut i, ""), (12, 4, 4));
    assert_eq!(sizes(&mut i, "a"), (4, 4, 0));

    // Hardlink one of the clones after initial scan (promotes group from pure clones to linked).
    d.link("b/x", "d/x");
    d.refresh(&mut i, "");
    d.refresh(&mut i, "b");
    assert_eq!(everything(&mut i), everything(&mut d.scan()));

    // Delete the hardlink and one clone; remaining clone in `a` must match fresh scan.
    fs::remove_dir_all(d.0.join("d")).unwrap();
    fs::remove_dir_all(d.0.join("c")).unwrap();
    d.refresh(&mut i, "");
    d.refresh(&mut i, "b");
    assert_eq!(everything(&mut i), everything(&mut d.scan()));

    fs::remove_dir_all(d.0.join("b")).unwrap();
    d.refresh(&mut i, "");
    assert_eq!(sizes(&mut i, "a"), (4, 4, 4));
    assert_eq!(everything(&mut i), everything(&mut d.scan()));
}

mod sessions {
    use crate::alerts::{Alerts, Level, parse_level, parse_size};
    use crate::hook::{Agent, Event, answer, parse};
    use crate::setup::{edit_antigravity, edit_cursor, edit_droid, edit_shared, edit_skill, rewrite};
    use crate::sys::Space;
    use crate::ledger::{Change, Ledger, Reach, Target, Verdict, Who};
    use serde_json::{Map, Value, json};

    const GB: i64 = 1_000_000_000;

    fn who(id: &str, project: &str) -> Who {
        Who {
            session: id.into(),
            agent: "claude".into(),
            cwd: project.into(),
            parent: None,
            project: Some(project.into()),
            scratch: Some(format!("private/tmp/{id}")),
        }
    }
    fn files(path: &str, bytes: i64) -> Change {
        Change { path: path.into(), bytes, tree: false, ino: 0, moved: false }
    }
    fn folder(path: &str, bytes: i64) -> Change {
        let ino = path.bytes().fold(7, |h: u64, b| h.wrapping_mul(31).wrapping_add(b.into()));
        Change { path: path.into(), bytes, tree: true, ino, moved: false }
    }
    /// certain, likely, unsure
    fn sums(l: &Ledger, id: &str) -> (i64, i64, i64) {
        let s = l.get(id).unwrap();
        (s.certain() as i64, (s.holds() - s.certain()) as i64, s.unsure() as i64)
    }

    #[test]
    fn space_goes_to_the_session_whose_place_it_is() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        l.begin(&who("b", "u/dsk"), "1", vec![], false, 0);
        let changes = vec![folder("u/dsk/target", 3 * GB), files("private/tmp/a/x", GB), files("u/arc", GB), files("u/arcade", GB)];
        l.apply(changes, false, 1);
        assert_eq!(sums(&l, "a"), (GB, GB, GB));
        assert_eq!(sums(&l, "b"), (0, 3 * GB, GB));
    }

    #[test]
    fn a_shared_project_is_unsure() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/dsk"), "1", vec![], false, 0);
        l.seen(&who("b", "u/dsk"), 0);
        l.apply(vec![files("u/dsk", GB)], false, 1);
        assert_eq!((sums(&l, "a"), sums(&l, "b")), ((0, 0, GB), (0, 0, GB)));
        // Once the other one's turn is over, it is clear again.
        l.idle("b", false, 2);
        l.apply(vec![files("u/dsk", GB)], false, 3);
        assert_eq!(sums(&l, "a"), (0, GB, GB));
    }

    #[test]
    fn naming_another_sessions_project_does_not_claim_it() {
        let mut l = Ledger::default();
        l.seen(&who("a", "u/arc"), 0);
        let named = vec![Target { path: "u/arc".into(), reach: Reach::Whole }, Target { path: "u".into(), reach: Reach::Loose }];
        l.begin(&who("b", "u/dsk"), "1", named, false, 0);
        l.apply(vec![files("u/arc/target", GB), files("u", GB), files("u/other", GB)], false, 1);
        assert_eq!(sums(&l, "a"), (0, 0, GB));
        assert_eq!(sums(&l, "b"), (0, GB, 2 * GB));
    }

    #[test]
    fn an_agent_started_by_another_gets_the_credit() {
        let mut l = Ledger::default();
        l.begin(&who("outer", "u/arc"), "1", vec![Target { path: "v/work".into(), reach: Reach::Whole }], false, 0);
        for project in ["v/work", "u/arc"] {
            let id = format!("inner {project}");
            l.begin(&Who { parent: Some("outer".into()), ..who(&id, project) }, "1", vec![], false, 1);
            l.apply(vec![files(project, GB)], false, 2);
            assert_eq!((sums(&l, &id), sums(&l, "outer")), ((0, GB, 0), (0, 0, 0)));
            l.idle(&id, false, 3);
        }
        // Once it is done, the outer one is on its own again.
        l.apply(vec![files("u/arc", GB)], false, 10);
        assert_eq!(sums(&l, "outer"), (0, GB, 0));
    }

    #[test]
    fn changes_nobody_ran_a_command_for_are_nobodys() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        l.end("a", "1", |_| None, 10);
        // Read a moment after the command ended, so still perhaps its doing.
        l.apply(vec![files("Users/x/.cargo/registry", GB)], false, 12);
        assert_eq!(sums(&l, "a").2, GB);
        l.apply(vec![files("Users/x/.cargo/registry", GB)], false, 60);
        assert_eq!(sums(&l, "a").2, GB);
        // After its turn, a build started by hand is not the agent's.
        l.idle("a", true, 61);
        l.apply(vec![files("u/arc", GB)], false, 62);
        l.idle("a", false, 63);
        l.apply(vec![files("u/arc", GB)], false, 64);
        assert_eq!(sums(&l, "a").1, GB);
        // Apps write to these all the time.
        l.begin(&who("a", "u/arc"), "2", vec![], false, 100);
        l.apply(vec![files("Users/x/Library/Caches/Chrome", GB), files("Users/x/Library/pnpm/store", GB)], false, 101);
        assert_eq!(sums(&l, "a").2, 2 * GB);
    }

    #[test]
    fn deleting_takes_it_off_whoever_added_it() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        l.apply(vec![folder("u/arc/target", 3 * GB), files("u/arc/logs", GB)], false, 1);
        // Files deep inside a tree it added as a whole.
        l.apply(vec![files("u/arc/target/debug", -GB)], false, 2);
        assert_eq!(sums(&l, "a").1, 3 * GB);
        // Someone else deletes all of it, partly older than the session.
        l.seen(&who("b", "u/dsk"), 3);
        l.apply(vec![folder("u/arc/target", -2 * GB), folder("u/arc/logs", -5 * GB)], false, 3);
        assert_eq!(sums(&l, "a"), (0, 0, 0));
        assert_eq!(l.get("a").unwrap().freed as i64, 4 * GB);
        assert_eq!(l.get("a").unwrap().added as i64, 4 * GB);
    }

    #[test]
    fn deleting_shrinks_what_was_unsure_higher_up() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        l.apply(vec![folder("v/new", 3 * GB), folder("v/new/x", -GB)], false, 1);
        assert_eq!(sums(&l, "a").2, 2 * GB);
        assert_eq!(l.claimed_inside("u"), ["u/arc"]);
        assert!(l.claimed_inside("u/arc").is_empty());
    }

    #[test]
    fn replayed_changes_only_take_away() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        l.apply(vec![files("u/arc", 2 * GB)], false, 1);
        l.apply(vec![files("u/arc", GB), files("u/arc", -GB)], true, 2);
        assert_eq!(sums(&l, "a").1, GB);
    }

    #[test]
    fn notes_come_only_after_real_growth_and_once() {
        let mut l = Ledger::default();
        let half = |_| Some(500_000_000);
        let mut step = |id: &str, bytes: i64, quiet: bool, at: i64| {
            l.begin(&who("a", "u/arc"), id, vec![], false, at);
            l.apply(vec![files("u/arc", bytes)], false, at);
            l.end("a", id, |holds| half(holds).filter(|_| !quiet), at)
        };
        assert_eq!(step("1", GB * 3 / 10, false, 0), None);
        // Enough, but it cannot be told now: nothing is lost.
        assert_eq!(step("2", GB * 3 / 10, true, 1), None);
        let note = step("3", 0, false, 2).unwrap();
        assert_eq!((note.added as i64, note.holds as i64), (GB * 6 / 10, GB * 6 / 10));
        assert_eq!(note.places, vec![("u/arc".to_string(), note.added)]);
        assert_eq!(step("4", GB / 5, false, 3), None);
        // Written and deleted again: nothing to say.
        l.apply(vec![files("u/arc", GB), files("u/arc", -GB)], false, 5);
        assert_eq!(l.end("a", "4", half, 5), None);
    }

    #[test]
    fn alerts_follow_the_settings() {
        let disk = |free: u64| Space { total: 1000 * GB as u64, free: free * GB as u64 };
        let gb = GB as u64;
        let default = Alerts::default();
        assert_eq!(default.threshold(&disk(500), 0), Some(gb / 2));
        assert_eq!(default.threshold(&disk(500), 50 * gb), Some(5 * gb));
        assert_eq!(default.threshold(&disk(40), 50 * gb), Some(gb / 10));
        let own = Alerts { every: Some(5 * gb), below: Some(Level::Percent(20.0)), off: false };
        assert_eq!(own.threshold(&disk(800), 0), None);
        assert_eq!(own.threshold(&disk(199), 90 * gb), Some(5 * gb));
        assert_eq!(own.threshold(&disk(10), 0), Some(5 * gb));
        let size = Alerts { below: Some(Level::Bytes(100 * gb)), ..Alerts::default() };
        assert_eq!((size.threshold(&disk(100), 0), size.threshold(&disk(99), 0)), (None, Some(gb / 2)));
        assert_eq!(Alerts { off: true, ..own }.threshold(&disk(1), 0), None);

        assert_eq!(parse_size("1gb"), Ok(gb));
        assert_eq!(parse_size("1.5 GB"), Ok(gb * 3 / 2));
        assert_eq!(parse_size("500M"), Ok(gb / 2));
        assert_eq!(parse_level("20%"), Ok(Level::Percent(20.0)));
        assert_eq!(parse_level("100gb"), Ok(Level::Bytes(100 * gb)));
        assert!(["", "gb", "5", "0gb", "-1gb", "5kb", "nangb"].iter().all(|t| parse_size(t).is_err()));
        assert!(["0%", "101%", "x%", "nan%", "20"].iter().all(|t| parse_level(t).is_err()));
    }

    #[test]
    fn the_ledger_survives_a_restart() {
        let mut l = Ledger::default();
        l.begin(&who("abc-1", "u/arc"), "1", vec![], false, 0);
        l.apply(vec![folder("u/arc/target", GB)], false, 1);
        let again: Ledger = serde_json::from_slice(&serde_json::to_vec(&l).unwrap()).unwrap();
        assert_eq!(sums(&again, "abc-1"), (0, GB, 0));
        assert!(again.find("abc").is_some() && again.find("").is_none() && again.find("x").is_none());
    }

    #[test]
    fn setup_only_touches_its_own_hooks() {
        // Four spaces, an unusual order and an empty event, all to be kept.
        let before = "{\n    \"z\": 1,\n    \"hooks\": {\n        \"Odd\": [],\n        \"Stop\": [\n            {\n                \"hooks\": [\n                    {\n                        \"command\": \"mine\"\n                    }\n                ]\n            }\n        ]\n    },\n    \"a\": 2\n}\n";
        for agent in [Agent::Claude, Agent::Codex] {
            let edit = |old: &str, install| rewrite(old, |f| edit_shared(f, "/a b/dsk", agent, install)).unwrap();
            let once = edit(before, true);
            let file: Map<String, Value> = serde_json::from_str(&once).unwrap();
            // Ours goes last: Codex remembers approvals by position.
            assert_eq!(file["hooks"]["Stop"][0]["hooks"][0]["command"], "mine");
            assert_eq!(file["hooks"]["Stop"][1]["hooks"][0]["command"], format!("'/a b/dsk' hook {} 2>/dev/null || true", agent.id()));
            assert_eq!(edit(&once, true), once);
            assert_eq!(edit(&once, false), before);
        }
        assert!(rewrite(r#"{"hooks": []}"#, |f| edit_shared(f, "dsk", Agent::Claude, true)).is_err());

        let other = json!({"lint": {"enabled": false}}).to_string();
        let both = rewrite(&other, |f| edit_antigravity(f, "/dsk", true)).unwrap();
        let file: Map<String, Value> = serde_json::from_str(&both).unwrap();
        assert_eq!(file["lint"]["enabled"], false);
        assert_eq!(file["dsk"]["PreToolUse"][0]["matcher"], "run_command");
        assert_eq!(file["dsk"]["PreInvocation"][0]["type"], "command");
        let after: Value = serde_json::from_str(&rewrite(&both, |f| edit_antigravity(f, "/dsk", false)).unwrap()).unwrap();
        assert_eq!(after.to_string(), other);
    }

    #[test]
    fn setup_only_touches_its_own_skill() {
        let dir = std::env::temp_dir().join(format!("dsk-skill-{}", std::process::id()));
        let path = dir.join("skills/dsk/SKILL.md");
        assert!(!edit_skill(&path, false).unwrap() && !dir.exists());
        assert!(edit_skill(&path, true).unwrap() && !edit_skill(&path, true).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let description = text.lines().find_map(|l| l.strip_prefix("description: ")).unwrap();
        // Agents skip a skill with a longer one, or one that is not plain YAML.
        assert!(text.starts_with("---\nname: dsk\n") && description.len() <= 1024 && !description.contains(": ") && !description.contains(" #"));
        // An older version of ours is updated.
        std::fs::write(&path, text.replace("milliseconds", "a while")).unwrap();
        assert!(edit_skill(&path, true).unwrap() && std::fs::read_to_string(&path).unwrap() == text);
        // What the user keeps beside it stays, and so does a skill of their own.
        std::fs::write(path.with_file_name("notes.md"), "mine").unwrap();
        assert!(edit_skill(&path, false).unwrap() && !path.exists() && path.with_file_name("notes.md").exists());
        std::fs::write(&path, "---\nname: dsk\n---\nmine").unwrap();
        assert!(edit_skill(&path, true).is_err() && edit_skill(&path, false).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("mine"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_du_alias_leaves_the_rest_of_zshrc_alone() {
        use crate::setup::with_alias;
        for old in ["", "export A=1\n", "alias du=\"$HOME/bin/rdu\"\n\n# end\n"] {
            let new = with_alias(old, true);
            assert!(new.starts_with(old) && new[old.len()..].starts_with("alias du='dsk --compatibility' #") && new.ends_with('\n'));
            assert_eq!(with_alias(&new, true), new);
            assert_eq!(with_alias(&new, false), old);
        }
        assert!(with_alias("export A=1", true).starts_with("export A=1\nalias du="));
        let own = "alias du='dsk --compatibility'\n";
        assert_eq!(with_alias(own, false), own);
    }

    #[test]
    fn a_list_is_chosen_from_with_the_keyboard() {
        use crate::pick::{Choice, Key, Next};
        let press = |many: bool, keys: &[Key]| {
            let mut choice = Choice { at: 0, on: vec![true; 3], many };
            let last = keys.iter().map(|k| choice.press(*k)).last().unwrap();
            (choice.at, choice.on, last)
        };
        let space = Key::Char(' ');
        assert_eq!(press(true, &[space, Key::Down, Key::Down, space, Key::Enter]), (2, vec![false, true, false], Next::Done));
        assert_eq!(press(true, &[Key::Up, Key::Char('j')]), (0, vec![true; 3], Next::Continue), "it wraps around");
        assert_eq!(press(true, &[Key::Char('a')]).1, [false; 3]);
        assert_eq!(press(true, &[space, Key::Char('a')]).1, [true; 3]);
        assert_eq!(press(true, &[Key::Char('2'), Key::Char('9')]), (1, vec![true, false, true], Next::Continue));
        assert_eq!(press(false, &[Key::Down, space, Key::Enter]), (1, vec![true; 3], Next::Done));
        assert_eq!(press(true, &[Key::Cancel]).2, Next::Cancelled);
    }

    #[test]
    fn versions_are_read_and_compared_by_number() {
        use crate::upgrade::{version, version_in};
        assert_eq!(version_in("https://github.com/x/dsk/releases/tag/v0.10.2\n"), Some("0.10.2"));
        assert_eq!(version_in("https://github.com/x/dsk/releases"), None);
        assert_eq!(version_in("https://github.com/x/dsk/releases/tag/v1.0-beta"), None);
        assert!(version("0.10.0") > version("0.9.9"));
        let in_order = ["0.3.2", "0.4.0-beta.1", "0.4.0-beta.10", "0.4.0", "0.4.1-beta.1"];
        assert!(in_order.is_sorted_by(|a, b| version(a).is_some() && version(a) < version(b)));
        assert!(version(env!("CARGO_PKG_VERSION")).is_some());
    }

    #[test]
    fn documented_commands_exist() {
        use crate::help::*;
        use clap::Parser;
        let skill = include_str!("skill.md");
        let help = [MAIN, LS, TOP, GROW, FILES, SESSION, AGENTS, BLAME, ALERTS, SETUP, UPGRADE, WHY, STATUS].join("\n");
        // Examples stand at the start of a line, before a comment, and other
        // mentions stand in backticks.
        let examples = help.lines().chain(skill.lines()).map(str::trim_start).filter(|l| l.starts_with("dsk ") && !l.starts_with("dsk only"));
        let examples = examples.map(|l| l.split("  ").next().unwrap_or(l).split(['|', '#']).next().unwrap_or(l));
        let mentions = [&help, skill].into_iter().flat_map(|t| t.split('`').skip(1).step_by(2)).filter(|m| m.starts_with("dsk "));
        let all: Vec<&str> = examples.chain(mentions).map(str::trim).collect();
        assert!(all.len() > 40, "{all:?}");
        for line in all {
            let words = line.split_whitespace().map(|w| if w == "COMMAND" || w == "<command>" { "ls" } else { w });
            let parsed = crate::Cli::try_parse_from(crate::attach_depth(words.map(Into::into)));
            let fine = parsed.as_ref().map_or_else(|e| e.kind() == clap::error::ErrorKind::DisplayHelp, |_| true);
            assert!(fine, "{line}: {:?}", parsed.err());
            // Otherwise a misspelt command passes as the name of a folder.
            let second = line.split_whitespace().nth(1).unwrap_or_default();
            let known = second.is_empty() || second.starts_with(['-', '~', '<']) || second == "DIR" || second == "COMMAND" || help_lists(second);
            assert!(known, "{line}");
        }
    }

    fn help_lists(name: &str) -> bool {
        <crate::Cli as clap::CommandFactory>::command().find_subcommand(name).is_some()
    }

    #[test]
    fn hooks_understand_each_agent() {
        let codex = json!({"session_id": "s", "cwd": "/w", "hook_event_name": "PreToolUse", "model": "m", "turn_id": "t",
            "transcript_path": null, "tool_name": "Bash", "tool_use_id": "u", "tool_input": {"command": "make"}});
        let call = parse(Agent::Codex, &codex.to_string()).unwrap();
        assert_eq!(call.event, Event::Begin { action: "u".into(), command: "make".into(), dir: "/w".into(), background: false });

        let agy = |event: &str, more: Value| {
            let mut input = json!({"conversationId": "sub", "rootConversationId": "root", "workspacePaths": ["/w"], "cwd": "/w",
                "artifactDirectoryPath": "/brain/sub", "hookEventName": event, "stepIdx": 5});
            input.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            parse(Agent::Antigravity, &input.to_string()).unwrap()
        };
        let tool = json!({"toolCall": {"id": "", "name": "run_command", "args": {"CommandLine": "make", "Cwd": "/x"}}});
        let call = agy("PreToolUse", tool.clone());
        assert_eq!(call.session, "root");
        assert_eq!(call.event, Event::Begin { action: "sub:5".into(), command: "make".into(), dir: "/x".into(), background: false });
        assert_eq!(agy("PostToolUse", tool).event, Event::End { action: "sub:5".into() });
        assert_eq!(agy("PreInvocation", json!({"invocationNum": 0})).event, Event::Listening);
        assert_eq!(agy("Stop", json!({"fullyIdle": true})).event, Event::Other);
        assert_eq!(agy("Stop", json!({"fullyIdle": false, "rootConversationId": "sub"})).event, Event::Stop { background: true });

        // Silence must never read as a decision about the command.
        assert_eq!(answer(Agent::Antigravity, "PreToolUse", None).as_deref(), Some("{}"));
        assert!(Agent::ALL.into_iter().filter(|a| *a != Agent::Antigravity).all(|a| answer(a, "PreToolUse", None).is_none()));
        assert_eq!(answer(Agent::Pi, "PostToolUse", Some("hi".into())).as_deref(), Some("hi"));
    }

    #[test]
    fn hooks_understand_agents_that_differ_from_claude() {
        let read = |agent, input: Value| parse(agent, &input.to_string()).unwrap();
        // Cursor names the session twice at the start, and once later.
        let cursor = json!({"session_id": "s", "conversation_id": "s", "hook_event_name": "sessionStart", "workspace_roots": ["/w", "/x"]});
        let call = read(Agent::Cursor, cursor);
        assert_eq!((call.session.as_str(), call.cwd, call.event), ("s", std::path::PathBuf::from("/w"), Event::Start));
        let cursor = json!({"conversation_id": "s", "hook_event_name": "preToolUse", "tool_use_id": "u", "cwd": "/w",
            "tool_input": {"command": "make", "working_directory": "/x"}});
        assert_eq!(read(Agent::Cursor, cursor).event, Event::Begin { action: "u".into(), command: "make".into(), dir: "/x".into(), background: false });
        // Without an id, a command's text pairs its end with its start.
        let droid = |event: &str| json!({"session_id": "s", "cwd": "/w", "hook_event_name": event, "tool_input": {"command": "make"}});
        assert_eq!(read(Agent::Droid, droid("PreToolUse")).event, Event::Begin { action: "make".into(), command: "make".into(), dir: "/w".into(), background: false });
        assert_eq!(read(Agent::Droid, droid("PostToolUse")).event, Event::End { action: "make".into() });
        assert_eq!(read(Agent::Droid, droid("Stop")).event, Event::Stop { background: false });
        assert!(parse(Agent::Cursor, r#"{"hook_event_name": "workspaceOpen"}"#).is_err());
        assert_eq!(answer(Agent::Cursor, "postToolUse", Some("hi".into())).as_deref(), Some(r#"{"additional_context":"hi"}"#));
        assert_eq!(answer(Agent::Copilot, "PostToolUse", Some("hi".into())).as_deref(), Some(r#"{"additionalContext":"hi"}"#));
    }

    #[test]
    fn setup_keeps_other_hooks_in_every_shape() {
        let cursor = |old: &str, install| rewrite(old, |f| edit_cursor(f, "/a b/dsk", install)).unwrap();
        let before = "{\n  \"hooks\": {\n    \"stop\": [\n      {\n        \"command\": \"mine\"\n      }\n    ],\n    \"sessionEnd\": []\n  },\n  \"version\": 1\n}";
        let once = cursor(before, true);
        assert!(once.contains("mine") && once.contains("postToolUseFailure"));
        assert_eq!((cursor(&once, true), cursor(&once, false).as_str()), (once.clone(), before));
        assert!(cursor("{}", true).contains("\"version\": 1"));

        let object = |v: Value| v.as_object().unwrap().clone();
        let mine = json!([{"hooks": [{"command": "mine"}]}]);
        let settings = object(json!({"model": "m", "hooks": {"PostToolUse": mine, "hooksDisabled": false}}));
        let mut alone = settings.clone();
        edit_droid(&mut alone, None, "dsk", true).unwrap();
        assert_eq!(alone["hooks"]["PostToolUse"].as_array().map(Vec::len), Some(2));
        // Ours in hooks.json would hide the user's in settings.json.
        assert!(edit_droid(&mut settings.clone(), Some(&mut Map::new()), "dsk", true).is_err());
        // With the user's moved there, ours move too.
        let mut hooks = object(json!({"PostToolUse": mine}));
        edit_droid(&mut alone, Some(&mut hooks), "dsk", true).unwrap();
        assert_eq!((&alone, hooks["PostToolUse"].as_array().map(Vec::len)), (&settings, Some(2)));
        edit_droid(&mut alone, Some(&mut hooks), "dsk", false).unwrap();
        assert_eq!((alone, Value::Object(hooks)), (settings, json!({"PostToolUse": mine})));
    }

    #[test]
    fn a_settings_folder_is_not_an_installed_agent() {
        use crate::setup::is_here;
        let home = std::env::temp_dir().join(format!("dsk-signs-{}", std::process::id()));
        let signs = ["dsk-test-agent", "Dsk Test.app", "dsk.test"];
        assert!(signs.iter().all(|s| !is_here(s, &home)));
        for dir in [".local/bin", "Applications/Dsk Test.app", ".vscode/extensions/dsk.test-1.0.0"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::write(home.join(".local/bin/dsk-test-agent"), "").unwrap();
        assert!(signs.iter().all(|s| is_here(s, &home)));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_repeated_command_counts_again() {
        use crate::ledger::{Ledger, Who};
        let who = Who { session: "s".into(), agent: "droid".into(), cwd: "w".into(), parent: None, project: Some("w".into()), scratch: None };
        let mut ledger = Ledger::default();
        let runs = |l: &Ledger, now| l.get("s").unwrap().running(now);
        ledger.begin(&who, "make", vec![], false, 100);
        ledger.end("s", "make", |_| None, 101);
        assert!(!runs(&ledger, 101));
        ledger.begin(&who, "make", vec![], false, 102);
        assert!(runs(&ledger, 102));
        ledger.end("s", "make", |_| None, 103);
        // An end that overtook its start still ends it.
        ledger.end("s", "other", |_| None, 104);
        ledger.begin(&who, "other", vec![], false, 104);
        assert!(!runs(&ledger, 104));
    }

    #[test]
    fn commands_claim_only_what_they_may_write_to() {
        let dir = super::Dir::new("targets");
        let home = dir.0.join("home");
        for d in ["code/one/.git", "code/two/.git", "Downloads", "Pictures", "plain", ".cargo", ".npm", "Library/Caches/ms-playwright"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(home.join("Downloads"), home.join("link")).unwrap();
        let base = crate::hook::on_volume(&home).unwrap();
        let short = |targets: Vec<Target>| -> Vec<(String, Reach)> {
            targets.into_iter().map(|t| (t.path.strip_prefix(&base).unwrap_or(&t.path).trim_start_matches('/').to_string(), t.reach)).collect()
        };
        let read = |command: &str| crate::hook::reading(command, &home.join("code/one"), &home);
        let writes = |command: &str| short(read(command).writes);
        let mentions = |command: &str| short(read(command).mentions);
        let p = |path: &str, reach| (path.to_string(), reach);
        use Reach::{Cache, Loose, Whole};
        assert_eq!(writes("cd ../two && make"), [p("code/two", Whole)]);
        assert_eq!(writes("cd ../two; tar xf a.tar -C ./out"), [p("code/two", Whole), p("code/two", Loose), p("code/two/out", Whole)]);
        assert_eq!(writes("RUSTFLAGS=x cargo build && echo done"), [p(".cargo", Cache)]);
        assert_eq!(writes("cd ..; npx -y playwright install"), [p(".npm", Cache), p("Library/Caches/ms-playwright", Cache)]);
        assert_eq!(writes("curl https://x.y/z -o $HOME/Downloads/z.iso"), [p("Downloads", Loose), p("Downloads/z.iso", Whole)]);
        assert_eq!(writes("git clone x ~/plain/new/deep; ls $X/y"), [p("plain/new", Whole)]);
        // Looking at a folder does not make what is in it yours.
        for command in ["grep cargo Cargo.toml | wc", "ls -la ~/plain ~/Pictures", if cfg!(target_os = "macos") { "du -sh /System/Volumes/Data / /private ~" } else { "du -sh /usr / /var ~" }, "cd ~", "cd ~/link", if cfg!(target_os = "macos") { "cd /private/tmp" } else { "cd /tmp" }, "cat <<'E' > x\n~/plain/quoted/text\nE"] {
            assert_eq!(writes(command), [], "{command}");
        }
        assert_eq!(mentions(if cfg!(target_os = "macos") { "ls ~/plain ~/Pictures ~/pictures ~/link ~/code" } else { "ls ~/plain ~/Pictures ~/link ~/code" }), [p("plain", Whole), p("Pictures", Loose), p("Downloads", Loose), p("code", Loose)]);
        let project = |d: &str| crate::hook::project(&home.join(d), &home).map(|p| p.strip_prefix(&base).unwrap().trim_start_matches('/').to_string());
        assert_eq!(project("code/one"), Some("code/one".into()));
        for d in ["", "code", "Downloads", "link", "Pictures", ".cargo", "/", "/System/Volumes/Data", "/private", "/private/var/vm", "/Library", "/Users"] {
            assert_eq!(project(d), None, "{d}");
        }
    }

    #[test]
    fn a_place_others_use_is_unsure_while_others_run() {
        let loose = || vec![Target { path: "private/tmp".into(), reach: Reach::Loose }];
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", loose(), false, 0);
        l.apply(vec![files("private/tmp", GB)], false, 1);
        assert_eq!(sums(&l, "a"), (0, GB, 0));
        l.begin(&who("b", "u/dsk"), "1", vec![], false, 2);
        l.apply(vec![files("private/tmp", GB)], false, 3);
        assert_eq!((sums(&l, "a"), sums(&l, "b")), ((0, GB, GB), (0, 0, GB)));
        // Having just ended counts as much as still running.
        l.end("a", "1", |_| None, 4);
        l.begin(&who("b", "u/dsk"), "2", loose(), false, 4);
        l.apply(vec![files("private/tmp", GB)], false, 5);
        assert_eq!((sums(&l, "a"), sums(&l, "b")), ((0, GB, 2 * GB), (0, 0, 2 * GB)));
        // Apps write to their folders whatever a command names.
        let mut l = Ledger::default();
        let library = vec![Target { path: "Users/x/Library/Caches/com.spotify.client".into(), reach: Reach::Whole }];
        l.begin(&who("a", "u/arc"), "1", library, false, 0);
        l.apply(vec![files("Users/x/Library/Caches/com.spotify.client/Data", GB)], false, 1);
        assert_eq!(sums(&l, "a"), (0, 0, 0));
    }

    #[test]
    fn between_commands_its_project_is_only_perhaps_its_doing() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        l.end("a", "1", |_| None, 1);
        l.apply(vec![files("u/arc", GB)], false, 60);
        assert_eq!(sums(&l, "a"), (0, 0, GB));
        l.begin(&who("a", "u/arc"), "2", vec![], true, 61);
        l.end("a", "2", |_| None, 62);
        l.apply(vec![files("u/arc", GB)], false, 120);
        assert_eq!(sums(&l, "a"), (0, GB, GB));
    }

    #[test]
    fn a_parent_that_keeps_working_is_not_just_waiting() {
        let child = || Who { parent: Some("outer".into()), ..who("inner", "u/arc") };
        let mut l = Ledger::default();
        // Started the child in the background, then went on in the same place.
        l.begin(&who("outer", "u/arc"), "1", vec![], true, 0);
        l.end("outer", "1", |_| None, 1);
        l.begin(&child(), "1", vec![], false, 2);
        l.begin(&who("outer", "u/arc"), "2", vec![], false, 3);
        l.apply(vec![files("u/arc", GB)], false, 4);
        assert_eq!((sums(&l, "outer"), sums(&l, "inner")), ((0, 0, GB), (0, 0, GB)));
        // A child working in its parent's scratch folder owns its output.
        let mut l = Ledger::default();
        l.begin(&who("outer", "u/arc"), "1", vec![], false, 0);
        l.begin(&Who { project: Some("private/tmp/outer/work".into()), ..child() }, "1", vec![], false, 1);
        l.apply(vec![files("private/tmp/outer/work/out", GB)], false, 2);
        assert_eq!((sums(&l, "outer"), sums(&l, "inner")), ((0, 0, 0), (0, GB, 0)));
        // Two sessions with the same scratch folder.
        let mut l = Ledger::default();
        for id in ["x", "y"] {
            l.begin(&Who { scratch: Some("private/tmp/both".into()), ..who(id, "u/arc") }, "1", vec![], false, 0);
        }
        assert!(matches!(l.judge("private/tmp/both/f", 1), Verdict::Shared(ids) if ids.len() == 2));
    }

    #[test]
    fn renaming_adds_nothing_and_takes_the_space_along() {
        let half = |_| Some(500_000_000);
        let to = |from: &Change, path: &str, moved| Change { path: path.into(), bytes: -from.bytes, moved, ..from.clone() };
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        // Someone's older folder.
        let gone = folder("u/arc/dataset", -5 * GB);
        l.apply(vec![gone.clone(), to(&gone, "u/arc/data", false)], false, 1);
        assert_eq!((sums(&l, "a"), l.end("a", "1", half, 1)), ((0, 0, 0), None));
        // Its own, seen in either order.
        l.apply(vec![folder("u/arc/new", 3 * GB)], false, 2);
        assert!(l.end("a", "1", half, 2).is_some());
        let gone = folder("u/arc/new", -3 * GB);
        l.apply(vec![gone.clone(), to(&gone, "v/kept", false)], false, 3);
        assert_eq!((sums(&l, "a"), l.get("a").unwrap().added as i64), ((0, 3 * GB, 0), 3 * GB));
        let gone = Change { path: "v/kept".into(), ..gone };
        l.apply(vec![to(&gone, "w/again", true), gone], false, 4);
        assert_eq!((sums(&l, "a"), l.get("a").unwrap().added as i64), ((0, 3 * GB, 0), 3 * GB));
        assert_eq!(l.get("a").unwrap().likely_places(1), [("w/again".to_string(), 3 * GB as u64)]);
        assert_eq!(l.end("a", "1", half, 5), None);
        // A real deletion afterwards still counts.
        l.apply(vec![Change { path: "w/again".into(), ..folder("other", -3 * GB) }], false, 6);
        assert_eq!(sums(&l, "a"), (0, 0, 0));
    }

    #[test]
    fn the_index_tells_a_move_from_new_files() {
        let d = super::Dir::new("moves");
        d.file("one/data/f", 2);
        d.file("two/x", 1);
        let mut i = d.scan();
        std::fs::rename(d.0.join("one/data"), d.0.join("two/data")).unwrap();
        d.refresh(&mut i, "two");
        d.refresh(&mut i, "one");
        let seen: Vec<(String, bool, bool)> = i.history.uncredited.iter().map(|c| (c.path.clone(), c.bytes > 0, c.moved)).collect();
        assert_eq!(seen, [("two/data".into(), true, true), ("one/data".into(), false, false)]);
        assert_eq!(i.history.uncredited[0].ino, i.history.uncredited[1].ino);
    }

    #[test]
    fn a_check_lowers_claims_to_what_is_there() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], false, 0);
        l.apply(vec![folder("u/arc/big", 3 * GB), folder("u/arc/gone", GB), folder("v/x", GB)], false, 1);
        l.check(|path, _| if path == "u/arc/big" { GB as u64 } else { 0 });
        assert_eq!(sums(&l, "a"), (0, GB, 0));
    }

    #[test]
    fn a_busy_disk_does_not_hold_up_commands() {
        let mut l = Ledger::default();
        for id in 0..20 {
            l.begin(&who(&format!("s{id}"), &format!("u/{id}")), "1", vec![], false, 0);
        }
        let all = |sign: i64| (0..10_000).map(|i| files(&format!("v/{i}"), sign * 1_000_000)).collect::<Vec<_>>();
        l.apply(all(1), false, 1);
        let started = std::time::Instant::now();
        l.apply(all(-1), false, 2);
        assert!(started.elapsed().as_millis() < 1000, "{:?}", started.elapsed());
        assert!((0..20).all(|id| sums(&l, &format!("s{id}")).2 == 0));
    }

    #[test]
    fn setup_leaves_what_it_does_not_understand() {
        let edit = |old: &str, install| rewrite(old, |f| edit_shared(f, "/new/dsk", Agent::Claude, install));
        // Another tool whose hooks look alike.
        let theirs = r#"{"hooks": {"Stop": [{"hooks": [{"command": "/opt/mytool hook claude 2>/dev/null || true"}, {"command": "'/x/notdsk' hook claude 2>/dev/null || true"}]}]}}"#;
        let same = |a: &str, b: &str| assert_eq!(serde_json::from_str::<Value>(a).unwrap(), serde_json::from_str::<Value>(b).unwrap());
        same(&edit(&edit(theirs, true).unwrap(), false).unwrap(), theirs);
        // What the user added after ours stays after ours.
        let ours = edit("{}", true).unwrap();
        let later = rewrite(&ours, |f| {
            f["hooks"]["Stop"].as_array_mut().unwrap().push(json!({"hooks": [{"command": "later"}]}));
            Ok(())
        })
        .unwrap();
        assert_eq!(edit(&later, true).unwrap(), later);
        // Another dsk took its place: replaced, not doubled.
        let moved = rewrite(&later, |f| edit_shared(f, "/other/dsk", Agent::Claude, true)).unwrap();
        assert_eq!((moved.matches("/other/dsk").count(), moved.contains("/new/dsk")), (5, false));
        for lossy in [r#"{"a": 1, "a": 2}"#, r#"{"id": 123456789012345678901234567890}"#, r#"{"x": 0.1234567890123456789}"#] {
            assert!(edit(lossy, true).is_err(), "{lossy}");
        }
        for fine in [r#"{"a": "x: 1, \"b\": 2", "n": [-1, 2.5, 18446744073709551615]}"#, "{}", ""] {
            assert!(edit(fine, true).is_ok(), "{fine}");
        }
        assert!(rewrite(r#"{"dsk": {"Stop": [{"command": "mine"}]}}"#, |f| edit_antigravity(f, "/dsk", true)).is_err());
    }

    #[test]
    fn names_cannot_pose_as_anything_else() {
        assert_eq!(crate::render::nice("/tmp/a\u{1b}[31m\nb`rm`"), "/tmp/a?[31m?b?rm?");
    }
}

/// Attribution after the fact, from transcripts and file dates.
mod blame {
    use crate::blame::{Arrival, replay};
    use crate::hook::Agent;
    use crate::ledger::{Ledger, Verdict, Who};
    use crate::sys;
    use crate::transcripts::{self, Ran, seconds};
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::Path;
    use std::process::Command;

    const T: i64 = 1_797_826_230;

    fn iso(at: i64) -> String {
        let out = Command::new("date").args(if cfg!(target_os = "macos") { ["-u".into(), "-r".into(), at.to_string()] } else { ["-u".into(), "-d".into(), format!("@{at}")] }).args(["+%Y-%m-%dT%H:%M:%S.123Z"]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    #[test]
    fn times_are_read_like_date_prints_them() {
        for at in [0, 951_782_399, 951_782_400, 1_709_164_800, 1_735_689_599, T, 4_107_542_400] {
            assert_eq!(seconds(&iso(at)), Some(at));
        }
        assert_eq!(seconds("2026-12-21T04:10:30Z"), Some(T));
        assert_eq!(seconds("2026-12-21T04:10:30+01:00"), None);
        assert_eq!(seconds("yesterday"), None);
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dsk-blame-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn read_all(home: &Path, since: i64, until: i64) -> Vec<Ran> {
        transcripts::commands(&transcripts::all(home), since, until, home)
    }

    fn write(path: &Path, lines: &[String]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn every_agents_transcripts_are_understood() {
        let home = temp("formats");
        let (a, b) = (iso(T), iso(T + 9));
        let repo = home.join("work/repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let claude = [
            format!(r#"{{"message":{{"content":[{{"type":"tool_use","id":"c1","name":"Bash","input":{{"command":"make","run_in_background":true}}}}]}},"cwd":"/w","sessionId":"claude-1","timestamp":"{a}"}}"#),
            format!(r#"{{"message":{{"content":[{{"type":"tool_result","tool_use_id":"c1","content":"\"timestamp\":\"x\""}}]}},"cwd":"/w","sessionId":"claude-1","timestamp":"{b}"}}"#),
        ];
        write(&home.join(".claude/projects/-w/claude-1.jsonl"), &claude);
        // A resumed session starts with a copy.
        write(&home.join(".claude/projects/-w/claude-2.jsonl"), &claude);
        let root = "01a19bd9-6265-7472-a89e-74dba9a76a68";
        write(&home.join(".codex/sessions/2026/12/21/rollout-2026-12-21T04-10-30-01a294d2-1083-7b33-b656-45fa391b6d6f.jsonl"), &[
            format!(r#"{{"timestamp":"{a}","type":"session_meta","payload":{{"session_id":"{root}","id":"01a294d2-1083-7b33-b656-45fa391b6d6f","cwd":"/w"}}}}"#),
            format!(r#"{{"timestamp":"{a}","type":"response_item","payload":{{"type":"custom_tool_call","call_id":"x1","name":"exec","input":"tools.exec_command({{cmd:\"cargo build\",workdir:\"/w/sub\"}})"}}}}"#),
            format!(r#"{{"timestamp":"{b}","type":"response_item","payload":{{"type":"custom_tool_call_output","call_id":"x1","output":[{{"text":"Script running with cell ID 5"}}]}}}}"#),
        ]);
        write(&home.join(".pi/agent/sessions/-w/2026-12-21T04-10-30-532Z_other.jsonl"), &[
            format!(r#"{{"type":"session","version":3,"id":"pi-1","timestamp":"{a}","cwd":"/w"}}"#),
            format!(r#"{{"type":"message","timestamp":"{a}","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"p1","name":"bash","arguments":{{"command":"make"}}}}]}}}}"#),
            format!(r#"{{"type":"message","timestamp":"{b}","message":{{"role":"toolResult","toolCallId":"p1","content":[]}}}}"#),
        ]);
        let file = repo.join("src/main.rs");
        write(&home.join(".gemini/antigravity/brain/agy-1/.system_generated/logs/transcript_full.jsonl"), &[
            format!(r#"{{"type":"PLANNER_RESPONSE","created_at":"{a}","tool_calls":[{{"name":"read_file","args":{{"Path":"{}"}}}},{{"name":"run_command","args":{{"CommandLine":"make"}}}}]}}"#, file.display()),
            format!(r#"{{"type":"GENERIC","created_at":"{a}","content":"Tool is running as a background task"}}"#),
            format!(r#"{{"type":"PLANNER_RESPONSE","created_at":"{b}","tool_calls":[]}}"#),
        ]);
        let mut all = read_all(&home, T, T + 10);
        all.sort_by_key(|r| r.agent.id());
        let short: Vec<(&str, &str, String, &str, bool)> =
            all.iter().map(|r| (r.agent.id(), r.session.as_str(), r.cwd.display().to_string(), r.command.lines().find(|l| l.contains(' ') || *l == "make").unwrap_or(""), r.background)).collect();
        assert!(all.iter().all(|r| (r.start, r.end) == (T, T + 9)), "{all:?}");
        assert_eq!(short[0], ("antigravity", "agy-1", repo.display().to_string(), "make", true));
        assert_eq!((short[1].0, short[1].2.as_str(), short[1].3, short[1].4), ("claude", "/w", "make", true));
        assert_eq!((short[2].1, short[2].2.as_str(), short[2].4), (root, "/w/sub", true));
        assert!(all[2].command.lines().any(|l| l == "cargo build"));
        assert_eq!(short[3], ("pi", "pi-1", "/w".into(), "make", false));
        assert_eq!(all.len(), 4, "the copied transcript counts once");
        assert_eq!(read_all(&home, T + 86_400, T + 90_000), []);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn long_transcripts_are_read_from_the_right_place() {
        // Commands cannot be newer than the transcript.
        let start = T - 10 * 86_400;
        let home = temp("long");
        let path = home.join(".claude/projects/-w/long.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut out = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        let padding = "x".repeat(30_000);
        for i in 0..600 {
            let at = iso_fast(start + i * 600);
            writeln!(out, r#"{{"message":{{"content":[{{"type":"tool_use","id":"c{i}","input":{{"command":"echo {padding}"}}}}]}},"cwd":"/w","sessionId":"long","timestamp":"{at}"}}"#).unwrap();
            writeln!(out, r#"{{"message":{{"content":[{{"type":"tool_result","tool_use_id":"c{i}"}}]}},"cwd":"/w","sessionId":"long","timestamp":"{at}"}}"#).unwrap();
            writeln!(out, r#"{{"type":"mode","sessionId":"long"}}"#).unwrap();
        }
        out.into_inner().unwrap();
        let (since, until) = (start + 300 * 600, start + 303 * 600);
        let starts: Vec<i64> = read_all(&home, since, until).iter().map(|r| r.start).filter(|s| *s >= since).collect();
        assert_eq!(starts, (300..=303).map(|i| start + i * 600).collect::<Vec<_>>());
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Like `iso`, for days in December, without starting a program.
    fn iso_fast(at: i64) -> String {
        let s = at - (T - T % 86_400) + 10 * 86_400;
        format!("2026-12-{:02}T{:02}:{:02}:{:02}Z", 11 + s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60)
    }

    #[test]
    fn unpacked_and_copied_files_keep_the_time_they_arrived() {
        let dir = temp("arrivals");
        let before = sys::now();
        std::fs::write(dir.join("old"), vec![1u8; 8192]).unwrap();
        let ok = |c: &mut Command| assert!(c.current_dir(&dir).status().unwrap().success());
        ok(Command::new("touch").args(["-t", "202001010000", "old"]));
        ok(Command::new("tar").args(["cf", "t.tar", "old"]));
        std::fs::create_dir(dir.join("out")).unwrap();
        ok(Command::new("tar").args(["xf", "t.tar", "-C", "out"]));
        let mut seen = Vec::new();
        sys::arrivals(dir.join("out").to_str().unwrap().as_bytes(), &mut sys::buffer(), |at, bytes| seen.push((at, bytes))).unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].0 >= before - 1 && seen[0].1 == 8192, "{seen:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn ran(session: &str, call: &str, start: i64, end: i64, background: bool) -> Ran {
        Ran { session: session.into(), agent: Agent::Claude, call: call.into(), cwd: "/w".into(), command: String::new(), start, end, background }
    }

    /// Everyone works in `w`. Returns likely and maybe bytes by session, and
    /// what nobody explains.
    fn judge(all: &[Ran], at: i64, folder: &str) -> (BTreeMap<String, (u64, u64)>, u64) {
        let mut sorted: Vec<&Ran> = all.iter().collect();
        sorted.sort_by_key(|r| r.start);
        let mut who = |r: &Ran| Who { session: r.session.clone(), agent: "claude".into(), cwd: "w".into(), parent: None, project: Some("w".into()), scratch: None };
        let found = replay(&sorted, &[Arrival { at, folder: folder.into(), bytes: 7 }], &mut who, Path::new("/none"));
        let sum = |m: &BTreeMap<String, u64>| m.values().sum::<u64>();
        (found.sessions.iter().map(|(id, t)| (id.clone(), (sum(&t.likely), sum(&t.maybe)))).collect(), sum(&found.unknown))
    }

    #[test]
    fn blame_goes_to_whoever_was_working_there() {
        let sure = |id: &str| (BTreeMap::from([(id.to_string(), (7, 0))]), 0);
        let maybe = |ids: &[&str]| (ids.iter().map(|id| (id.to_string(), (0, 7))).collect::<BTreeMap<_, _>>(), 0);
        let nobody = (BTreeMap::new(), 7);
        let build = ran("a", "1", 100, 200, false);
        assert_eq!(judge(&[build.clone()], 150, "w/target"), sure("a"));
        assert_eq!(judge(&[build.clone()], 150, "elsewhere"), nobody);
        assert_eq!(judge(&[build.clone()], 50, "w/target"), nobody, "before it started");
        assert_eq!(judge(&[build.clone()], 1000, "w/target"), maybe(&["a"]), "its turn was over");
        assert_eq!(judge(&[build.clone()], 200 + 3 * 3600, "w/target"), nobody, "long over");
        let server = ran("a", "1", 100, 101, true);
        assert_eq!(judge(&[server.clone()], 1000, "w/target"), sure("a"), "left running");
        // Someone else has a quick look while the server writes.
        let look = ran("b", "2", 999, 1001, false);
        assert_eq!(judge(&[server, look.clone()], 1000, "w/target"), maybe(&["a", "b"]));
        let busy: Vec<Ran> = (0..9).map(|i| ran("a", &format!("a{i}"), 900 + i * 10, 901 + i * 10, false)).collect();
        assert_eq!(judge(&[busy.clone(), vec![look]].concat(), 1000, "w/target"), maybe(&["a", "b"]), "not the visitor alone");
        let mut who = |r: &Ran| Who { session: r.session.clone(), agent: "claude".into(), cwd: "w".into(), parent: None, project: Some("w".into()), scratch: None };
        let mut shared = |all: &[&Ran]| {
            let found = replay(all, &[Arrival { at: 1000, folder: "w/target".into(), bytes: 7 }], &mut who, Path::new("/none"));
            found.sessions.values().map(|t| t.shared).collect::<Vec<_>>()
        };
        assert_eq!(shared(&[&ran("a", "1", 100, 101, true), &ran("b", "2", 999, 1001, false)]), [7, 7]);
        assert_eq!(shared(&[&build]), [0], "in doubt, but nobody else's");
        let later = ran("b", "2", 5000, 5100, false);
        assert_eq!(judge(&[busy, vec![later]].concat(), 5050, "w/target"), sure("b"), "the other one is long done");
    }

    #[test]
    fn a_quick_look_does_not_take_the_blame_for_background_work() {
        let who = |id: &str| Who { session: id.into(), agent: "claude".into(), cwd: "w".into(), parent: None, project: Some("w".into()), scratch: None };
        let mut l = Ledger::default();
        l.begin(&who("server"), "1", vec![], true, 0);
        l.end("server", "1", |_| None, 1);
        l.idle("server", true, 2);
        l.begin(&who("visitor"), "2", vec![], false, 60);
        assert!(matches!(l.judge("w/data", 60), Verdict::Shared(ids) if ids.len() == 2));
        l.idle("server", false, 61);
        assert!(matches!(l.judge("w/data", 61), Verdict::Likely(id) if id == "visitor"));
    }

    #[test]
    fn a_long_build_keeps_its_claim() {
        let who = Who { session: "a".into(), agent: "claude".into(), cwd: "w".into(), parent: None, project: Some("w".into()), scratch: None };
        let mut l = Ledger::default();
        l.begin(&who, "1", vec![], false, 0);
        assert!(matches!(l.judge("w/target", 3600), Verdict::Likely(_)));
    }
}

/// Where files can share blocks, such as btrfs. Elsewhere this tests nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_that_shares_blocks_frees_nothing() {
    let d = Dir::new("reflink");
    d.file("a/x", 4);
    fs::create_dir_all(d.0.join("b")).unwrap();
    let copied = Command::new("cp").arg("--reflink=always").arg(d.0.join("a/x")).arg(d.0.join("b/x")).output().unwrap();
    if !copied.status.success() {
        return;
    }
    fs::File::open(d.0.join("b/x")).unwrap().sync_all().unwrap();
    let mut index = d.scan();
    assert_eq!(sizes(&mut index, "b"), (4, 4, 0));
    assert_eq!(sizes(&mut index, ""), (8, 4, 0));
    // Changed in part, it shares only the rest.
    let mut copy = fs::OpenOptions::new().write(true).open(d.0.join("b/x")).unwrap();
    copy.write_all(&vec![1; MB as usize]).unwrap();
    copy.sync_all().unwrap();
    let mut index = d.scan();
    assert_eq!((sizes(&mut index, "b").2, index.accounts().overlap / MB), (1, 6));
}

#[test]
fn a_checkpoint_is_saved_with_the_index() {
    let d = Dir::new("checkpoint");
    d.file("a/x", 1);
    let mut index = d.scan();
    let path = d.0.join("index");
    let checkpoint = crate::index::Checkpoint { at: 5, volumes: vec![(256, 7), (9, 8)], waiting: vec![b"a/b"[..].into(), b"c"[..].into()] };
    for wanted in [None, Some(checkpoint)] {
        index.checkpoint = wanted.clone();
        store::save(&mut index, [1; 16], &path).unwrap();
        assert_eq!(store::load(&path).unwrap().unwrap().0.checkpoint, wanted);
    }
}

/// Folders use space on ext4 and most others.
#[cfg(target_os = "linux")]
#[test]
fn folders_count_like_du_counts_them() {
    let d = Dir::new("folders");
    (0..300).for_each(|i| fs::create_dir_all(d.0.join(format!("a/{i}/b"))).unwrap());
    let out = Command::new("du").args(["-s", "-B1"]).arg(&d.0).output().unwrap();
    let real: u64 = String::from_utf8(out.stdout).unwrap().split('\t').next().unwrap().parse().unwrap();
    let mut index = d.scan();
    assert_eq!(index.accounts().du[0], real);
}
