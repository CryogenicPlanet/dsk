//! Human output.

use crate::client;
use crate::daemon::VOLUME;
use crate::error::{Context, Error, Result};
use crate::proto::{Agents, Blame, Branch, Files, Grow, List, Place, Request, Response, Session, Status, Tree};
use crate::sys;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

fn color(code: &str, text: &str) -> String {
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none());
    if on { format!("\x1b[{code}m{text}\x1b[0m") } else { text.into() }
}
pub fn dim(t: &str) -> String {
    color("2", t)
}
pub fn bold(t: &str) -> String {
    color("1", t)
}
pub fn accent(t: &str) -> String {
    color("36", t)
}
pub fn good(t: &str) -> String {
    color("32", t)
}
pub fn bad(t: &str) -> String {
    color("31", t)
}

/// Decimal units, matching Finder and Disk Utility.
pub fn size(bytes: u64) -> String {
    let b = bytes as f64;
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.0} KB", b / 1e3),
        1_000_000..1_000_000_000 => format!("{:.0} MB", b / 1e6),
        1_000_000_000..1_000_000_000_000 => format!("{:.1} GB", b / 1e9),
        _ => format!("{:.2} TB", b / 1e12),
    }
}

pub fn signed(bytes: i64) -> String {
    format!("{}{}", if bytes < 0 { "-" } else { "+" }, size(bytes.unsigned_abs()))
}

fn signed_color(bytes: i64) -> String {
    let text = format!("{:>10}", signed(bytes));
    color(if bytes < 0 { "32" } else { "31" }, &text)
}

