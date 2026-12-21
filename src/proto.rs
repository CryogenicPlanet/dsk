//! Messages between the CLI and the daemon: one JSON object per line.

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
    Rescan,
    Stop,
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
    /// When recording began, if later than the start asked for.
    pub since: i64,
    pub until: i64,
    /// Whole-disk change according to APFS, and when its first sample was.
    pub disk_change: Option<i64>,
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
    pub last_answer_ms: f64,
}
