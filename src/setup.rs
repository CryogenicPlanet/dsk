//! `dsk setup`: adds our hooks to each coding agent's own configuration.

use crate::error::{Context, Error, Result};
use crate::hook::Agent;
use crate::render::nice;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const PI_EXTENSION: &str = include_str!("pi-extension.ts");
const NAME: &str = "dsk";

fn command(exe: &str, agent: Agent) -> String {
    format!("'{}'{}", exe.replace('\'', r"'\''"), arguments(agent))
}

/// Ends every command of ours, wherever dsk is installed. The `|| true` keeps
/// an uninstalled dsk from failing anything.
fn arguments(agent: Agent) -> String {
    format!(" hook {} 2>/dev/null || true", agent.id())
}

/// Event, tools it is limited to, and timeout in seconds.
type Events = &'static [(&'static str, Option<&'static str>, u32)];

const CLAUDE: Events = &[
    ("SessionStart", None, 5),
    ("PreToolUse", Some("Bash"), 5),
    ("PostToolUse", Some("Bash"), 10),
    ("PostToolUseFailure", Some("Bash"), 10),
    ("Stop", None, 5),
];
/// Codex reports failed commands as `PostToolUse` too, and allows `Interrupt`
/// three seconds at most.
const CODEX: Events = &[
    ("SessionStart", None, 5),
    ("PreToolUse", Some("^Bash$"), 5),
    ("PostToolUse", Some("^Bash$"), 10),
    ("Stop", None, 5),
    ("Interrupt", None, 3),
];
const ANTIGRAVITY: Events = &[
    ("SessionStart", None, 5),
    ("PreToolUse", Some("run_command"), 5),
    ("PostToolUse", Some("run_command"), 10),
    ("PreInvocation", None, 10),
    ("Stop", None, 5),
];

fn handler(exe: &str, agent: Agent, timeout: u32) -> Value {
    json!({"type": "command", "command": command(exe, agent), "timeout": timeout})
}

/// Edits the shape Claude Code and Codex share. Everything else in it stays as
/// it is, in the same order, and doing it twice changes nothing.
pub fn edit_shared(file: &mut Map<String, Value>, exe: &str, agent: Agent, install: bool) -> Result<()> {
    let bad = || Error::Usage(format!("the hooks for {} have an unexpected shape, so nothing was changed", agent.id()));
    let events = if agent == Agent::Codex { CODEX } else { CLAUDE };
    let ours = arguments(agent);
    let is_ours = |h: &Value| h.get("command").and_then(Value::as_str).is_some_and(|c| c.ends_with(&ours));
    let hooks = file.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(bad)?;
    for groups in hooks.values_mut() {
        groups.as_array_mut().ok_or_else(bad)?.retain_mut(|group| match group.get_mut("hooks").and_then(Value::as_array_mut) {
            Some(list) if list.iter().any(is_ours) => {
                list.retain(|h| !is_ours(h));
                !list.is_empty()
            }
            _ => true,
        });
    }
    if install {
        for (event, matcher, timeout) in events {
            let mut group = Map::new();
            if let Some(matcher) = matcher {
                group.insert("matcher".into(), (*matcher).into());
            }
            group.insert("hooks".into(), json!([handler(exe, agent, *timeout)]));
            let groups = hooks.entry(*event).or_insert_with(|| json!([]));
            groups.as_array_mut().ok_or_else(bad)?.push(Value::Object(group));
        }
    }
    let added_empty = |event: &String| events.iter().any(|(e, _, _)| e == event);
    hooks.retain(|event, groups| !(added_empty(event) && groups.as_array().is_some_and(Vec::is_empty)));
    if hooks.is_empty() && !install {
        file.shift_remove("hooks");
    }
    Ok(())
}

/// Antigravity keeps each tool's hooks under a name of its own.
pub fn edit_antigravity(file: &mut Map<String, Value>, exe: &str, install: bool) {
    if !install {
        file.shift_remove(NAME);
        return;
    }
    let events: Map<String, Value> = ANTIGRAVITY
        .iter()
        .map(|(event, matcher, timeout)| {
            let handler = handler(exe, Agent::Antigravity, *timeout);
            let entry = match matcher {
                Some(matcher) => json!([{"matcher": matcher, "hooks": [handler]}]),
                None => json!([handler]),
            };
            ((*event).to_string(), entry)
        })
        .collect();
    file.insert(NAME.into(), Value::Object(events));
}

/// The indentation a JSON file already uses.
fn indent(text: &str) -> &str {
    let line = text.lines().nth(1).unwrap_or_default();
    let width = line.len() - line.trim_start().len();
    if width == 0 { "  " } else { &line[..width] }
}

