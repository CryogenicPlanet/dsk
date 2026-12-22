//! `dsk blame`: which agent sessions made the files in a folder, including
//! sessions from before dsk kept track.
//!
//! APFS remembers when each file was put in its folder, and unlike the other
//! dates, unpacking or copying does not change it. Transcripts say which
//! command ran where at that moment. The ledger then judges as it does live.

use crate::client;
use crate::error::Result;
use crate::hook::{self, Agent};
use crate::ledger::{CLAIM_LASTS, Ledger, Reach, Target, Verdict, Who, ancestors};
use crate::proto::{Blame, Culprit, Place, Request, Response};
use crate::spread;
use crate::sys;
use crate::transcripts::{self, Ran, Transcript};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

/// Folders read, largest first. Covers nearly all space even on a full disk.
const FOLDERS: usize = 60_000;
const READERS: usize = 6;
/// How long after its commands a session may still explain new files in the
/// places it worked in, if nothing explains them better.
const RECENT: i64 = 2 * 3600;
/// Sessions named for space that several may have added.
const MOST_NAMED: usize = 3;
/// Without a command for this long, an agent's turn is taken to be over.
const TURN_ENDS: i64 = 120;

/// Space that appeared in one folder within one second.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arrival {
    pub at: i64,
    pub folder: String,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct Tally {
    pub likely: BTreeMap<String, u64>,
    /// It worked there around that time, or another session has an equal claim.
    pub maybe: BTreeMap<String, u64>,
    /// How much of `maybe` counts for other sessions too.
    pub shared: u64,
    pub first: i64,
    pub last: i64,
}

#[derive(Debug, Default)]
pub struct Found {
    pub sessions: BTreeMap<String, Tally>,
    pub maybe: u64,
    pub unknown: BTreeMap<String, u64>,
}

impl Found {
    fn credit(&mut self, id: &str, a: &Arrival, sure: bool) {
        let t = self.sessions.entry(id.into()).or_default();
        *(if sure { &mut t.likely } else { &mut t.maybe }).entry(a.folder.clone()).or_default() += a.bytes;
        t.first = if t.first == 0 { a.at } else { t.first.min(a.at) };
        t.last = t.last.max(a.at);
    }

    fn doubt(&mut self, ids: &[String], a: &Arrival) {
        if ids.is_empty() {
            *self.unknown.entry(a.folder.clone()).or_default() += a.bytes;
        } else {
            self.maybe += a.bytes;
            for id in ids {
                self.credit(id, a, false);
                if ids.len() > 1 {
                    self.sessions.entry(id.clone()).or_default().shared += a.bytes;
                }
            }
        }
    }

    fn merge(mut self, other: Found) -> Found {
        let add = |into: &mut BTreeMap<String, u64>, from: BTreeMap<String, u64>| {
            from.into_iter().for_each(|(folder, bytes)| *into.entry(folder).or_default() += bytes);
        };
        for (id, o) in other.sessions {
            let t = self.sessions.entry(id).or_default();
            add(&mut t.likely, o.likely);
            add(&mut t.maybe, o.maybe);
            t.shared += o.shared;
            t.first = [t.first, o.first].into_iter().filter(|at| *at > 0).min().unwrap_or(0);
            t.last = t.last.max(o.last);
        }
        add(&mut self.unknown, other.unknown);
        self.maybe += other.maybe;
        self
    }
}

