//! `dsk hook <agent>`: called by coding agents around every command, so it
//! must be quick, silent when there is nothing to say, and never fail the
//! command. Nothing it prints approves or blocks one.

use crate::client;
use crate::daemon::{Paths, VOLUME};
use crate::error::{Context, Error, Result};
use crate::ledger::{Reach, Target, Who};
use crate::proto::{Note, Request, Response};
use crate::render::{nice, size};
use std::time::Duration;
use crate::sys;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The agents whose sessions dsk can follow. `dsk blame` reads the chat logs of
/// the first four.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Antigravity,
    Pi,
    OpenCode,
    Cursor,
    Gemini,
    Copilot,
    Droid,
}

impl Agent {
    pub const ALL: [Agent; 9] = [
        Agent::Claude,
        Agent::Codex,
        Agent::Antigravity,
        Agent::Pi,
        Agent::OpenCode,
        Agent::Cursor,
        Agent::Gemini,
        Agent::Copilot,
        Agent::Droid,
    ];

    /// Its id, its name, and what a command that starts it contains.
    fn names(self) -> [&'static str; 3] {
        match self {
            Agent::Claude => ["claude", "Claude Code", "claude "],
            Agent::Codex => ["codex", "Codex", "codex "],
            Agent::Antigravity => ["antigravity", "Antigravity", "agy "],
            Agent::Pi => ["pi", "Pi", "pi "],
            Agent::OpenCode => ["opencode", "OpenCode", "opencode "],
            Agent::Cursor => ["cursor", "Cursor", "cursor-agent "],
            Agent::Gemini => ["gemini", "Gemini CLI", "gemini "],
            Agent::Copilot => ["copilot", "GitHub Copilot", "copilot "],
            Agent::Droid => ["droid", "Droid", "droid "],
        }
    }

    pub fn id(self) -> &'static str {
        self.names()[0]
    }

    pub fn name(self) -> &'static str {
        self.names()[1]
    }

    pub fn program(self) -> &'static str {
        self.names()[2]
    }

    pub fn from_id(id: &str) -> std::result::Result<Agent, String> {
        Agent::ALL.into_iter().find(|a| a.id() == id).ok_or_else(|| format!("dsk has no hooks for {id}"))
    }

    /// The variables that name the session inside an agent's own commands.
    fn variables(self) -> &'static [&'static str] {
        match self {
            Agent::Antigravity => &["ANTIGRAVITY_ROOT_CONVERSATION_ID", "ANTIGRAVITY_CONVERSATION_ID"],
            Agent::Codex => &["CODEX_THREAD_ID"],
            Agent::Claude => &["CLAUDE_CODE_SESSION_ID"],
            Agent::OpenCode => &["OPENCODE_SESSION_ID"],
            Agent::Copilot => &["COPILOT_AGENT_SESSION_ID"],
            _ => &[],
        }
    }
}

/// The sessions around this command, one per agent. When one agent starts
/// another, the inner one sees both.
fn sessions_around() -> Vec<String> {
    let value = |v: &&str| std::env::var(v).ok().filter(|id| !id.is_empty());
    Agent::ALL.into_iter().filter_map(|a| a.variables().iter().find_map(value)).collect()
}

/// The session this command runs in, unless that is a guess: showing an agent
/// another one's files as its own is worse than asking.
pub fn current_session() -> Result<String> {
    match &sessions_around()[..] {
        [one] => Ok(one.clone()),
        [] => Err(Error::Usage("which session? `dsk agents` lists them".into())),
        many => Err(Error::Usage(format!("one agent started another here, so say which session: {}", many.join(" or ")))),
    }
}

