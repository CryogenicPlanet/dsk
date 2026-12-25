//! Messages between the CLI and the daemon: one JSON object per line.

use crate::ledger::{Target, Who};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Status,
    /// Children of a directory, or with `spread`, the folders that best
    /// explain where its space is.
    List { path: String, limit: usize, spread: bool },
    Tree { path: String, depth: usize, limit: usize },
    Grow { path: String, seconds: i64, limit: usize },
    Files { path: String, limit: usize },
    /// Folders by the size of the files directly inside, largest first.
    Heavy { path: String, limit: usize },
    /// What `du` prints for these folders, down to a depth.
    Du { paths: Vec<String>, depth: usize },
    Rescan,
    /// Continue as this program, which may be a newer version. Only on Linux.
    Restart { exe: String },
    Stop,
    /// What one agent session added, by id or the start of it.
    Session { id: String },
    Agents,
    /// From agent hooks. Paths in these are relative to the volume.
    Seen { who: Who },
    /// `background`: the command leaves something running when it returns.
    Begin { who: Who, action: String, targets: Vec<Target>, #[serde(default)] background: bool },
    /// `note`: whether the agent can be told something now.
    End { session: String, action: String, note: bool },
    Idle { session: String, background: bool },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Response {
    Busy { phase: Phase, files: u64, dirs: u64 },
    Status(Status),
    List(List),
    Tree(Tree),
    Grow(Grow),
    Files(Files),
    Heavy(Heavy),
    Du(Du),
    Session(Session),
    Agents(Agents),
    Note(Note),
    Ok,
    Error { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Loading,
    Scanning,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    pub path: String,
    pub on_disk: u64,
    pub frees: u64,
    pub logical: u64,
    pub du: u64,
    pub files: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct List {
    pub total: Row,
    pub rows: Vec<Row>,
    /// Files directly inside `total`, when listing children.
    pub loose: u64,
    pub catching_up: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Branch {
    pub row: Row,
    pub children: Vec<Branch>,
    /// Folders left out for being small, and their combined size.
    pub more: u64,
    pub more_on_disk: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tree {
    pub root: Branch,
    pub catching_up: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub bytes: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grow {
    pub path: String,
    pub net: i64,
    pub changes: Vec<Change>,
    /// The start asked for, or `recorded_from` if that is later.
    pub since: i64,
    pub until: i64,
    /// When dsk's history starts. 0 from a daemon that is too old to say.
    #[serde(default)]
    pub recorded_from: i64,
    /// Whole-disk change according to APFS, and when its first sample was.
    pub disk_change: Option<i64>,
    /// Swap files now, and how much they grew if that was recorded all along.
    #[serde(default)]
    pub swap: Option<u64>,
    #[serde(default)]
    pub swap_change: Option<i64>,
    #[serde(default)]
    pub swap_from: Option<i64>,
    pub catching_up: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRow {
    pub path: String,
    pub alloc: u64,
    pub logical: u64,
    pub mtime: i64,
    pub shared: bool,
    pub cloud: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Files {
    pub rows: Vec<FileRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    /// Modification time of the daemon's binary, to spot stale daemons.
    pub build: i64,
    pub dirs: u64,
    pub files: u64,
    pub scanned_at: i64,
    pub started_at: i64,
    pub memory: u64,
    pub catching_up: bool,
    pub on_disk: u64,
    pub du: u64,
    pub logical: u64,
    pub overlap: u64,
    pub unreadable: Vec<String>,
    /// Folders that a system limit keeps from being watched.
    #[serde(default)]
    pub unwatched: u64,
    pub last_answer_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Place {
    pub path: String,
    pub bytes: u64,
}

/// What an agent session added to the disk and has not cleaned up.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub agent: String,
    pub cwd: String,
    pub started: i64,
    pub seen: i64,
    pub running: bool,
    /// Still there, `certain` and `likely` together.
    pub holds: u64,
    /// In the session's own scratch folders.
    pub certain: u64,
    pub certain_places: Vec<Place>,
    /// In its project, or folders its commands named.
    pub likely: u64,
    pub likely_places: Vec<Place>,
    /// Appeared elsewhere while it ran commands, so perhaps not its own.
    pub unsure: u64,
    pub unsure_places: Vec<Place>,
    /// Everything it ever added, including what is gone again.
    pub added: u64,
    /// Space it freed that no session had added.
    pub freed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agents {
    pub sessions: Vec<Session>,
}

/// Growth worth telling an agent about.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub added: u64,
    pub places: Vec<Place>,
    pub holds: u64,
    pub free: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Heavy {
    pub path: String,
    pub folders: Vec<String>,
    /// What the folders beyond the limit hold.
    pub left_out: u64,
}

/// Sizes as `du` counts them, one tree for each folder asked about.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Du {
    pub folders: Vec<DuTree>,
}

/// Paths are relative to the folder asked about, which itself is "".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuTree {
    pub total: u64,
    /// In the order `du` prints them: what is inside a folder comes first.
    pub rows: Vec<(String, u64)>,
    pub unreadable: Vec<String>,
}

/// A session that made files in the folder asked about.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Culprit {
    pub id: String,
    pub agent: String,
    pub title: Option<String>,
    pub transcript: Option<String>,
    pub likely: u64,
    pub places: Vec<Place>,
    /// Added where it had worked shortly before, or by one of several sessions
    /// working there.
    pub maybe: u64,
    /// The part of `maybe` that other sessions have in theirs too.
    pub shared: u64,
    pub first: i64,
    pub last: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blame {
    pub path: String,
    pub total: u64,
    /// How many sessions there are, of which `culprits` lists the largest.
    pub sessions: usize,
    pub culprits: Vec<Culprit>,
    pub maybe: u64,
    /// Made while no session was working there.
    pub unknown: u64,
    pub unknown_places: Vec<Place>,
    pub not_read: u64,
    /// Folders that could not be read.
    pub unreadable: usize,
}
