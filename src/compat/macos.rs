//! `dsk --compatibility`: takes the arguments of macOS's `du` and prints what
//! it would print, so that `du` can be an alias for it.
//!
//! What the index can answer exactly comes from there. Everything else goes to
//! `/usr/bin/du` with the same arguments, so every option works, only slower.

use crate::client;
use crate::daemon::VOLUME;
use crate::proto::{Request, Response};
use crate::sys;
use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

const DU: &str = "/usr/bin/du";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Blocks(u64),
    /// `-h` and `--si`: whether 1K is 1000 bytes.
    Human { decimal: bool },
}

/// A `du` command that the index may be able to answer.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub unit: Unit,
    pub depth: usize,
    pub total: bool,
    pub follow: bool,
    pub one_volume: bool,
    pub paths: Vec<OsString>,
}

/// Reads arguments the way `du` does: options may be joined, and end at the
/// first path. `None` for what only `du` can do, mistakes included.
pub fn plan(args: &[OsString], block_size_set: bool) -> Option<Plan> {
    let mut unit = None;
    let (mut summary, mut depth) = (false, None);
    let (mut total, mut follow, mut one_volume) = (false, false, false);
    let mut rest = args.iter();
    let mut paths = Vec::new();
    while let Some(arg) = rest.next() {
        let bytes = arg.as_bytes();
        if bytes == b"--" {
            break;
        }
        if bytes == b"--si" {
            unit = Some(Unit::Human { decimal: true });
            continue;
        }
        let Some(letters) = bytes.strip_prefix(b"-").filter(|l| !l.is_empty()) else {
            paths.push(arg.clone());
            break;
        };
        for (i, letter) in letters.iter().enumerate() {
            match letter {
                b's' => summary = true,
                b'h' => unit = Some(Unit::Human { decimal: false }),
                b'k' => unit = Some(Unit::Blocks(1 << 10)),
                b'm' => unit = Some(Unit::Blocks(1 << 20)),
                b'g' => unit = Some(Unit::Blocks(1 << 30)),
                b'c' => total = true,
                b'x' => one_volume = true,
                b'H' => follow = true,
                b'P' => follow = false,
                b'r' => {}
                b'd' => {
                    let joined = &letters[i + 1..];
                    let value = if joined.is_empty() { rest.next()?.as_bytes() } else { joined };
                    let digits = !value.is_empty() && value.iter().all(u8::is_ascii_digit);
                    depth = Some(std::str::from_utf8(value).ok().filter(|_| digits)?.parse().ok()?);
                    break;
                }
                _ => return None,
            }
        }
    }
    paths.extend(rest.cloned());
    if paths.is_empty() {
        paths.push(".".into());
    }
    let unit = match unit {
        Some(unit) => unit,
        None if block_size_set => return None,
        None => Unit::Blocks(512),
    };
    let depth = match (summary, depth) {
        (true, Some(_)) => return None,
        (true, None) => 0,
        (false, depth) => depth.unwrap_or(usize::MAX),
    };
    Some(Plan { unit, depth, total, follow, one_volume, paths })
}

#[link(name = "util")]
unsafe extern "C" {
    fn humanize_number(buf: *mut libc::c_char, len: usize, number: i64, suffix: *const libc::c_char, scale: i32, flags: i32) -> i32;
}

/// An amount as `du` prints it, rounded the same way.
pub fn amount(bytes: u64, unit: Unit) -> String {
    const AUTOSCALE: i32 = 0x20;
    const DECIMAL: i32 = 0x01;
    const NOSPACE: i32 = 0x02;
    const B: i32 = 0x04;
    const DIVISOR_1000: i32 = 0x08;
    match unit {
        Unit::Blocks(size) => bytes.div_ceil(size).to_string(),
        Unit::Human { decimal } => {
            let mut buf = [0u8; 5];
            let flags = DECIMAL | NOSPACE | B | if decimal { DIVISOR_1000 } else { 0 };
            let number = i64::try_from(bytes).unwrap_or(i64::MAX);
            // SAFETY: writes at most `buf.len()` bytes, with a final zero.
            unsafe { humanize_number(buf.as_mut_ptr().cast(), buf.len(), number, c"".as_ptr(), AUTOSCALE, flags) };
            let text = buf.split(|b| *b == 0).next().unwrap_or_default();
            format!("{:>4}", String::from_utf8_lossy(text))
        }
    }
}