/// What Claude Code sends, most others have copied, and our plugins imitate.
/// Fields that do not matter here are ignored on purpose: new versions add more.
#[derive(Deserialize)]
struct ClaudeInput {
    #[serde(default)]
    session_id: String,
    /// What Cursor calls it, in most events.
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    workspace_roots: Vec<PathBuf>,
    hook_event_name: String,
    #[serde(default)]
    cwd: PathBuf,
    scratchpad_dir: Option<PathBuf>,
    #[serde(default)]
    tool_use_id: String,
    #[serde(default)]
    tool_input: Value,
    #[serde(default)]
    background_tasks: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityInput {
    conversation_id: String,
    root_conversation_id: Option<String>,
    hook_event_name: String,
    #[serde(default)]
    cwd: PathBuf,
    artifact_directory_path: Option<PathBuf>,
    tool_call: Option<AntigravityCall>,
    #[serde(default)]
    step_idx: i64,
    #[serde(default)]
    fully_idle: bool,
}

#[derive(Deserialize)]
struct AntigravityCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    args: Value,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Start,
    Begin { action: String, command: String, dir: PathBuf, background: bool },
    End { action: String },
    /// The next thing the agent reads can carry a note.
    Listening,
    Stop { background: bool },
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Call {
    pub session: String,
    pub cwd: PathBuf,
    pub scratch: Option<PathBuf>,
    pub event: Event,
    /// The event's own name, to repeat in the answer.
    pub name: String,
}

pub fn parse(agent: Agent, text: &str) -> Result<Call> {
    let string = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    if agent != Agent::Antigravity {
        let i: ClaudeInput = serde_json::from_str(text)?;
        let session = if i.session_id.is_empty() { i.conversation_id } else { i.session_id };
        if session.is_empty() {
            return Err(Error::Usage("the hook input names no session".into()));
        }
        let cwd = if i.cwd.as_os_str().is_empty() { i.workspace_roots.into_iter().next().unwrap_or_default() } else { i.cwd };
        let command = string(&i.tool_input, "command");
        // Gemini, Copilot and Droid don't number their commands. The same one
        // twice at once then counts as one.
        let action = if i.tool_use_id.is_empty() { command.clone() } else { i.tool_use_id };
        let event = match i.hook_event_name.as_str() {
            "SessionStart" | "sessionStart" => Event::Start,
            "PreToolUse" | "preToolUse" | "BeforeTool" => {
                // Where Cursor and Gemini say a command runs, if not in the project.
                let dir = ["working_directory", "dir_path"].iter().find_map(|k| i.tool_input.get(k)?.as_str()).map_or_else(|| cwd.clone(), |d| cwd.join(d));
                let asked = ["run_in_background", "is_background"].iter().any(|k| i.tool_input.get(k).and_then(Value::as_bool).unwrap_or(false));
                let background = asked || leaves_something_running(&command);
                Event::Begin { action, command, dir, background }
            }
            "PostToolUse" | "PostToolUseFailure" | "postToolUse" | "postToolUseFailure" | "AfterTool" => Event::End { action },
            "Stop" | "stop" | "AfterAgent" | "Interrupt" => Event::Stop { background: !i.background_tasks.is_empty() },
            _ => Event::Other,
        };
        return Ok(Call { session, cwd, scratch: i.scratchpad_dir, event, name: i.hook_event_name });
    }
    let i: AntigravityInput = serde_json::from_str(text)?;
    let is_subagent = i.root_conversation_id.as_ref().is_some_and(|root| !root.is_empty() && *root != i.conversation_id);
    let (id, args) = i.tool_call.map_or_else(Default::default, |c| (c.id, c.args));
    // Commands without an id of their own are told apart by their step.
    let action = if id.is_empty() { format!("{}:{}", i.conversation_id, i.step_idx) } else { id };
    let event = match i.hook_event_name.as_str() {
        "SessionStart" => Event::Start,
        "PreToolUse" => {
            let dir = args.get("Cwd").and_then(Value::as_str).map_or_else(|| i.cwd.clone(), |d| i.cwd.join(d));
            let command = string(&args, "CommandLine");
            let background = leaves_something_running(&command);
            Event::Begin { action, command, dir, background }
        }
        "PostToolUse" => Event::End { action },
        "PreInvocation" => Event::Listening,
        // A subagent stopping says nothing about the session around it.
        "Stop" if !is_subagent => Event::Stop { background: !i.fully_idle },
        _ => Event::Other,
    };
    let session = i.root_conversation_id.filter(|root| !root.is_empty()).unwrap_or(i.conversation_id);
    Ok(Call { session, cwd: i.cwd, scratch: i.artifact_directory_path, event, name: i.hook_event_name })
}

/// Wraps text for the agent to read, in the form that agent expects.
pub fn answer(agent: Agent, name: &str, text: Option<String>) -> Option<String> {
    match (agent, text) {
        (Agent::Claude | Agent::Codex | Agent::Gemini | Agent::Droid, text) => {
            text.map(|t| json!({"hookSpecificOutput": {"hookEventName": name, "additionalContext": t}}).to_string())
        }
        (Agent::Antigravity, Some(t)) => Some(json!({"injectSteps": [{"systemMessage": {"systemMessage": t}}]}).to_string()),
        // It wants an object every time. An empty one means no opinion.
        (Agent::Antigravity, None) => Some("{}".into()),
        (Agent::Cursor, text) => text.map(|t| json!({"additional_context": t}).to_string()),
        (Agent::Copilot, text) => text.map(|t| json!({"additionalContext": t}).to_string()),
        (Agent::Pi | Agent::OpenCode, text) => text,
    }
}

/// How long a command waits for a daemon that is busy or stuck, at most.
const BEFORE: Duration = Duration::from_millis(300);
const AFTER: Duration = Duration::from_secs(2);

pub fn run(agent: Agent) -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).context("reading the hook input")?;
    let call = parse(agent, &text)?;
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let session = call.session.clone();
    let who = || Who {
        session: call.session.clone(),
        agent: agent.id().into(),
        cwd: on_volume(&call.cwd).unwrap_or_default(),
        parent: sessions_around().into_iter().find(|id| *id != call.session),
        project: project(&call.cwd, &home),
        scratch: call.scratch.as_deref().and_then(on_volume),
    };
    let note = |action: String| match client::tell(&Request::End { session: call.session.clone(), action, note: true }, AFTER) {
        Some(Response::Note(n)) => Some(wording(&call.session, &n)),
        _ => None,
    };
    let said = match call.event {
        Event::Start => {
            let paths = Paths::from_env();
            // The first scan is left to a terminal, which may read more folders
            // than an agent's app.
            if paths.index().exists() {
                client::start_if_stopped(&paths)?;
            }
            let refused = matches!(client::tell(&Request::Seen { who: who() }, BEFORE), Some(Response::Error { .. }));
            (!refused).then(|| format!("dsk records the disk space this session adds. `dsk session {session}` shows how much, and where."))
        }
        Event::Begin { action, command, dir, background } => {
            let targets = reading(&command, &dir, &home).writes;
            client::tell(&Request::Begin { who: who(), action, targets, background }, BEFORE);
            None
        }
        // Antigravity shows the agent nothing after a tool, only before the
        // next model call, so the note has to wait for that.
        Event::End { action } if agent == Agent::Antigravity => {
            client::tell(&Request::End { session, action, note: false }, AFTER);
            None
        }
        Event::End { action } => note(action),
        Event::Listening => note(String::new()),
        Event::Stop { background } => {
            client::tell(&Request::Idle { session, background }, BEFORE);
            None
        }
        Event::Other => None,
    };
    if let Some(line) = answer(agent, &call.name, said) {
        println!("{line}");
    }
    Ok(())
}