fn age(secs: i64) -> String {
    match secs {
        ..60 => format!("{}s", secs.max(0)),
        60..3600 => format!("{}m", secs / 60),
        3600..172_800 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// A path to show. Names can hold anything, so they are kept from moving the
/// cursor, or from looking like more than a name to an agent.
pub fn nice(path: &str) -> String {
    let path: String = path.chars().map(|c| if c.is_control() || c == '`' { '?' } else { c }).collect();
    let path = path.as_str();
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Some("") if !home.is_empty() => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.into(),
    }
}

fn catching_up_note(catching_up: bool) {
    if catching_up {
        println!("{}", dim("still catching up with a lot of changes; numbers may shift"));
    }
}

fn row_line(on_disk: u64, frees: u64, du: u64, path: &str) {
    println!("{:>9}  {:>9}  {}  {}", size(on_disk), size(frees), dim(&format!("{:>9}", size(du))), path);
}

pub fn list(l: &List) {
    println!("{}", dim(&format!("{:>9}  {:>9}  {:>9}", "ON DISK", "FREES", "DU SAYS")));
    for r in &l.rows {
        row_line(r.on_disk, r.frees, r.du, &nice(&r.path));
    }
    let t = &l.total;
    let rest = t.on_disk.saturating_sub(l.rows.iter().map(|r| r.on_disk).sum());
    if rest > t.on_disk / 50 {
        println!("{}", dim(&format!("{:>9}  {:>9}  {:>9}  in smaller folders and loose files", size(rest), "", "")));
    }
    println!("{:>9}  {:>9}  {}  {}", bold(&format!("{:>9}", size(t.on_disk))), size(t.frees), dim(&format!("{:>9}", size(t.du))), bold(&nice(&t.path)));
    if t.logical > t.du / 10 * 11 {
        println!("{}", dim(&format!("files claim {} because some are sparse or compressed", size(t.logical))));
    }
    catching_up_note(l.catching_up);
}

const BAR: usize = 10;

pub fn tree(t: &Tree) {
    println!("{}", dim(&format!("{:>9}  {:>9}", "ON DISK", "FREES")));
    let root = &t.root;
    println!("{}  {:>9}  {:BAR$}  {}", bold(&format!("{:>9}", size(root.row.on_disk))), size(root.row.frees), "", bold(&nice(&root.row.path)));
    branches(root, "", root.row.on_disk);
    catching_up_note(t.catching_up);
}

fn branches(b: &Branch, indent: &str, whole: u64) {
    let last = b.children.len() + usize::from(b.more > 0);
    for (i, c) in b.children.iter().enumerate() {
        let end = i + 1 == last;
        let filled = (c.row.on_disk as f64 / whole.max(1) as f64 * BAR as f64).round() as usize;
        let bar = format!("{}{}", "█".repeat(filled.min(BAR)), dim(&"░".repeat(BAR.saturating_sub(filled))));
        let shown = nice(&c.row.path);
        let name = shown.rsplit('/').next().unwrap_or_default();
        let twig = dim(&format!("{indent}{}", if end { "└─ " } else { "├─ " }));
        println!("{:>9}  {:>9}  {bar}  {twig}{name}", size(c.row.on_disk), size(c.row.frees));
        branches(c, &format!("{indent}{}", if end { "   " } else { "│  " }), whole);
    }
    if b.more > 0 {
        let text = format!("{:>9}  {:>9}  {:BAR$}  {indent}└─ {} smaller", size(b.more_on_disk), "", "", b.more);
        println!("{}", dim(&text));
    }
}

pub fn grow(g: &Grow) {
    let span = age(g.until - g.since);
    let disk = g.disk_change.map_or(String::new(), |d| format!("; whole disk {}", signed(d)));
    println!("{} in {} over the last {span}{disk}", bold(&signed(g.net)), nice(&g.path));
    for c in &g.changes {
        println!("{}  {}", signed_color(c.bytes), nice(&c.path));
    }
    if g.changes.is_empty() {
        println!("{}", dim("no change recorded"));
    }
    // A daemon too old to say when its history starts does not know swap either.
    if g.path == "/" && g.recorded_from > 0 {
        for (bytes, what) in beyond_files(g) {
            println!("{}  {what}", signed_color(bytes));
        }
    }
    if g.recorded_from > 0 {
        let start = format!("dsk's history starts {}, {} ago", sys::date(g.recorded_from), age(g.until - g.recorded_from));
        // `since` is later than that unless the question went back further.
        println!("{}", if g.since > g.recorded_from { dim(&start) } else { format!("{start}, so this can't go back further") });
    }
    catching_up_note(g.catching_up);
}

/// Smaller differences come and go by themselves.
const WORTH_SAYING: u64 = 100_000_000;

/// What the whole disk's change holds besides files.
pub fn beyond_files(g: &Grow) -> Vec<(i64, String)> {
    let swap = (g.swap_change.unwrap_or(0), "swap: memory that macOS moved to disk, which a restart clears".into());
    let why = match (g.swap, g.swap_change) {
        (Some(now), None) => {
            let since = sys::date(g.swap_from.unwrap_or(g.until));
            format!("in no file: perhaps swap, which is {} now (dsk only has its size since {since})", size(now))
        }
        _ => "in no file dsk can see, such as deleted files still open; try `dsk why`".into(),
    };
    // Files that are yet to be read would look like space in no file.
    let rest = g.disk_change.filter(|_| !g.catching_up).map_or(0, |d| d - g.net - swap.0);
    [swap, (rest, why)].into_iter().filter(|(bytes, _)| bytes.unsigned_abs() >= WORTH_SAYING).collect()
}

pub fn files(f: &Files) {
    let now = sys::now();
    println!("{}", dim(&format!("{:>9}  {:>9}  {:>8}", "ON DISK", "CLAIMS", "MODIFIED")));
    for r in &f.rows {
        let tag = if r.cloud { "  (in iCloud)" } else if r.shared { "  (shares blocks)" } else { "" };
        let claims = dim(&format!("{:>9}", size(r.logical)));
        println!("{:>9}  {claims}  {:>8}  {}{}", size(r.alloc), age(now - r.mtime), nice(&r.path), dim(tag));
    }
}

fn places(title: &str, total: u64, places: &[Place]) {
    if total == 0 {
        return;
    }
    println!("\n{:>9}  {}", size(total), title);
    for p in places {
        println!("{}", dim(&format!("{:>9}  {}", size(p.bytes), nice(&p.path))));
    }
}

pub fn session(s: &Session) {
    let now = sys::now();
    println!("{} added by {} session {} and still there", bold(&size(s.holds)), s.agent, s.id);
    println!("{}", dim(&format!("in {}, started {} ago, last active {} ago", nice(&s.cwd), age(now - s.started), age(now - s.seen))));
    places("in its own scratch folder", s.certain, &s.certain_places);
    places("in its project or folders its commands named: likely its own", s.likely, &s.likely_places);
    places("elsewhere while it ran commands: perhaps someone else's, so check first", s.unsure, &s.unsure_places);
    let gone = s.added.saturating_sub(s.holds);
    if gone + s.freed > 0 {
        println!("\nit also cleaned up {} of its own and {} it had not added", size(gone), size(s.freed));
    }
}

/// How much of the ids to show so that each still names one session. Ids that
/// begin with the time look alike for longer.
fn short_id<'a>(all: impl Iterator<Item = &'a str>) -> usize {
    let mut ids: Vec<&str> = all.collect();
    ids.sort_unstable();
    let common = |w: &[&str]| w[0].chars().zip(w[1].chars()).take_while(|(a, b)| a == b).count();
    ids.windows(2).map(|w| common(w) + 1).max().unwrap_or(0).max(8)
}

