//! What Linux keeps besides files.

use super::OpenDeleted;
use crate::error::Result;
use std::os::unix::fs::MetadataExt;

/// Deleted files keep their space until every process closes them. Without
/// root, only this user's processes can be looked into.
pub fn deleted_but_open() -> Vec<OpenDeleted> {
    let mut seen = std::collections::HashSet::new();
    let home = std::fs::metadata("/").map(|m| m.dev());
    let list = |path: &std::path::Path| std::fs::read_dir(path).into_iter().flatten().flatten();
    let mut found: Vec<OpenDeleted> = list("/proc".as_ref())
        .filter_map(|p| p.file_name().into_string().ok().filter(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .flat_map(|pid| list(format!("/proc/{pid}/fd").as_ref()).map(move |fd| (pid.clone(), fd.path())))
        .filter_map(|(pid, fd)| {
            let name = std::fs::read_link(&fd).ok()?.into_os_string().into_string().ok()?;
            let name = name.strip_suffix(" (deleted)").filter(|n| n.starts_with('/'))?.to_string();
            let meta = std::fs::metadata(&fd).ok()?;
            // Memory shared between processes looks like a deleted file too.
            let on_disk = !["/memfd:", "/dev/", "/SYSV", "/run/"].iter().any(|p| name.starts_with(p));
            let on_disk = on_disk && (!name.starts_with("/tmp/") || home.as_ref().is_ok_and(|d| *d == meta.dev()));
            (meta.is_file() && on_disk && meta.blocks() > 0 && seen.insert((meta.dev(), meta.ino()))).then(|| OpenDeleted {
                command: std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().into(),
                pid,
                size: meta.blocks() * 512,
                name,
            })
        })
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.size));
    found
}

/// Only root can list them.
pub fn snapshots() -> Option<usize> {
    None
}

/// One filesystem, with nothing beside it.
pub fn volumes() -> Result<Vec<(String, u64)>> {
    Ok(Vec::new())
}

pub fn is_swap(_: &str) -> bool {
    false
}
