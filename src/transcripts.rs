//! Which commands agents ran, and when, read from the transcripts they keep.
//!
//! Transcripts run to many gigabytes, so only those that were active at the
//! right time are opened, and in long ones reading starts near that time.

use crate::hook::{self, Agent};
use crate::sys;
use memchr::memmem;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// No command is assumed to run for longer than this.
pub const LONGEST: i64 = 2 * 3600;
/// Shorter transcripts are read whole.
const WORTH_SEEKING: u64 = 8 << 20;
const READERS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub session: String,
    pub agent: Agent,
    /// The agent's own id for the call. Copies of a transcript repeat it.
    pub call: String,
    pub cwd: PathBuf,
    pub command: String,
    pub start: i64,
    pub end: i64,
    /// Whether something was left running when the command returned.
    pub background: bool,
}

pub struct Transcript {
    pub agent: Agent,
    pub path: PathBuf,
    pub session: String,
    written: i64,
    len: u64,
}

/// Seconds since 1970 of `2026-12-21T04:10:30.320Z`.
pub fn seconds(iso: &str) -> Option<i64> {
    let b = iso.as_bytes();
    if b.len() < 20 || b[10] != b'T' || b.last() != Some(&b'Z') {
        return None;
    }
    let n = |from: usize, to: usize| iso.get(from..to)?.parse::<i64>().ok();
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    // Days since 1970, counting years from March so leap days come last.
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    Some(days * 86_400 + n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)?)
}

/// Every file below a folder that `keep` accepts.
fn files_below(dir: &Path, keep: &impl Fn(&Path) -> bool, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => files_below(&path, keep, out),
            Ok(t) if t.is_file() && keep(&path) => out.push(path),
            _ => {}
        }
    }
}

fn folders_in(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir())
}

fn setting(name: &str, otherwise: PathBuf) -> PathBuf {
    std::env::var_os(name).filter(|v| !v.is_empty()).map_or(otherwise, PathBuf::from)
}

fn first_line(path: &Path) -> Option<Value> {
    let mut line = Vec::new();
    BufReader::new(File::open(path).ok()?).read_until(b'\n', &mut line).ok()?;
    serde_json::from_slice(&line).ok()
}

/// The session a transcript belongs to, as far as its path tells.
fn session_of(agent: Agent, path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // Codex puts a date before the id, which always has 36 characters.
    let id_at_the_end = || stem.get(stem.len().checked_sub(36)?..);
    let below = |name: &str| path.ancestors().find(|p| p.parent().is_some_and(|up| up.ends_with(name)))?.file_name()?.to_str();
    match agent {
        Agent::Claude => match path.ancestors().find(|p| p.ends_with("subagents")) {
            Some(d) => d.parent()?.file_name()?.to_str(),
            None => Some(stem),
        },
        Agent::Codex => id_at_the_end(),
        // Its file names can hold an id of their own.
        Agent::Pi => return first_line(path)?.get("id")?.as_str().map(Into::into),
        Agent::Antigravity => below("brain"),
        _ => return None,
    }
    .map(Into::into)
}

/// Every transcript on this Mac, most recently written last.
pub fn all(home: &Path) -> Vec<Transcript> {
    let is_log = |p: &Path| p.extension().is_some_and(|e| e == "jsonl");
    let codex = setting("CODEX_HOME", home.join(".codex"));
    let mut antigravity: Vec<PathBuf> = folders_in(&home.join(".gemini")).collect();
    antigravity.extend(folders_in(&home.join(".t3/userdata/providers/antigravity")).map(|d| d.join("antigravity-acp")));
    let mut found = Vec::new();
    let mut add = |agent: Agent, paths: Vec<PathBuf>| {
        found.extend(paths.into_iter().filter_map(|path| {
            let m = path.metadata().ok()?;
            Some(Transcript { agent, session: session_of(agent, &path)?, path, written: m.mtime(), len: m.len() })
        }));
    };
    let below = |dirs: &[PathBuf]| {
        let mut out = Vec::new();
        dirs.iter().for_each(|d| files_below(d, &is_log, &mut out));
        out
    };
    add(Agent::Claude, below(&[setting("CLAUDE_CONFIG_DIR", home.join(".claude")).join("projects")]));
    add(Agent::Codex, below(&[codex.join("sessions"), codex.join("archived_sessions")]));
    add(Agent::Pi, below(&[setting("PI_CODING_AGENT_DIR", home.join(".pi/agent")).join("sessions")]));
    let logs = |d: PathBuf| {
        let dir = d.join(".system_generated/logs");
        ["transcript_full.jsonl", "transcript.jsonl"].iter().map(|n| dir.join(n)).find(|p| p.exists())
    };
    add(Agent::Antigravity, antigravity.iter().flat_map(|a| folders_in(&a.join("brain"))).filter_map(logs).collect());
    found.sort_by_key(|t| t.written);
    found
}

