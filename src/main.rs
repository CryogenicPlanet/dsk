mod account;
mod alerts;
mod blame;
#[cfg(target_os = "linux")]
mod btrfs;
mod client;
#[cfg_attr(target_os = "macos", path = "compat/macos.rs")]
#[cfg_attr(target_os = "linux", path = "compat/linux.rs")]
mod compat;
mod daemon;
mod error;
mod events;
mod help;
mod history;
mod hook;
mod index;
mod ledger;
mod pick;
mod proto;
mod render;
mod scan;
mod setup;
mod spread;
mod store;
mod sys;
mod transcripts;
mod upgrade;
mod why;
#[cfg(test)]
mod tests;

use clap::{Parser, Subcommand};
use error::{Context, Result};
use proto::{Request, Response};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Shows where this computer's disk space went, and which AI agent used it
#[derive(Parser)]
#[command(version, after_long_help = help::MAIN, args_conflicts_with_subcommands = false, subcommand_precedence_over_arg = true)]
struct Cli {
    /// Print JSON instead of a table
    #[arg(long, global = true)]
    json: bool,
    /// With a folder, ls, top or blame: read straight from disk, without the background index
    #[arg(long, global = true)]
    no_index: bool,
    /// With a folder, ls or top: show nested folders, 3 levels deep or as many as given (--tree 5)
    #[arg(long, global = true, value_name = "DEPTH", num_args = 0..=1, default_missing_value = "3", require_equals = true)]
    tree: Option<usize>,
    /// Act as `du`: what follows are du's own options, and it prints what du would. Has to come first
    #[arg(long, value_name = "DU OPTIONS", num_args = 0.., allow_hyphen_values = true)]
    compatibility: Option<Vec<OsString>>,
    /// Folder to look into; leave out for an overview of the whole disk
    path: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Sizes of the folders inside a folder
    #[command(after_long_help = help::LS)]
    Ls {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// The folders that best explain where space is, at any depth
    #[command(after_long_help = help::TOP)]
    Top {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// What grew and shrank recently
    #[command(after_long_help = help::GROW)]
    Grow {
        #[arg(default_value = "/")]
        path: PathBuf,
        /// How far back: 10m, 3h, 2d, 1w
        #[arg(short, long, default_value = "24h", value_parser = parse_age)]
        since: i64,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Largest single files (32 MB and up)
    #[command(after_long_help = help::FILES)]
    Files {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// What an agent session added to the disk and has not cleaned up
    #[command(after_long_help = help::SESSION)]
    Session {
        /// Session id or the start of it; leave out for the session this runs in
        id: Option<String>,
    },
    /// Every agent session, by how much space it still holds
    #[command(after_long_help = help::AGENTS)]
    Agents {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Which agent sessions made a folder's files, going by their transcripts
    #[command(after_long_help = help::BLAME)]
    Blame {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
    },
    /// When agents are told about the space they added
    #[command(after_long_help = help::ALERTS)]
    Alerts {
        /// Tell them each time a session adds this much: 1gb, 500mb
        #[arg(long, value_name = "SIZE", value_parser = alerts::parse_size)]
        every: Option<u64>,
        /// Stay silent while more than this is free: 20%, 100gb
        #[arg(long, value_name = "LEVEL", value_parser = alerts::parse_level)]
        below: Option<alerts::Level>,
        /// Never tell them
        #[arg(long, conflicts_with_all = ["every", "below"])]
        off: bool,
        /// Go back to the defaults first
        #[arg(long)]
        reset: bool,
    },
    /// Track agent sessions and teach agents dsk, with hooks and a skill for each
    #[command(after_long_help = help::SETUP)]
    Setup {
        /// Only these agents; leave out to be asked
        #[arg(value_enum, hide_possible_values = true)]
        agents: Vec<setup::Harness>,
        /// Take the hooks and the skill out again
        #[arg(long)]
        remove: bool,
        /// Refresh the hooks and the skill of agents already set up, without asking
        #[arg(long, conflicts_with_all = ["agents", "remove"])]
        update: bool,
        /// Let btrfs tell what changed while dsk wasn't running. Asks for your password once; `--remove` undoes it
        #[arg(long, conflicts_with_all = ["agents", "update"], hide = cfg!(not(target_os = "linux")))]
        btrfs_helper: bool,
    },
    /// Install the latest version of dsk
    #[command(after_long_help = help::UPGRADE)]
    Upgrade {
        /// Only say whether there is a newer version
        #[arg(long)]
        check: bool,
    },
    /// Called by agent hooks
    #[command(hide = true)]
    Hook {
        #[arg(value_parser = hook::Agent::from_id)]
        agent: hook::Agent,
    },
    /// Where every byte of the disk is, including what no file scan can see
    #[command(after_long_help = help::WHY)]
    Why,
    /// Health of the background index
    #[command(after_long_help = help::STATUS)]
    Status,
    /// Throw the index away and scan again
    Rescan,
    /// Restart the background process, if it runs, as this version of dsk
    Restart,
    /// Stop the background process (the next command restarts it)
    Stop,
    /// Run the background process in the foreground
    Daemon,
}

fn parse_age(s: &str) -> std::result::Result<i64, String> {
    let split = s.len() - s.chars().next_back().map_or(0, char::len_utf8);
    let (number, unit) = s.split_at(split);
    let scale = match unit {
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return Err("use a number and a unit, like 10m, 3h, 2d or 1w".into()),
    };
    number.parse::<i64>().ok().filter(|n| *n > 0).and_then(|n| n.checked_mul(scale)).ok_or_else(|| "not a positive number".into())
}

/// Identifies the running binary so an upgraded CLI replaces an old daemon.
/// Read once: the file may be replaced while the daemon runs.
pub fn build_time() -> i64 {
    static BUILD: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *BUILD.get_or_init(|| {
        std::env::current_exe()
            .and_then(std::fs::metadata)
            .map(|m| std::os::unix::fs::MetadataExt::mtime(&m))
            .unwrap_or(0)
    })
}

/// Joins `--tree 5` into `--tree=5` only when a number follows, so that
/// `--tree ~/code` means the default depth and a folder.
fn attach_depth(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    args.fold(Vec::new(), |mut out, arg| {
        let is_depth = arg.to_str().is_some_and(|a| !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit()));
        match out.last_mut() {
            Some(last) if is_depth && last == "--tree" => {
                last.push("=");
                last.push(arg);
            }
            _ => out.push(arg),
        }
        out
    })
}

/// Changes only what was asked for, then shows the result.
fn set_alerts(every: Option<u64>, below: Option<alerts::Level>, off: bool, reset: bool, json: bool) -> Result<()> {
    let paths = daemon::Paths::from_env();
    let old = alerts::Alerts::load(&paths.alerts());
    let mut new = if reset { alerts::Alerts::default() } else { old? };
    new.every = every.or(new.every);
    new.below = below.or(new.below);
    if off || every.is_some() || below.is_some() {
        new.off = off;
    }
    if off || reset || every.is_some() || below.is_some() {
        std::fs::create_dir_all(&paths.dir).context("creating the state directory")?;
        new.save(&paths.alerts())?;
    }
    if json {
        println!("{}", serde_json::to_string(&new)?);
    } else {
        println!("{}", new.describe(&sys::space(Path::new(daemon::VOLUME)).context("reading free space")?));
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    // Before anything else: this copy may do more than its user.
    #[cfg(target_os = "linux")]
    if btrfs::is_helper() {
        return btrfs::serve();
    }
    build_time();
    // Before clap, which would take du's options for its own.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == "--compatibility") {
        end_with_the_reader(None);
        return compat::run(&args.collect::<Vec<_>>());
    }
    match run(Cli::parse_from(attach_depth(std::env::args_os()))) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dsk: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Lets `dsk | head` end quietly instead of failing to print. Hooks and the
/// daemon keep going when nobody listens.
fn end_with_the_reader(command: Option<&Command>) {
    if !matches!(command, Some(Command::Hook { .. } | Command::Daemon)) {
        // SAFETY: only sets a signal's default action, before any thread starts.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
}

fn run(cli: Cli) -> Result<()> {
    end_with_the_reader(cli.command.as_ref());
    if cli.compatibility.is_some() {
        return Err(error::Error::Usage("--compatibility has to come first: dsk --compatibility -sh ~/code".into()));
    }
    let direct = cli.no_index;
    let ask = |r: Request| if direct { daemon::answer_unindexed(&r) } else { client::ask(&r) };
    let look = |path: &Path, limit: usize, spread: bool| {
        let path = client::resolve(path)?;
        ask(match cli.tree {
            Some(depth) => Request::Tree { path, depth, limit },
            None => Request::List { path, limit, spread },
        })
    };
    let shown = if let Some(Command::Agents { limit }) = &cli.command { *limit } else { usize::MAX };
    let response = match (cli.command, &cli.path) {
        (Some(Command::Daemon), _) => return daemon::run(),
        (Some(Command::Stop), _) => return client::stop(),
        (Some(Command::Restart), _) => return client::restart(),
        (Some(Command::Hook { agent }), _) => return hook::run(agent),
        #[cfg(target_os = "linux")]
        (Some(Command::Setup { btrfs_helper: true, remove, .. }), _) => return btrfs::set_up(!remove),
        #[cfg(not(target_os = "linux"))]
        (Some(Command::Setup { btrfs_helper: true, .. }), _) => return Err(error::Error::Usage("only Linux has btrfs".into())),
        (Some(Command::Setup { update: true, .. }), _) => return setup::update(),
        (Some(Command::Setup { agents, remove, .. }), _) => return setup::run(&agents, !remove),
        (Some(Command::Upgrade { check }), _) => return upgrade::run(check),
        (Some(Command::Alerts { every, below, off, reset }), _) => return set_alerts(every, below, off, reset, cli.json),
        (Some(Command::Session { id }), _) => {
            let id = id.map_or_else(hook::current_session, Ok)?;
            ask(Request::Session { id })
        }
        (Some(Command::Agents { .. }), _) => ask(Request::Agents),
        (Some(Command::Blame { path, limit }), _) => {
            let blame = blame::run(&path, limit, |r| if direct { daemon::answer_unindexed(r) } else { client::ask(r) })?;
            if cli.json {
                println!("{}", serde_json::to_string(&blame)?);
            } else {
                render::blame(&blame);
            }
            return Ok(());
        }
        (Some(Command::Why), _) => return why::run(cli.json),
        (None, None) if cli.tree.is_none() => return render::overview(cli.json),
        (None, None) => look(Path::new("/"), 20, false),
        (None, Some(path)) => look(path, 20, false),
        (Some(Command::Ls { path, limit }), _) => look(&path, limit, false),
        (Some(Command::Top { path, limit }), _) => look(&path, limit, true),
        (Some(Command::Grow { path, since, limit }), _) => {
            ask(Request::Grow { path: client::resolve(&path)?, seconds: since, limit })
        }
        (Some(Command::Files { path, limit }), _) => ask(Request::Files { path: client::resolve(&path)?, limit }),
        (Some(Command::Status), _) => ask(Request::Status),
        (Some(Command::Rescan), _) => ask(Request::Rescan),
    }?;
    if cli.json {
        println!("{}", serde_json::to_string(&response)?);
        return Ok(());
    }
    match response {
        Response::List(l) => render::list(&l),
        Response::Tree(t) => render::tree(&t),
        Response::Grow(g) => render::grow(&g),
        Response::Files(f) => render::files(&f),
        Response::Status(s) => render::status(&s),
        Response::Session(s) => render::session(&s),
        Response::Agents(a) => render::agents(a, shown),
        Response::Ok | Response::Note(_) | Response::Heavy(_) | Response::Du(_) => println!("ok"),
        Response::Busy { .. } | Response::Error { .. } => {}
    }
    Ok(())
}
