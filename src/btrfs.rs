//! Asks btrfs which folders changed since one of its generations. It keeps that
//! for free, but tells only root, so a copy of dsk that is installed for this
//! with `dsk setup --btrfs-helper` asks. That copy does nothing else.

use crate::pick::{Item, pick};
use crate::render::{bold, dim, good};
use rustc_hash::{FxHashMap, FxHashSet};
use std::fs::File;
use std::io::{Error, Result, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

pub const HELPER: &str = "/usr/local/libexec/dsk-btrfs";

const INODE_ITEM: u32 = 1;
const INODE_REF: u32 = 12;
const INODE_EXTREF: u32 = 13;

fn open(path: &[u8]) -> Option<File> {
    File::open(std::ffi::OsStr::from_bytes(path)).ok()
}

/// The generation in which a subvolume last changed, as far as it is on disk.
/// Every later change belongs to this one or a later one.
pub fn generation(path: &[u8]) -> Option<u64> {
    const GET_SUBVOL_INFO: u64 = 0x81F8_943C;
    let file = open(path)?;
    let mut info = [0u64; 63];
    // SAFETY: the kernel writes 504 bytes, the size of `info`.
    (unsafe { libc::ioctl(file.as_raw_fd(), GET_SUBVOL_INFO as _, info.as_mut_ptr()) } == 0).then_some(info[35])
}

/// Inode numbers of the folders in a subvolume where anything changed since a
/// generation: entries, contents of files, or links to them. `None` without
/// the helper.
pub fn changed_folders(path: &[u8], since: u64) -> Option<Vec<u64>> {
    if !Path::new(HELPER).exists() || generation(path)? < since {
        return None;
    }
    let file = open(path)?;
    // SAFETY: valid descriptor. Until then, btrfs keeps some changes to itself.
    unsafe { libc::syncfs(file.as_raw_fd()) };
    let out = Command::new(HELPER).arg(since.to_string()).stdin(file).stderr(Stdio::inherit()).output().ok()?;
    let numbers = || out.stdout.chunks_exact(8).filter_map(|c| c.try_into().ok()).map(u64::from_le_bytes).collect();
    out.status.success().then(numbers)
}

/// Whether this process was given rights that its user doesn't have.
pub fn is_helper() -> bool {
    // SAFETY: reads a constant.
    unsafe { libc::getauxval(libc::AT_SECURE) != 0 }
}

/// What the helper does: `dsk-btrfs GENERATION < SUBVOLUME`.
pub fn serve() -> ExitCode {
    let since = std::env::args().nth(1).and_then(|n| n.parse().ok());
    let answer = since.ok_or_else(|| Error::other("it takes a generation")).and_then(|since| changed(libc::STDIN_FILENO, since));
    let written = answer.and_then(|folders| {
        let bytes: Vec<u8> = folders.into_iter().flat_map(u64::to_le_bytes).collect();
        std::io::stdout().write_all(&bytes)
    });
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dsk-btrfs: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `struct btrfs_ioctl_search_args_v2`, with room for the answer.
#[repr(C)]
struct Search {
    tree: u64,
    objectid: [u64; 2],
    offset: [u64; 2],
    transid: [u64; 2],
    kind: [u32; 2],
    items: u32,
    _unused: [u32; 9],
    size: u64,
    buf: [u64; 32 * 1024],
}

/// Calls `each(object, kind, offset, generation, data)` for the items of a subvolume's
/// tree that lie in parts written since a generation.
fn search(fd: i32, objects: [u64; 2], kinds: [u32; 2], since: u64, mut each: impl FnMut(u64, u32, u64, &[u8])) -> Result<()> {
    const TREE_SEARCH_V2: u64 = 0xC070_9411;
    const HEADER: usize = 32;
    let (mut object, mut kind, mut offset) = (objects[0], kinds[0], 0);
    let mut s = Box::new(Search {
        tree: 0,
        objectid: [0; 2],
        offset: [0; 2],
        transid: [since, u64::MAX],
        kind: [0; 2],
        items: 0,
        _unused: [0; 9],
        size: 0,
        buf: [0; 32 * 1024],
    });
    loop {
        s.objectid = [object, objects[1]];
        s.offset = [offset, u64::MAX];
        s.kind = [kind, kinds[1]];
        s.items = u32::MAX;
        s.size = size_of_val(&s.buf) as u64;
        // SAFETY: `size` is how much fits behind the header.
        if unsafe { libc::ioctl(fd, TREE_SEARCH_V2 as _, &raw mut *s) } != 0 {
            return Err(Error::last_os_error());
        }
        if s.items == 0 {
            return Ok(());
        }
        let mut rest: &[u8] = bytemuck::cast_slice(&s.buf);
        for _ in 0..s.items {
            let Some((header, after)) = rest.split_first_chunk::<HEADER>() else { return Err(Error::other("cut short")) };
            let number = |at: usize| bytemuck::pod_read_unaligned::<u64>(&header[at..at + 8]);
            let [this_kind, len]: [u32; 2] = bytemuck::pod_read_unaligned(&header[24..32]);
            let Some((data, after)) = after.split_at_checked(len as usize) else { return Err(Error::other("cut short")) };
            (object, offset, kind) = (number(8), number(16), this_kind);
            if (kinds[0]..=kinds[1]).contains(&kind) {
                each(object, kind, offset, data);
            }
            rest = after;
        }
        // Go on behind the last one.
        (offset, kind, object) = match (offset.checked_add(1), kind) {
            (Some(next), _) => (next, kind, object),
            (None, ..255) => (0, kind + 1, object),
            (None, _) => (0, 0, object + 1),
        };
        if object > objects[1] {
            return Ok(());
        }
    }
}

fn changed(fd: i32, since: u64) -> Result<Vec<u64>> {
    const TRANSID: usize = 8;
    const NLINK: usize = 40;
    const MODE: usize = 52;
    let number = |data: &[u8], at: usize| data.get(at..at + 4).map_or(0, bytemuck::pod_read_unaligned::<u32>);
    let parent = |kind, offset, data: &[u8]| match kind {
        INODE_REF => Some(offset),
        INODE_EXTREF => data.get(..8).map(bytemuck::pod_read_unaligned::<u64>),
        _ => None,
    };
    let mut folders = FxHashSet::default();
    // Changed files, and how many of their links' folders are still unknown.
    let mut files: FxHashMap<u64, bool> = FxHashMap::default();
    search(fd, [256, u64::MAX - 256], [INODE_ITEM, INODE_EXTREF], since, |ino, kind, offset, data| {
        if kind == INODE_ITEM {
            let transid = data.get(TRANSID..TRANSID + 8).map_or(u64::MAX, bytemuck::pod_read_unaligned::<u64>);
            if transid < since {
                return;
            }
            if number(data, MODE) & libc::S_IFMT as u32 == libc::S_IFDIR as u32 {
                folders.insert(ino);
            } else {
                files.insert(ino, number(data, NLINK) == 1);
            }
        } else if let Some(only) = files.get(&ino).copied()
            && let Some(folder) = parent(kind, offset, data)
        {
            folders.insert(folder);
            if only {
                files.remove(&ino);
            }
        }
    })?;
    // Links that are stored elsewhere, in a part that did not change.
    for ino in files.into_keys() {
        search(fd, [ino, ino], [INODE_REF, INODE_EXTREF], 0, |_, kind, offset, data| folders.extend(parent(kind, offset, data)))?;
    }
    Ok(folders.into_iter().collect())
}

/// Whether the index holds folders that btrfs can answer for.
fn is_used() -> bool {
    let home = std::env::var_os("HOME").unwrap_or_default();
    [b"/", home.as_bytes()].iter().any(|dir| generation(dir).is_some())
}

/// Offers the helper where it is of use and not there yet.
pub fn offer() -> crate::error::Result<()> {
    if Path::new(HELPER).exists() || !is_used() {
        return Ok(());
    }
    println!("\n{}", bold("Your disk uses btrfs. Let it tell dsk what changed after a restart?"));
    println!("{}\n", dim("Without it, dsk reads your files again in the background each time."));
    let items = [
        Item { label: "Yes".into(), note: "installs a small helper with sudo, which may ask for your password".into() },
        Item { label: "No".into(), note: "`dsk setup --btrfs-helper` adds it later".into() },
    ];
    if pick(&items, false)? != Some(vec![0]) {
        println!("{} Left btrfs as it is", dim("–"));
        return Ok(());
    }
    set_up(true)
}

/// Installs or removes the helper with `sudo`, which asks for the password.
pub fn set_up(install: bool) -> crate::error::Result<()> {
    use crate::error::{Context, Error};
    let sudo = |args: &[&str]| {
        println!("sudo {}", args.join(" "));
        let ok = Command::new("sudo").args(args).status().context("running sudo")?.success();
        if ok { Ok(()) } else { Err(Error::Usage(format!("sudo {} failed", args[0]))) }
    };
    if !install {
        if Path::new(HELPER).exists() {
            sudo(&["rm", HELPER])?;
            println!("{} {:<14} removed  {}", good("✓"), "btrfs helper", dim(HELPER));
        }
        return Ok(());
    }
    if !is_used() {
        return Err(Error::Usage("neither / nor your home folder is on btrfs, so this wouldn't help".into()));
    }
    let exe = std::env::current_exe().context("finding the dsk binary")?;
    let exe = exe.to_str().ok_or_else(|| Error::Usage("the path of dsk isn't readable text".into()))?;
    // SAFETY: always succeeds.
    let group = unsafe { libc::getgid() }.to_string();
    sudo(&["install", "-D", "-o", "root", "-g", &group, "-m", "0750", exe, HELPER])?;
    sudo(&["setcap", "cap_sys_admin=ep", HELPER])?;
    println!("{} {:<14} added  {}", good("✓"), "btrfs helper", dim(HELPER));
    Ok(())
}
