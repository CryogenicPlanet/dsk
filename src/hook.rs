//! `dsk hook <agent>`: called by coding agents around every command, so it
//! must be quick, silent when there is nothing to say, and never fail the
//! command. Nothing it prints approves or blocks one.

use crate::client;
use crate::daemon::{Paths, VOLUME};
use crate::error::{Context, Result};
use crate::ledger::{Target, Who};
use crate::proto::{Note, Request, Response};
use crate::render::{nice, size};
use crate::sys;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Agent {
    Claude,
    Codex,
    Antigravity,
    Pi,
}

impl Agent {
    pub const ALL: [Agent; 4] = [Agent::Claude, Agent::Codex, Agent::Antigravity, Agent::Pi];

    pub fn id(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Antigravity => "antigravity",
            Agent::Pi => "pi",
        }
    }

    /// The variables that name the session inside an agent's own commands.
    const SESSION_VARIABLES: [&str; 4] =
        ["ANTIGRAVITY_ROOT_CONVERSATION_ID", "ANTIGRAVITY_CONVERSATION_ID", "CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID"];

    /// The session this command runs in. Claude Code comes last because it is
    /// the one that most often starts the others, which then see both.
    pub fn current_session() -> Option<String> {
        Self::sessions_around().next()
    }

    fn sessions_around() -> impl Iterator<Item = String> {
        Self::SESSION_VARIABLES.iter().filter_map(|v| std::env::var(v).ok()).filter(|id| !id.is_empty())
    }
}

/// What Claude Code and Codex send, and our Pi extension imitates. Fields that
/// do not matter here are ignored on purpose: new versions add more.
#[derive(Deserialize)]
struct ClaudeInput {
    session_id: String,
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
    Begin { action: String, command: String, dir: PathBuf },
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
        let event = match i.hook_event_name.as_str() {
            "SessionStart" => Event::Start,
            "PreToolUse" => Event::Begin { action: i.tool_use_id, command: string(&i.tool_input, "command"), dir: i.cwd.clone() },
            "PostToolUse" | "PostToolUseFailure" => Event::End { action: i.tool_use_id },
            "Stop" | "Interrupt" => Event::Stop { background: !i.background_tasks.is_empty() },
            _ => Event::Other,
        };
        return Ok(Call { session: i.session_id, cwd: i.cwd, scratch: i.scratchpad_dir, event, name: i.hook_event_name });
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
            Event::Begin { action, command: string(&args, "CommandLine"), dir }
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
        (Agent::Claude | Agent::Codex, text) => {
            text.map(|t| json!({"hookSpecificOutput": {"hookEventName": name, "additionalContext": t}}).to_string())
        }
        (Agent::Antigravity, Some(t)) => Some(json!({"injectSteps": [{"systemMessage": {"systemMessage": t}}]}).to_string()),
        // It wants an object every time. An empty one means no opinion.
        (Agent::Antigravity, None) => Some("{}".into()),
        (Agent::Pi, text) => text,
    }
}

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
        parent: Agent::sessions_around().find(|id| *id != call.session),
        project: project(&call.cwd, &home),
        scratch: call.scratch.as_deref().and_then(on_volume),
    };
    let note = |action: String| match client::tell(&Request::End { session: call.session.clone(), action, note: true }) {
        Some(Response::Note(n)) => Some(wording(agent, &call.session, &n)),
        _ => None,
    };
    let said = match call.event {
        Event::Start => {
            client::start_if_stopped(&Paths::from_env())?;
            client::tell(&Request::Seen { who: who() });
            let look = look(agent, &session);
            Some(format!("dsk records the disk space this session adds. {look} shows how much, and where."))
        }
        Event::Begin { action, command, dir } => {
            client::tell(&Request::Begin { who: who(), action, targets: targets(&command, &dir, &home) });
            None
        }
        // Antigravity shows the agent nothing after a tool, only before the
        // next model call, so the note has to wait for that.
        Event::End { action } if agent == Agent::Antigravity => {
            client::tell(&Request::End { session, action, note: false });
            None
        }
        Event::End { action } => note(action),
        Event::Listening => note(String::new()),
        Event::Stop { background } => {
            client::tell(&Request::Idle { session, background });
            None
        }
        Event::Other => None,
    };
    if let Some(line) = answer(agent, &call.name, said) {
        println!("{line}");
    }
    Ok(())
}