#[derive(Deserialize)]
struct ClaudeLine<'a> {
    #[serde(rename = "sessionId")]
    session: Option<String>,
    cwd: Option<PathBuf>,
    #[serde(borrow)]
    message: Option<Message<'a>>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(rename = "toolCallId")]
    answers: Option<Cow<'a, str>>,
}

/// One part of a message, as Claude Code and Pi write them.
#[derive(Deserialize)]
struct Part {
    id: Option<String>,
    tool_use_id: Option<String>,
    #[serde(alias = "arguments", default)]
    input: Value,
}

#[derive(Deserialize)]
struct PiLine<'a> {
    cwd: Option<PathBuf>,
    #[serde(borrow)]
    message: Option<Message<'a>>,
}

#[derive(Deserialize)]
struct CodexLine {
    payload: CodexItem,
}

#[derive(Deserialize)]
struct CodexItem {
    #[serde(rename = "type")]
    kind: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    cwd: Option<PathBuf>,
    session_id: Option<String>,
    #[serde(default)]
    input: Value,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct AntigravityLine {
    #[serde(default)]
    tool_calls: Vec<AntigravityCall>,
}

#[derive(Deserialize)]
struct AntigravityCall {
    name: String,
    #[serde(default)]
    args: Value,
}

/// Collects the commands of one transcript.
struct Reader<'a> {
    from: &'a Transcript,
    session: String,
    cwd: PathBuf,
    open: Vec<Ran>,
    done: Vec<Ran>,
    /// Folders of files an Antigravity session touched: it keeps no record of
    /// where it works.
    touched: FxHashMap<PathBuf, usize>,
}

fn contains(line: &[u8], needle: &str) -> bool {
    memmem::find(line, needle.as_bytes()).is_some()
}

/// The text between quotes in a script, one piece per line, so commands inside
/// it read like commands.
fn quoted(script: &str) -> String {
    script.replace("\\n", "\n").replace(['"', '\'', '`'], "\n")
}

/// `workdir: "/some/folder"` in the script Codex runs.
fn workdir(script: &str) -> Option<PathBuf> {
    let after = script.split_once("workdir")?.1.trim_start_matches(['"', '\'', ':', ' ']);
    let dir = after.split(['"', '\'', '`', ',', '}']).next()?;
    dir.starts_with('/').then(|| dir.into())
}

