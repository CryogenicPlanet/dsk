//! `dsk setup`: adds our hooks and skill to each coding agent's own configuration.

use crate::error::{Context, Error, Result};
use crate::hook::Agent;
use crate::pick::{Item, pick};
use crate::render::{bad, bold, dim, good, nice};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::io::{ErrorKind, IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const PI_EXTENSION: &str = include_str!("pi-extension.ts");
const OPENCODE_PLUGIN: &str = include_str!("opencode-plugin.ts");
/// Something `dsk setup` can set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    /// Gets hooks and the skill.
    Tracked(Agent),
    /// Gets the skill only: its id, its name, the folder that shows it is
    /// installed, and where it reads skills. Folders are below the home folder,
    /// as listed in `src/agents/definitions.ts` of github.com/vercel-labs/skills.
    /// Then what else shows it, as in `signs`.
    Taught([&'static str; 4], &'static [&'static str]),
}

const HARNESSES: &[Harness] = &[
    Harness::Tracked(Agent::Claude),
    Harness::Tracked(Agent::Codex),
    Harness::Tracked(Agent::OpenCode),
    Harness::Tracked(Agent::Cursor),
    Harness::Tracked(Agent::Copilot),
    Harness::Tracked(Agent::Droid),
    Harness::Tracked(Agent::Antigravity),
    Harness::Tracked(Agent::Pi),
    Harness::Taught(["amp", "Amp", ".config/amp", ".config/agents/skills"], &["amp"]),
    Harness::Taught(["augment", "Augment", ".augment", ".augment/skills"], &["auggie", "augment.vscode-augment"]),
    Harness::Taught(["cline", "Cline", ".cline", ".cline/skills"], &["cline", "saoudrizwan.claude-dev"]),
    Harness::Taught(["continue", "Continue", ".continue", ".continue/skills"], &["cn", "continue.continue"]),
    Harness::Taught(["crush", "Crush", ".config/crush", ".config/crush/skills"], &["crush"]),
    Harness::Taught(["goose", "Goose", ".config/goose", ".config/goose/skills"], &["goose", "Goose.app"]),
    Harness::Taught(["grok", "Grok Build", ".grok", ".grok/skills"], &["grok"]),
    Harness::Taught(["hermes", "Hermes Agent", ".hermes", ".hermes/skills"], &["hermes"]),
    Harness::Taught(["junie", "Junie", ".junie", ".junie/skills"], &["junie"]),
    Harness::Taught(["kilo", "Kilo Code", ".kilo", ".kilo/skills"], &["kilo", "kilocode.kilo-code"]),
    Harness::Taught(["kiro", "Kiro", ".kiro", ".kiro/skills"], &["kiro", "kiro-cli", "Kiro.app"]),
    Harness::Taught(["openclaw", "OpenClaw", ".openclaw", ".openclaw/skills"], &["openclaw", "OpenClaw.app"]),
    Harness::Taught(["openhands", "OpenHands", ".openhands", ".openhands/skills"], &["openhands"]),
    Harness::Taught(["qwen", "Qwen Code", ".qwen", ".qwen/skills"], &["qwen"]),
    Harness::Taught(["roo", "Roo Code", ".roo", ".roo/skills"], &["rooveterinaryinc.roo-cline"]),
    Harness::Taught(["trae", "Trae", ".trae", ".trae/skills"], &["trae", "Trae.app"]),
    Harness::Taught(["windsurf", "Windsurf", ".codeium/windsurf", ".codeium/windsurf/skills"], &["windsurf", "Windsurf.app"]),
];

impl clap::ValueEnum for Harness {
    fn value_variants<'a>() -> &'a [Self] {
        HARNESSES
    }
    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(self.id().into())
    }
}

impl Harness {
    pub fn id(self) -> &'static str {
        match self {
            Harness::Tracked(agent) => agent.id(),
            Harness::Taught([id, ..], _) => id,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Harness::Tracked(agent) => agent.name(),
            Harness::Taught([_, name, ..], _) => name,
        }
    }

    /// Where its configuration is, with the skill file for each. Empty when it
    /// is not installed.
    fn places(self, home: &Path) -> Vec<(PathBuf, PathBuf)> {
        match self {
            Harness::Tracked(agent) => folders(agent, home).into_iter().map(|f| (f.clone(), f.join("skills").join(SKILL_FILE))).collect(),
            Harness::Taught([_, _, folder, skills], _) => {
                let place = (below(home, folder), below(home, skills).join(SKILL_FILE));
                if place.0.is_dir() { vec![place] } else { Vec::new() }
            }
        }
    }
}

impl Harness {
    /// Its programs, apps and editor extensions. Other tools leave settings for
    /// agents that aren't installed, so a folder alone doesn't show that these
    /// are. The rest come bundled in too many ways to look for.
    fn signs(self) -> &'static [&'static str] {
        match self {
            Harness::Taught(_, signs) => signs,
            Harness::Tracked(Agent::OpenCode) => &["opencode", "OpenCode.app"],
            Harness::Tracked(Agent::Cursor) => &["cursor-agent", "Cursor.app"],
            Harness::Tracked(Agent::Copilot) => &["copilot"],
            Harness::Tracked(Agent::Droid) => &["droid", "Factory.app"],
            Harness::Tracked(_) => &[],
        }
    }

    fn is_installed(self, home: &Path) -> bool {
        !self.places(home).is_empty() && (self.signs().is_empty() || self.signs().iter().any(|sign| is_here(sign, home)))
    }
}

