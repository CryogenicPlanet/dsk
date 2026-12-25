//! Thin, safe wrappers over the system calls everything else is built on. Each
//! system has a module of its own with the same functions.

use std::ffi::{CString, c_int};
use std::io;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;

/// In an answer of `private_size`: the file has no blocks of its own, and the
/// other bits tell whose it shares.
pub const COPY: u64 = 1 << 63;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `skip` marks mount points, automount triggers and cloud placeholders:
    /// opening those leaves the volume or makes macOS download things.
    Dir { empty: bool, skip: bool },
    File { nlink: u32, logical: u64, alloc: u64, clone_id: u64, refcnt: u32, may_share: bool, dataless: bool },
}

#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub name: &'a [u8],
    pub ino: u64,
    pub mtime: i64,
    pub kind: Kind,
}

fn cstr(path: &[u8]) -> io::Result<CString> {
    CString::new(path).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

struct Fd(c_int);
impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: we own the descriptor.
        unsafe { libc::close(self.0) };
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Stat {
    pub ino: u64,
    pub dev: i32,
    pub alloc: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// `Dec 8 02:11`, or with the year when that is not this year.
pub fn date(at: i64) -> String {
    let parts = |at: i64| {
        // SAFETY: `tm` is plain data that localtime_r fills in.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&at, &mut tm);
            tm
        }
    };
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = parts(at);
    let month = MONTHS.get(t.tm_mon as usize).copied().unwrap_or("?");
    if t.tm_year == parts(now()).tm_year {
        format!("{month} {} {:02}:{:02}", t.tm_mday, t.tm_hour, t.tm_min)
    } else {
        format!("{month} {} {}", t.tm_mday, t.tm_year + 1900)
    }
}

/// Processor time this process has used, across all threads.
pub fn cpu_time() -> std::time::Duration {
    // SAFETY: rusage is plain data, filled in by the call.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let of = |t: libc::timeval| std::time::Duration::new(t.tv_sec.max(0) as u64, t.tv_usec.max(0) as u32 * 1000);
    of(ru.ru_utime) + of(ru.ru_stime)
}

pub fn now() -> i64 {
    // SAFETY: a null argument is allowed.
    unsafe { libc::time(std::ptr::null_mut()) }
}