fn wording(session: &str, n: &Note) -> String {
    let places: Vec<String> = n.places.iter().map(|p| format!("{} in \"{}\"", size(p.bytes), nice(&p.path).chars().take(200).collect::<String>())).collect();
    format!(
        "dsk: this session's commands added about {} of disk space since the last note, mostly {}. It now holds {}, and {} is free. \
         Delete what you created and no longer need; `dsk session {session}` lists it.",
        size(n.added),
        places.join(", "),
        size(n.holds),
        size(n.free)
    )
}

/// The path relative to the volume, as the index knows it. Parts that do not
/// exist yet are kept as given.
pub fn on_volume(path: &Path) -> Option<String> {
    let there = path.ancestors().find(|p| p.symlink_metadata().is_ok())?;
    let real = String::from_utf8(sys::real_path(there).ok()?).ok()?;
    let rest = path.strip_prefix(there).ok()?.to_str()?;
    let full = if rest.is_empty() { real } else { format!("{real}/{rest}") };
    Some(full.strip_prefix(VOLUME)?.trim_start_matches('/').to_string())
}

fn is_project(dir: &Path) -> bool {
    dir.join(".git").exists()
}

/// Whether everything below a folder can be put down to whoever works in it.
/// Not so for home, system folders, or a folder full of separate projects.
fn is_too_broad(dir: &Path, home: &Path) -> bool {
    // As they really are, so that links and letter case make no difference.
    let real = |p: &Path| on_volume(p).map(|rel| Path::new("/").join(rel));
    let (Some(dir), Some(home)) = (real(dir), real(home)) else { return true };
    if home.starts_with(&dir) {
        return true;
    }
    if let Ok(inside) = dir.strip_prefix(&home) {
        let ordinary = ["Library", "Desktop", "Documents", "Downloads", "Pictures", "Movies", "Music", "Public", "Applications"];
        let name = inside.iter().next().and_then(|n| n.to_str()).unwrap_or_default();
        let at_top = inside.components().count() == 1;
        return name == "Library"
            || (at_top && (ordinary.contains(&name) || name.starts_with('.')) && !is_project(&dir))
            || (!is_project(&dir) && holds_projects(&dir));
    }
    let depth = dir.components().count() - 1;
    let below = |top: &str| dir.starts_with(top);
    // `/private/var/folders/ab/xyz/T` is one user's temporary folder.
    let in_temp = below("/private/var/folders") && depth > 6 && dir.iter().nth(6).is_some_and(|n| n == "T");
    depth <= 2 && !is_project(&dir)
        || depth <= 1
        || (["/System", "/Library", "/Applications", "/private/var", "/private/etc", "/usr", "/opt"].into_iter().any(below) && !in_temp)
        || (!is_project(&dir) && holds_projects(&dir))
}