pub fn agents(a: Agents, limit: usize) {
    let now = sys::now();
    let mut all = a.sessions;
    if all.is_empty() {
        println!("no agent sessions recorded yet; `dsk setup` adds the hooks");
        return;
    }
    all.sort_by_key(|s| std::cmp::Reverse((s.holds, s.unsure)));
    let width = short_id(all.iter().map(|s| s.id.as_str()));
    println!("{}", dim(&format!("{:>9}  {:>9}  {:>7}  {:<11}  {:<width$}  FOLDER", "HOLDS", "UNSURE", "ACTIVE", "AGENT", "SESSION")));
    for s in all.iter().take(limit) {
        let active = if s.running { "now".into() } else { age(now - s.seen) };
        let id: String = s.id.chars().take(width).collect();
        println!("{:>9}  {}  {active:>7}  {:<11}  {id:<width$}  {}", size(s.holds), dim(&format!("{:>9}", size(s.unsure))), s.agent, nice(&s.cwd));
    }
    let holds = all.iter().map(|s| s.holds).sum();
    println!("{} held by {} sessions; `dsk session <id>` shows where", bold(&size(holds)), all.len());
}

/// Titles come from other programs' files, so they must stay on their line.
fn one_line(text: &str, limit: usize) -> String {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if clean.chars().count() <= limit { clean } else { clean.chars().take(limit - 1).chain(['…']).collect() }
}

pub fn blame(b: &Blame) {
    println!("{} in {}", bold(&size(b.total)), bold(&nice(&b.path)));
    if !b.culprits.is_empty() {
        let width = short_id(b.culprits.iter().map(|c| c.id.as_str()));
        println!("\n{}", dim(&format!("{:>9}  {:>9}   {:<12}  {:<11}  {:<width$}  MOSTLY IN", "LIKELY", "MAYBE", "LAST ADDED", "AGENT", "SESSION")));
        for c in &b.culprits {
            let id: String = c.id.chars().take(width).collect();
            let place = c.places.first().map_or(String::new(), |p| nice(&p.path));
            let title = c.title.as_ref().map_or(String::new(), |t| dim(&format!("  {}", one_line(t, 50))));
            let last = if c.last > 0 { sys::date(c.last) } else { String::new() };
            let star = if c.shared > 0 { '*' } else { ' ' };
            let maybe = dim(&format!("{:>9}{star}", if c.maybe > 0 { size(c.maybe) } else { "-".into() }));
            println!("{:>9}  {maybe}  {last:<12}  {:<11}  {id:<width$}  {place}{title}", size(c.likely), c.agent);
        }
    }
    if b.culprits.iter().any(|c| c.shared > 0) {
        println!("{}", dim("* other sessions have some of the same files in their MAYBE, so don't add these up"));
    }
    let likely = b.total.saturating_sub(b.maybe + b.unknown);
    println!();
    println!("{:>9}  likely made by the agent sessions above", bold(&format!("{:>9}", size(likely))));
    println!("{:>9}  maybe: made where they had been working, or by one of several", size(b.maybe));
    println!("{:>9}  made while no session was working there, as far as transcripts show", size(b.unknown));
    for p in &b.unknown_places {
        println!("{}", dim(&format!("           {:>9}  {}", size(p.bytes), nice(&p.path))));
    }
    if b.not_read > b.total / 100 {
        println!("{:>9}  in small folders, not checked", size(b.not_read));
    }
    if b.unreadable > 0 {
        println!("{:>9}  folders could not be read", b.unreadable);
    }
    println!("{}", dim("worked out from file dates and transcripts, so check before you delete"));
}