impl Reader<'_> {
    fn begin(&mut self, call: String, command: String, at: i64, background: bool) {
        let background = background || hook::leaves_something_running(&command);
        let (session, cwd) = (self.session.clone(), self.cwd.clone());
        self.open.push(Ran { session, agent: self.from.agent, call, cwd, command, start: at, end: at, background });
    }

    fn end(&mut self, call: Option<&str>, at: i64, background: bool) {
        let (ended, open) = std::mem::take(&mut self.open).into_iter().partition(|r| call.is_none_or(|c| c == r.call));
        self.open = open;
        let ended: Vec<Ran> = ended;
        self.done.extend(ended.into_iter().map(|r| Ran { end: at.max(r.start), background: r.background || background, ..r }));
    }

    fn line(&mut self, line: &[u8], at: i64) -> Option<()> {
        match self.from.agent {
            Agent::Claude => {
                let (starts, ends) = (contains(line, "\"tool_use\""), contains(line, "\"tool_use_id\""));
                if !(starts && contains(line, "\"command\"")) && !ends {
                    return None;
                }
                let l: ClaudeLine = serde_json::from_slice(line).ok()?;
                self.session = l.session.unwrap_or_else(|| self.from.session.clone());
                self.cwd = l.cwd.unwrap_or_default();
                for p in serde_json::from_str::<Vec<Part>>(l.message?.content?.get()).ok()? {
                    let background = p.input.get("run_in_background").and_then(Value::as_bool).unwrap_or(false);
                    match (p.input.get("command").and_then(Value::as_str), p.id, p.tool_use_id) {
                        (Some(c), Some(id), _) => self.begin(id, c.into(), at, background),
                        (_, _, Some(id)) => self.end(Some(&id), at, false),
                        _ => {}
                    }
                }
            }
            Agent::Pi => {
                if contains(&line[..line.len().min(40)], "\"session\"") {
                    self.cwd = serde_json::from_slice::<PiLine>(line).ok()?.cwd?;
                } else if contains(line, "\"toolCallId\"") {
                    let l: PiLine = serde_json::from_slice(line).ok()?;
                    self.end(Some(&l.message?.answers?), at, false);
                } else if contains(line, "\"toolCall\"") {
                    let l: PiLine = serde_json::from_slice(line).ok()?;
                    for p in serde_json::from_str::<Vec<Part>>(l.message?.content?.get()).ok()? {
                        if let (Some(c), Some(id)) = (p.input.get("command").and_then(Value::as_str), p.id) {
                            self.begin(id, c.into(), at, false);
                        }
                    }
                }
            }
            Agent::Codex => {
                // The type comes near the start; outputs can be megabytes long.
                let head = &line[..line.len().min(400)];
                if contains(head, "call_output\"") {
                    let still = contains(&line[..line.len().min(1000)], "Script running");
                    let l: CodexLine = serde_json::from_slice(line).ok()?;
                    self.end(l.payload.call_id.as_deref(), at, still);
                } else if ["custom_tool_call\"", "function_call\"", "turn_context\"", "session_meta\""].iter().any(|k| contains(head, k)) {
                    let CodexLine { payload: p } = serde_json::from_slice(line).ok()?;
                    if let Some(id) = p.session_id {
                        self.session = id;
                    }
                    if let Some(cwd) = p.cwd {
                        self.cwd = cwd;
                    }
                    let command = match (p.kind.as_deref(), p.name.as_deref()) {
                        (Some("custom_tool_call"), Some("exec")) => p.input.as_str().map(Into::into),
                        // Waiting for a script that is still running.
                        (Some("function_call"), Some("wait")) => Some(String::new()),
                        (Some("function_call"), Some("exec_command" | "shell" | "shell_command")) => p.arguments,
                        _ => None,
                    }?;
                    let turn = self.cwd.clone();
                    self.cwd = workdir(&command).unwrap_or(turn.clone());
                    self.begin(p.call_id?, quoted(&command), at, false);
                    self.cwd = turn;
                }
            }
            Agent::Antigravity => {
                if contains(line, "running as a background task") {
                    self.open.iter_mut().for_each(|r| r.background = true);
                }
                if !contains(line, "\"PLANNER_RESPONSE\"") {
                    return None;
                }
                self.end(None, at, false);
                let l: AntigravityLine = serde_json::from_slice(line).ok()?;
                for (i, call) in l.tool_calls.into_iter().enumerate() {
                    match call.args.get("CommandLine").and_then(Value::as_str) {
                        Some(c) if call.name == "run_command" => self.begin(format!("{}:{at}:{i}", self.session), c.into(), at, false),
                        _ => {
                            let paths = call.args.as_object().into_iter().flat_map(|o| o.values()).filter_map(Value::as_str);
                            for dir in paths.filter(|p| p.starts_with('/')).filter_map(|p| Path::new(p).parent()) {
                                *self.touched.entry(dir.into()).or_default() += 1;
                            }
                        }
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }

    /// The project most of the touched files are in.
    fn workplace(&self, home: &Path) -> Option<PathBuf> {
        let mut dirs: Vec<(&PathBuf, &usize)> = self.touched.iter().collect();
        dirs.sort_by_key(|(d, n)| (std::cmp::Reverse(**n), (*d).clone()));
        let mut votes: FxHashMap<PathBuf, usize> = FxHashMap::default();
        for (dir, n) in dirs.into_iter().take(50) {
            if let Some(repo) = hook::repository(dir, home) {
                *votes.entry(repo).or_default() += n;
            }
        }
        votes.into_iter().max_by_key(|(d, n)| (*n, d.clone())).map(|(d, _)| d)
    }
}

/// The time a line was written, from its outermost `timestamp` or `created_at`.
fn time_of(line: &[u8]) -> Option<i64> {
    ["\"timestamp\":\"", "\"created_at\":\""].iter().find_map(|key| {
        let at = memmem::find(line, key.as_bytes())? + key.len();
        let end = memchr::memchr(b'"', line.get(at..(at + 40).min(line.len()))?)?;
        seconds(std::str::from_utf8(&line[at..at + end]).ok()?)
    })
}

/// Finds a place in a long transcript shortly before `since`.
fn seek_near(file: &mut BufReader<File>, len: u64, since: i64) -> std::io::Result<u64> {
    let (mut early, mut late) = (0, len);
    let mut line = Vec::new();
    while late - early > WORTH_SEEKING / 8 {
        let middle = early + (late - early) / 2;
        file.seek(SeekFrom::Start(middle))?;
        // The first line is cut off, and some have no time.
        let mut found = None;
        for _ in 0..50 {
            line.clear();
            if file.read_until(b'\n', &mut line)? == 0 || found.is_some() {
                break;
            }
            found = time_of(&line);
        }
        if found.is_some_and(|t| t < since) { early = middle } else { late = middle }
    }
    Ok(early)
}

/// The commands in one transcript that may have run between two times.
pub fn read(t: &Transcript, since: i64, until: i64, home: &Path) -> std::io::Result<Vec<Ran>> {
    let mut file = BufReader::with_capacity(1 << 20, File::open(&t.path)?);
    let mut r = Reader { from: t, session: t.session.clone(), cwd: PathBuf::new(), open: Vec::new(), done: Vec::new(), touched: FxHashMap::default() };
    let mut line = Vec::new();
    let mut last = 0;
    if t.len > WORTH_SEEKING {
        // The first line names the session and where it works.
        file.read_until(b'\n', &mut line)?;
        r.line(&line, time_of(&line).unwrap_or(0));
        let start = seek_near(&mut file, t.len, since - LONGEST)?;
        file.seek(SeekFrom::Start(start))?;
    }
    loop {
        line.clear();
        if file.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let Some(at) = time_of(&line) else { continue };
        if at > until + LONGEST {
            break;
        }
        last = last.max(at);
        r.line(&line, at);
    }
    // Whatever never reported back was cut off when the transcript was.
    r.end(None, last, false);
    if t.agent == Agent::Antigravity {
        let dir = r.workplace(home).unwrap_or_default();
        r.done.iter_mut().for_each(|c| c.cwd.clone_from(&dir));
    }
    r.done.retain(|c| c.start <= until && c.end + LONGEST >= since);
    Ok(r.done)
}

/// Runs `work` on every item, several at a time. The order is kept.
pub fn in_parallel<T: Sync, R: Send>(items: &[T], threads: usize, work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    in_parallel_with(items, threads, || (), |(), item| work(item))
}

/// As `in_parallel`, with something each thread keeps between items.
pub fn in_parallel_with<T: Sync, R: Send, S>(
    items: &[T],
    threads: usize,
    start: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, &T) -> R + Sync,
) -> Vec<R> {
    let next = Mutex::new(0usize..items.len());
    let take = || next.lock().unwrap_or_else(std::sync::PoisonError::into_inner).next();
    let mut done: Vec<(usize, R)> = std::thread::scope(|s| {
        let worker = || {
            let mut kept = start();
            std::iter::from_fn(take).map(|i| (i, work(&mut kept, &items[i]))).collect::<Vec<_>>()
        };
        let workers: Vec<_> = (0..threads.min(items.len())).map(|_| s.spawn(worker)).collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, r)| r).collect()
}

/// Every command that may have run between two times, oldest first.
pub fn commands(transcripts: &[Transcript], since: i64, until: i64, home: &Path) -> Vec<Ran> {
    let active: Vec<&Transcript> = transcripts.iter().filter(|t| t.written + LONGEST >= since).collect();
    // One left out for being unreadable only makes its files count as unknown.
    let read = in_parallel(&active, READERS, |t| read(t, since, until, home).unwrap_or_default());
    // Resumed and forked sessions start with a copy of the earlier transcript.
    let mut seen = FxHashSet::default();
    let mut all: Vec<Ran> = read.into_iter().flatten().filter(|c| seen.insert((c.agent.id(), c.call.clone()))).collect();
    all.sort_by_key(|c| c.start);
    all
}

/// What a session was about, where its agent keeps a title.
pub fn title(t: &Transcript, codex_titles: &FxHashMap<String, String>) -> Option<String> {
    if t.agent == Agent::Codex {
        return codex_titles.get(&t.session).cloned();
    }
    let mut file = File::open(&t.path).ok()?;
    file.seek(SeekFrom::Start(t.len.saturating_sub(256 << 10))).ok()?;
    let mut end = Vec::new();
    file.read_to_end(&mut end).ok()?;
    ["\"customTitle\"", "\"aiTitle\""].iter().find_map(|key| {
        let line = end.split(|b| *b == b'\n').rev().find(|l| contains(l, key))?;
        let v: Value = serde_json::from_slice(line).ok()?;
        v.get(key.trim_matches('"'))?.as_str().map(Into::into)
    })
}

pub fn codex_titles(home: &Path) -> FxHashMap<String, String> {
    #[derive(Deserialize)]
    struct Named {
        id: String,
        thread_name: String,
    }
    let text = std::fs::read_to_string(setting("CODEX_HOME", home.join(".codex")).join("session_index.jsonl")).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str::<Named>(l).ok()).map(|n| (n.id, n.thread_name)).collect()
}

/// When the session began, as far as the file itself tells.
pub fn started(t: &Transcript) -> Option<i64> {
    let mut lines = BufReader::new(File::open(&t.path).ok()?);
    let mut line = Vec::new();
    (0..10).find_map(|_| {
        line.clear();
        lines.read_until(b'\n', &mut line).ok()?;
        time_of(&line)
    })
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).and_then(|h| sys::real_path(&h).ok()).map_or_else(PathBuf::new, |b| {
        let real = String::from_utf8_lossy(&b).into_owned();
        real.strip_prefix(crate::daemon::VOLUME).unwrap_or(&real).into()
    })
}