/// Who worked where lately, by the folders their commands ran in or named.
#[derive(Default)]
struct Lately<'a> {
    whole: FxHashMap<String, VecDeque<(i64, &'a str)>>,
    exact: FxHashMap<String, VecDeque<(i64, &'a str)>>,
}

impl<'a> Lately<'a> {
    fn note(&mut self, session: &'a str, project: Option<&String>, targets: &[Target], now: i64) {
        for path in project.into_iter().chain(targets.iter().filter(|t| t.reach != Reach::Loose).map(|t| &t.path)) {
            self.whole.entry(path.clone()).or_default().push_back((now, session));
        }
        for t in targets.iter().filter(|t| t.reach == Reach::Loose) {
            self.exact.entry(t.path.clone()).or_default().push_back((now, session));
        }
    }

    /// How many commands each session ran for the closest place around a
    /// folder that anyone worked in, busiest first.
    fn around(&mut self, folder: &str, since: i64) -> Vec<(&'a str, usize)> {
        let votes = |of: Option<&mut VecDeque<(i64, &'a str)>>| {
            let list = of?;
            while list.front().is_some_and(|(at, _)| *at < since - RECENT) {
                list.pop_front();
            }
            let mut count: BTreeMap<&str, usize> = BTreeMap::new();
            list.iter().filter(|(at, _)| *at >= since).for_each(|(_, id)| *count.entry(id).or_default() += 1);
            let mut all: Vec<_> = count.into_iter().collect();
            all.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            Some(all).filter(|a| !a.is_empty())
        };
        votes(self.exact.get_mut(folder))
            .or_else(|| ancestors(folder).find_map(|up| votes(self.whole.get_mut(up))))
            .unwrap_or_default()
    }
}

/// Goes through commands and arrivals in order, asking the ledger about each
/// arrival. Both must be sorted by time.
pub fn replay<'a>(ran: &[&'a Ran], arrivals: &[Arrival], who: &mut impl FnMut(&Ran) -> Who, home: &Path) -> Found {
    enum Step<'a> {
        Begin(&'a Ran),
        Arrive(&'a Arrival),
        End(&'a Ran),
        Rest(&'a Ran),
    }
    let mut next_start: FxHashMap<&str, i64> = FxHashMap::default();
    let mut left_running: FxHashMap<&str, i64> = FxHashMap::default();
    let mut steps: Vec<(i64, u8, Step)> = arrivals.iter().map(|a| (a.at, 1, Step::Arrive(a))).collect();
    for r in ran.iter().rev() {
        let quiet = next_start.insert(&r.session, r.start).is_none_or(|next| next > r.end + TURN_ENDS);
        steps.push((r.start, 0, Step::Begin(r)));
        steps.push((r.end, 2, Step::End(r)));
        if quiet {
            steps.push((r.end + TURN_ENDS, 3, Step::Rest(r)));
        }
    }
    steps.sort_by_key(|(at, order, _)| (*at, *order));
    let mut ledger = Ledger::default();
    let mut found = Found::default();
    let mut lately = Lately::default();
    for (now, _, step) in steps {
        match step {
            Step::Begin(r) => {
                let (who, reading) = (who(r), hook::reading(&r.command, &r.cwd, home));
                lately.note(&r.session, who.project.as_ref(), &reading.writes, now);
                lately.note(&r.session, None, &reading.mentions, now);
                ledger.begin(&who, &r.call, reading.writes, r.background, now);
            }
            Step::End(r) => {
                ledger.end(&r.session, &r.call, |_| None, now);
                if r.background {
                    left_running.insert(&r.session, now);
                }
            }
            Step::Rest(r) => {
                let background = left_running.get(r.session.as_str()).is_some_and(|at| now - at < CLAIM_LASTS);
                if !ledger.get(&r.session).is_some_and(|s| s.running(now)) {
                    ledger.idle(&r.session, background, now);
                }
            }
            Step::Arrive(a) => match ledger.judge(&a.folder, now) {
                Verdict::Certain(id) => found.credit(&id, a, true),
                Verdict::Likely(id) => {
                    let votes = lately.around(&a.folder, now - CLAIM_LASTS);
                    let own = votes.iter().find(|(s, _)| *s == id).map_or(0, |(_, n)| *n);
                    let mut rivals: Vec<String> = votes.iter().filter(|(s, n)| *s != id && *n >= own).map(|(s, _)| s.to_string()).collect();
                    // A quick look around does not beat someone busy there.
                    if rivals.is_empty() {
                        found.credit(&id, a, true);
                    } else {
                        rivals.truncate(MOST_NAMED);
                        rivals.push(id);
                        found.doubt(&rivals, a);
                    }
                }
                Verdict::Shared(ids) => found.doubt(&ids, a),
                Verdict::Elsewhere(_) | Verdict::Nobody => {
                    let votes = lately.around(&a.folder, now - RECENT);
                    let most = votes.first().map_or(0, |(_, n)| *n);
                    let busiest = votes.iter().take_while(|(_, n)| *n * 2 > most).take(MOST_NAMED);
                    found.doubt(&busiest.map(|(s, _)| s.to_string()).collect::<Vec<_>>(), a);
                }
            },
        }
    }
    found
}

/// When the files directly inside a folder were put there. `None` if it cannot
/// be read, or is gone by now.
fn arrivals_in(folder: &str, buf: &mut sys::Buffer) -> Option<Vec<Arrival>> {
    let mut by_time: BTreeMap<i64, u64> = BTreeMap::new();
    sys::arrivals(folder.as_bytes(), buf, |at, bytes| *by_time.entry(at).or_default() += bytes).ok()?;
    let folder = folder.trim_start_matches('/');
    Some(by_time.into_iter().map(|(at, bytes)| Arrival { at, folder: folder.into(), bytes }).collect())
}

/// The session whose command started another one, such as `codex exec`.
fn parents(ran: &[Ran], transcripts: &FxHashMap<&str, &Transcript>) -> FxHashMap<String, String> {
    let starts_agents = |r: &&Ran| Agent::ALL.iter().any(|a| r.command.contains(a.program()));
    let starters: Vec<&Ran> = ran.iter().filter(starts_agents).collect();
    let sessions: FxHashSet<&str> = ran.iter().map(|r| r.session.as_str()).collect();
    let parent = |id: &&str| {
        let t = transcripts.get(id)?;
        let at = transcripts::started(t)?;
        let around = |r: &&&Ran| r.session != **id && r.start <= at && at <= r.end && r.command.contains(t.agent.program());
        Some((id.to_string(), starters.iter().find(around)?.session.clone()))
    };
    if starters.is_empty() { FxHashMap::default() } else { sessions.iter().filter_map(parent).collect() }
}

pub fn run(path: &Path, limit: usize, ask: impl Fn(&Request) -> Result<Response>) -> Result<Blame> {
    sys::be_a_quiet_observer();
    let path = client::resolve(path)?;
    let Response::Heavy(heavy) = ask(&Request::Heavy { path, limit: FOLDERS })? else {
        return Err(crate::error::Error::Daemon("answered a different question; run `dsk stop` and retry".into()));
    };
    let home = transcripts::home();
    let read = transcripts::in_parallel_with(&heavy.folders, READERS, sys::buffer, |buf, f| arrivals_in(f, buf));
    let unreadable = read.iter().filter(|r| r.is_none()).count();
    let mut arrivals: Vec<Arrival> = read.into_iter().flatten().flatten().collect();
    arrivals.sort_by_key(|a| a.at);
    let total = arrivals.iter().map(|a| a.bytes).sum();
    let all = transcripts::all(&home);
    let by_session: FxHashMap<&str, &Transcript> = all.iter().map(|t| (t.session.as_str(), t)).collect();

    // A folder named after a session is that session's, whenever it was made.
    let mut found = Found::default();
    let (named, open): (Vec<Arrival>, Vec<Arrival>) =
        arrivals.into_iter().partition(|a| a.folder.split('/').any(|part| by_session.contains_key(part)));
    for a in &named {
        if let Some(id) = a.folder.split('/').find(|part| by_session.contains_key(part)) {
            found.credit(id, a, true);
        }
    }
    let (since, until) = (open.first().map_or(0, |a| a.at), open.last().map_or(0, |a| a.at));
    let matters = |r: &Ran| {
        let next = open.partition_point(|a| a.at < r.start);
        open.get(next).is_some_and(|a| a.at <= r.end + RECENT)
    };
    let ran: Vec<Ran> = transcripts::commands(&all, since, until, &home).into_iter().filter(matters).collect();
    let parents = parents(&ran, &by_session);

    let parts: Vec<&[Arrival]> = open.chunks((open.len() / (READERS * 4)).max(1000)).collect();
    let results = transcripts::in_parallel(&parts, READERS, |part| {
        let (from, to) = (part.first().map_or(0, |a| a.at), part.last().map_or(0, |a| a.at));
        let near: Vec<&Ran> = ran.iter().filter(|r| r.start <= to && r.end + RECENT >= from).collect();
        let mut projects: FxHashMap<PathBuf, Option<String>> = FxHashMap::default();
        let mut who = |r: &Ran| {
            // Of a deleted worktree only the repository around it is left,
            // which is not where the session worked.
            let project = projects.entry(r.cwd.clone()).or_insert_with(|| r.cwd.is_dir().then(|| hook::project(&r.cwd, &home)).flatten());
            Who {
                session: r.session.clone(),
                agent: r.agent.id().into(),
                cwd: r.cwd.to_string_lossy().trim_start_matches('/').into(),
                parent: parents.get(&r.session).cloned(),
                project: project.clone(),
                scratch: None,
            }
        };
        replay(&near, part, &mut who, &home)
    });
    let found = results.into_iter().fold(found, Found::merge);

    let codex_titles = transcripts::codex_titles(&home);
    let mut sessions: Vec<(String, Tally)> = found.sessions.into_iter().collect();
    sessions.sort_by_key(|(_, t)| std::cmp::Reverse((t.likely.values().sum::<u64>(), t.maybe.values().sum::<u64>())));
    let places = |amounts: &BTreeMap<String, u64>, limit: usize| -> Vec<Place> {
        let absolute = |(path, bytes)| Place { path: format!("/{path}"), bytes };
        spread::by_folder(amounts.iter().map(|(p, b)| (p.as_str(), *b)), limit).into_iter().map(absolute).collect()
    };
    let count = sessions.len();
    let culprit = |(id, t): (String, Tally)| {
        let transcript = by_session.get(id.as_str());
        Culprit {
            agent: transcript.map_or("", |t| t.agent.id()).into(),
            title: transcript.and_then(|t| transcripts::title(t, &codex_titles)),
            transcript: transcript.map(|t| t.path.display().to_string()),
            likely: t.likely.values().sum(),
            places: places(if t.likely.is_empty() { &t.maybe } else { &t.likely }, 5),
            maybe: t.maybe.values().sum(),
            shared: t.shared,
            first: t.first,
            last: t.last,
            id,
        }
    };
    Ok(Blame {
        path: heavy.path,
        total,
        sessions: count,
        culprits: sessions.into_iter().take(limit).map(culprit).collect(),
        maybe: found.maybe,
        unknown: found.unknown.values().sum(),
        unknown_places: places(&found.unknown, 5),
        not_read: heavy.left_out,
        unreadable,
    })
}