pub fn status(s: &Status) {
    let now = sys::now();
    println!("{} files in {} folders, full scan {} ago", s.files, s.dirs, age(now - s.scanned_at));
    println!("daemon {} up {}, using {} of memory", s.pid, age(now - s.started_at), size(s.memory));
    println!("previous answer took {:.1} ms", s.last_answer_ms);
    println!("{} folders macOS will not let dsk read", s.unreadable.len());
    if s.build != crate::build_time() {
        println!("the daemon runs an older build; `dsk stop` replaces it");
    }
    catching_up_note(s.catching_up);
}

fn expect<T>(response: Response, pick: impl FnOnce(Response) -> Option<T>) -> Result<T> {
    pick(response).ok_or_else(|| Error::Daemon("answered a different question; run `dsk stop` and retry".into()))
}

#[derive(Serialize)]
struct Overview {
    total: u64,
    used: u64,
    free: u64,
    free_with_purgeable: Option<u64>,
    day: Grow,
    top: List,
}

pub fn overview(json: bool) -> Result<()> {
    let root = || VOLUME.to_string();
    let top = expect(client::ask(&Request::List { path: root(), limit: 15, spread: true })?, |r| match r {
        Response::List(l) => Some(l),
        _ => None,
    })?;
    let day = expect(client::ask(&Request::Grow { path: root(), seconds: 86_400, limit: 8 })?, |r| match r {
        Response::Grow(g) => Some(g),
        _ => None,
    })?;
    let space = sys::space(Path::new(VOLUME)).context("reading free space")?;
    let o = Overview {
        total: space.total,
        used: space.total - space.free,
        free: space.free,
        free_with_purgeable: sys::free_with_purgeable(Path::new(VOLUME)),
        day,
        top,
    };
    if json {
        println!("{}", serde_json::to_string(&o)?);
        return Ok(());
    }
    let purgeable = o.free_with_purgeable.and_then(|f| f.checked_sub(o.free)).filter(|p| *p > 100_000_000);
    let extra = purgeable.map_or(String::new(), |p| format!(" (+{} purgeable)", size(p)));
    println!("{} free{extra} of {}, {:.0}% used", bold(&size(o.free)), size(o.total), o.used as f64 / o.total as f64 * 100.0);
    println!();
    grow(&o.day);
    println!();
    list(&o.top);
    Ok(())
}

#[derive(Serialize)]
struct Why {
    total: u64,
    free: u64,
    free_with_purgeable: Option<u64>,
    volumes: Vec<(String, u64)>,
    /// Container space in no mounted volume, such as Recovery.
    unmounted: u64,
    files_on_disk: u64,
    files_du: u64,
    files_logical: u64,
    double_count_risk: u64,
    hidden: u64,
    deleted_but_open: Vec<OpenDeleted>,
    snapshots: usize,
    unreadable: Vec<String>,
}

#[derive(Serialize)]
struct OpenDeleted {
    command: String,
    pid: String,
    size: u64,
    name: String,
}

/// Deleted files keep their space until every process closes them.
fn deleted_but_open() -> Vec<OpenDeleted> {
    let Ok(out) = Command::new("/usr/sbin/lsof").args(["-nP", "-w", "+L1", "-F", "pcfsin"]).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let (mut pid, mut command) = (String::new(), String::new());
    let mut size = 0;
    let mut ino = String::new();
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for line in text.lines().filter(|l| l.is_char_boundary(1) && !l.is_empty()) {
        let (field, value) = line.split_at(1);
        match field {
            "p" => pid = value.into(),
            "c" => command = value.into(),
            "f" => (size, ino) = (0, String::new()),
            "s" => size = value.parse().unwrap_or(0),
            "i" => ino = value.into(),
            "n" if size > 0 && seen.insert(ino.clone()) => {
                found.push(OpenDeleted { command: command.clone(), pid: pid.clone(), size, name: value.into() });
            }
            _ => {}
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.size));
    found
}

fn snapshots(device: &str) -> usize {
    Command::new("/usr/sbin/diskutil")
        .args(["apfs", "listSnapshots", device])
        .output()
        .map_or(0, |o| String::from_utf8_lossy(&o.stdout).matches("Name:").count())
}

/// `/dev/disk3s1s1` -> `/dev/disk3s1`: a mounted snapshot is not a new volume.
fn volume(device: &str) -> &str {
    device.match_indices('s').nth(2).map_or(device, |(i, _)| &device[..i])
}

