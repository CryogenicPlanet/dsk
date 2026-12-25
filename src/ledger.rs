//! Which agent session added which space.
//!
//! macOS says which folder changed, not who changed it. So every change is
//! judged by where it happened and which sessions were running a command then:
//!
//! * certain: inside the session's own scratch folder
//! * likely: inside its project, a folder its command made, or a cache its
//!   command fills
//! * unsure: elsewhere while it was running something, or in its project while
//!   it was not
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
pub const CLAIM_LASTS: i64 = 30 * MINUTE;
/// A command whose end was never reported stops counting after this.
const ACTION_LASTS: i64 = 2 * 60 * MINUTE;
const FORGET_AFTER: i64 = 30 * DAY;
/// How long the two halves of a move may be apart.
const MOVE_LASTS: i64 = 10 * MINUTE;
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
    /// The folder's inode, which stays the same when it is renamed.
    pub ino: u64,
    /// The same folder is still known under another name: it is being moved.
    pub moved: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Held {
    certain: u64,
    likely: u64,
    tree: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Everything inside, because the command works there or makes the folder.
    Whole,
    /// Files directly inside a folder that others use too.
    Loose,
    /// Everything inside a tool's cache, which others use too.
    Cache,
}

/// A place a command is expected to write to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub path: String,
    pub reach: Reach,
}

impl Target {
    pub fn covers(&self, path: &str) -> bool {
        if self.reach == Reach::Loose { self.path == path } else { within(&self.path, path) }
    }
}

#[derive(Debug, Clone)]
struct Action {
    since: i64,
    project: Option<String>,
    ended: Option<i64>,
    targets: Vec<Target>,
    /// Its end was reported, but not its start yet.
    early: bool,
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
    /// A command returned but left something running.
    #[serde(default)]
    left_running: bool,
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
    /// Folders on the move, by inode, seen at only one of their two names yet.
    #[serde(skip)]
    moving: BTreeMap<u64, Moving>,
}

/// What sessions held in a folder that disappeared, or where it reappeared.
struct Moving {
    at: i64,
    state: Half,
}

enum Half {
    Gone(Vec<(String, Held)>),
    Back(String),
}