/// Looks for an app, for an editor extension such as `continue.continue`, or
/// for a program, also where installers put one before a new terminal finds it.
pub fn is_here(sign: &str, home: &Path) -> bool {
    if sign.ends_with(".app") {
        return [Path::new("/Applications"), &home.join("Applications")].iter().any(|d| d.join(sign).is_dir());
    }
    if sign.contains('.') {
        let named = |e: std::fs::DirEntry| e.file_name().to_string_lossy().to_lowercase().starts_with(&format!("{sign}-"));
        let editors = [".vscode", ".vscode-insiders", ".cursor", ".windsurf"].iter().map(|e| home.join(e).join("extensions"));
        return editors.filter_map(|d| std::fs::read_dir(d).ok()).flatten().flatten().any(named);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let usual = [".local/bin", ".bun/bin", ".opencode/bin"].iter().map(|d| home.join(d));
    let shared = ["/opt/homebrew/bin", "/usr/local/bin"].iter().map(PathBuf::from);
    std::env::split_paths(&path).chain(usual).chain(shared).any(|d| d.join(sign).is_file())
}

/// A folder in the home folder, or wherever `~/.config` was moved to.
fn below(home: &Path, folder: &str) -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty());
    match (folder.strip_prefix(".config/"), config) {
        (Some(rest), Some(config)) => PathBuf::from(config).join(rest),
        _ => home.join(folder),
    }
}

const SKILL: &str = include_str!("skill.md");
/// In every version of the skill, to tell it from one the user wrote.
const SKILL_MARK: &str = "<!-- Installed by `dsk setup`";
const NAME: &str = "dsk";

fn command(exe: &str, agent: Agent) -> String {
    format!("'{}'{}", exe.replace('\'', r"'\''"), arguments(agent))
}

/// Ends every command of ours, wherever dsk is installed. The last part keeps
/// an uninstalled dsk from failing anything. Antigravity wants an object.
fn arguments(agent: Agent) -> String {
    let otherwise = if agent == Agent::Antigravity { "echo '{}'" } else { "true" };
    format!(" hook {} 2>/dev/null || {otherwise}", agent.id())
}

