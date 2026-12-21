//! The lower filesystem: the real git clone PAVO sits on.
//!
//! Every access is relative to the lower root and confined beneath it. PAVO
//! keeps its own state in `<root>/.pavo/`, which the overlay hides.

use crate::record::Obj;
use crate::sys::{self, Handle, cstr};
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

pub const META_DIR: &[u8] = b".pavo";
pub const STAGING: &[u8] = b".pavo/staging";
pub const ID_XATTR: &CStr = c"trusted.pavo.id";
/// On an object: its records below this LSN are applied and durable (rule 4
/// in apply.rs).
pub const LSN_XATTR: &CStr = c"trusted.pavo.lsn";
/// On `.pavo`: one past the LSN of the last namespace record writeback
/// applied; every namespace record below it is in the lower filesystem.
pub const APPLIED_XATTR: &CStr = c"trusted.pavo.applied";
/// Every xattr name PAVO reserves; the overlay neither shows nor accepts them.
pub const RESERVED_PREFIX: &[u8] = b"trusted.pavo.";

pub struct Lower {
    /// O_PATH descriptor of the root, for *at() calls.
    root: OwnedFd,
    /// O_RDONLY descriptor of the root, for open_by_handle_at and syncfs.
    root_rd: OwnedFd,
    /// The uuid of the log this filesystem is bound to; set by recovery.
    /// Object lsn marks belong to it.
    log_uuid: std::sync::OnceLock<[u8; 16]>,
    /// The ZFS pool the lower filesystem is in, if it is ZFS (`syncfs`).
    zfs_pool: Option<String>,
}

