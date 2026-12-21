mod account;
mod alerts;
mod blame;
mod client;
mod daemon;
mod error;
mod events;
mod history;
mod hook;
mod index;
mod ledger;
mod proto;
mod render;
mod scan;
mod setup;
mod spread;
mod store;
mod sys;
mod transcripts;
#[cfg(test)]
mod tests;

use clap::{Parser, Subcommand};
use error::{Context, Result};
use proto::{Request, Response};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Fast, honest disk usage for APFS. Run it bare for an overview.
#[derive(Parser)]
#[command(version, about, args_conflicts_with_subcommands = false, subcommand_precedence_over_arg = true)]
struct Cli {
    /// Print JSON instead of a table
    #[arg(long, global = true)]
    json: bool,
    /// Read folders directly from disk, without the background index
    #[arg(long, global = true)]
    no_index: bool,
    /// Show nested folders, 3 levels deep or as many as given: --tree, --tree 5
    #[arg(long, global = true, value_name = "DEPTH", num_args = 0..=1, default_missing_value = "3", require_equals = true)]
    tree: Option<usize>,
    /// Folder to look into; leave out for an overview of the whole disk
    path: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Sizes of the folders inside a folder
    Ls {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// The folders that best explain where space is, at any depth
    Top {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// What grew and shrank recently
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
    Files {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// What an agent session added to the disk and has not cleaned up
    Session {
        /// Session id or the start of it; agents can leave it out
        id: Option<String>,
    },
    /// Every agent session, by how much space it still holds
    Agents {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Which agent sessions made a folder's files, going by their transcripts
    ///
    /// Also covers sessions from before `dsk setup`.
    Blame {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
    },
    /// When agents are told about the space they added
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
    /// Track agent sessions, by adding hooks to the agents on this Mac
    Setup {
        /// Only these agents, instead of all
        #[arg(value_enum)]
        agents: Vec<hook::Agent>,
        /// Take the hooks out again
        #[arg(long)]
        remove: bool,
    },
    /// Called by agent hooks
    #[command(hide = true)]
    Hook {
        #[arg(value_enum)]
        agent: hook::Agent,
    },
    /// Where every byte of the disk is, including what no file scan can see
    Why,
    /// Health of the background index
    Status,
    /// Throw the index away and scan again
    Rescan,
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
    build_time();
    match run(Cli::parse_from(attach_depth(std::env::args_os()))) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dsk: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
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
        (Some(Command::Hook { agent }), _) => return hook::run(agent),
        (Some(Command::Setup { agents, remove }), _) => return setup::run(&agents, !remove),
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
        (Some(Command::Why), _) => return render::why(cli.json),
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
        Response::Ok | Response::Note(_) | Response::Heavy(_) => println!("ok"),
        Response::Busy { .. } | Response::Error { .. } => {}
    }
    Ok(())
}