/// Whether a command is one we wrote, and not another tool's that looks alike.
fn is_ours(handler: &Value, agent: Agent) -> bool {
    let command = handler.get("command").and_then(Value::as_str).unwrap_or_default();
    // The first version ended every agent's commands the same way.
    let program = [arguments(agent), format!(" hook {} 2>/dev/null || true", agent.id())].iter().find_map(|end| command.strip_suffix(end.as_str()));
    let quoted = program.and_then(|p| p.strip_prefix('\'')?.strip_suffix('\'')).map(|p| p.replace(r"'\''", ""));
    quoted.is_some_and(|p| !p.contains('\'') && Path::new(&p).file_name().is_some_and(|n| n == NAME))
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
/// Droid doesn't report failed commands. The end of the turn ends them.
const DROID: Events = &[
    ("SessionStart", None, 5),
    ("PreToolUse", Some("Execute"), 5),
    ("PostToolUse", Some("Execute"), 10),
    ("Stop", None, 5),
];
const CURSOR: Events = &[
    ("sessionStart", None, 5),
    ("preToolUse", Some("Shell"), 5),
    ("postToolUse", Some("Shell"), 10),
    ("postToolUseFailure", Some("Shell"), 10),
    ("stop", None, 5),
];
/// Copilot goes by its own name for a tool in some events, and by Claude Code's
/// in others.
const COPILOT: Events = &[
    ("SessionStart", None, 5),
    ("PreToolUse", Some("bash|Bash"), 5),
    ("PostToolUse", Some("bash|Bash"), 10),
    ("PostToolUseFailure", Some("bash|Bash"), 10),
    ("Stop", None, 5),
];

fn handler(exe: &str, agent: Agent, timeout: u32) -> Value {
    json!({"type": "command", "command": command(exe, agent), "timeout": timeout})
}

/// Edits the shape Claude Code, Codex and Droid share. Everything else in it stays as
/// it is, in the same order, and doing it twice changes nothing.
pub fn edit_shared(file: &mut Map<String, Value>, exe: &str, agent: Agent, install: bool) -> Result<()> {
    let bad = || Error::Usage(format!("the hooks for {} have an unexpected shape, so nothing was changed", agent.id()));
    let events = match agent {
        Agent::Codex => CODEX,
        Agent::Droid => DROID,
        _ => CLAUDE,
    };
    let is_ours = |h: &Value| is_ours(h, agent);
    let group = |matcher: &Option<&str>, timeout: u32| {
        let mut group = Map::new();
        if let Some(matcher) = matcher {
            group.insert("matcher".into(), (*matcher).into());
        }
        group.insert("hooks".into(), json!([handler(exe, agent, timeout)]));
        Value::Object(group)
    };
    // Codex remembers approvals by position, so hooks that are fine stay put.
    let present = |(event, groups): (&String, &Value)| {
        let ours: Vec<&Value> = groups.as_array()?.iter().filter(|g| g.get("hooks").and_then(Value::as_array).is_some_and(|l| l.iter().any(is_ours))).collect();
        (!ours.is_empty()).then(|| events.iter().any(|(e, m, t)| e == event && ours == [&group(m, *t)]))
    };
    let found: Vec<bool> = file.get("hooks").and_then(Value::as_object).into_iter().flatten().filter_map(present).collect();
    if install && found.len() == events.len() && found.iter().all(|fine| *fine) {
        return Ok(());
    }
    let hooks = file.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(bad)?;
    // Droid keeps a switch among them.
    for groups in hooks.values_mut().filter(|g| !g.is_boolean()) {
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
            let groups = hooks.entry(*event).or_insert_with(|| json!([]));
            groups.as_array_mut().ok_or_else(bad)?.push(group(matcher, *timeout));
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
pub fn edit_antigravity(file: &mut Map<String, Value>, exe: &str, install: bool) -> Result<()> {
    let flat = |entry: &Value| entry.get("hooks").and_then(Value::as_array).cloned().unwrap_or_else(|| vec![entry.clone()]);
    let ours = |events: &Value| {
        let entries: Vec<&Value> = events.as_object().into_iter().flatten().filter_map(|(_, e)| e.as_array()).flatten().collect();
        !entries.is_empty() && entries.into_iter().flat_map(flat).all(|h| is_ours(&h, Agent::Antigravity))
    };
    if file.get(NAME).is_some_and(|there| !ours(there)) {
        return Err(Error::Usage("there are other hooks named dsk, so nothing was changed".into()));
    }
    if !install {
        file.shift_remove(NAME);
        return Ok(());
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
    Ok(())
}

/// Edits Cursor's shape, where each event lists its commands directly.
pub fn edit_cursor(file: &mut Map<String, Value>, exe: &str, install: bool) -> Result<()> {
    let bad = || Error::Usage("the hooks for cursor have an unexpected shape, so nothing was changed".into());
    let entry = |matcher: &Option<&str>, timeout: u32| match matcher {
        Some(matcher) => json!({"command": command(exe, Agent::Cursor), "matcher": matcher, "timeout": timeout}),
        None => json!({"command": command(exe, Agent::Cursor), "timeout": timeout}),
    };
    if !install && !file.contains_key("hooks") {
        return Ok(());
    }
    let hooks = file.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(bad)?;
    for (event, matcher, timeout) in CURSOR {
        let list = match hooks.get_mut(*event) {
            Some(list) => list.as_array_mut().ok_or_else(bad)?,
            None if install => hooks.entry(*event).or_insert_with(|| json!([])).as_array_mut().ok_or_else(bad)?,
            None => continue,
        };
        let new = entry(matcher, *timeout);
        if install && list.iter().filter(|h| is_ours(h, Agent::Cursor)).eq([&new]) {
            continue;
        }
        let before = list.len();
        list.retain(|h| !is_ours(h, Agent::Cursor));
        let took = list.len() < before;
        if install {
            list.push(new);
        } else if took && list.is_empty() {
            hooks.shift_remove(*event);
        }
    }
    if hooks.is_empty() && !install {
        file.shift_remove("hooks");
    }
    if install {
        file.entry("version").or_insert_with(|| 1.into());
    }
    Ok(())
}

/// Copilot reads every file in a folder, so ours is one of its own.
fn copilot_file(exe: &str) -> Result<String> {
    let entry = |matcher: &Option<&str>, timeout: u32| {
        let mut entry = handler(exe, Agent::Copilot, timeout);
        if let (Some(entry), Some(matcher)) = (entry.as_object_mut(), matcher) {
            entry.insert("matcher".into(), (*matcher).into());
        }
        json!([entry])
    };
    let hooks: Map<String, Value> = COPILOT.iter().map(|(event, matcher, timeout)| ((*event).to_string(), entry(matcher, *timeout))).collect();
    Ok(serde_json::to_string_pretty(&json!({"version": 1, "hooks": hooks}))? + "\n")
}

/// Whether every hook in a file is ours, as in the one above.
fn is_copilot_file(text: &str) -> bool {
    let file: Value = serde_json::from_str(text).unwrap_or_default();
    let mut hooks = file.get("hooks").and_then(Value::as_object).into_iter().flatten().filter_map(|(_, l)| l.as_array()).flatten().peekable();
    hooks.peek().is_some() && hooks.all(|h| is_ours(h, Agent::Copilot))
}

/// Droid's hooks are in `settings.json`, or in a `hooks.json` without the outer
/// key. An event in the second hides the same one in the first.
pub fn edit_droid(settings: &mut Map<String, Value>, hooks: Option<&mut Map<String, Value>>, exe: &str, install: bool) -> Result<()> {
    let Some(hooks) = hooks else { return edit_shared(settings, exe, Agent::Droid, install) };
    edit_shared(settings, exe, Agent::Droid, false)?;
    let hidden = |event: &&str| !hooks.contains_key(*event) && settings.get("hooks").and_then(|h| h.get(*event)).is_some_and(|l| l.as_array().is_some_and(|l| !l.is_empty()));
    if let Some(event) = DROID.iter().map(|(event, ..)| *event).find(hidden).filter(|_| install) {
        return Err(Error::Usage(format!("your {event} hooks in settings.json would stop working if hooks.json had any; move them there first, with /hooks in droid")));
    }
    let mut outer = Map::from_iter([("hooks".to_string(), Value::Object(std::mem::take(hooks)))]);
    edit_shared(&mut outer, exe, Agent::Droid, install)?;
    if let Some(Value::Object(inner)) = outer.remove("hooks") {
        *hooks = inner;
    }
    Ok(())
}

/// The numbers in a JSON text as written, and how many keys it has.
fn outline(text: &str) -> (Vec<String>, usize) {
    let (mut in_string, mut escaped) = (false, false);
    let bare: String = text
        .chars()
        .filter(|c| {
            let inside = in_string;
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = in_string,
                '"' => in_string = !in_string,
                _ => {}
            }
            !inside && *c != '"'
        })
        .collect();
    let numbers = bare.split(|c: char| c.is_whitespace() || ",:[]{}".contains(c)).filter(|w| w.starts_with(|c: char| c == '-' || c.is_ascii_digit()));
    (numbers.map(Into::into).collect(), bare.matches(':').count())
}

/// The indentation a JSON file already uses.
fn indent(text: &str) -> &str {
    let line = text.lines().nth(1).unwrap_or_default();
    let width = line.len() - line.trim_start().len();
    if width == 0 { "  " } else { &line[..width] }
}

pub fn rewrite(old: &str, edit: impl FnOnce(&mut Map<String, Value>) -> Result<()>) -> Result<String> {
    let mut file: Map<String, Value> = if old.trim().is_empty() { Map::new() } else { serde_json::from_str(old)? };
    // A key given twice, or a number too long to hold, would come out changed.
    if !old.trim().is_empty() && outline(old) != outline(&serde_json::to_string(&file)?) {
        return Err(Error::Usage("it has repeated keys or unusual numbers that would be lost, so nothing was changed".into()));
    }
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
    let tmp = path.with_extension(format!("dsk-tmp-{}", std::process::id()));
    let written = (|| {
        // Settings can hold keys, so nobody else may read the copy.
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).context(what())?;
        file.write_all(new.as_bytes()).and_then(|()| file.sync_all()).context(what())?;
        let mode = std::fs::metadata(path).map_or(0o644, |m| m.permissions().mode());
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)).context(what())?;
        if read(path)?.as_deref() != old {
            return Err(Error::Usage(format!("{} was just changed by something else; run it again", path.display())));
        }
        std::fs::rename(&tmp, path).context(what())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map(|()| true)
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context(path.display().to_string()),
    }
}

/// Where an agent keeps its configuration. Empty when it is not installed.
fn folders(agent: Agent, home: &Path) -> Vec<PathBuf> {
    let from = |variable: &str, default: &str| vec![std::env::var_os(variable).map_or_else(|| home.join(default), PathBuf::from)];
    let folders = match agent {
        Agent::Claude => from("CLAUDE_CONFIG_DIR", ".claude"),
        Agent::Codex => from("CODEX_HOME", ".codex"),
        Agent::Pi => from("PI_CODING_AGENT_DIR", ".pi/agent"),
        Agent::OpenCode => vec![below(home, ".config/opencode")],
        Agent::Cursor => vec![home.join(".cursor")],
        Agent::Copilot => from("COPILOT_HOME", ".copilot"),
        Agent::Droid => vec![home.join(".factory")],
        // T3 Code runs Antigravity with a configuration folder per account.
        Agent::Antigravity => {
            let accounts = std::fs::read_dir(home.join(".t3/userdata/providers/antigravity")).into_iter().flatten().flatten();
            std::iter::once(home.join(".gemini")).chain(accounts.map(|a| a.path())).map(|dir| dir.join("config")).collect()
        }
    };
    folders.into_iter().filter(|dir| dir.is_dir()).collect()
}

/// The file in an agent's configuration that holds our hooks.
fn hooks_file(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude | Agent::Droid => "settings.json",
        Agent::Codex | Agent::Antigravity | Agent::Cursor => "hooks.json",
        Agent::Pi => "extensions/dsk.ts",
        Agent::OpenCode => "plugins/dsk.ts",
        Agent::Copilot => "hooks/dsk.json",
    }
}

