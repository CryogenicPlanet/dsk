//! `dsk hook claude`: called by Claude Code around every command, so it must
//! be quick, silent when there is nothing to say, and never fail the command.

use crate::client;
use crate::daemon::{Paths, VOLUME};
use crate::error::{Context, Error, Result};
use crate::ledger::{Target, Who};
use crate::proto::{Note, Request, Response};
use crate::render::{nice, size};
use crate::sys;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The part of Claude Code's hook input that matters here. Other fields are
/// ignored on purpose: new versions add more.
#[derive(Deserialize)]
struct Input {
    session_id: String,
    hook_event_name: String,
    #[serde(default)]
    cwd: PathBuf,
    scratchpad_dir: Option<PathBuf>,
    tool_use_id: Option<String>,
    #[serde(default)]
    tool_input: Value,
    #[serde(default)]
    background_tasks: Vec<Value>,
}

pub fn run() -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).context("reading the hook input")?;
    let input: Input = serde_json::from_str(&text)?;
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let who = || Who {
        session: input.session_id.clone(),
        agent: "claude".into(),
        cwd: on_volume(&input.cwd).unwrap_or_default(),
        project: project(&input.cwd, &home),
        scratch: input.scratchpad_dir.as_deref().and_then(on_volume),
    };
    let session = input.session_id.clone();
    let action = input.tool_use_id.clone().unwrap_or_default();
    let context = match input.hook_event_name.as_str() {
        "SessionStart" => {
            client::start_if_stopped(&Paths::from_env())?;
            client::tell(&Request::Seen { who: who() });
            Some("dsk records the disk space this session adds. `dsk session` shows how much, and where.".to_string())
        }
        "PreToolUse" => {
            let command = input.tool_input.get("command").and_then(Value::as_str).unwrap_or_default();
            client::tell(&Request::Begin { who: who(), action, targets: targets(command, &input.cwd, &home) });
            None
        }
        "PostToolUse" | "PostToolUseFailure" => match client::tell(&Request::End { session, action }) {
            Some(Response::Note(n)) => Some(wording(&n)),
            _ => None,
        },
        "Stop" => {
            client::tell(&Request::Idle { session, background: !input.background_tasks.is_empty() });
            None
        }
        _ => None,
    };
    if let Some(context) = context {
        println!("{}", json!({"hookSpecificOutput": {"hookEventName": input.hook_event_name, "additionalContext": context}}));
    }
    Ok(())
}

fn wording(n: &Note) -> String {
    let places: Vec<String> = n.places.iter().map(|p| format!("{} in {}", size(p.bytes), printable(&nice(&p.path)))).collect();
    format!(
        "dsk: this session's commands added about {} of disk space since the last note, mostly {}. It now holds {}, and {} is free. \
         Delete what you created and no longer need; `dsk session` lists it.",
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

/// Folders outside the project that a shell command names. A rough reading:
/// missing one only means its growth counts as unsure.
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

const EVENTS: [(&str, Option<&str>, u32); 5] = [
    ("SessionStart", None, 5),
    ("PreToolUse", Some("Bash"), 5),
    ("PostToolUse", Some("Bash"), 10),
    ("PostToolUseFailure", Some("Bash"), 10),
    ("Stop", None, 5),
];

fn is_ours(hook: &Value) -> bool {
    hook.get("command").and_then(Value::as_str).is_some_and(|c| c.ends_with(" hook claude 2>/dev/null || true"))
}

/// Adds our hooks to Claude Code settings, or takes them out. Everything else
/// stays as it is; running it twice changes nothing.
pub fn edit_settings(settings: &mut Map<String, Value>, exe: &str, install: bool) -> Result<()> {
    let bad = || Error::Usage("the hooks in Claude Code's settings.json have an unexpected shape, so nothing was changed".into());
    let hooks = settings.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(bad)?;
    for groups in hooks.values_mut() {
        let groups = groups.as_array_mut().ok_or_else(bad)?;
        groups.retain_mut(|group| match group.get_mut("hooks").and_then(Value::as_array_mut) {
            Some(list) if list.iter().any(is_ours) => {
                list.retain(|h| !is_ours(h));
                !list.is_empty()
            }
            _ => true,
        });
    }
    if install {
        let command = format!("'{}' hook claude 2>/dev/null || true", exe.replace('\'', r"'\''"));
        for (event, matcher, timeout) in EVENTS {
            let mut group = Map::new();
            if let Some(matcher) = matcher {
                group.insert("matcher".into(), matcher.into());
            }
            group.insert("hooks".into(), json!([{"type": "command", "command": command, "timeout": timeout}]));
            let groups = hooks.entry(event).or_insert_with(|| json!([]));
            groups.as_array_mut().ok_or_else(bad)?.push(Value::Object(group));
        }
    }
    hooks.retain(|_, groups| groups.as_array().is_none_or(|g| !g.is_empty()));
    if hooks.is_empty() {
        settings.shift_remove("hooks");
    }
    Ok(())
}

/// Installs the hooks for every Claude Code session of this user.
pub fn setup(install: bool) -> Result<()> {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".claude")
    });
    if !dir.is_dir() {
        return Err(Error::Usage(format!("Claude Code is not set up here: {} does not exist", dir.display())));
    }
    let link = dir.join("settings.json");
    // Follow a link, so a settings file kept in a dotfiles folder stays there.
    let path = link.canonicalize().unwrap_or(link);
    let old = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "{}".into(),
        Err(e) => return Err(e).context(path.display().to_string()),
    };
    let mut settings: Map<String, Value> = serde_json::from_str(&old)?;
    let exe = std::env::current_exe().context("finding the dsk binary")?;
    edit_settings(&mut settings, &exe.to_string_lossy(), install)?;
    let new = serde_json::to_string_pretty(&settings)? + if old.ends_with('\n') { "\n" } else { "" };
    if new == old {
        println!("nothing to change in {}", nice(&path.to_string_lossy()));
        return Ok(());
    }
    let what = || format!("writing {}", path.display());
    let tmp = path.with_extension("json.dsk-tmp");
    std::fs::write(&tmp, new).context(what())?;
    if let Ok(meta) = std::fs::metadata(&path) {
        std::fs::set_permissions(&tmp, meta.permissions()).context(what())?;
    }
    std::fs::rename(&tmp, &path).context(what())?;
    let done = if install { "Added the dsk hooks to" } else { "Removed the dsk hooks from" };
    println!("{done} {}.", nice(&path.to_string_lossy()));
    Ok(())
}