/// `/dev/disk3s1s1` -> `/dev/disk3`
fn container(device: &str) -> &str {
    let digits = device.strip_prefix("/dev/disk").map_or(0, |d| d.bytes().take_while(u8::is_ascii_digit).count());
    &device[..(9 + digits).min(device.len())]
}

pub fn why(json: bool) -> Result<()> {
    let mounts = sys::mounts();
    let data = mounts
        .iter()
        .find(|m| m.path == VOLUME)
        .map(|m| m.device.clone())
        .ok_or_else(|| Error::Daemon("the data volume is not mounted".into()))?;
    let (status, open, snapshots) = std::thread::scope(|s| {
        let open = s.spawn(deleted_but_open);
        let snaps = s.spawn(|| snapshots(&data));
        (client::ask(&Request::Status), open.join().unwrap_or_default(), snaps.join().unwrap_or(0))
    });
    let status = expect(status?, |r| match r {
        Response::Status(s) => Some(s),
        _ => None,
    })?;
    let space = sys::space(Path::new(VOLUME)).context("reading free space")?;
    let mut seen = std::collections::HashSet::new();
    let mut volumes: Vec<(String, u64)> = mounts
        .iter()
        .filter(|m| container(&m.device) == container(&data) && seen.insert(volume(&m.device).to_string()))
        .filter_map(|m| Some((m.path.clone(), sys::volume_used(Path::new(&m.path))?)))
        .collect();
    volumes.sort_by_key(|v| std::cmp::Reverse(v.1));
    let data_used = volumes.iter().find(|v| v.0 == VOLUME).map_or(0, |v| v.1);
    let w = Why {
        total: space.total,
        free: space.free,
        free_with_purgeable: sys::free_with_purgeable(Path::new(VOLUME)),
        unmounted: (space.total - space.free).saturating_sub(volumes.iter().map(|v| v.1).sum()),
        volumes,
        files_on_disk: status.on_disk,
        files_du: status.du,
        files_logical: status.logical,
        double_count_risk: status.overlap,
        hidden: data_used.saturating_sub(status.on_disk),
        deleted_but_open: open,
        snapshots,
        unreadable: status.unreadable,
    };
    if json {
        println!("{}", serde_json::to_string(&w)?);
        return Ok(());
    }
    print_why(&w, data_used);
    Ok(())
}

fn print_why(w: &Why, data_used: u64) {
    let line = |bytes: u64, text: &str| println!("{:>9}  {text}", size(bytes));
    println!("{}", bold("The disk"));
    line(w.total, "total");
    line(w.free, "free");
    if let Some(p) = w.free_with_purgeable.and_then(|f| f.checked_sub(w.free)).filter(|p| *p > 0) {
        line(p, "more that macOS would purge on demand (Finder counts this as free)");
    }
    for (path, used) in &w.volumes {
        line(*used, &if path == sys::SWAP { format!("{path}  (swap)") } else { path.clone() });
    }
    line(w.unmounted, "unmounted volumes, such as Recovery");
    if w.volumes.iter().any(|(path, used)| path == sys::SWAP && *used > 2_000_000_000) {
        println!("{}", dim("swap is memory that macOS moved to disk. A restart clears it, and quitting apps may shrink it."));
        println!("{}", dim("Don't delete the swap files: they are in use."));
    }
    println!("\n{}", bold("Your files, four ways"));
    line(w.files_logical, "what files claim (counts holes in sparse files)");
    line(w.files_du, "what du adds up (counts every clone in full)");
    line(w.files_on_disk, "actually on disk, each block once");
    line(data_used, "what APFS says the volume uses");
    if w.double_count_risk > 0 {
        println!("{}", dim(&format!("up to {} may still be counted twice: edited clones that share some blocks", size(w.double_count_risk))));
    }
    println!("\n{}", bold(&format!("{} is in no file dsk can see", size(w.hidden))));
    let open: u64 = w.deleted_but_open.iter().map(|o| o.size).sum();
    line(open, "deleted files still held open (quit the app to free it)");
    for o in w.deleted_but_open.iter().take(5).filter(|o| o.size > 50_000_000) {
        println!("{}", dim(&format!("           {} {} ({}) {}", size(o.size), o.command, o.pid, nice(&o.name))));
    }
    println!("{:>9}  snapshots on the data volume", w.snapshots);
    println!("{:>9}  folders only root or macOS can read", w.unreadable.len());
    println!("{}", dim("           the rest is APFS metadata, extended attributes and those folders"));
}