/// Whether another volume is mounted somewhere below these folders.
fn holds_a_mount(folders: &[String]) -> bool {
    let below = |mount: &str, folder: &str| mount.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'));
    sys::mounts().into_iter().filter(|m| m.path != "/").any(|m| {
        let real = if m.path.starts_with(VOLUME) { m.path } else { format!("{VOLUME}{}", m.path) };
        folders.iter().any(|f| below(&real, f))
    })
}

enum Operand {
    File(u64),
    /// Its place among the folders asked about.
    Folder(usize),
}

pub struct Output {
    pub out: Vec<u8>,
    pub errors: Vec<u8>,
}

/// What `du` would print, or `None` when only `du` itself can tell.
pub fn answer(plan: &Plan, ask: impl FnOnce(&Request) -> Option<Response>) -> Option<Output> {
    let volume = std::fs::metadata(VOLUME).ok()?.dev();
    let mut folders: Vec<String> = Vec::new();
    let mut operands = Vec::new();
    for path in &plan.paths {
        let path = Path::new(path);
        let meta = if plan.follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) }.ok()?;
        if meta.dev() != volume || (!meta.is_dir() && meta.nlink() > 1 && plan.paths.len() > 1) {
            return None;
        }
        operands.push(if meta.is_dir() {
            // The system volume has the same device number, but another path.
            let real = String::from_utf8(sys::real_path(path).ok()?).ok()?;
            folders.push(Some(real).filter(|r| Path::new(r).starts_with(VOLUME))?);
            Operand::Folder(folders.len() - 1)
        } else {
            Operand::File(meta.blocks() * 512)
        });
    }
    let mut sorted: Vec<&Path> = folders.iter().map(Path::new).collect();
    sorted.sort_unstable();
    // Then what is counted for one depends on the others.
    if sorted.windows(2).any(|w| w[1].starts_with(w[0])) || (!plan.one_volume && holds_a_mount(&folders)) {
        return None;
    }
    let trees = if folders.is_empty() {
        Vec::new()
    } else {
        let Response::Du(du) = ask(&Request::Du { paths: folders, depth: plan.depth })? else { return None };
        du.folders
    };

    let mut output = Output { out: Vec::new(), errors: Vec::new() };
    let mut sum = 0;
    for (path, operand) in plan.paths.iter().zip(operands) {
        let full = |inside: &str| {
            let mut full = path.as_bytes().to_vec();
            if !inside.is_empty() {
                full.push(b'/');
                full.extend(inside.as_bytes());
            }
            full
        };
        let mut line = |inside: &str, bytes: u64| {
            output.out.extend(amount(bytes, plan.unit).into_bytes());
            output.out.push(b'\t');
            output.out.extend(full(inside));
            output.out.push(b'\n');
        };
        match operand {
            Operand::File(bytes) => {
                line("", bytes);
                sum += bytes;
            }
            Operand::Folder(at) => {
                let tree = trees.get(at)?;
                tree.rows.iter().for_each(|(inside, bytes)| line(inside, *bytes));
                sum += tree.total;
                for inside in &tree.unreadable {
                    let full = full(inside);
                    // If this process may read it, dsk's total is too low.
                    let error = std::fs::read_dir(OsStr::from_bytes(&full)).err().filter(|e| e.kind() == ErrorKind::PermissionDenied)?;
                    let reason = error.to_string();
                    output.errors.extend(b"du: ");
                    output.errors.extend(full);
                    output.errors.extend(format!(": {}\n", reason.split(" (os error").next().unwrap_or(&reason)).into_bytes());
                }
            }
        }
    }
    if plan.total {
        output.out.extend(format!("{}\ttotal\n", amount(sum, plan.unit)).into_bytes());
    }
    Some(output)
}

pub fn run(args: &[OsString]) -> ExitCode {
    let block_size_set = std::env::var_os("BLOCKSIZE").is_some();
    if let Some(output) = plan(args, block_size_set).and_then(|p| answer(&p, client::ask_now)) {
        let _ = std::io::stderr().write_all(&output.errors);
        let written = std::io::stdout().write_all(&output.out);
        return if written.is_ok() && output.errors.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    let error = Command::new(DU).args(args).exec();
    eprintln!("dsk: running {DU}: {error}");
    ExitCode::FAILURE
}