/// The command that shows a session. Pi gives its commands no id to look up.
fn look(agent: Agent, session: &str) -> String {
    if agent == Agent::Pi { format!("`dsk session {session}`") } else { "`dsk session`".into() }
}

fn wording(agent: Agent, session: &str, n: &Note) -> String {
    let places: Vec<String> = n.places.iter().map(|p| format!("{} in {}", size(p.bytes), printable(&nice(&p.path)))).collect();
    let look = look(agent, session);
    format!(
        "dsk: this session's commands added about {} of disk space since the last note, mostly {}. It now holds {}, and {} is free. \
         Delete what you created and no longer need; {look} lists it.",
        size(n.added),
        places.join(", "),
        size(n.holds),
        size(n.free)
    )
}

/// Folder names go into the agent's context, so they must stay names.
fn printable(path: &str) -> String {
    path.chars().filter(|c| !c.is_control()).take(200).collect()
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
    let shared = ["/tmp", "/private/tmp", "/var", "/private/var", "/opt", "/usr", "/Applications", "/Volumes"];
    let direct_in_home = ["Library", "Desktop", "Documents", "Downloads", ".cache", ".config", ".local"];
    home.starts_with(dir)
        || shared.iter().any(|s| dir == Path::new(s))
        || direct_in_home.iter().any(|d| dir == home.join(d))
        || dir.starts_with(home.join("Library"))
        || is_temp_root(dir)
        || (!is_project(dir) && holds_projects(dir))
}

/// `/var/folders/ab/xyz/T`, which every program shares, and what is above it.
fn is_temp_root(dir: &Path) -> bool {
    dir.strip_prefix("/private").map_or(dir.strip_prefix("/var/folders"), |d| d.strip_prefix("var/folders")).is_ok_and(|d| d.components().count() <= 3)
}

fn holds_projects(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| entries.flatten().take(1000).any(|e| is_project(&e.path())))
}

/// The repository around the working directory, or else the directory itself.
fn project(cwd: &Path, home: &Path) -> Option<String> {
    let around = cwd.ancestors().take_while(|d| !home.starts_with(d)).find(|d| is_project(d));
    let dir = around.unwrap_or(cwd);
    (!dir.as_os_str().is_empty() && !is_too_broad(dir, home)).then(|| on_volume(dir)).flatten()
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

/// Folders outside the project that a shell command names, or that its tools
/// are known to fill. A rough reading: missing one only means its growth counts
/// as unsure.
pub fn targets(command: &str, cwd: &Path, home: &Path) -> Vec<Target> {
    const MAX: usize = 32;
    let command = command.replace("${HOME}", "~").replace("$HOME", "~");
    let mut found: Vec<Target> = Vec::new();
    let words = command
        .split(|c: char| c.is_whitespace() || ";&|()<>\"'`=,".contains(c))
        .filter(|w| w.contains('/') && !w.contains("://") && !w.contains(['$', '*', '?', '{']))
        .take(MAX);
    for word in words {
        let path = match word.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => cwd.join(word),
        };
        for target in target(&tidy(&path), home) {
            if !found.contains(&target) {
                found.push(target);
            }
        }
    }
    for path in tool_folders(&command, home).filter(|p| p.is_dir()).filter_map(|p| on_volume(&p)) {
        let target = Target { path, exact: false };
        if !found.contains(&target) {
            found.push(target);
        }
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

fn target(path: &Path, home: &Path) -> Vec<Target> {
    let exact = |dir: &Path| on_volume(dir).map(|path| Target { path, exact: true });
    let whole = |dir: &Path| on_volume(dir).map(|path| Target { path, exact: false });
    if path.is_dir() {
        return if is_too_broad(path, home) { exact(path) } else { whole(path) }.into_iter().collect();
    }
    // A file, or something the command may create: a loose file lands in the
    // folder that exists, a new folder shows up under its first missing name.
    let Some(there) = path.ancestors().skip(1).find(|p| p.is_dir()) else { return Vec::new() };
    let first_missing = path.ancestors().find(|p| p.parent() == Some(there)).filter(|p| !p.exists());
    exact(there).into_iter().chain(first_missing.and_then(whole)).collect()
}
