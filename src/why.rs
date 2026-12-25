//! `dsk why`: where every byte of the disk is.

use crate::client;
use crate::error::{Context, Result};
use crate::proto::{Request, Response};
use crate::render::{bold, dim, expect, nice, size};
use crate::sys::{self, VOLUME};
use serde::Serialize;
use std::path::Path;

#[cfg_attr(target_os = "macos", path = "why/macos.rs")]
#[cfg_attr(target_os = "linux", path = "why/linux.rs")]
mod system;

#[derive(Serialize)]
struct Why {
    total: u64,
    free: u64,
    free_with_purgeable: Option<u64>,
    volumes: Vec<(String, u64)>,
    /// Container space in no mounted volume, such as Recovery.
    unmounted: u64,
    files_on_disk: u64,
    files_du: u64,
    files_logical: u64,
    double_count_risk: u64,
    hidden: u64,
    deleted_but_open: Vec<OpenDeleted>,
    /// `None` if only root can tell.
    snapshots: Option<usize>,
    unreadable: Vec<String>,
}

#[derive(Serialize)]
pub struct OpenDeleted {
    command: String,
    pid: String,
    size: u64,
    name: String,
}

pub fn run(json: bool) -> Result<()> {
    let volumes = system::volumes()?;
    let (status, open, snapshots) = std::thread::scope(|s| {
        let open = s.spawn(system::deleted_but_open);
        let snaps = s.spawn(system::snapshots);
        (client::ask(&Request::Status), open.join().unwrap_or_default(), snaps.join().unwrap_or_default())
    });
    let status = expect(status?, |r| match r {
        Response::Status(s) => Some(s),
        _ => None,
    })?;
    let space = sys::space(Path::new(VOLUME)).context("reading free space")?;
    let space = sys::other_disks().iter().fold(space, |a, (_, b)| sys::Space { total: a.total + b.total, free: a.free + b.free });
    let used = space.total - space.free;
    let data_used = volumes.iter().find(|v| v.0 == VOLUME).map_or(used, |v| v.1);
    let unmounted = if volumes.is_empty() { 0 } else { used.saturating_sub(volumes.iter().map(|v| v.1).sum()) };
    let w = Why {
        total: space.total,
        free: space.free,
        free_with_purgeable: sys::free_with_purgeable(Path::new(VOLUME)),
        unmounted,
        volumes,
        files_on_disk: status.on_disk,
        files_du: status.du,
        files_logical: status.logical,
        double_count_risk: status.overlap,
        hidden: data_used.saturating_sub(status.on_disk),
        deleted_but_open: open,
        snapshots,
        unreadable: status.unreadable,
    };
    if json {
        println!("{}", serde_json::to_string(&w)?);
        return Ok(());
    }
    print_why(&w, data_used);
    Ok(())
}

fn print_why(w: &Why, data_used: u64) {
    let line = |bytes: u64, text: &str| println!("{:>9}  {text}", size(bytes));
    println!("{}", bold("The disk"));
    line(w.total, "total");
    line(w.free, "free");
    if let Some(p) = w.free_with_purgeable.and_then(|f| f.checked_sub(w.free)).filter(|p| *p > 0) {
        line(p, "more that macOS would purge on demand (Finder counts this as free)");
    }
    for (path, used) in &w.volumes {
        line(*used, &if system::is_swap(path) { format!("{path}  (swap)") } else { path.clone() });
    }
    if !w.volumes.is_empty() {
        line(w.unmounted, "unmounted volumes, such as Recovery");
    }
    if w.volumes.iter().any(|(path, used)| system::is_swap(path) && *used > 2_000_000_000) {
        println!("{}", dim("swap is memory that macOS moved to disk. A restart clears it, and quitting apps may shrink it."));
        println!("{}", dim("Don't delete the swap files: they are in use."));
    }
    println!("\n{}", bold("Your files, four ways"));
    line(w.files_logical, "what files claim (counts holes in sparse files)");
    line(w.files_du, "what du adds up (counts every clone in full)");
    line(w.files_on_disk, "actually on disk, each block once");
    line(data_used, "what the filesystem says is used");
    if data_used + 1_000_000_000 < w.files_on_disk {
        println!("{}", dim("files can use less than dsk says when the filesystem compresses them, as btrfs does"));
    }
    if w.double_count_risk > 0 {
        println!("{}", dim(&format!("up to {} may still be counted twice: edited clones that share some blocks", size(w.double_count_risk))));
    }
    println!("\n{}", bold(&format!("{} is in no file dsk can see", size(w.hidden))));
    let open: u64 = w.deleted_but_open.iter().map(|o| o.size).sum();
    line(open, "deleted files still held open (quit the app to free it)");
    for o in w.deleted_but_open.iter().take(5).filter(|o| o.size > 50_000_000) {
        println!("{}", dim(&format!("           {} {} ({}) {}", size(o.size), o.command, o.pid, nice(&o.name))));
    }
    if let Some(n) = w.snapshots {
        println!("{n:>9}  snapshots on the data volume");
    }
    println!("{:>9}  folders only root or {} can read", w.unreadable.len(), sys::NAME);
    println!("{}", dim("           the rest is filesystem metadata, extended attributes, snapshots and those folders"));
}
