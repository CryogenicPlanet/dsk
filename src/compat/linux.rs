//! `dsk --compatibility` on Linux: runs the real `du`. GNU `du` also counts the
//! blocks of folders themselves, which the index doesn't keep.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

pub fn run(args: &[OsString]) -> ExitCode {
    let error = Command::new("du").args(args).exec();
    eprintln!("dsk: running du: {error}");
    ExitCode::FAILURE
}