/// Whose a change is. `Shared`: several have an equal claim. `Elsewhere`: they
/// were running something, but not in this place.
pub enum Verdict {
    Certain(String),
    Likely(String),
    Shared(Vec<String>),
    Elsewhere(Vec<String>),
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
pub fn ancestors(path: &str) -> impl Iterator<Item = &str> {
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
    if cfg!(target_os = "linux") {
        // Browsers and the desktop write to the rest of ~/.cache.
        let cache = path.strip_prefix("home/").and_then(|p| p.split_once('/')).and_then(|(_, p)| p.strip_prefix(".cache/"));
        let own = |name: &str| TOOLS.iter().chain(&["yarn", "huggingface"]).any(|t| *t == name);
        if ["var/log", "var/cache", "var/lib/systemd"].iter().any(|p| within(p, path))
            || cache.is_some_and(|rest| !own(rest.split('/').next().unwrap_or_default()))
        {
            return true;
        }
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

fn worth_reading<'a>(places: impl Iterator<Item = &'a String>, targets: &'a [Target]) -> Vec<String> {
    // Reading everything below home for one loose file is not worth it.
    let small = |t: &&Target| t.reach != Reach::Loose || t.path.matches('/').count() >= 2;
    let mut all: Vec<&String> = places.chain(targets.iter().filter(small).map(|t| &t.path)).collect();
    all.sort();
    outermost(all)
}

/// Folders to read before a command starts.
pub fn scopes_of(who: &Who, targets: &[Target]) -> Vec<String> {
    worth_reading(who.project.iter().chain(&who.scratch), targets)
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

    pub fn has_untold(&self) -> bool {
        !self.untold.is_empty()
    }

    /// Folders to read before judging what its latest command did.
    pub fn scopes(&self, action: &str) -> Vec<String> {
        let targets = self.actions.get(action).map_or(&[][..], |a| &a.targets);
        worth_reading(self.roots.keys().chain(&self.scratch), targets)
    }

    fn add(&mut self, change: &Change, bytes: u64, certain: bool) {
        let held = self.held.entry(change.path.clone()).or_default();
        *(if certain { &mut held.certain } else { &mut held.likely }) += bytes;
        held.tree |= change.tree;
        self.added += bytes;
        *self.untold.entry(change.path.clone()).or_default() += bytes;
    }

    /// Takes up to `bytes` off what is held at one folder; returns what it took.
    fn take(&mut self, path: &str, bytes: u64) -> Held {
        let Some(held) = self.held.get_mut(path) else { return Held::default() };
        let likely = held.likely.min(bytes);
        let certain = held.certain.min(bytes - likely);
        held.likely -= likely;
        held.certain -= certain;
        if held.likely + held.certain == 0 {
            self.held.remove(path);
        }
        lower(&mut self.untold, path, likely + certain);
        Held { certain, likely, tree: true }
    }

    /// Forgets everything at or below a deleted folder; returns what it held.
    fn drop_below(&mut self, path: &str) -> Held {
        remove_below(&mut self.unsure, path);
        remove_below(&mut self.untold, path);
        remove_below(&mut self.held, path).into_iter().fold(Held { tree: true, ..Held::default() }, |sum, h| Held {
            certain: sum.certain + h.certain,
            likely: sum.likely + h.likely,
            tree: true,
        })
    }

    /// Merges the deepest folders into their parents when there are too many.
    fn trim(&mut self) {
        trim(&mut self.held, |into, h| {
            into.certain += h.certain;
            into.likely += h.likely;
            into.tree = true;
        });
        trim(&mut self.unsure, |into, bytes| *into += bytes);
        trim(&mut self.untold, |into, bytes| *into += bytes);
    }
}

fn lower(map: &mut BTreeMap<String, u64>, path: &str, bytes: u64) {
    if let Some(there) = map.get_mut(path) {
        *there = there.saturating_sub(bytes);
        if *there == 0 {
            map.remove(path);
        }
    }
}

/// Removes a folder and everything in it. Names in it sort between `path/` and
/// `path0`, since `0` follows the slash.
fn remove_below<T>(map: &mut BTreeMap<String, T>, path: &str) -> Vec<T> {
    let inside: Vec<String> = if path.is_empty() {
        map.keys().cloned().collect()
    } else {
        map.range(format!("{path}/")..format!("{path}0")).map(|(p, _)| p.clone()).chain([path.to_string()]).collect()
    };
    inside.iter().filter_map(|p| map.remove(p)).collect()
}

fn trim<T: Default>(map: &mut BTreeMap<String, T>, merge: impl Fn(&mut T, T)) {
    while map.len() > MAX_PLACES {
        let deepest = map.keys().map(|p| p.matches('/').count()).max().unwrap_or(0);
        if deepest == 0 {
            return;
        }
        let (deep, rest): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(map).into_iter().partition(|(p, _)| p.matches('/').count() == deepest);
        *map = rest;
        for (path, value) in deep {
            let parent = path.rsplit_once('/').map_or("", |(p, _)| p).to_string();
            merge(map.entry(parent).or_default(), value);
        }
    }
}

impl Ledger {
    pub fn get(&self, id: &str) -> Option<&Session> {
        self.sessions.get(id)
    }

    /// Finds a session by its id or the start of it, if that names only one.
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
    pub fn begin(&mut self, who: &Who, action: &str, targets: Vec<Target>, background: bool, now: i64) {
        self.seen(who, now);
        // Its end can overtake its start when the disk is being read.
        if let Some(s) = self.sessions.get_mut(&who.session) {
            s.left_running |= background;
            let new = Action { since: now, project: who.project.clone(), ended: None, targets, early: false };
            match s.actions.get_mut(action).filter(|a| a.early || a.ended.is_none()) {
                Some(there) => there.early = false,
                // Agents that don't number their commands reuse the id when one runs again.
                None => drop(s.actions.insert(action.into(), new)),
            }
        }
    }

    /// A command ended. Returns a note if the agent should hear about its
    /// growth: `enough` says how much that takes, given what it holds.
    pub fn end(&mut self, session: &str, action: &str, enough: impl Fn(u64) -> Option<u64>, now: i64) -> Option<Note> {
        let s = self.sessions.get_mut(session)?;
        s.seen = now;
        if !action.is_empty() {
            let unknown = Action { since: now, project: None, ended: None, targets: Vec::new(), early: true };
            s.actions.entry(action.into()).or_insert(unknown).ended = Some(now);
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
            s.left_running = background;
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

    /// Works out whose a change in a folder is.
    pub fn judge(&self, path: &str, now: i64) -> Verdict {
        #[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
        enum Kind {
            /// A place others use too.
            Open,
            Named,
            Project,
            Own,
        }
        struct Claim<'a> {
            id: &'a String,
            depth: usize,
            kind: Kind,
            active: bool,
        }
        let mut claims: Vec<Claim> = Vec::new();
        let mut running: Vec<&String> = Vec::new();
        for (id, s) in &self.sessions {
            let ran = s.actions.values().any(|a| a.ran_lately(now));
            if ran {
                running.push(id);
            }
            let named_after_it = ancestors(path).find(|up| up.rsplit('/').next() == Some(id.as_str())).map(str::len);
            let own = s.scratch.iter().filter(|d| within(d, path)).map(String::len).max().max(named_after_it);
            let recently = s.roots.iter().filter(|(_, at)| now - **at < CLAIM_LASTS).map(|(r, _)| r);
            // A build can take longer than that.
            let busy_in = s.actions.values().filter(|a| a.runs(now)).filter_map(|a| a.project.as_ref());
            let project = recently.chain(busy_in).filter(|r| within(r, path)).map(String::len).max();
            let targets = || s.actions.values().filter(|a| a.ran_lately(now)).flat_map(|a| &a.targets).filter(|t| t.covers(path));
            let named = targets().filter(|t| t.reach == Reach::Whole).map(|t| t.path.len()).max();
            let open = targets().filter(|t| t.reach != Reach::Whole).map(|t| t.path.len()).max();
            // Apps write to their own folders whatever a command names.
            let noise = own.is_none() && project.is_none() && (named.is_some() || open.is_some()) && is_background_noise(path);
            let best = [(own, Kind::Own), (project, Kind::Project), (named, Kind::Named), (open, Kind::Open)];
            if let Some((Some(depth), kind)) = best.into_iter().find(|(depth, _)| depth.is_some()).filter(|_| !noise) {
                claims.push(Claim { id, depth, kind, active: ran || s.left_running });
            }
        }
        // An agent whose only command started another agent is waiting for it,
        // and the other one does the writing.
        let waits_for = |child: &String| {
            let child = self.sessions.get(child)?;
            let parent = child.parent.as_ref()?;
            let mut busy = self.sessions.get(parent)?.actions.values().filter(|a| a.runs(now)).peekable();
            (busy.peek().is_some() && busy.all(|a| a.since <= child.started)).then_some(parent)
        };
        let waiting: Vec<&String> = running.iter().filter_map(|id| waits_for(id)).collect();
        claims.retain(|c| !waiting.contains(&c.id));
        running.retain(|id| !waiting.contains(id));
        let ids = |of: &[&String]| of.iter().map(|id| (*id).clone()).collect::<Vec<_>>();
        if claims.is_empty() {
            return if running.is_empty() || is_background_noise(path) { Verdict::Nobody } else { Verdict::Elsewhere(ids(&running)) };
        }
        let everyone: Vec<&String> = claims.iter().map(|c| c.id).collect();
        // Naming someone else's project in a command does not make it yours.
        let contested = claims.iter().any(|c| c.kind == Kind::Project) && claims.iter().any(|c| c.kind < Kind::Project);
        let deepest = claims.iter().map(|c| c.depth).max().unwrap_or(0);
        claims.retain(|c| c.depth == deepest);
        match &claims[..] {
            [one] if one.kind == Kind::Own => Verdict::Certain(one.id.clone()),
            _ if contested => Verdict::Shared(ids(&everyone)),
            // Anyone running a command could have written there.
            [one] if one.kind == Kind::Open && running.iter().any(|id| *id != one.id) => Verdict::Shared(ids(&running)),
            // Between its commands, with nothing left running, someone else is
            // just as likely.
            [one] if !one.active => Verdict::Elsewhere(vec![one.id.clone()]),
            [one] => Verdict::Likely(one.id.clone()),
            many => Verdict::Shared(many.iter().map(|c| c.id.clone()).collect()),
        }
    }

    /// Credits changes to sessions. While `replaying` changes made before the
    /// daemon started, additions are nobody's: who ran what then is unknown.
    pub fn apply(&mut self, changes: Vec<Change>, replaying: bool, now: i64) {
        for c in changes {
            if self.sessions.is_empty() {
                return;
            }
            self.unsaved = true;
            let bytes = c.bytes.unsigned_abs();
            if c.bytes < 0 {
                let actor = match self.judge(&c.path, now) {
                    Verdict::Certain(id) | Verdict::Likely(id) => Some(id),
                    _ => None,
                };
                let (took, rest) = self.remove(&c, bytes, actor.as_deref());
                match self.moving.remove(&c.ino).filter(|_| c.tree) {
                    Some(Moving { state: Half::Back(path), .. }) => self.give_back(&path, took),
                    _ => {
                        if let Some(id) = actor {
                            self.with(&id, |s| s.freed += rest);
                        }
                        if c.tree {
                            self.moving.insert(c.ino, Moving { at: now, state: Half::Gone(took) });
                        }
                    }
                }
                continue;
            }
            if c.tree && self.is_moving(&c) {
                match self.moving.remove(&c.ino).map(|m| m.state) {
                    Some(Half::Gone(took)) => self.give_back(&c.path, took),
                    _ => drop(self.moving.insert(c.ino, Moving { at: now, state: Half::Back(c.path) })),
                }
                continue;
            }
            if replaying {
                continue;
            }
            match self.judge(&c.path, now) {
                Verdict::Certain(id) => self.with(&id, |s| s.add(&c, bytes, true)),
                Verdict::Likely(id) => self.with(&id, |s| s.add(&c, bytes, false)),
                Verdict::Shared(ids) | Verdict::Elsewhere(ids) => {
                    for id in ids {
                        self.with(&id, |s| *s.unsure.entry(c.path.clone()).or_default() += bytes);
                    }
                }
                Verdict::Nobody => {}
            }
        }
        self.moving.retain(|_, m| now - m.at < MOVE_LASTS);
    }

    /// Whether a folder that appeared was only renamed.
    pub fn is_moving(&self, c: &Change) -> bool {
        c.moved || self.moving.get(&c.ino).is_some_and(|m| matches!(m.state, Half::Gone(_)))
    }

    /// What sessions held in a folder follows it to its new name. Nothing was
    /// added by that.
    fn give_back(&mut self, path: &str, took: Vec<(String, Held)>) {
        for (id, h) in took {
            self.with(&id, |s| {
                let held = s.held.entry(path.into()).or_default();
                held.certain += h.certain;
                held.likely += h.likely;
                held.tree = true;
            });
        }
    }

    /// Lowers what sessions hold to what is really there. Needed after changes
    /// that nobody saw, such as deletions just before a crash.
    pub fn check(&mut self, there: impl Fn(&str, bool) -> u64) {
        for s in self.sessions.values_mut() {
            for (path, h) in &mut s.held {
                let real = there(path, h.tree);
                h.certain = h.certain.min(real);
                h.likely = h.likely.min(real - h.certain);
            }
            s.held.retain(|_, h| h.certain + h.likely > 0);
            s.unsure.iter_mut().for_each(|(path, bytes)| *bytes = (*bytes).min(there(path, true)));
            s.unsure.retain(|_, bytes| *bytes > 0);
            let held = &s.held;
            s.untold.retain(|path, _| held.contains_key(path));
        }
        self.unsaved = true;
    }

    fn with(&mut self, id: &str, f: impl FnOnce(&mut Session)) {
        if let Some(s) = self.sessions.get_mut(id) {
            f(s);
            s.trim();
        }
    }

    /// Space is gone, whoever deleted it, so nobody holds it any more. Returns
    /// what was taken from whom, and the part that no session had added.
    fn remove(&mut self, change: &Change, bytes: u64, actor: Option<&str>) -> (Vec<(String, Held)>, u64) {
        let mut rest = bytes;
        let mut took: Vec<(String, Held)> = Vec::new();
        if change.tree {
            took.extend(self.sessions.iter_mut().map(|(id, s)| (id.clone(), s.drop_below(&change.path))));
            rest = rest.saturating_sub(took.iter().map(|(_, h)| h.certain + h.likely).sum());
        }
        for s in self.sessions.values_mut() {
            if let Some(holder) = ancestors(&change.path).find(|p| s.unsure.contains_key(*p)) {
                lower(&mut s.unsure, holder, rest);
            }
        }
        // Whoever acted most likely removed their own files.
        let mut ids: Vec<&String> = self.sessions.keys().collect();
        ids.sort_by_key(|id| Some(id.as_str()) != actor);
        let ids: Vec<String> = ids.into_iter().cloned().collect();
        for (i, folder) in ancestors(&change.path).enumerate() {
            for id in &ids {
                let Some(s) = self.sessions.get_mut(id).filter(|_| rest > 0) else { continue };
                // Above the folder itself, only a session that added that
                // whole tree can have added what was in here.
                if i == 0 || s.held.get(folder).is_some_and(|h| h.tree) {
                    let h = s.take(folder, rest);
                    rest -= h.certain + h.likely;
                    took.push((id.clone(), h));
                }
            }
        }
        took.retain(|(_, h)| h.certain + h.likely > 0);
        (took, rest)
    }

    pub fn forget_old(&mut self, now: i64) {
        self.sessions.retain(|_, s| now - s.seen < FORGET_AFTER);
        for s in self.sessions.values_mut() {
            s.roots.retain(|_, at| now - *at < CLAIM_LASTS);
            s.actions.retain(|_, a| a.ran_lately(now));
        }
    }
}