/// Writes or deletes a file that is wholly ours, unless `ours` says that what
/// is there now is not.
fn own_file(path: &Path, old: Option<&str>, new: &str, install: bool, ours: impl Fn(&str) -> bool) -> Result<bool> {
    if old.is_some_and(|o| !ours(o)) {
        return Err(Error::Usage(format!("{} is not from dsk, so nothing was changed", path.display())));
    }
    if !install {
        return Ok(old.is_some() && std::fs::remove_file(path).context(path.display().to_string()).map(|()| true)?);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).context(dir.display().to_string())?;
    }
    replace(path, old, new)
}

/// Installs or removes the skill in an agent's `skills` folder.
pub fn edit_skill(path: &Path, install: bool) -> Result<bool> {
    let changed = own_file(path, read(path)?.as_deref(), SKILL, install, |old| old.contains(SKILL_MARK))?;
    if let Some(dir) = path.parent().filter(|_| changed && !install) {
        // Fails when something else is in there, which is then kept.
        let _ = std::fs::remove_dir(dir);
    }
    Ok(changed)
}

/// Droid with both of its files.
fn edit_both(settings: &Path, old: Option<&str>, hooks: &Path, exe: &str, install: bool) -> Result<bool> {
    let hooks = &hooks.canonicalize().context(hooks.display().to_string())?;
    let old_hooks = read(hooks)?;
    let mut new_settings = String::new();
    let new_hooks = rewrite(old_hooks.as_deref().unwrap_or_default(), |inner| {
        new_settings = rewrite(old.unwrap_or_default(), |outer| edit_droid(outer, Some(inner), exe, install))?;
        Ok(())
    })?;
    // First where they take effect, so that a failure leaves too many, not none.
    let hooks_changed = replace(hooks, old_hooks.as_deref(), &new_hooks)?;
    Ok(old.is_some() && replace(settings, old, &new_settings)? || hooks_changed)
}