fn holds_projects(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| entries.flatten().take(1000).any(|e| is_project(&e.path())))
}

pub fn repository(dir: &Path, home: &Path) -> Option<PathBuf> {
    dir.ancestors().take_while(|d| !home.starts_with(d)).find(|d| is_project(d)).map(Into::into)
}

/// The repository around the working directory, or else the directory itself.
pub fn project(cwd: &Path, home: &Path) -> Option<String> {
    let around = repository(cwd, home);
    let dir = around.as_deref().unwrap_or(cwd);
    (!dir.as_os_str().is_empty() && !is_too_broad(dir, home)).then(|| on_volume(dir)).flatten()
}

/// Whether a shell command returns while something it started keeps going.
pub fn leaves_something_running(command: &str) -> bool {
    let c = command.trim_end();
    c.contains("nohup ") || c.contains("& disown") || (c.ends_with('&') && !c.ends_with("&&"))
}

/// Where common tools keep downloads and builds without being told to. Paths
/// are below home unless they start with a slash.
const TOOL_FOLDERS: [(&[&str], &[&str]); 15] = [
    (&["cargo", "rustup"], &[".cargo", ".rustup"]),
    (&["pnpm", "pnpx"], &["Library/pnpm", "Library/Caches/pnpm", ".local/share/pnpm"]),
    (&["npm", "npx"], &[".npm"]),
    (&["yarn"], &["Library/Caches/Yarn", ".yarn"]),
    (&["bun", "bunx"], &[".bun"]),
    (&["uv", "uvx"], &[".cache/uv", ".local/share/uv"]),
    (&["pip", "pip3"], &["Library/Caches/pip"]),
    (&["brew"], &["/opt/homebrew", "Library/Caches/Homebrew"]),
    (&["go"], &["go", "Library/Caches/go-build"]),
    (&["playwright"], &["Library/Caches/ms-playwright"]),
    (&["xcodebuild", "swift"], &["Library/Developer", "Library/Caches/org.swift.swiftpm"]),
    (&["docker"], &["Library/Containers/com.docker.docker", ".orbstack", ".colima"]),
    (&["gradle", "gradlew", "mvn"], &[".gradle", ".m2"]),
    (&["ollama"], &[".ollama"]),
    (&["hf", "huggingface-cli"], &[".cache/huggingface"]),
];

/// The folders of the tools a command runs. Only the first word of each part
/// counts, and what a runner like `npx` starts, so that searching for the word
/// "cargo" claims nothing.
fn tool_folders<'a>(command: &'a str, home: &'a Path) -> impl Iterator<Item = PathBuf> + 'a {
    let names = |part: &'a str| {
        let words = part.split_whitespace().skip_while(|w| w.contains('=') || ["sudo", "env", "time", "nohup", "exec"].contains(w));
        let mut words = words.map(|w| w.rsplit('/').next().unwrap_or(w));
        let first = words.next();
        let runs_another = first.is_some_and(|w| ["npx", "pnpx", "bunx", "uvx", "pnpm", "bun", "yarn", "uv"].contains(&w));
        first.into_iter().chain(words.take(if runs_another { 3 } else { 0 }))
    };
    command
        .split(['\n', ';', '&', '|', '('])
        .flat_map(names)
        .flat_map(|name| TOOL_FOLDERS.iter().filter(move |(tools, _)| tools.contains(&name)))
        .flat_map(|(_, folders)| folders.iter())
        .map(|folder| home.join(folder))
}

