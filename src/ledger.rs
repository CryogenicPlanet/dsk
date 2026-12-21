//! Which agent session added which space.
//!
//! macOS says which folder changed, not who changed it. So every change is
//! judged by where it happened and which sessions were running a command then:
//!
//! * certain: inside the session's own scratch folder
//! * likely: inside its project, or a folder its running command names
//! * unsure: elsewhere, while it was running something
//!
//! Another session with an equal claim turns "likely" into "unsure". Blaming
//! the wrong agent is worse than admitting doubt: it might delete the files.

use crate::spread;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MINUTE: i64 = 60;
const DAY: i64 = 24 * 60 * MINUTE;
/// How long a project keeps counting as a session's after its last command.
/// Covers builds and servers it left running in the background.
const CLAIM_LASTS: i64 = 30 * MINUTE;
/// A command whose end was never reported stops counting after this.
const ACTION_LASTS: i64 = 2 * 60 * MINUTE;
const FORGET_AFTER: i64 = 30 * DAY;
const MAX_PLACES: usize = 4000;

/// Changes outside a command's folders are read a moment after it ends.
const LATE: i64 = 5;

/// A change to the disk. `tree` means a whole folder appeared or disappeared,
/// as opposed to files directly inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub bytes: i64,
    pub tree: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Held {
    certain: u64,
    likely: u64,
    tree: bool,
}

/// A folder a command names. `exact`: only files directly inside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub path: String,
    pub exact: bool,
}

#[derive(Debug, Clone)]
struct Action {
    since: i64,
    ended: Option<i64>,
    targets: Vec<Target>,
}

impl Action {
    fn runs(&self, now: i64) -> bool {
        self.ended.is_none() && now - self.since < ACTION_LASTS
    }