fn edit(agent: Agent, path: &Path, exe: &str, install: bool) -> Result<bool> {
    // Follow a link, so a file kept in a dotfiles folder stays there.
    if path.is_symlink() && !path.exists() {
        return Err(Error::Usage(format!("{} is a link to a missing file, so nothing was changed", path.display())));
    }
    let path = &path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let old = read(path)?;
    if let Some(code) = match agent {
        Agent::Pi => Some(PI_EXTENSION),
        Agent::OpenCode => Some(OPENCODE_PLUGIN),
        _ => None,
    } {
        let new = code.replace("\"__DSK__\"", &serde_json::to_string(exe)?);
        return own_file(path, old.as_deref(), &new, install, |old| old.lines().next() == code.lines().next());
    }
    if agent == Agent::Copilot {
        return own_file(path, old.as_deref(), &copilot_file(exe)?, install, is_copilot_file);
    }
    if agent == Agent::Droid
        && let Some(hooks) = ["hooks.json", "hooks/hooks.json"].iter().map(|f| path.with_file_name(f)).find(|f| f.exists())
    {
        return edit_both(path, old.as_deref(), &hooks, exe, install);
    }
    if old.is_none() && !install {
        return Ok(false);
    }
    let new = rewrite(old.as_deref().unwrap_or("{}"), |file| match agent {
        Agent::Antigravity => edit_antigravity(file, exe, install),
        Agent::Cursor => edit_cursor(file, exe, install),
        Agent::Droid => edit_droid(file, None, exe, install),
        _ => edit_shared(file, exe, agent, install),
    })?;
    replace(path, old.as_deref(), &new)
}