impl Lower {
    pub fn open(path: &Path) -> io::Result<Lower> {
        let p = cstr(path.as_os_str().as_encoded_bytes())?;
        // SAFETY: valid path.
        let root = sys::cvt(unsafe { libc::open(p.as_ptr(), libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
        // SAFETY: valid path.
        let rd = sys::cvt(unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
        // SAFETY: fresh descriptors we own.
        let lower = unsafe {
            use std::os::fd::FromRawFd;
            Lower { root: OwnedFd::from_raw_fd(root), root_rd: OwnedFd::from_raw_fd(rd), log_uuid: Default::default(), zfs_pool: None }
        };
        let mut lower = lower;
        lower.zfs_pool = zfs_pool_of(lower.root_rd.as_fd())?;
        if let Some(p) = &lower.zfs_pool {
            log::info!("the lower filesystem is ZFS (pool {p}): checkpoints wait for its txg to sync");
        }
        Ok(lower)
    }

    pub fn root(&self) -> BorrowedFd<'_> {
        self.root.as_fd()
    }

    /// Creates `.pavo/` and `.pavo/staging/` if missing.
    pub fn ensure_meta(&self) -> io::Result<()> {
        for d in [META_DIR, STAGING] {
            let c = cstr(d)?;
            // SAFETY: valid path.
            let r = unsafe { libc::mkdirat(self.root.as_fd().as_raw_fd_(), c.as_ptr(), 0o700) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EEXIST) {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Opens `path` (relative; empty for the root).
    pub fn open_path(&self, path: &[u8], flags: i32) -> io::Result<OwnedFd> {
        sys::openat_beneath(self.root.as_fd(), path, flags, 0)
    }

    /// Splits `path` into an O_PATH descriptor of its parent directory and the
    /// final component.
    pub fn parent(&self, path: &[u8]) -> io::Result<(OwnedFd, CString)> {
        let (dir, name) = match path.iter().rposition(|&b| b == b'/') {
            Some(i) => (&path[..i], &path[i + 1..]),
            None => (&b""[..], path),
        };
        let fd = sys::openat_beneath(self.root.as_fd(), dir, libc::O_PATH | libc::O_DIRECTORY, 0)?;
        Ok((fd, cstr(name)?))
    }

    pub fn open_handle(&self, h: &Handle, flags: i32) -> io::Result<OwnedFd> {
        sys::open_by_handle(self.root_rd.as_fd(), h, flags)
    }

    /// Makes everything written so far durable, in the sense recovery needs:
    /// nothing before this may change after a crash. On ZFS, syncfs commits
    /// only the intent log, and replaying that after a power cut can grow a
    /// file to its block boundary (OpenZFS PR #19274, in no release yet);
    /// so it also waits until the transaction group then open has synced,
    /// after which no intent-log replay touches those writes.
    pub fn syncfs(&self) -> io::Result<()> {
        sys::syncfs(self.root_rd.as_fd())?;
        if let Some(pool) = &self.zfs_pool {
            zfs_wait_txg(pool)?;
        }
        Ok(())
    }

    pub fn statfs(&self) -> io::Result<libc::statvfs> {
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: valid pointer.
        sys::cvt(unsafe { libc::fstatvfs(self.root_rd.as_fd().as_raw_fd_(), &mut st) })?;
        Ok(st)
    }

    /// The PAVO id stamped on `dir/name`, if any.
    pub fn get_id(dir: BorrowedFd, name: &CStr) -> io::Result<Option<u128>> {
        match sys::getxattrat(dir, name, ID_XATTR)? {
            Some(v) if v.len() == 16 => Ok(Some(u128::from_le_bytes(v.try_into().unwrap()))),
            Some(_) => Err(io::Error::from_raw_os_error(libc::EIO)),
            None => Ok(None),
        }
    }

    pub fn set_id(dir: BorrowedFd, name: &CStr, id: u128) -> io::Result<()> {
        sys::setxattrat(dir, name, ID_XATTR, &id.to_le_bytes(), 0)
    }

    /// The applied marker (see apply.rs); 0 when never set.
    pub fn applied(&self) -> io::Result<u64> {
        let meta = self.open_path(META_DIR, libc::O_RDONLY | libc::O_DIRECTORY)?;
        match sys::getxattrat(meta.as_fd(), c"", APPLIED_XATTR)? {
            Some(v) if v.len() == 8 => Ok(u64::from_le_bytes(v.try_into().unwrap())),
            Some(_) => Err(io::Error::from_raw_os_error(libc::EIO)),
            None => Ok(0),
        }
    }

    pub fn set_applied(&self, lsn: u64) -> io::Result<()> {
        let meta = self.open_path(META_DIR, libc::O_RDONLY | libc::O_DIRECTORY)?;
        sys::setxattrat(meta.as_fd(), c"", APPLIED_XATTR, &lsn.to_le_bytes(), 0)
    }

    pub fn bind_log(&self, uuid: [u8; 16]) {
        let _ = self.log_uuid.set(uuid);
    }

    /// The object's lsn mark (rule 4): the log's uuid, the LSN, and for a
    /// regular file its size when the mark was set. (0, None) when it has
    /// none, or one from another log (the lower filesystem may have been
    /// bound to a log before; its LSNs mean nothing to this one). Marks
    /// from before sizes were kept have none.
    pub fn obj_mark(&self, dir: BorrowedFd, name: &CStr) -> io::Result<(u64, Option<u64>)> {
        match (sys::getxattrat(dir, name, LSN_XATTR)?, self.log_uuid.get()) {
            (Some(v), Some(uuid)) if (v.len() == 24 || v.len() == 32) && v[..16] == uuid[..] => {
                let lsn = u64::from_le_bytes(v[16..24].try_into().unwrap());
                let size = (v.len() == 32).then(|| u64::from_le_bytes(v[24..32].try_into().unwrap()));
                Ok((lsn, size))
            }
            _ => Ok((0, None)),
        }
    }

    pub fn obj_lsn(&self, dir: BorrowedFd, name: &CStr) -> io::Result<u64> {
        Ok(self.obj_mark(dir, name)?.0)
    }

    /// Marks the object with `lsn` and, for a regular file, its size now
    /// (which, with every record before `lsn` applied, is its size as of
    /// `lsn`).
    pub fn set_obj_lsn(&self, dir: BorrowedFd, name: &CStr, lsn: u64, size: Option<u64>) -> io::Result<()> {
        let uuid = self.log_uuid.get().ok_or_else(|| io::Error::other("lower filesystem not bound to a log"))?;
        let mut v = Vec::with_capacity(32);
        v.extend_from_slice(uuid);
        v.extend_from_slice(&lsn.to_le_bytes());
        if let Some(s) = size {
            v.extend_from_slice(&s.to_le_bytes());
        }
        sys::setxattrat(dir, name, LSN_XATTR, &v, 0)
    }

    /// Whether `dir/name` is the object `obj` (see apply.rs for the rule).
    /// Missing: false.
    pub fn matches(dir: BorrowedFd, name: &CStr, obj: Obj) -> io::Result<bool> {
        match sys::fstatat(dir, name, libc::AT_SYMLINK_NOFOLLOW) {
            Ok(_) => {}
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(false),
            Err(e) => return Err(e),
        }
        Ok(match Lower::get_id(dir, name)? {
            Some(id) => id == obj.id,
            None => obj.base,
        })
    }
}

/// `as_raw_fd` without importing the trait everywhere.
pub trait RawFdExt {
    fn as_raw_fd_(&self) -> i32;
}

impl RawFdExt for BorrowedFd<'_> {
    fn as_raw_fd_(&self) -> i32 {
        std::os::fd::AsRawFd::as_raw_fd(self)
    }
}

impl RawFdExt for OwnedFd {
    fn as_raw_fd_(&self) -> i32 {
        std::os::fd::AsRawFd::as_raw_fd(self)
    }
}

const ZFS_SUPER_MAGIC: i64 = 0x2fc1_2fc1;

/// The pool of the ZFS dataset `fd` is on; None if not ZFS.
fn zfs_pool_of(fd: BorrowedFd) -> io::Result<Option<String>> {
    // SAFETY: valid out pointer.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    sys::cvt(unsafe { libc::fstatfs(std::os::fd::AsRawFd::as_raw_fd(&fd), &mut sfs) })?;
    if sfs.f_type as i64 != ZFS_SUPER_MAGIC {
        return Ok(None);
    }
    let st = sys::fstat(fd)?;
    let dev = format!("{}:{}", libc::major(st.st_dev), libc::minor(st.st_dev));
    let info = std::fs::read_to_string("/proc/self/mountinfo")?;
    for line in info.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let Some(sep) = fields.iter().position(|&f| f == "-") else { continue };
        if fields.get(2) == Some(&dev.as_str()) && fields.get(sep + 1) == Some(&"zfs") {
            if let Some(src) = fields.get(sep + 2) {
                return Ok(Some(src.split('/').next().unwrap_or(src).to_string()));
            }
        }
    }
    Err(io::Error::other(format!("ZFS lower filesystem (dev {dev}) not found in /proc/self/mountinfo")))
}

/// Waits until the pool's transaction group open now has synced, so that
/// everything written before is in the pool's synced state.
fn zfs_wait_txg(pool: &str) -> io::Result<()> {
    let path = format!("/proc/spl/kstat/zfs/{pool}/txgs");
    // (highest txg, highest committed txg) from the txg history.
    let read = || -> Option<(u64, u64)> {
        let text = std::fs::read_to_string(&path).ok()?;
        let (mut top, mut done) = (0u64, 0u64);
        for line in text.lines().skip(1) {
            let mut f = line.split_whitespace();
            let (Some(txg), Some(_birth), Some(state)) = (f.next(), f.next(), f.next()) else { continue };
            let Ok(txg) = txg.parse::<u64>() else { continue };
            top = top.max(txg);
            if state == "C" {
                done = done.max(txg);
            }
        }
        (top > 0).then_some((top, done))
    };
    let Some((target, _)) = read() else {
        // No txg history (zfs_txg_history=0): make the pool sync now.
        let st = std::process::Command::new("zpool").args(["sync", pool]).status()?;
        return if st.success() { Ok(()) } else { Err(io::Error::other(format!("zpool sync {pool}: {st}"))) };
    };
    let start = std::time::Instant::now();
    loop {
        match read() {
            Some((_, done)) if done >= target => return Ok(()),
            _ if start.elapsed() > std::time::Duration::from_secs(120) => {
                return Err(io::Error::other(format!("pool {pool}: txg {target} not synced after 120 s")));
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
}
