//! The Linux calls.

use super::{COPY, Entry, Fd, Kind, Space, Stat, cstr};
use std::ffi::{CStr, c_int};
use std::hash::{Hash, Hasher};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// The index covers the filesystem of `/`, with all its btrfs subvolumes, and
/// the one home is on if that is another.
pub const VOLUME: &str = "/";
/// Whether copying a file so that both share blocks changes nothing about it.
pub const COPIES_GO_UNNOTICED: bool = true;
/// Below this, a file counts as sharing nothing. Asking about every file takes
/// three times as long and changes totals by a few percent.
pub const PRIVATE_SIZE_MIN: u64 = 16 * 1024;
pub const NAME: &str = "Linux";
/// Where dsk keeps its state, below home.
pub const STATE: &str = ".local/state/dsk";

const BTRFS: i64 = 0x9123_683E;
const XFS: i64 = 0x5846_5342;

pub fn as_shown(path: &str) -> &str {
    path
}

pub struct Buffer {
    raw: Vec<u64>,
    path: Vec<u8>,
}

pub fn buffer() -> Buffer {
    Buffer { raw: vec![0; 8 * 1024], path: Vec::with_capacity(1024) }
}

fn statfs(fd: c_int) -> io::Result<libc::statfs> {
    let mut st = MaybeUninit::uninit();
    // SAFETY: a successful call fills the struct.
    unsafe { if libc::fstatfs(fd, st.as_mut_ptr()) == 0 { Ok(st.assume_init()) } else { Err(io::Error::last_os_error()) } }
}

/// The upper bits of an inode number, which filesystems leave unused.
fn upper_bits(a: u64) -> u64 {
    a.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> INODE_BITS << INODE_BITS
}

const INODE_BITS: u32 = 40;

/// The inode number, made to mean one thing only. It repeats between btrfs
/// subvolumes, and ext4 gives a deleted folder's number to the next new one,
/// so the volume and the time a folder was made are mixed in.
fn identity(st: &libc::statx, volume: u64) -> u64 {
    let made = if is_dir(st) && st.stx_mask & libc::STATX_BTIME != 0 {
        upper_bits((st.stx_btime.tv_sec as u64).rotate_left(30) ^ u64::from(st.stx_btime.tv_nsec) ^ 1)
    } else {
        0
    };
    st.stx_ino ^ volume ^ made
}

/// Sorts folders the way they lie on the disk.
pub fn disk_order(ino: u64) -> u64 {
    ino << (64 - INODE_BITS)
}

/// Tells volumes apart. Device numbers would too, but change with every restart.
fn volume_of(st: &libc::statfs) -> u64 {
    // SAFETY: an fsid is two 32-bit numbers.
    let [a, b] = unsafe { std::mem::transmute_copy::<libc::fsid_t, [u32; 2]>(&st.f_fsid) };
    upper_bits(u64::from(a) << 32 | u64::from(b))
}

fn statx(dir: c_int, name: &CStr, flags: c_int) -> io::Result<libc::statx> {
    let mask = libc::STATX_BASIC_STATS | libc::STATX_BTIME | libc::STATX_MNT_ID;
    let flags = flags | libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT;
    let mut st = MaybeUninit::uninit();
    // SAFETY: valid C string; a successful call fills the struct.
    unsafe { if libc::statx(dir, name.as_ptr(), flags, mask, st.as_mut_ptr()) == 0 { Ok(st.assume_init()) } else { Err(io::Error::last_os_error()) } }
}

fn device(st: &libc::statx) -> (u32, u32) {
    (st.stx_dev_major, st.stx_dev_minor)
}

fn is_dir(st: &libc::statx) -> bool {
    u32::from(st.stx_mode) & libc::S_IFMT == libc::S_IFDIR
}

