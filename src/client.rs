//! Talks to the daemon, starting it when needed.

use crate::daemon::{self, Paths, VOLUME};
use crate::error::{Context, Error, Result};
use crate::proto::{Phase, Request, Response};
use crate::sys;
use std::io::{BufRead, BufReader, ErrorKind, IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The path as the index knows it: absolute, without symlinks or firmlinks.
pub fn resolve(path: &Path) -> Result<String> {
    if path == Path::new("/") {
        return Ok(VOLUME.into());
    }
    let real = sys::real_path(path).context(path.display().to_string())?;
    Ok(String::from_utf8_lossy(&real).into_owned())
}

fn exchange(stream: UnixStream, request: &Request) -> Result<Response> {
    let mut line = serde_json::to_string(request)?;
    line.push('\n');
    (&stream).write_all(line.as_bytes()).context("asking the daemon")?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).context("reading the daemon's answer")?;
    Ok(serde_json::from_str(&reply)?)
}

/// Starts the daemon as a child of this terminal, not through launchd, so it
/// inherits the terminal's Full Disk Access instead of needing its own.
fn start(paths: &Paths) -> Result<()> {
    std::fs::create_dir_all(&paths.dir).context("creating the state directory")?;
    let log = std::fs::File::create(paths.log()).context("opening the daemon log")?;
    let exe = std::env::current_exe().context("finding the dsk binary")?;
    let mut command = Command::new(exe);
    command.arg("daemon").current_dir("/").stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().context("starting the daemon")?;
    Ok(())
}

pub fn start_if_stopped(paths: &Paths) -> Result<()> {
    match UnixStream::connect(paths.socket()) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Ok(()),
        Err(_) => start(paths),
    }
}

/// Connects to a running daemon. While a new version takes over, which is only
/// done on Linux, nobody listens for a moment, but the lock is still held.
fn reach(paths: &Paths) -> std::io::Result<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match UnixStream::connect(paths.socket()) {
            Err(e) if cfg!(target_os = "linux") && e.kind() == ErrorKind::ConnectionRefused && Instant::now() < deadline && is_locked(paths) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

fn is_locked(paths: &Paths) -> bool {
    // SAFETY: valid descriptor; closing the file gives the lock back.
    std::fs::File::open(paths.lock()).is_ok_and(|f| unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0)
}

/// Says something to a running daemon. Gives up rather than hold up an agent;
/// the daemon still acts on what it was told.
pub fn tell(request: &Request, wait: Duration) -> Option<Response> {
    let stream = reach(&Paths::from_env()).ok()?;
    stream.set_read_timeout(Some(wait)).ok()?;
    stream.set_write_timeout(Some(wait)).ok()?;
    exchange(stream, request).ok()
}

fn connect(paths: &Paths) -> Result<UnixStream> {
    let socket = paths.socket();
    match reach(paths) {
        Ok(s) => return Ok(s),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return Err(Error::Sandboxed),
        Err(_) => {}
    }
    start(paths)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        std::thread::sleep(Duration::from_millis(10));
        match UnixStream::connect(&socket) {
            Ok(s) => return Ok(s),
            Err(_) if Instant::now() < deadline => {}
            Err(_) => {
                let log = std::fs::read_to_string(paths.log()).unwrap_or_default();
                return Err(Error::Daemon(format!("did not start. {}", log.trim())));
            }
        }
    }
}

/// Asks once, waiting (with progress) while the index is being built.
///
/// A question about one folder does not wait for the whole disk: with no index
/// yet, it is answered from disk first, and the daemon starts afterwards so the
/// two scans do not compete. It is also read from disk in a sandbox that blocks
/// the daemon.
pub fn ask(request: &Request) -> Result<Response> {
    let paths = Paths::from_env();
    let one_folder = daemon::folder(request).is_some_and(|path| path != VOLUME);
    // Only the main filesystem is indexed. Others are read each time.
    if daemon::folder(request).is_some_and(|path| sys::is_elsewhere(Path::new(path))) {
        return daemon::answer_unindexed(request);
    }
    if one_folder && !paths.index().exists() && UnixStream::connect(paths.socket()).is_err() {
        let answer = daemon::answer_unindexed(request)?;
        start(&paths)?;
        return Ok(answer);
    }
    let progress = std::io::stderr().is_terminal();
    let mut shown = false;
    let mut cut_off = !cfg!(target_os = "linux");
    loop {
        let stream = match connect(&paths) {
            Err(Error::Sandboxed) if one_folder => return daemon::answer_unindexed(request),
            Err(Error::Sandboxed) => return daemon::answer_saved(&paths, request),
            other => other?,
        };
        let answer = match exchange(stream, request) {
            // A new version took over just then, and knows the answer too.
            Err(_) if !std::mem::replace(&mut cut_off, true) => continue,
            other => other?,
        };
        match answer {
            Response::Busy { phase, files, dirs } => {
                if phase == Phase::Scanning && one_folder {
                    return daemon::answer_unindexed(request);
                }
                if progress {
                    match phase {
                        Phase::Loading => eprint!("\r\x1b[Kloading the index..."),
                        Phase::Scanning => {
                            eprint!("\r\x1b[Kfirst scan: {:.1}M files, {:.1}M folders...", files as f64 / 1e6, dirs as f64 / 1e6);
                        }
                    }
                    shown = true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Response::Error { message } => return Err(Error::Daemon(message)),
            answer => {
                if shown {
                    eprint!("\r\x1b[K");
                }
                return Ok(answer);
            }
        }
    }
}

#[cfg(target_os = "macos")]
/// Asks a question that something else can answer too, so it does not wait for
/// a scan. Starts the daemon if needed, so that it can answer the next one.
pub fn ask_now(request: &Request) -> Option<Response> {
    let paths = Paths::from_env();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match exchange(connect(&paths).ok()?, request).ok()? {
            Response::Busy { phase: Phase::Loading, .. } if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Response::Busy { .. } | Response::Error { .. } => return None,
            answer => return Some(answer),
        }
    }
}

/// Has a running daemon continue as this version of dsk.
pub fn restart() -> Result<()> {
    let paths = Paths::from_env();
    let Ok(stream) = reach(&paths) else {
        println!("not running");
        return Ok(());
    };
    let exe = std::env::current_exe().context("finding the dsk binary")?;
    let request = Request::Restart { exe: exe.to_string_lossy().into_owned() };
    if !matches!(exchange(stream, &request), Ok(Response::Ok)) {
        // macOS, or a version that can't do that yet.
        stop()?;
        start(&paths)?;
    }
    println!("restarted");
    Ok(())
}

pub fn stop() -> Result<()> {
    let paths = Paths::from_env();
    let Ok(stream) = reach(&paths) else {
        println!("not running");
        return Ok(());
    };
    exchange(stream, &Request::Stop)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    // The socket disappears once the index is safely on disk.
    while paths.socket().exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("stopped");
    Ok(())
}