/// What a shell command says about where it works. A rough reading: whatever
/// it misses only counts as unsure.
#[derive(Debug, Default)]
pub struct Reading {
    /// Places it is expected to write to.
    pub writes: Vec<Target>,
    /// Existing places it mentions, perhaps only to read them.
    pub mentions: Vec<Target>,
}

/// The command without the text it passes along in `<<END` blocks.
fn without_heredocs(command: &str) -> String {
    let mut end: Option<String> = None;
    let keep = |line: &&str| {
        if let Some(word) = &end {
            if line.trim() == word {
                end = None;
            }
            return false;
        }
        let word = line.split_once("<<").filter(|(_, rest)| !rest.starts_with('<')).map(|(_, rest)| {
            let quoted = rest.trim_start_matches(['-', ' ']);
            quoted.trim_start_matches(['\'', '"', '\\']).chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect::<String>()
        });
        end = word.filter(|w| !w.is_empty());
        true
    };
    command.lines().filter(keep).collect::<Vec<_>>().join("\n")
}

pub fn reading(command: &str, cwd: &Path, home: &Path) -> Reading {
    const MAX: usize = 32;
    let command = without_heredocs(&command.replace("${HOME}", "~").replace("$HOME", "~"));
    let mut found = Reading::default();
    let add = |list: &mut Vec<Target>, path: Option<String>, reach: Reach| {
        if let Some(target) = path.map(|path| Target { path, reach }).filter(|t| list.len() < MAX && !list.contains(t)) {
            list.push(target);
        }
    };
    let mut dir = cwd.to_path_buf();
    for part in command.split(['\n', ';', '&', '|', '(', ')']) {
        let mut words = part.split(|c: char| c.is_whitespace() || "<>\"'`=,".contains(c)).filter(|w| !w.is_empty()).peekable();
        let moves = words.next_if(|w| ["cd", "pushd"].contains(w)).is_some();
        for (i, word) in words.enumerate() {
            let is_path = word.contains('/') || word == ".." || word == "~" || (moves && i == 0);
            if !is_path || word.contains("://") || word.contains(['$', '*', '?', '{']) {
                continue;
            }
            let path = tidy(&match word.strip_prefix("~").filter(|rest| rest.is_empty() || rest.starts_with('/')) {
                Some(rest) => home.join(rest.trim_start_matches('/')),
                None => dir.join(word),
            });
            if moves && i == 0 && path.is_dir() {
                add(&mut found.writes, project(&path, home), Reach::Whole);
                dir = path;
                continue;
            }
            let Some(parent) = path.parent() else { continue };
            if path.symlink_metadata().is_ok() {
                let (place, reach) = match path.is_dir() {
                    true if !is_too_broad(&path, home) => (path.as_path(), Reach::Whole),
                    true => (path.as_path(), Reach::Loose),
                    false => (parent, Reach::Loose),
                };
                add(&mut found.mentions, on_volume(place), reach);
                continue;
            }
            // Something it may create: a file lands in the folder around it, a
            // new folder shows up under its first missing name.
            if parent.is_dir() {
                add(&mut found.writes, on_volume(parent).filter(|p| !p.is_empty()), Reach::Loose);
            }
            let first_missing = path.ancestors().find(|p| p.parent().is_some_and(Path::is_dir));
            add(&mut found.writes, first_missing.and_then(on_volume), Reach::Whole);
        }
    }
    for path in tool_folders(&command, home).filter(|p| p.is_dir()) {
        add(&mut found.writes, on_volume(&path), Reach::Cache);
    }
    found
}

/// Resolves `.` and `..` by name, which also works for missing paths.
fn tidy(path: &Path) -> PathBuf {
    path.components().fold(PathBuf::new(), |mut out, part| {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
        out
    })
}
