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
    i.history.record(b"a", 42, false, 1000);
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
        h.record(b"a", 1, false, now - 5 * 86_400 + minute * 60);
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

mod sessions {
    use crate::alerts::{Alerts, Level, parse_level, parse_size};
    use crate::hook::{Agent, Event, answer, parse};
    use crate::setup::{edit_antigravity, edit_shared, rewrite};
    use crate::sys::Space;
    use crate::ledger::{Change, Ledger, Target, Who};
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
        Change { path: path.into(), bytes, tree: false }
    }
    fn folder(path: &str, bytes: i64) -> Change {
        Change { path: path.into(), bytes, tree: true }
    }
    /// certain, likely, unsure
    fn sums(l: &Ledger, id: &str) -> (i64, i64, i64) {
        let s = l.get(id).unwrap();
        (s.certain() as i64, (s.holds() - s.certain()) as i64, s.unsure() as i64)
    }

    #[test]
    fn space_goes_to_the_session_whose_place_it_is() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], 0);
        l.begin(&who("b", "u/dsk"), "1", vec![], 0);
        let changes = vec![folder("u/dsk/target", 3 * GB), files("private/tmp/a/x", GB), files("u/arc", GB), files("u/arcade", GB)];
        l.apply(changes, false, 1);
        assert_eq!(sums(&l, "a"), (GB, GB, GB));
        assert_eq!(sums(&l, "b"), (0, 3 * GB, GB));
    }

    #[test]
    fn a_shared_project_is_unsure_unless_one_is_running() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/dsk"), "1", vec![], 0);
        l.seen(&who("b", "u/dsk"), 0);
        l.apply(vec![files("u/dsk", GB)], false, 1);
        assert_eq!((sums(&l, "a"), sums(&l, "b")), ((0, GB, 0), (0, 0, 0)));
        l.begin(&who("b", "u/dsk"), "1", vec![], 2);
        l.apply(vec![files("u/dsk", GB)], false, 3);
        assert_eq!((sums(&l, "a"), sums(&l, "b")), ((0, GB, GB), (0, 0, GB)));
    }

    #[test]
    fn naming_another_sessions_project_does_not_claim_it() {
        let mut l = Ledger::default();
        l.seen(&who("a", "u/arc"), 0);
        let named = vec![Target { path: "u/arc".into(), exact: false }, Target { path: "u".into(), exact: true }];
        l.begin(&who("b", "u/dsk"), "1", named, 0);
        l.apply(vec![files("u/arc/target", GB), files("u", GB), files("u/other", GB)], false, 1);
        assert_eq!(sums(&l, "a"), (0, 0, GB));
        assert_eq!(sums(&l, "b"), (0, GB, 2 * GB));
    }

    #[test]
    fn an_agent_started_by_another_gets_the_credit() {
        let mut l = Ledger::default();
        l.begin(&who("outer", "u/arc"), "1", vec![Target { path: "v/work".into(), exact: false }], 0);
        for project in ["v/work", "u/arc"] {
            let id = format!("inner {project}");
            l.begin(&Who { parent: Some("outer".into()), ..who(&id, project) }, "1", vec![], 1);
            l.apply(vec![files(project, GB)], false, 2);
            assert_eq!((sums(&l, &id), sums(&l, "outer")), ((0, GB, 0), (0, 0, 0)));
            l.idle(&id, false, 3);
        }
        // Once it is done, the outer one is on its own again.
        l.apply(vec![files("u/arc", GB)], false, 4);
        assert_eq!(sums(&l, "outer"), (0, GB, 0));
    }

    #[test]
    fn changes_nobody_ran_a_command_for_are_nobodys() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], 0);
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
        l.begin(&who("a", "u/arc"), "2", vec![], 100);
        l.apply(vec![files("Users/x/Library/Caches/Chrome", GB), files("Users/x/Library/pnpm/store", GB)], false, 101);
        assert_eq!(sums(&l, "a").2, 2 * GB);
    }

    #[test]
    fn deleting_takes_it_off_whoever_added_it() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], 0);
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
        l.begin(&who("a", "u/arc"), "1", vec![], 0);
        l.apply(vec![folder("v/new", 3 * GB), folder("v/new/x", -GB)], false, 1);
        assert_eq!(sums(&l, "a").2, 2 * GB);
        assert_eq!(l.claimed_inside("u"), ["u/arc"]);
        assert!(l.claimed_inside("u/arc").is_empty());
    }

    #[test]
    fn replayed_changes_only_take_away() {
        let mut l = Ledger::default();
        l.begin(&who("a", "u/arc"), "1", vec![], 0);
        l.apply(vec![files("u/arc", 2 * GB)], false, 1);
        l.apply(vec![files("u/arc", GB), files("u/arc", -GB)], true, 2);
        assert_eq!(sums(&l, "a").1, GB);
    }

    #[test]
    fn notes_come_only_after_real_growth_and_once() {
        let mut l = Ledger::default();
        let half = |_| Some(500_000_000);
        let mut step = |id: &str, bytes: i64, quiet: bool, at: i64| {
            l.begin(&who("a", "u/arc"), id, vec![], at);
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
        l.begin(&who("abc-1", "u/arc"), "1", vec![], 0);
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
        let both = rewrite(&other, |f| Ok(edit_antigravity(f, "/dsk", true))).unwrap();
        let file: Map<String, Value> = serde_json::from_str(&both).unwrap();
        assert_eq!(file["lint"]["enabled"], false);
        assert_eq!(file["dsk"]["PreToolUse"][0]["matcher"], "run_command");
        assert_eq!(file["dsk"]["PreInvocation"][0]["type"], "command");
        let after: Value = serde_json::from_str(&rewrite(&both, |f| Ok(edit_antigravity(f, "/dsk", false))).unwrap()).unwrap();
        assert_eq!(after.to_string(), other);
    }

    #[test]
    fn hooks_understand_each_agent() {
        let codex = json!({"session_id": "s", "cwd": "/w", "hook_event_name": "PreToolUse", "model": "m", "turn_id": "t",
            "transcript_path": null, "tool_name": "Bash", "tool_use_id": "u", "tool_input": {"command": "make"}});
        let call = parse(Agent::Codex, &codex.to_string()).unwrap();
        assert_eq!(call.event, Event::Begin { action: "u".into(), command: "make".into(), dir: "/w".into() });

        let agy = |event: &str, more: Value| {
            let mut input = json!({"conversationId": "sub", "rootConversationId": "root", "workspacePaths": ["/w"], "cwd": "/w",
                "artifactDirectoryPath": "/brain/sub", "hookEventName": event, "stepIdx": 5});
            input.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            parse(Agent::Antigravity, &input.to_string()).unwrap()
        };
        let tool = json!({"toolCall": {"id": "", "name": "run_command", "args": {"CommandLine": "make", "Cwd": "/x"}}});
        let call = agy("PreToolUse", tool.clone());
        assert_eq!(call.session, "root");
        assert_eq!(call.event, Event::Begin { action: "sub:5".into(), command: "make".into(), dir: "/x".into() });
        assert_eq!(agy("PostToolUse", tool).event, Event::End { action: "sub:5".into() });
        assert_eq!(agy("PreInvocation", json!({"invocationNum": 0})).event, Event::Listening);
        assert_eq!(agy("Stop", json!({"fullyIdle": true})).event, Event::Other);
        assert_eq!(agy("Stop", json!({"fullyIdle": false, "rootConversationId": "sub"})).event, Event::Stop { background: true });

        // Silence must never read as a decision about the command.
        assert_eq!(answer(Agent::Antigravity, "PreToolUse", None).as_deref(), Some("{}"));
        assert!([Agent::Claude, Agent::Codex, Agent::Pi].into_iter().all(|a| answer(a, "PreToolUse", None).is_none()));
        assert_eq!(answer(Agent::Pi, "PostToolUse", Some("hi".into())).as_deref(), Some("hi"));
    }

    #[test]
    fn commands_name_the_folders_they_write_to() {
        let dir = super::Dir::new("targets");
        let home = dir.0.join("home");
        for d in ["home/code/one/.git", "home/code/two/.git", "home/Downloads", "home/plain", "home/.cargo", "home/.npm", "home/Library/Caches/ms-playwright"] {
            std::fs::create_dir_all(dir.0.join(d)).unwrap();
        }
        let base = crate::hook::on_volume(&home).unwrap();
        let named = |command: &str| -> Vec<(String, bool)> {
            crate::hook::targets(command, &home.join("code/one"), &home)
                .into_iter()
                .map(|t| (t.path.strip_prefix(&base).unwrap().trim_start_matches('/').to_string(), t.exact))
                .collect()
        };
        let p = |path: &str, exact| (path.to_string(), exact);
        assert_eq!(named("cd ../two && make"), [p("code/two", false)]);
        assert_eq!(named("RUSTFLAGS=x cargo build && echo done"), [p(".cargo", false)]);
        assert_eq!(named("cd x; npx -y playwright install"), [p(".npm", false), p("Library/Caches/ms-playwright", false)]);
        assert_eq!(named("grep cargo Cargo.toml | wc"), []);
        assert_eq!(named("du -sh ~/code/"), [p("code", true)]);
        assert_eq!(named("curl https://x.y/z -o $HOME/Downloads/z.iso"), [p("Downloads", true), p("Downloads/z.iso", false)]);
        assert_eq!(named("git clone git@h:a/b ~/plain/new/deep; ls $X/y"), [p("code/one", true), p("code/one/git@h:a", false), p("plain", true), p("plain/new", false)]);
    }
}