const SKILL_FILE: &str = "dsk/SKILL.md";

const ALIAS: &str = "alias du='dsk --compatibility'";
const ALIAS_MARK: &str = " # added by `dsk setup`";

/// A `.zshrc` with our alias as its last line, where it wins over an earlier
/// one for `du`, or without it. Every other line stays.
pub fn with_alias(old: &str, install: bool) -> String {
    let mut new: String = old.split_inclusive('\n').filter(|l| !l.trim_end().ends_with(ALIAS_MARK)).collect();
    if install {
        if !new.is_empty() && !new.ends_with('\n') {
            new.push('\n');
        }
        new.push_str(&format!("{ALIAS}{ALIAS_MARK}\n"));
    }
    new
}

/// Where zsh reads aliases from. The real file, if it is a symlink.
fn zshrc(home: &Path) -> PathBuf {
    let path = std::env::var_os("ZDOTDIR").filter(|d| !d.is_empty()).map_or_else(|| home.to_path_buf(), PathBuf::from).join(".zshrc");
    path.canonicalize().unwrap_or(path)
}

/// Offers to have `du` answered by dsk, unless it already is.
fn offer_alias(home: &Path) -> Result<()> {
    // On Linux, dsk only passes it on to the real one.
    if cfg!(target_os = "linux") {
        return Ok(());
    }
    if !std::env::var("SHELL").is_ok_and(|s| s.ends_with("/zsh")) {
        println!("\nTo have `du` answered by dsk too, add this to your shell's settings:\n  {ALIAS}");
        return Ok(());
    }
    let path = zshrc(home);
    let old = read(&path)?;
    let text = old.as_deref().unwrap_or_default();
    let last = text.lines().map(str::trim_start).rfind(|l| l.starts_with("alias du="));
    if last.is_some_and(|l| l.starts_with(ALIAS)) {
        return Ok(());
    }
    let shown = nice(&path.to_string_lossy());
    println!("\n{}", bold("Have dsk answer `du` too?"));
    println!("{}\n", dim("The same options and numbers, from the index when it can."));
    let instead = last.map_or_else(String::new, |l| format!(", in place of {}", l.trim_start_matches("alias ")));
    let items = [
        Item { label: "Yes".into(), note: format!("adds an alias to {shown}{instead}") },
        Item { label: "No".into(), note: format!("leaves {shown} as it is") },
    ];
    if pick(&items, false)? != Some(vec![0]) {
        println!("{} Left {shown} as it is", dim("–"));
        return Ok(());
    }
    replace(&path, old.as_deref(), &with_alias(text, true))?;
    println!("{} Added to {shown}. Open a new terminal to use it", good("✓"));
    Ok(())
}

