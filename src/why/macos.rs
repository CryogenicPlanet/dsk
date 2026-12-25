//! What macOS keeps besides files.

use super::OpenDeleted;
use crate::error::{Error, Result};
use crate::sys::{self, VOLUME};
use std::path::Path;
use std::process::Command;

/// Deleted files keep their space until every process closes them.
pub fn deleted_but_open() -> Vec<OpenDeleted> {
    let Ok(out) = Command::new("/usr/sbin/lsof").args(["-nP", "-w", "+L1", "-F", "pcfsin"]).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let (mut pid, mut command) = (String::new(), String::new());
    let mut size = 0;
    let mut ino = String::new();
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for line in text.lines().filter(|l| l.is_char_boundary(1) && !l.is_empty()) {
        let (field, value) = line.split_at(1);
        match field {
            "p" => pid = value.into(),
            "c" => command = value.into(),
            "f" => (size, ino) = (0, String::new()),
            "s" => size = value.parse().unwrap_or(0),
            "i" => ino = value.into(),
            "n" if size > 0 && seen.insert(ino.clone()) => {
                found.push(OpenDeleted { command: command.clone(), pid: pid.clone(), size, name: value.into() });
            }
            _ => {}
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.size));
    found
}

fn snapshots_of(device: &str) -> usize {
    Command::new("/usr/sbin/diskutil")
        .args(["apfs", "listSnapshots", device])
        .output()
        .map_or(0, |o| String::from_utf8_lossy(&o.stdout).matches("Name:").count())
}

/// `/dev/disk3s1s1` -> `/dev/disk3s1`: a mounted snapshot is not a new volume.
fn volume(device: &str) -> &str {
    device.match_indices('s').nth(2).map_or(device, |(i, _)| &device[..i])
}

/// `/dev/disk3s1s1` -> `/dev/disk3`
fn container(device: &str) -> &str {
    let digits = device.strip_prefix("/dev/disk").map_or(0, |d| d.bytes().take_while(u8::is_ascii_digit).count());
    &device[..(9 + digits).min(device.len())]
}

fn data_device() -> Result<String> {
    let data = sys::mounts().into_iter().find(|m| m.path == VOLUME).map(|m| m.device);
    data.ok_or_else(|| Error::Daemon("the data volume is not mounted".into()))
}

pub fn snapshots() -> Option<usize> {
    data_device().ok().map(|d| snapshots_of(&d))
}

/// What each volume that shares the disk uses.
pub fn volumes() -> Result<Vec<(String, u64)>> {
    let data = data_device()?;
    let mut seen = std::collections::HashSet::new();
    let mut volumes: Vec<(String, u64)> = sys::mounts()
        .iter()
        .filter(|m| container(&m.device) == container(&data) && seen.insert(volume(&m.device).to_string()))
        .filter_map(|m| Some((m.path.clone(), sys::volume_used(Path::new(&m.path))?)))
        .collect();
    volumes.sort_by_key(|v| std::cmp::Reverse(v.1));
    Ok(volumes)
}

/// Whether this is where the swap files are.
pub fn is_swap(volume: &str) -> bool {
    volume == sys::SWAP
}