/// Opens a folder and calls `each` for everything in it. The descriptor passed
/// along is the folder's.
fn each_entry(path: &[u8], buf: &mut Buffer, mut start: impl FnMut(c_int) -> io::Result<()>, mut each: impl FnMut(c_int, &CStr)) -> io::Result<()> {
    if path.contains(&0) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    buf.path.clear();
    buf.path.extend_from_slice(path);
    buf.path.push(0);
    // SAFETY: NUL-terminated path without interior NULs; the descriptor is owned by `Fd`.
    let fd = unsafe { libc::open(buf.path.as_ptr().cast(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = Fd(fd);
    start(fd.0)?;
    loop {
        // SAFETY: buffer pointer and length match; the kernel stays in bounds.
        let n = unsafe { libc::syscall(libc::SYS_getdents64, fd.0, buf.raw.as_mut_ptr(), buf.raw.len() * 8) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Ok(());
        }
        let mut at = 0;
        while at < n as usize {
            // SAFETY: the kernel packs records of 8-byte aligned length: inode
            // and offset, the length as u16, a type byte, and the name.
            let name = unsafe {
                let record = buf.raw.as_ptr().cast::<u8>().add(at);
                at += usize::from(record.add(16).cast::<u16>().read_unaligned());
                CStr::from_ptr(record.add(19).cast())
            };
            if !matches!(name.to_bytes(), b"." | b"..") {
                each(fd.0, name);
            }
        }
    }
}

/// Lists a directory with every attribute we need. Returns what the directory
/// itself uses, such as a block or more on ext4.
pub fn read_dir(path: &[u8], _: i32, buf: &mut Buffer, mut each: impl FnMut(Entry<'_>)) -> io::Result<u64> {
    let here: std::cell::Cell<Option<(u64, bool, libc::statx)>> = std::cell::Cell::new(None);
    let start = |fd| {
        let fs = statfs(fd)?;
        let kind = fs.f_type as i64;
        here.set(Some((volume_of(&fs), kind == BTRFS || kind == XFS, statx(fd, c"", libc::AT_EMPTY_PATH)?)));
        Ok(())
    };
    each_entry(path, buf, start, |fd, name| {
        let Some((volume, shares_blocks, dir)) = here.get() else { return };
        // It may be gone by now.
        let Ok(st) = statx(fd, name, 0) else { return };
        let mut ino = identity(&st, volume);
        let kind = if is_dir(&st) {
            let mount = st.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0;
            let crosses = mount || device(&st) != device(&dir);
            let skip = crosses
                && match subvolume(fd, name) {
                    Some((other, snapshot)) => {
                        ino = identity(&st, other);
                        if mount { !belongs(dir.stx_mnt_id, st.stx_mnt_id) } else { snapshot }
                    }
                    None => true,
                };
            // Whether it is empty takes opening it.
            Kind::Dir { empty: false, skip }
        } else {
            Kind::File {
                nlink: st.stx_nlink,
                logical: st.stx_size,
                alloc: st.stx_blocks * 512,
                clone_id: 0,
                refcnt: 1,
                may_share: shares_blocks,
                dataless: false,
            }
        };
        each(Entry { name: name.to_bytes(), ino, mtime: st.stx_mtime.tv_sec, kind });
    })?;
    Ok(here.get().map_or(0, |(_, _, dir)| dir.stx_blocks * 512))
}

/// What sets a folder's inode numbers apart, and whether it is a btrfs
/// snapshot: nearly all of what is in one is counted already where it was taken.
fn subvolume(dir: c_int, name: &CStr) -> Option<(u64, bool)> {
    // _IOR(0x94, 60, struct btrfs_ioctl_get_subvol_info_args)
    const GET_SUBVOL_INFO: u64 = 0x81F8_943C;
    const PARENT_UUID: usize = 312;
    // SAFETY: valid C string; the descriptor is owned by `Fd`.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let fd = Fd(fd);
    let mut info = [0u64; 63];
    // SAFETY: the kernel writes 504 bytes, the size of `info`.
    let ok = unsafe { libc::ioctl(fd.0, GET_SUBVOL_INFO as _, info.as_mut_ptr()) } == 0;
    let parent = &bytemuck::cast_slice::<u64, u8>(&info)[PARENT_UUID..PARENT_UUID + 16];
    Some((volume_of(&statfs(fd.0).ok()?), ok && parent.iter().any(|b| *b != 0)))
}

/// One line of `/proc/self/mountinfo`.
struct Mounted {
    id: u64,
    /// The same for all subvolumes of a filesystem.
    filesystem: String,
    /// Which folder of the filesystem is mounted.
    root: String,
    path: String,
    kind: String,
}

fn mounted() -> Vec<Mounted> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    // Spaces and such are written as octal numbers.
    let plain = |s: &str| [("\\040", " "), ("\\011", "\t"), ("\\012", "\n"), ("\\134", "\\")].iter().fold(s.to_string(), |s, (a, b)| s.replace(a, b));
    let line = |l: &str| {
        let (mount, source) = l.split_once(" - ")?;
        let mut m = mount.split(' ');
        let (id, _, filesystem, root, path) = (m.next()?, m.next()?, m.next()?, m.next()?, m.next()?);
        Some(Mounted {
            id: id.parse().ok()?,
            filesystem: filesystem.into(),
            root: plain(root),
            path: plain(path),
            kind: source.split(' ').next()?.into(),
        })
    };
    text.lines().filter_map(line).collect()
}

fn mount_of(path: &Path) -> Option<u64> {
    let c = cstr(path.as_os_str().as_bytes()).ok()?;
    // Resolved first, because `statx` does not follow a last symlink.
    let real = path.canonicalize().ok().and_then(|p| cstr(p.as_os_str().as_bytes()).ok()).unwrap_or(c);
    statx(libc::AT_FDCWD, &real, 0).ok().map(|s| s.stx_mnt_id)
}

/// The mount home is on, if that is another local filesystem than `/`.
fn home_disk(all: &[Mounted]) -> Option<&Mounted> {
    let find = |id| all.iter().find(|m| m.id == id);
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    let (root, home) = (find(mount_of(Path::new("/"))?)?, find(mount_of(Path::new(&home))?)?);
    // Changes that others make to a network folder are not reported.
    let remote = ["nfs", "cifs", "smb", "9p", "fuse", "ceph", "afs", "tmpfs"].iter().any(|k| home.kind.starts_with(k));
    (home.filesystem != root.filesystem && !remote).then_some(home)
}

/// Whether what is mounted in a folder is to be counted with it: a part of the
/// same filesystem that is not counted elsewhere, or the disk home is on.
fn belongs(outer: u64, inner: u64) -> bool {
    let all = mounted();
    let find = |id| all.iter().find(|m| m.id == id);
    let (Some(outer), Some(inner)) = (find(outer), find(inner)) else { return false };
    let first = all.iter().find(|m| m.filesystem == inner.filesystem && m.root == inner.root);
    let below = |a: &str, b: &str| Path::new(b).starts_with(a);
    if home_disk(&all).is_some_and(|m| m.id == inner.id) {
        return true;
    }
    outer.filesystem == inner.filesystem
        && !below(&outer.root, &inner.root)
        && !below(&inner.root, &outer.root)
        && first.is_some_and(|m| m.id == inner.id)
}

/// Whether the index leaves this folder out because it is on another filesystem.
pub fn is_elsewhere(path: &Path) -> bool {
    let all = mounted();
    let of = |p: &Path| mount_of(p).and_then(|id| all.iter().find(|m| m.id == id)).map(|m| &m.filesystem);
    of(path).zip(of(Path::new(VOLUME))).is_some_and(|(a, b)| a != b && home_disk(&all).is_none_or(|h| h.filesystem != *a))
}

/// For each file in a folder: when it was made, and its share of the blocks it
/// uses together with its hard links.
pub fn arrivals(path: &[u8], buf: &mut Buffer, mut each: impl FnMut(i64, u64)) -> io::Result<()> {
    each_entry(path, buf, |_| Ok(()), |fd, name| {
        let Ok(st) = statx(fd, name, 0) else { return };
        let share = st.stx_blocks * 512 / u64::from(st.stx_nlink.max(1));
        if !is_dir(&st) && share > 0 {
            let made = if st.stx_mask & libc::STATX_BTIME != 0 { st.stx_btime } else { st.stx_mtime };
            each(made.tv_sec, share);
        }
    })
}

/// Bytes that belong to this file alone, or `COPY` and a number that all files
/// with exactly the same blocks have in common. Only asked for larger files on
/// filesystems where files can share blocks.
pub fn private_size(path: &[u8]) -> Option<u64> {
    const FIEMAP: u64 = 0xC020_660B;
    const LAST: u32 = 0x1;
    const SHARED: u32 = 0x2000;
    const EXTENTS: usize = 128;
    /// The kernel's `struct fiemap`, with room for the answer.
    #[repr(C)]
    struct Map {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        extents: [Extent; EXTENTS],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved64: [u64; 2],
        flags: u32,
        reserved: [u32; 3],
    }
    let c = cstr(path).ok()?;
    // SAFETY: valid C string; the descriptor is owned by `Fd`.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let fd = Fd(fd);
    // SAFETY: plain numbers.
    let mut map: Map = unsafe { std::mem::zeroed() };
    let mut own = 0;
    let mut blocks = rustc_hash::FxHasher::default();
    loop {
        (map.length, map.count, map.mapped) = (u64::MAX - map.start, EXTENTS as u32, 0);
        // SAFETY: `count` says how many extents fit behind the header.
        if unsafe { libc::ioctl(fd.0, FIEMAP as _, &raw mut map) } != 0 {
            return None;
        }
        let found = &map.extents[..(map.mapped as usize).min(EXTENTS)];
        own += found.iter().filter(|e| e.flags & SHARED == 0).map(|e| e.length).sum::<u64>();
        found.iter().for_each(|e| (e.logical, e.physical, e.length).hash(&mut blocks));
        match found.last() {
            Some(last) if last.flags & LAST == 0 => map.start = last.logical + last.length,
            _ if own == 0 && !found.is_empty() => return Some(COPY | blocks.finish() >> 2),
            _ => return Some(own),
        }
    }
}

/// Swap is a partition, memory, or a file that the index counts like any other.
pub fn swap_used() -> Option<u64> {
    None
}

pub fn lstat(path: &[u8]) -> io::Result<Stat> {
    let c = cstr(path)?;
    let st = statx(libc::AT_FDCWD, &c, 0)?;
    let mut fs = MaybeUninit::uninit();
    // A symlink would lead elsewhere, but only folders are looked up by inode.
    // SAFETY: valid C string; a successful call fills the struct.
    let volume = unsafe { if libc::statfs(c.as_ptr(), fs.as_mut_ptr()) == 0 { volume_of(&fs.assume_init()) } else { 0 } };
    Ok(Stat { ino: identity(&st, volume), dev: libc::makedev(st.stx_dev_major, st.stx_dev_minor) as i32, alloc: st.stx_blocks * 512 })
}

/// When the entries of a folder last changed, or `None` if it is gone.
pub fn changed_at(path: &[u8]) -> Option<i64> {
    let st = statx(libc::AT_FDCWD, &cstr(path).ok()?, 0).ok()?;
    is_dir(&st).then_some(st.stx_ctime.tv_sec)
}

/// Lets the program that replaces this one use a descriptor.
pub fn keep_open(fd: c_int) {
    // SAFETY: changes only a flag.
    unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
}

/// The opposite. Returns whether the descriptor is open at all.
pub fn close_on_exec(fd: c_int) -> bool {
    // SAFETY: changes only a flag.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0 }
}

/// There is no other way to a folder than its path.
pub fn short_path(_: i32, _: u64) -> Option<Vec<u8>> {
    None
}

/// Linux finds paths by inode only for root.
pub struct InodePaths;

impl InodePaths {
    pub fn of_volume(_: &[u8]) -> io::Result<InodePaths> {
        Ok(InodePaths)
    }

    pub fn find(&self, _: u64) -> Option<Vec<u8>> {
        None
    }
}

/// Resolves symlinks.
pub fn real_path(path: &Path) -> io::Result<Vec<u8>> {
    path.canonicalize().map(|p| p.into_os_string().into_encoded_bytes())
}

/// Size and free space of the disk that matters most: the one home is on.
pub fn space(path: &Path) -> io::Result<Space> {
    let home = (path == Path::new(VOLUME)).then(|| home_disk(&mounted()).map(|m| m.path.clone())).flatten();
    space_at(home.as_ref().map_or(path, Path::new))
}

/// The indexed disks that `space` leaves out.
pub fn other_disks() -> Vec<(String, Space)> {
    let other = home_disk(&mounted()).and_then(|_| space_at(Path::new(VOLUME)).ok());
    other.map(|s| (VOLUME.to_string(), s)).into_iter().collect()
}

/// What is free for this user, without what is kept for root.
fn space_at(path: &Path) -> io::Result<Space> {
    let c = cstr(path.as_os_str().as_bytes())?;
    let mut st = MaybeUninit::uninit();
    // SAFETY: valid C string; a successful call fills the struct.
    let st: libc::statvfs = unsafe {
        if libc::statvfs(c.as_ptr(), st.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        st.assume_init()
    };
    Ok(Space { total: st.f_blocks as u64 * st.f_frsize as u64, free: st.f_bavail as u64 * st.f_frsize as u64 })
}

/// Linux has no cloud files, and `relatime` keeps access times cheap.
pub fn be_a_quiet_observer() {}

/// Hands freed memory back instead of keeping it for later.
pub fn release_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: no arguments that could be wrong.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Lets everything else go before the calling thread.
pub fn run_in_background() {
    // SAFETY: on Linux, 0 is the calling thread.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
}

pub fn free_with_purgeable(_: &Path) -> Option<u64> {
    None
}

/// Memory this process holds.
pub fn memory() -> u64 {
    let pages = std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| s.split(' ').nth(1)?.parse::<u64>().ok());
    // SAFETY: only reads a constant.
    pages.unwrap_or(0) * unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64
}