fn remove_alias(home: &Path) -> Result<()> {
    let path = zshrc(home);
    if let Some(old) = read(&path)?
        && replace(&path, Some(&old), &with_alias(&old, false))?
    {
        println!("{} {:<14} removed  {}", good("✓"), "du alias", dim(&nice(&path.to_string_lossy())));
    }
    Ok(())
}

fn has_skill((_, skill): &(PathBuf, PathBuf)) -> bool {
    read(skill).ok().flatten().is_some_and(|s| s.contains(SKILL_MARK))
}

/// Asks which of the agents on this Mac to set up. `None` when the user would
/// rather not.
fn ask_which(home: &Path) -> Result<Option<Vec<Harness>>> {
    let here: Vec<(Harness, Vec<(PathBuf, PathBuf)>)> = HARNESSES.iter().filter(|h| h.is_installed(home)).map(|h| (*h, h.places(home))).collect();
    if here.is_empty() {
        return Ok(Some(Vec::new()));
    }
    println!("{}", bold("Set up dsk for your agents"));
    println!("{}\n", dim("Hooks note how much space each one adds, and a skill teaches it to use dsk."));
    let note = |harness: &Harness, places: &[(PathBuf, PathBuf)]| {
        let only = matches!(harness, Harness::Taught(..)).then_some("skill only");
        let done = places.iter().all(has_skill).then_some("already set up");
        only.into_iter().chain(done).collect::<Vec<_>>().join(", ")
    };
    let items: Vec<Item> = here.iter().map(|(h, places)| Item { label: h.name().into(), note: note(h, places) }).collect();
    let picked = pick(&items, true)?;
    if picked.is_none() {
        println!("{} Nothing was changed", dim("–"));
    }
    Ok(picked.map(|p| p.into_iter().map(|i| here[i].0).collect()))
}

