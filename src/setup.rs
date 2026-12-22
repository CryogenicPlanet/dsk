//! `dsk setup`: adds our hooks and skill to each coding agent's own configuration.

use crate::error::{Context, Error, Result};
use crate::hook::Agent;
use crate::render::nice;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::io::{ErrorKind, IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const PI_EXTENSION: &str = include_str!("pi-extension.ts");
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

fn handler(exe: &str, agent: Agent, timeout: u32) -> Value {
    json!({"type": "command", "command": command(exe, agent), "timeout": timeout})
}

/// Edits the shape Claude Code and Codex share. Everything else in it stays as
/// it is, in the same order, and doing it twice changes nothing.
pub fn edit_shared(file: &mut Map<String, Value>, exe: &str, agent: Agent, install: bool) -> Result<()> {
    let bad = || Error::Usage(format!("the hooks for {} have an unexpected shape, so nothing was changed", agent.id()));
    let events = if agent == Agent::Codex { CODEX } else { CLAUDE };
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
        Agent::Claude => "settings.json",
        Agent::Codex | Agent::Antigravity => "hooks.json",
        Agent::Pi => "extensions/dsk.ts",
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

fn edit(agent: Agent, path: &Path, exe: &str, install: bool) -> Result<bool> {
    // Follow a link, so a file kept in a dotfiles folder stays there.
    if path.is_symlink() && !path.exists() {
        return Err(Error::Usage(format!("{} is a link to a missing file, so nothing was changed", path.display())));
    }
    let path = &path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let old = read(path)?;
    if agent == Agent::Pi {
        let new = PI_EXTENSION.replace("\"__DSK__\"", &serde_json::to_string(exe)?);
        return own_file(path, old.as_deref(), &new, install, |old| old.lines().next() == PI_EXTENSION.lines().next());
    }
    if old.is_none() && !install {
        return Ok(false);
    }
    let new = rewrite(old.as_deref().unwrap_or("{}"), |file| match agent {
        Agent::Antigravity => edit_antigravity(file, exe, install),
        _ => edit_shared(file, exe, agent, install),
    })?;
    replace(path, old.as_deref(), &new)
}

const SKILL_FILE: &str = "skills/dsk/SKILL.md";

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
    println!("\ndsk can answer `du` too, with the same options and numbers. This adds a line to {shown}:\n  {ALIAS}");
    if let Some(last) = last {
        println!("It takes over from this one, which stays in the file:\n  {last}");
    }
    print!("Add it? [Y/n] ");
    std::io::stdout().flush().context("asking")?;
    let mut answer = String::new();
    let read = std::io::stdin().read_line(&mut answer).context("reading your answer")?;
    if read == 0 || !matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes") {
        println!("Left {shown} as it was.");
        return Ok(());
    }
    replace(&path, old.as_deref(), &with_alias(text, true))?;
    println!("Added. It works in new terminals; `dsk setup --remove` takes it out again.");
    Ok(())
}

fn remove_alias(home: &Path) -> Result<()> {
    let path = zshrc(home);
    if let Some(old) = read(&path)?
        && replace(&path, Some(&old), &with_alias(&old, false))?
    {
        println!("{:<12} removed from {}", "du alias", nice(&path.to_string_lossy()));
    }
    Ok(())
}

/// Reads an answer such as "1 3" or "1,3" for a list of `count` items. Nothing
/// means all of them, and `None` means it makes no sense.
pub fn picked(answer: &str, count: usize) -> Option<Vec<usize>> {
    let words: Vec<&str> = answer.split([' ', ',', '\t']).map(str::trim).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Some((0..count).collect());
    }
    let mut all = words.into_iter().map(|w| w.parse::<usize>().ok().filter(|n| (1..=count).contains(n)).map(|n| n - 1)).collect::<Option<Vec<_>>>()?;
    all.sort_unstable();
    all.dedup();
    Some(all)
}

/// Asks which of the agents on this Mac to set up. `None` when the user would
/// rather not.
fn ask_which(home: &Path) -> Result<Option<Vec<Agent>>> {
    let here: Vec<(Agent, Vec<PathBuf>)> = Agent::ALL.into_iter().map(|a| (a, folders(a, home))).filter(|(_, f)| !f.is_empty()).collect();
    if here.is_empty() {
        return Ok(Some(Vec::new()));
    }
    println!("dsk can note how much space each agent adds (hooks), and teach it to use dsk (a skill).\n");
    for (i, (agent, folders)) in here.iter().enumerate() {
        let done = folders.iter().all(|f| read(&f.join(SKILL_FILE)).ok().flatten().is_some_and(|s| s.contains(SKILL_MARK)));
        println!("  {}  {}{}", i + 1, agent.name(), if done { "  (already set up)" } else { "" });
    }
    println!();
    loop {
        print!("Set up which? Enter for all, numbers such as 1 3, or q to cancel: ");
        std::io::stdout().flush().context("asking")?;
        let mut answer = String::new();
        let read = std::io::stdin().read_line(&mut answer).context("reading your answer")?;
        if read == 0 || matches!(answer.trim(), "q" | "Q") {
            println!("Nothing was changed.");
            return Ok(None);
        }
        if let Some(picked) = picked(answer.trim(), here.len()) {
            println!();
            return Ok(Some(picked.into_iter().map(|i| here[i].0).collect()));
        }
    }
}

/// Installs or removes the hooks and the skill, for the agents asked for or all
/// that are set up on this Mac. One agent's trouble does not stop the others.
pub fn run(only: &[Agent], install: bool) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let exe = std::env::current_exe().context("finding the dsk binary")?.to_string_lossy().into_owned();
    // Agents and scripts can't answer, so for them it is all or those named.
    let asks = install && only.is_empty() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let answer = if asks { ask_which(&home)? } else { Some(only.to_vec()) };
    let Some(only) = answer.as_deref() else { return Ok(()) };
    let mut failed = None;
    let mut found = false;
    for agent in Agent::ALL.into_iter().filter(|a| only.is_empty() || only.contains(a)) {
        let folders = folders(agent, &home);
        if folders.is_empty() && only.contains(&agent) {
            println!("{:<12} not set up on this Mac", agent.id());
        }
        for folder in folders {
            found = true;
            let hooks = folder.join(hooks_file(agent));
            let skill = folder.join(SKILL_FILE);
            for (what, path, result) in [("hooks", &hooks, edit(agent, &hooks, &exe, install)), ("skill", &skill, edit_skill(&skill, install))] {
                let done = match (&result, install) {
                    (Ok(true), true) => "added to",
                    (Ok(true), false) => "removed from",
                    (Ok(false), true) => "already up to date in",
                    (Ok(false), false) => "nothing to remove from",
                    (Err(e), _) => {
                        println!("{:<12} {what}: {e}", agent.id());
                        failed = Some(Error::Usage("not everything was changed".into()));
                        continue;
                    }
                };
                println!("{:<12} {what} {done} {}", agent.id(), nice(&path.to_string_lossy()));
                if what == "hooks" && agent == Agent::Codex && install && matches!(result, Ok(true)) {
                    println!("{:<12} Codex skips new hooks until you approve them: open codex and run /hooks", "");
                }
            }
        }
    }
    if !found && only.is_empty() {
        println!("found none of the agents dsk knows: Claude Code, Codex, Antigravity, Pi");
    }
    if asks {
        offer_alias(&home)?;
    } else if !install && only.is_empty() {
        remove_alias(&home)?;
    }
    failed.map_or(Ok(()), Err)
}