    /// Whether a change seen only now may have been made while it ran.
    fn ran_lately(&self, now: i64) -> bool {
        self.runs(now) || self.ended.is_some_and(|at| now - at <= LATE)
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Session {
    pub agent: String,
    pub cwd: String,
    #[serde(default)]
    parent: Option<String>,
    pub started: i64,
    pub seen: i64,
    /// Project folders, and when a command last ran there.
    roots: BTreeMap<String, i64>,
    /// Scratch folders that belong to this session alone.
    scratch: Vec<String>,
    /// Space it added that is still there, by folder.
    held: BTreeMap<String, Held>,
    unsure: BTreeMap<String, u64>,
    pub added: u64,
    /// Space it freed that no session had added.
    pub freed: u64,
    /// What it added since it was last told.
    #[serde(default)]
    untold: BTreeMap<String, u64>,
    #[serde(skip)]
    actions: BTreeMap<String, Action>,
}

/// Who a session is, as its hooks report it. Paths are relative to the volume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Who {
    pub session: String,
    pub agent: String,
    pub cwd: String,
    /// The session whose command started this one, if any.
    #[serde(default)]
    pub parent: Option<String>,
    /// The project it works in, unless that is too broad to claim, like home.
    pub project: Option<String>,
    pub scratch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub added: u64,
    pub places: Vec<(String, u64)>,
    pub holds: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Ledger {
    sessions: BTreeMap<String, Session>,
    #[serde(skip)]
    pub unsaved: bool,
}

enum Verdict {
    Certain(String),
    Likely(String),
    Unsure(Vec<String>),
    Nobody,
}

/// Drops paths inside others. Sorting puts a folder before what is in it.
fn outermost(sorted: Vec<&String>) -> Vec<String> {
    sorted.into_iter().fold(Vec::new(), |mut kept: Vec<String>, path| {
        if !kept.iter().any(|k| within(k, path)) {
            kept.push(path.clone());
        }
        kept
    })
}

/// A folder and everything above it.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |p| p.rsplit_once('/').map(|(up, _)| up))
}

fn within(outer: &str, path: &str) -> bool {
    outer.is_empty() || path.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Places apps and macOS write to on their own all the time. Tool caches in
/// there are kept, because commands do fill those.
fn is_background_noise(path: &str) -> bool {
    const TOOLS: [&str; 14] = [
        "pnpm", "bun", "Homebrew", "ms-playwright", "pip", "go-build", "Yarn", "deno", "uv", "node-gyp", "CocoaPods",
        "org.swift.swiftpm", "typescript", "Cypress",
    ];
    if ["Library", "System", "private/var/db", "private/var/log", "private/var/vm", ".Spotlight-V100"].iter().any(|p| within(p, path)) {
        return true;
    }
    let Some(library) = path.strip_prefix("Users/").and_then(|p| p.split_once('/')).and_then(|(_, p)| p.strip_prefix("Library/")) else {
        return false;
    };
    let tool = |name: &str| TOOLS.contains(&name) || name == "Developer";
    let mut parts = library.split('/');
    match parts.next() {
        Some("Caches") => !parts.next().is_some_and(tool),
        Some(first) => !tool(first),
        None => true,
    }
}

impl Session {
    pub fn holds(&self) -> u64 {
        self.held.values().map(|h| h.certain + h.likely).sum()
    }

    pub fn certain(&self) -> u64 {
        self.held.values().map(|h| h.certain).sum()
    }

    pub fn unsure(&self) -> u64 {
        self.unsure.values().sum()
    }

    /// The folders that best explain what it holds for certain.
    pub fn certain_places(&self, limit: usize) -> Vec<(String, u64)> {
        spread::by_folder(self.held.iter().map(|(p, h)| (p.as_str(), h.certain)), limit)
    }

    pub fn likely_places(&self, limit: usize) -> Vec<(String, u64)> {
        spread::by_folder(self.held.iter().map(|(p, h)| (p.as_str(), h.likely)), limit)
    }

    pub fn unsure_places(&self, limit: usize) -> Vec<(String, u64)> {
        spread::by_folder(self.unsure.iter().map(|(p, b)| (p.as_str(), *b)), limit)
    }

    pub fn running(&self, now: i64) -> bool {
        self.actions.values().any(|a| a.runs(now))
    }

    /// Folders to read before judging what its latest command did.
    pub fn scopes(&self, action: &str) -> Vec<String> {
        // Reading everything below home for one loose file is not worth it.
        let small = |t: &&Target| !t.exact || t.path.matches('/').count() >= 2;
        let targets = self.actions.get(action).into_iter().flat_map(|a| &a.targets).filter(small).map(|t| &t.path);
        let mut all: Vec<&String> = self.roots.keys().chain(&self.scratch).chain(targets).collect();
        all.sort();
        outermost(all)
    }

    fn add(&mut self, change: &Change, bytes: u64, certain: bool) {
        let held = self.held.entry(change.path.clone()).or_default();
        *(if certain { &mut held.certain } else { &mut held.likely }) += bytes;
        held.tree |= change.tree;
        self.added += bytes;
        *self.untold.entry(change.path.clone()).or_default() += bytes;
    }

    /// Takes up to `bytes` off what is held at one folder; returns how much.
    fn take(&mut self, path: &str, bytes: u64) -> u64 {
        let Some(held) = self.held.get_mut(path) else { return 0 };
        let likely = held.likely.min(bytes);
        let certain = held.certain.min(bytes - likely);
        held.likely -= likely;
        held.certain -= certain;
        if held.likely + held.certain == 0 {
            self.held.remove(path);
        }
        if let Some(untold) = self.untold.get_mut(path) {
            *untold = untold.saturating_sub(likely + certain);
        }
        self.untold.retain(|_, bytes| *bytes > 0);
        likely + certain
    }

    /// Forgets everything at or below a deleted folder; returns how much.
    fn drop_below(&mut self, path: &str) -> u64 {
        let before = self.holds();
        self.held.retain(|p, _| !within(path, p));
        self.unsure.retain(|p, _| !within(path, p));
        self.untold.retain(|p, _| !within(path, p));
        before - self.holds()
    }

    /// Merges the deepest folders into their parents when there are too many.
    fn trim(&mut self) {
        while self.held.len() > MAX_PLACES {
            let deepest = self.held.keys().map(|p| p.matches('/').count()).max().unwrap_or(0);
            if deepest == 0 {
                return;
            }
            let (deep, mut rest): (BTreeMap<_, _>, BTreeMap<_, _>) =
                std::mem::take(&mut self.held).into_iter().partition(|(p, _)| p.matches('/').count() == deepest);
            for (path, h) in deep {
                let parent = path.rsplit_once('/').map_or("", |(p, _)| p).to_string();
                let into: &mut Held = rest.entry(parent).or_default();
                into.certain += h.certain;
                into.likely += h.likely;
                into.tree = true;
            }
            self.held = rest;
        }
    }
}

impl Ledger {
    pub fn get(&self, id: &str) -> Option<&Session> {
        self.sessions.get(id)
    }

    /// Finds a session by its id or the start of it.
    pub fn find(&self, id: &str) -> Option<(&String, &Session)> {
        self.sessions.get_key_value(id).or_else(|| {
            let mut matches = self.sessions.iter().filter(|(k, _)| k.starts_with(id));
            matches.next().filter(|_| !id.is_empty() && matches.next().is_none())
        })
    }

    pub fn all(&self) -> impl Iterator<Item = (&String, &Session)> {
        self.sessions.iter()
    }

    /// Registers a session, or notes that it is still around.
    pub fn seen(&mut self, who: &Who, now: i64) {
        let s = self.sessions.entry(who.session.clone()).or_insert_with(|| Session {
            agent: who.agent.clone(),
            cwd: who.cwd.clone(),
            started: now,
            ..Session::default()
        });
        s.seen = now;
        s.parent.clone_from(&who.parent);
        if let Some(project) = &who.project {
            s.roots.insert(project.clone(), now);
        }
        if let Some(scratch) = who.scratch.as_ref().filter(|d| !s.scratch.contains(d)) {
            s.scratch.push(scratch.clone());
        }
        self.unsaved = true;
    }

    /// A command starts.
    pub fn begin(&mut self, who: &Who, action: &str, targets: Vec<Target>, now: i64) {
        self.seen(who, now);
        if let Some(s) = self.sessions.get_mut(&who.session) {
            s.actions.insert(action.into(), Action { since: now, ended: None, targets });
        }
    }

    /// A command ended. Returns a note if the agent should hear about its
    /// growth: `enough` says how much that takes, given what it holds.
    pub fn end(&mut self, session: &str, action: &str, enough: impl Fn(u64) -> Option<u64>, now: i64) -> Option<Note> {
        let s = self.sessions.get_mut(session)?;
        s.seen = now;
        if let Some(a) = s.actions.get_mut(action) {
            a.ended = Some(now);
        }
        s.actions.retain(|_, a| a.ran_lately(now));
        let (added, holds) = (s.untold.values().sum(), s.holds());
        enough(holds).is_some_and(|enough| added >= enough).then(|| {
            self.unsaved = true;
            let untold = std::mem::take(&mut s.untold);
            Note { added, places: spread::by_folder(untold.iter().map(|(p, b)| (p.as_str(), *b)), 3), holds }
        })
    }

    /// The agent finished its turn. Commands whose end was never reported were
    /// interrupted. With nothing left in the background, later changes to the
    /// project are someone else's, such as a build started by hand.
    pub fn idle(&mut self, session: &str, background: bool, now: i64) {
        if let Some(s) = self.sessions.get_mut(session) {
            s.actions.values_mut().filter(|a| a.ended.is_none()).for_each(|a| a.ended = Some(now));
            if !background {
                s.roots.clear();
            }
        }
    }

    /// Places inside `folder` that sessions have a claim to, outermost only.
    pub fn claimed_inside(&self, folder: &str) -> Vec<String> {
        let mut all: Vec<&String> = self
            .sessions
            .values()
            .flat_map(|s| s.roots.keys().chain(&s.scratch).chain(s.actions.values().flat_map(|a| &a.targets).map(|t| &t.path)))
            .filter(|p| p.as_str() != folder && within(folder, p))
            .collect();
        all.sort();
        outermost(all)
    }

    fn judge(&self, path: &str, now: i64) -> Verdict {
        let own = |(id, s): &(&String, &Session)| path.split('/').any(|part| part == id.as_str()) || s.scratch.iter().any(|d| within(d, path));
        if let Some((id, _)) = self.sessions.iter().find(own) {
            return Verdict::Certain(id.clone());
        }
        struct Claim<'a> {
            id: &'a String,
            depth: usize,
            by_project: bool,
            running: bool,
        }
        let mut claims: Vec<Claim> = Vec::new();
        let mut running = Vec::new();
        for (id, s) in &self.sessions {
            if s.actions.values().any(|a| a.ran_lately(now)) {
                running.push(id.clone());
            }
            let project = s.roots.iter().filter(|(r, at)| now - **at < CLAIM_LASTS && within(r, path)).map(|(r, _)| r.len()).max();
            let names = |t: &&Target| if t.exact { t.path == path } else { within(&t.path, path) };
            let recent = s.actions.values().filter(|a| a.ran_lately(now));
            let target = recent.flat_map(|a| &a.targets).filter(names).map(|t| t.path.len()).max();
            if let Some(depth) = project.max(target) {
                claims.push(Claim { id, depth, by_project: project.is_some(), running: s.running(now) });
            }
        }
        if claims.is_empty() {
            return if running.is_empty() || is_background_noise(path) { Verdict::Nobody } else { Verdict::Unsure(running) };
        }
        // An agent started by another agent's command does the writing; the
        // other one only waits for it.
        let waiting: Vec<&String> = claims.iter().filter(|c| c.running).filter_map(|c| self.sessions.get(c.id)?.parent.as_ref()).collect();
        claims.retain(|c| !waiting.contains(&c.id));
        // Naming someone else's project in a command does not make it yours.
        if claims.iter().any(|c| c.by_project) && claims.iter().any(|c| !c.by_project) && claims.len() > 1 {
            return Verdict::Unsure(claims.iter().map(|c| c.id.clone()).collect());
        }
        let deepest = claims.iter().map(|c| c.depth).max().unwrap_or(0);
        claims.retain(|c| c.depth == deepest);
        if claims.iter().any(|c| c.running) {
            claims.retain(|c| c.running);
        }
        match &claims[..] {
            [one] => Verdict::Likely(one.id.clone()),
            many => Verdict::Unsure(many.iter().map(|c| c.id.clone()).collect()),
        }
    }

    /// Credits changes to sessions. While `replaying` changes made before the
    /// daemon started, additions are nobody's: who ran what then is unknown.
    pub fn apply(&mut self, changes: Vec<Change>, replaying: bool, now: i64) {
        for c in changes.into_iter().filter(|c| c.bytes < 0 || !replaying) {
            if self.sessions.is_empty() {
                return;
            }
            self.unsaved = true;
            let bytes = c.bytes.unsigned_abs();
            match (c.bytes > 0, self.judge(&c.path, now)) {
                (true, Verdict::Certain(id)) => self.with(&id, |s| s.add(&c, bytes, true)),
                (true, Verdict::Likely(id)) => self.with(&id, |s| s.add(&c, bytes, false)),
                (true, Verdict::Unsure(ids)) => {
                    for id in ids {
                        self.with(&id, |s| *s.unsure.entry(c.path.clone()).or_default() += bytes);
                    }
                }
                (true, Verdict::Nobody) => {}
                (false, verdict) => {
                    let actor = match verdict {
                        Verdict::Certain(id) | Verdict::Likely(id) => Some(id),
                        _ => None,
                    };
                    let rest = self.remove(&c, bytes, actor.as_deref());
                    if let Some(id) = actor {
                        self.with(&id, |s| s.freed += rest);
                    }
                }
            }
        }
    }

    fn with(&mut self, id: &str, f: impl FnOnce(&mut Session)) {
        if let Some(s) = self.sessions.get_mut(id) {
            f(s);
            s.trim();
        }
    }

    /// Space is gone, whoever deleted it, so nobody holds it any more. Returns
    /// the part that no session had added.
    fn remove(&mut self, change: &Change, bytes: u64, actor: Option<&str>) -> u64 {
        let mut rest = bytes;
        if change.tree {
            let dropped: u64 = self.sessions.values_mut().map(|s| s.drop_below(&change.path)).sum();
            rest = rest.saturating_sub(dropped);
        }
        for s in self.sessions.values_mut() {
            let holder = ancestors(&change.path).find(|p| s.unsure.contains_key(*p));
            if let Some(b) = holder.and_then(|p| s.unsure.get_mut(p)) {
                *b = b.saturating_sub(rest);
            }
            s.unsure.retain(|_, b| *b > 0);
        }
        // Whoever acted most likely removed their own files.
        let mut ids: Vec<String> = self.sessions.keys().cloned().collect();
        ids.sort_by_key(|id| Some(id.as_str()) != actor);
        for (i, folder) in ancestors(&change.path).enumerate() {
            for id in &ids {
                let Some(s) = self.sessions.get_mut(id).filter(|_| rest > 0) else { continue };
                // Above the folder itself, only a session that added that
                // whole tree can have added what was in here.
                if i == 0 || s.held.get(folder).is_some_and(|h| h.tree) {
                    rest -= s.take(folder, rest);
                }
            }
        }
        rest
    }

    pub fn forget_old(&mut self, now: i64) {
        self.sessions.retain(|_, s| now - s.seen < FORGET_AFTER);
        for s in self.sessions.values_mut() {
            s.roots.retain(|_, at| now - *at < CLAIM_LASTS);
            s.actions.retain(|_, a| a.ran_lately(now));
        }
    }
}
