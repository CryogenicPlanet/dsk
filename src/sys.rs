//! Thin, safe wrappers over the macOS calls everything else is built on.

use std::ffi::{CString, c_char, c_int, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    common: u32,
    vol: u32,
    dir: u32,
    file: u32,
    fork: u32,
}

unsafe extern "C" {
    fn getattrlistbulk(fd: c_int, al: *mut AttrList, buf: *mut c_void, size: usize, options: u64) -> c_int;
    fn getattrlist(path: *const c_char, al: *mut AttrList, buf: *mut c_void, size: usize, options: u32) -> c_int;
    fn fsgetpath(buf: *mut c_char, size: usize, fsid: *const libc::fsid_t, ino: u64) -> isize;
    fn malloc_zone_pressure_relief(zone: *mut c_void, goal: usize) -> usize;
    fn setiopolicy_np(iotype: c_int, scope: c_int, policy: c_int) -> c_int;
}

const CMN_NAME: u32 = 0x1;
const CMN_DEVID: u32 = 0x2;
const CMN_OBJTYPE: u32 = 0x8;
const CMN_MODTIME: u32 = 0x400;
const CMN_CRTIME: u32 = 0x200;
const CMN_ADDEDTIME: u32 = 0x1000_0000;
const CMN_FLAGS: u32 = 0x4_0000;
const CMN_FILEID: u32 = 0x200_0000;
const CMN_ERROR: u32 = 0x2000_0000;
const CMN_RETURNED: u32 = 0x8000_0000;
const DIR_ENTRYCOUNT: u32 = 0x2;
const DIR_MOUNTSTATUS: u32 = 0x4;
const FILE_LINKCOUNT: u32 = 0x1;
const FILE_TOTALSIZE: u32 = 0x2;
const FILE_ALLOCSIZE: u32 = 0x4;
const NEXT_PRIVATESIZE: u32 = 0x8;
const NEXT_CLONEID: u32 = 0x100;
const NEXT_EXT_FLAGS: u32 = 0x200;
const NEXT_CLONE_REFCNT: u32 = 0x1000;
const FSOPT_NOFOLLOW: u32 = 0x1;
const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x20;
const VDIR: u32 = 2;
const SF_DATALESS: u32 = 0x4000_0000;
const EF_MAY_SHARE_BLOCKS: u64 = 0x1;

const VOL_INFO: u32 = 0x8000_0000;
const VOL_SPACEUSED: u32 = 0x0080_0000;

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

/// Walks one attribute record; every read advances the cursor.
struct Cursor(*const u8);

impl Cursor {
    /// # Safety
    /// The caller guarantees `size_of::<T>()` readable bytes at the cursor.
    unsafe fn read<T: Copy>(&mut self) -> T {
        unsafe {
            let v = self.0.cast::<T>().read_unaligned();
            self.0 = self.0.add(size_of::<T>());
            v
        }
    }