pub fn rewrite(old: &str, edit: impl FnOnce(&mut Map<String, Value>) -> Result<()>) -> Result<String> {
    let mut file: Map<String, Value> = if old.trim().is_empty() { Map::new() } else { serde_json::from_str(old)? };
    edit(&mut file)?;
    let mut out = Vec::new();
    let format = serde_json::ser::PrettyFormatter::with_indent(indent(old).as_bytes());
    file.serialize(&mut serde_json::Serializer::with_formatter(&mut out, format))?;
    if old.ends_with('\n') {
        out.push(b'\n');
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Replaces a file in one step, keeping its permissions. Returns whether it
/// had to change.
fn replace(path: &Path, old: Option<&str>, new: &str) -> Result<bool> {
    if old == Some(new) {
        return Ok(false);
    }
    let what = || format!("writing {}", path.display());
    let tmp = path.with_extension("dsk-tmp");
    std::fs::write(&tmp, new).context(what())?;
    if let Ok(meta) = std::fs::metadata(path) {
        std::fs::set_permissions(&tmp, meta.permissions()).context(what())?;
    }
    std::fs::rename(&tmp, path).context(what())?;
    Ok(true)
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context(path.display().to_string()),
    }
}

/// The files to edit for an agent. Empty when it is not installed.
fn files(agent: Agent, home: &Path) -> Vec<PathBuf> {
    let from = |variable: &str, default: &str| std::env::var_os(variable).map_or_else(|| home.join(default), PathBuf::from);
    let inside = |dir: PathBuf, file: &str| if dir.is_dir() { vec![dir.join(file)] } else { Vec::new() };
    match agent {
        Agent::Claude => inside(from("CLAUDE_CONFIG_DIR", ".claude"), "settings.json"),
        Agent::Codex => inside(from("CODEX_HOME", ".codex"), "hooks.json"),
        Agent::Pi => inside(from("PI_CODING_AGENT_DIR", ".pi/agent"), "extensions/dsk.ts"),
        // T3 Code runs Antigravity with a configuration folder per account.
        Agent::Antigravity => {
            let accounts = std::fs::read_dir(home.join(".t3/userdata/providers/antigravity")).into_iter().flatten().flatten();
            std::iter::once(home.join(".gemini"))
                .chain(accounts.map(|a| a.path()))
                .flat_map(|dir| inside(dir.join("config"), "hooks.json"))
                .collect()
        }
    }
}

fn edit(agent: Agent, path: &Path, exe: &str, install: bool) -> Result<bool> {
    // Follow a link, so a file kept in a dotfiles folder stays there.
    let path = &path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let old = read(path)?;
    if agent == Agent::Pi {
        if !install {
            return Ok(old.is_some() && std::fs::remove_file(path).context(path.display().to_string()).map(|()| true)?);
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).context(dir.display().to_string())?;
        }
        let quoted = serde_json::to_string(exe)?;
        return replace(path, old.as_deref(), &PI_EXTENSION.replace("\"__DSK__\"", &quoted));
    }
    if old.is_none() && !install {
        return Ok(false);
    }
    let new = rewrite(old.as_deref().unwrap_or("{}"), |file| match agent {
        Agent::Antigravity => {
            edit_antigravity(file, exe, install);
            Ok(())
        }
        _ => edit_shared(file, exe, agent, install),
    })?;
    replace(path, old.as_deref(), &new)
}

/// Installs or removes the hooks, for the agents asked for or all that are set
/// up on this Mac. One agent's trouble does not stop the others.
pub fn run(only: &[Agent], install: bool) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let exe = std::env::current_exe().context("finding the dsk binary")?.to_string_lossy().into_owned();
    let mut failed = None;
    let mut found = false;
    for agent in Agent::ALL.into_iter().filter(|a| only.is_empty() || only.contains(a)) {
        let files = files(agent, &home);
        if files.is_empty() && only.contains(&agent) {
            println!("{:<12} not set up on this Mac", agent.id());
        }
        for path in files {
            found = true;
            let shown = nice(&path.to_string_lossy());
            match edit(agent, &path, &exe, install) {
                Ok(changed) => {
                    let done = match (changed, install) {
                        (true, true) => "added hooks to",
                        (true, false) => "removed hooks from",
                        (false, true) => "already up to date in",
                        (false, false) => "nothing to remove from",
                    };
                    println!("{:<12} {done} {shown}", agent.id());
                    if agent == Agent::Codex && changed && install {
                        println!("{:<12} Codex skips new hooks until you approve them: open codex and run /hooks", "");
                    }
                }
                Err(e) => {
                    println!("{:<12} {e}", agent.id());
                    failed = Some(Error::Usage("some hooks were not changed".into()));
                }
            }
        }
    }
    if !found && only.is_empty() {
        println!("found none of the agents dsk knows: Claude Code, Codex, Antigravity, Pi");
    }
    failed.map_or(Ok(()), Err)
}