/// What happened to the hooks, for agents that have them, and the skill.
pub fn outcome(hooks: Option<bool>, skill: bool, install: bool) -> String {
    let done = |changed| match (changed, install) {
        (true, true) => "added",
        (true, false) => "removed",
        (false, true) => "up to date",
        (false, false) => "not there",
    };
    match hooks {
        None => format!("skill {}", done(skill)),
        Some(hooks) if hooks == skill => format!("hooks and skill {}", done(hooks)),
        Some(hooks) => format!("hooks {}, skill {}", done(hooks), done(skill)),
    }
}

/// Installs or removes the hooks and the skill, for the agents asked for or all
/// that are set up on this Mac. One agent's trouble does not stop the others.
pub fn run(only: &[Harness], install: bool) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let exe = std::env::current_exe().context("finding the dsk binary")?.to_string_lossy().into_owned();
    // Agents and scripts can't answer, so for them it is all or those named.
    let asks = install && only.is_empty() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // Removing also covers agents that have since been uninstalled.
    let all = || HARNESSES.iter().copied().filter(|h| !install || h.is_installed(&home)).collect();
    let answer = if asks { ask_which(&home)? } else { Some(if only.is_empty() { all() } else { only.to_vec() }) };
    let Some(wanted) = answer else { return Ok(()) };
    for harness in wanted.iter().filter(|h| only.contains(h) && h.places(&home).is_empty()) {
        println!("{} {:<14} not on this computer", dim("–"), harness.name());
    }
    let places: Vec<_> = wanted.iter().map(|h| (*h, h.places(&home))).collect();
    let done = apply(&places, &exe, install);
    if install && only.is_empty() && !HARNESSES.iter().any(|h| h.is_installed(&home)) {
        println!("Found none of the agents dsk knows. `dsk setup --help` lists them.");
    }
    if asks {
        offer_alias(&home)?;
        #[cfg(target_os = "linux")]
        crate::btrfs::offer()?;
    } else if !install && only.is_empty() {
        remove_alias(&home)?;
        #[cfg(target_os = "linux")]
        crate::btrfs::set_up(false)?;
    }
    done
}

/// Brings the hooks and the skill up to date wherever they already are.
pub fn update() -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let exe = std::env::current_exe().context("finding the dsk binary")?.to_string_lossy().into_owned();
    let set_up = |h: &Harness| (*h, h.places(&home).into_iter().filter(has_skill).collect());
    apply(&HARNESSES.iter().map(set_up).collect::<Vec<_>>(), &exe, true)
}

/// Changes each agent's folders, and says what happened to each.
fn apply(wanted: &[(Harness, Vec<(PathBuf, PathBuf)>)], exe: &str, install: bool) -> Result<()> {
    let mut failed = false;
    for (harness, places) in wanted {
        for (folder, skill) in places {
            let hooks = match harness {
                Harness::Tracked(agent) => edit(*agent, &folder.join(hooks_file(*agent)), exe, install).map(Some),
                Harness::Taught(..) => Ok(None),
            };
            let skill = edit_skill(skill, install);
            let approve = *harness == Harness::Tracked(Agent::Codex) && install && matches!(hooks, Ok(Some(true)));
            let place = dim(&nice(&folder.to_string_lossy()));
            match (hooks, skill) {
                (Ok(hooks), Ok(skill)) => println!("{} {:<14} {}  {place}", good("✓"), harness.name(), outcome(hooks, skill, install)),
                (hooks, skill) => {
                    failed = true;
                    println!("{} {:<14} not everything was changed  {place}", bad("✗"), harness.name());
                    let errors = [("hooks", hooks.err()), ("skill", skill.err())];
                    errors.into_iter().filter_map(|(what, e)| Some((what, e?))).for_each(|(what, e)| println!("  {:<14} {what}: {e}", ""));
                }
            }
            if approve {
                println!("  {:<14} Codex skips new hooks until you approve them: open codex and run /hooks", "");
            }
        }
    }
    if failed { Err(Error::Usage("not everything was changed".into())) } else { Ok(()) }
}