    /// # Safety
    /// As `read`; only reads when `present`.
    unsafe fn opt<T: Copy>(&mut self, present: bool, default: T) -> T {
        if present { unsafe { self.read() } } else { default }
    }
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

pub struct Buffer {
    raw: Vec<u64>,
    path: Vec<u8>,
}

pub fn buffer() -> Buffer {
    Buffer { raw: vec![0; 32 * 1024], path: Vec::with_capacity(1024) }
}

/// Lists a directory with every attribute we need, many entries per syscall.
pub fn read_dir(path: &[u8], dev: i32, buf: &mut Buffer, mut each: impl FnMut(Entry<'_>)) -> io::Result<()> {
    if path.contains(&0) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    buf.path.clear();
    buf.path.extend_from_slice(path);
    buf.path.push(0);
    // SAFETY: NUL-terminated path without interior NULs; the descriptor is owned by `Fd`.
    let fd = unsafe {
        libc::open(buf.path.as_ptr().cast(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = Fd(fd);
    let mut al = AttrList {
        bitmapcount: 5,
        reserved: 0,
        common: CMN_RETURNED | CMN_NAME | CMN_DEVID | CMN_OBJTYPE | CMN_MODTIME | CMN_FLAGS | CMN_FILEID | CMN_ERROR,
        vol: 0,
        dir: DIR_ENTRYCOUNT | DIR_MOUNTSTATUS,
        file: FILE_LINKCOUNT | FILE_TOTALSIZE | FILE_ALLOCSIZE,
        // PRIVATESIZE is deliberately absent: it makes the scan 10x slower.
        fork: NEXT_CLONEID | NEXT_EXT_FLAGS | NEXT_CLONE_REFCNT,
    };
    loop {
        // SAFETY: buffer pointer and length match; the kernel stays in bounds.
        let n = unsafe {
            getattrlistbulk(fd.0, &mut al, buf.raw.as_mut_ptr().cast(), buf.raw.len() * 8, u64::from(FSOPT_ATTR_CMN_EXTENDED))
        };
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
        let mut record = buf.raw.as_ptr().cast::<u8>();
        for _ in 0..n {
            // SAFETY: the kernel packs `n` records, each led by its own length,
            // with attributes in bit order and only those named in `returned`.
            unsafe {
                let len = record.cast::<u32>().read_unaligned() as usize;
                let mut c = Cursor(record.add(4));
                let [common, _, dir, file, fork] = c.read::<[u32; 5]>();
                let failed = c.opt(common & CMN_ERROR != 0, 0u32);
                let name: &[u8] = if common & CMN_NAME != 0 {
                    let base = c.0;
                    let offset = c.read::<i32>();
                    let size = c.read::<u32>() as usize;
                    std::slice::from_raw_parts(base.offset(offset as isize), size.saturating_sub(1))
                } else {
                    &[]
                };
                let entry_dev = c.opt(common & CMN_DEVID != 0, dev);
                let kind = c.opt(common & CMN_OBJTYPE != 0, 0u32);
                let mtime = c.opt(common & CMN_MODTIME != 0, [0i64; 2])[0];
                let flags = c.opt(common & CMN_FLAGS != 0, 0u32);
                let ino = c.opt(common & CMN_FILEID != 0, 0u64);
                let dataless = flags & SF_DATALESS != 0;
                let kind = if kind == VDIR {
                    let entries = c.opt(dir & DIR_ENTRYCOUNT != 0, 1u32);
                    let mount = c.opt(dir & DIR_MOUNTSTATUS != 0, 0u32);
                    Kind::Dir { empty: entries == 0, skip: mount != 0 || entry_dev != dev || dataless }
                } else {
                    let nlink = c.opt(file & FILE_LINKCOUNT != 0, 1u32);
                    let logical = c.opt(file & FILE_TOTALSIZE != 0, 0u64);
                    let alloc = c.opt(file & FILE_ALLOCSIZE != 0, 0u64);
                    let clone_id = c.opt(fork & NEXT_CLONEID != 0, 0u64);
                    let ext = c.opt(fork & NEXT_EXT_FLAGS != 0, 0u64);
                    let refcnt = c.opt(fork & NEXT_CLONE_REFCNT != 0, 0u32);
                    Kind::File { nlink, logical, alloc, clone_id, refcnt, may_share: ext & EF_MAY_SHARE_BLOCKS != 0, dataless }
                };
                if failed == 0 && !name.is_empty() {
                    each(Entry { name, ino, mtime, kind });
                }
                record = record.add(len);
            }
        }
    }
}

/// For each file in a folder: when it was put there, and its share of the
/// blocks it uses together with its clones and hard links.
pub fn arrivals(path: &[u8], buf: &mut Buffer, mut each: impl FnMut(i64, u64)) -> io::Result<()> {
    if path.contains(&0) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    buf.path.clear();
    buf.path.extend_from_slice(path);
    buf.path.push(0);
    // SAFETY: NUL-terminated path without interior NULs; the descriptor is owned by `Fd`.
    let fd = unsafe {
        libc::open(buf.path.as_ptr().cast(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = Fd(fd);
    let mut al = AttrList {
        bitmapcount: 5,
        reserved: 0,
        // The call is refused without the name.
        common: CMN_RETURNED | CMN_NAME | CMN_OBJTYPE | CMN_CRTIME | CMN_ADDEDTIME | CMN_ERROR,
        vol: 0,
        dir: 0,
        file: FILE_LINKCOUNT | FILE_ALLOCSIZE,
        fork: NEXT_CLONE_REFCNT,
    };
    loop {
        // SAFETY: buffer pointer and length match; the kernel stays in bounds.
        let n = unsafe {
            getattrlistbulk(fd.0, &mut al, buf.raw.as_mut_ptr().cast(), buf.raw.len() * 8, u64::from(FSOPT_ATTR_CMN_EXTENDED))
        };
        match n {
            0 => return Ok(()),
            ..0 => {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    return Err(err);
                }
            }
            _ => {}
        }
        let mut record = buf.raw.as_ptr().cast::<u8>();
        for _ in 0..n {
            // SAFETY: as in `read_dir`: `n` records, each led by its length,
            // holding only the attributes named in `returned`, in bit order.
            unsafe {
                let len = record.cast::<u32>().read_unaligned() as usize;
                let mut c = Cursor(record.add(4));
                let [common, _, _, file, fork] = c.read::<[u32; 5]>();
                let failed = c.opt(common & CMN_ERROR != 0, 0u32);
                c.opt(common & CMN_NAME != 0, [0u32; 2]);
                let kind = c.opt(common & CMN_OBJTYPE != 0, VDIR);
                let created = c.opt(common & CMN_CRTIME != 0, [0i64; 2])[0];
                let added = c.opt(common & CMN_ADDEDTIME != 0, [0i64; 2])[0];
                if kind != VDIR && failed == 0 {
                    let nlink = c.opt(file & FILE_LINKCOUNT != 0, 1u32);
                    let alloc = c.opt(file & FILE_ALLOCSIZE != 0, 0u64);
                    let refcnt = c.opt(fork & NEXT_CLONE_REFCNT != 0, 1u32);
                    let share = alloc / u64::from(nlink.max(1)) / u64::from(refcnt.max(1));
                    if share > 0 {
                        each(if added > 0 { added } else { created }, share);
                    }
                }
                record = record.add(len);
            }
        }
    }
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

/// Bytes that belong to this file alone. Slow, so only asked for files whose
/// blocks are partly shared.
pub fn private_size(path: &[u8]) -> Option<u64> {
    let c = cstr(path).ok()?;
    let mut al = AttrList { bitmapcount: 5, reserved: 0, common: 0, vol: 0, dir: 0, file: 0, fork: NEXT_PRIVATESIZE };
    let mut out = [0u32; 3];
    // SAFETY: `out` holds the u32 length plus one 64-bit attribute.
    let rc = unsafe {
        getattrlist(c.as_ptr(), &mut al, out.as_mut_ptr().cast(), size_of_val(&out), FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED)
    };
    (rc == 0 && out[0] == 12).then(|| u64::from(out[1]) | u64::from(out[2]) << 32)
}

/// Where macOS keeps the swap files, on a volume of their own.
pub const SWAP: &str = "/System/Volumes/VM";

/// Bytes APFS says a mounted volume consumes.
pub fn volume_used(mount: &Path) -> Option<u64> {
    let c = cstr(mount.as_os_str().as_bytes()).ok()?;
    let mut al = AttrList { bitmapcount: 5, reserved: 0, common: 0, vol: VOL_INFO | VOL_SPACEUSED, dir: 0, file: 0, fork: 0 };
    let mut out = [0u32; 3];
    // SAFETY: as in `private_size`.
    let rc = unsafe { getattrlist(c.as_ptr(), &mut al, out.as_mut_ptr().cast(), size_of_val(&out), 0) };
    (rc == 0).then(|| u64::from(out[1]) | u64::from(out[2]) << 32)
}

#[derive(Debug, Clone, Copy)]
pub struct Stat {
    pub ino: u64,
    pub dev: i32,
    pub alloc: u64,
}

pub fn lstat(path: &[u8]) -> io::Result<Stat> {
    let c = cstr(path)?;
    // SAFETY: stat is plain data, filled in by the call.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Stat { ino: st.st_ino, dev: st.st_dev, alloc: st.st_blocks.max(0) as u64 * 512 })
}

/// Finds the path of an inode, normally the first name a hardlinked file had.
pub struct InodePaths(libc::fsid_t);

impl InodePaths {
    pub fn of_volume(path: &[u8]) -> io::Result<InodePaths> {
        let c = cstr(path)?;
        // SAFETY: statfs is plain data, filled in by the call.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(InodePaths(st.f_fsid))
    }

    pub fn find(&self, ino: u64) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: the kernel writes at most `buf.len()` bytes.
        let n = unsafe { fsgetpath(buf.as_mut_ptr().cast(), buf.len(), &self.0, ino) };
        buf.truncate(usize::try_from(n).ok()?);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        Some(buf)
    }
}

/// Resolves symlinks and firmlinks, so `/Users/x` becomes
/// `/System/Volumes/Data/Users/x`.
pub fn real_path(path: &Path) -> io::Result<Vec<u8>> {
    const F_GETPATH_NOFIRMLINK: c_int = 102;
    let c = cstr(path.as_os_str().as_bytes())?;
    // SAFETY: valid C string; O_EVTONLY needs no read permission on contents.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = Fd(fd);
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: the kernel writes at most PATH_MAX bytes.
    if unsafe { libc::fcntl(fd.0, F_GETPATH_NOFIRMLINK, buf.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(buf.iter().position(|b| *b == 0).unwrap_or(buf.len()));
    Ok(buf)
}

#[derive(Debug, Clone, Copy)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// Size and free space of the APFS container holding `path`.
pub fn space(path: &Path) -> io::Result<Space> {
    let c = cstr(path.as_os_str().as_bytes())?;
    // SAFETY: statfs is plain data, filled in by the call.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let block = u64::from(st.f_bsize);
    Ok(Space { total: st.f_blocks * block, free: st.f_bfree * block })
}

/// Process-wide: never download cloud files and never touch access times.
pub fn be_a_quiet_observer() {
    const ATIME_UPDATES: c_int = 2;
    const MATERIALIZE_DATALESS: c_int = 3;
    const PROCESS: c_int = 0;
    const OFF: c_int = 1;
    // SAFETY: plain syscalls. Failure only means the default policy stays.
    unsafe {
        setiopolicy_np(ATIME_UPDATES, PROCESS, OFF);
        setiopolicy_np(MATERIALIZE_DATALESS, PROCESS, OFF);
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

/// Hands freed memory back to macOS instead of keeping it for later.
pub fn release_memory() {
    // SAFETY: null means every zone, zero means as much as possible.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

/// Lets macOS run the calling thread on efficiency cores.
pub fn run_in_background() {
    // SAFETY: affects only the calling thread.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
}

pub fn now() -> i64 {
    // SAFETY: a null argument is allowed.
    unsafe { libc::time(std::ptr::null_mut()) }
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFURLVolumeAvailableCapacityForImportantUsageKey: *const c_void;
    fn CFURLCreateFromFileSystemRepresentation(alloc: *const c_void, path: *const u8, len: isize, is_dir: u8) -> *const c_void;
    fn CFURLCopyResourcePropertyForKey(url: *const c_void, key: *const c_void, out: *mut *const c_void, err: *mut c_void) -> u8;
    fn CFNumberGetValue(number: *const c_void, kind: isize, out: *mut c_void) -> u8;
    fn CFRelease(v: *const c_void);
}

/// Free space as Finder shows it: includes caches macOS would purge on demand.
pub fn free_with_purgeable(path: &Path) -> Option<u64> {
    const SINT64: isize = 4;
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: owned CF objects are released once; null results are checked.
    unsafe {
        let url = CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize, 1);
        if url.is_null() {
            return None;
        }
        let mut number: *const c_void = std::ptr::null();
        let key = kCFURLVolumeAvailableCapacityForImportantUsageKey;
        let ok = CFURLCopyResourcePropertyForKey(url, key, &mut number, std::ptr::null_mut());
        CFRelease(url);
        if ok == 0 || number.is_null() {
            return None;
        }
        let mut out = 0i64;
        let ok = CFNumberGetValue(number, SINT64, (&raw mut out).cast());
        CFRelease(number);
        (ok != 0).then_some(out.max(0) as u64)
    }
}

pub struct Mount {
    pub device: String,
    pub path: String,
}

pub fn mounts() -> Vec<Mount> {
    // SAFETY: the first call only counts; the second fills at most that many.
    unsafe {
        let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT).max(0) as usize;
        let mut all: Vec<libc::statfs> = vec![std::mem::zeroed(); n];
        let bytes = (n * size_of::<libc::statfs>()) as c_int;
        let got = libc::getfsstat(all.as_mut_ptr(), bytes, libc::MNT_NOWAIT).max(0) as usize;
        let text = |p: &[c_char]| std::ffi::CStr::from_ptr(p.as_ptr()).to_string_lossy().into_owned();
        all.iter().take(got).map(|m| Mount { device: text(&m.f_mntfromname), path: text(&m.f_mntonname) }).collect()
    }
}

/// Memory macOS charges to this process, as Activity Monitor shows it.
pub fn memory() -> u64 {
    // SAFETY: the buffer matches the requested flavor.
    unsafe {
        let mut info: libc::rusage_info_v2 = std::mem::zeroed();
        let rc = libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, (&raw mut info).cast());
        if rc == 0 { info.ri_phys_footprint } else { 0 }
    }
}
