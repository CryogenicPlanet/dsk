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
    fn clone(&self, from: &str, to: &str) {
        fs::create_dir_all(self.0.join(to).parent().unwrap()).unwrap();
        let ok = Command::new("/bin/cp").arg("-c").arg(self.0.join(from)).arg(self.0.join(to)).status().unwrap().success();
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
        let known = scan::Known { files: &nothing, refresh: true };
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
    let out = Command::new("/usr/bin/du").arg("-sm").arg(path).output().unwrap();
    String::from_utf8(out.stdout).unwrap().split('\t').next().unwrap().trim().parse().unwrap()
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
    i.history.record(b"a", 42, 1000);
    i.history.sample_free(99, 1000);
    let file = d.0.join("index.lz4");
    let before = everything(&mut i);
    store::save(&mut i, [9; 16], &file).unwrap();
    let (mut back, journal) = store::load(&file).unwrap().unwrap();
    assert_eq!((journal, back.event_id), ([9; 16], 7));
    assert_eq!(everything(&mut back), before);
    assert_eq!(back.history.changes, i.history.changes);
    assert_eq!(back.history.free, vec![(1000, 99)]);

    let bytes = fs::read(&file).unwrap();
    fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
    assert!(store::load(&file).is_err(), "a truncated index must be rejected");
    assert!(store::load(Path::new("/nonexistent/index")).unwrap().is_none());
}

#[test]
fn old_history_gets_coarser_but_keeps_its_total() {
    let mut h = History::default();
    let now = 100 * 86_400;
    for minute in 0..600 {
        h.record(b"a", 1, now - 5 * 86_400 + minute * 60);
    }
    let before = h.changes.len();
    h.prune(now);
    assert!(h.changes.len() < before);
    assert_eq!(h.changes.values().sum::<i64>(), 600);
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

/// macOS reports no change in a file's folder when its twin elsewhere is
/// deleted, so only the folder that did change is refreshed here.
#[test]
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
