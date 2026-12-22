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
const CAPS_XATTR: &CStr = c"security.capability";
/// Where older lowers kept the applied marker; still read.
pub const APPLIED_XATTR: &CStr = c"trusted.pavo.applied";
/// The applied marker: an empty file `.pavo/applied.<LSN, 16 hex digits>`.
pub const APPLIED_PREFIX: &[u8] = b"applied.";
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
    /// The LSN the applied marker file names, once known.
    applied_file: std::sync::Mutex<Option<u64>>,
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
            Lower { root: OwnedFd::from_raw_fd(root), root_rd: OwnedFd::from_raw_fd(rd), log_uuid: Default::default(), zfs_pool: None, applied_file: Default::default() }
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
        let sync = self.sync_start()?;
        let start = std::time::Instant::now();
        while !self.sync_done(&sync) {
            if start.elapsed() > std::time::Duration::from_secs(120) {
                return Err(io::Error::other(format!("{sync:?} not synced after 120 s")));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(())
    }

    /// `syncfs` in two halves, so that writeback can go on applying records
    /// while ZFS syncs the transaction group (which on an idle pool takes up
    /// to `zfs_txg_timeout`, 5 s by default). What was written before this
    /// call is durable in the sense of `syncfs` once `sync_done` says so.
    pub fn sync_start(&self) -> io::Result<PendingSync> {
        sys::syncfs(self.root_rd.as_fd())?;
        match &self.zfs_pool {
            Some(pool) => Ok(PendingSync(zfs_open_txg(pool)?)),
            None => Ok(PendingSync(None)),
        }
    }

    pub fn sync_done(&self, sync: &PendingSync) -> bool {
        match (sync.0, &self.zfs_pool) {
            (Some(txg), Some(pool)) => zfs_txgs(pool).is_some_and(|(_, done)| done >= txg),
            _ => true,
        }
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

    /// The applied marker (see apply.rs, rule 1); 0 when never set. It is
    /// the name of a file, renamed to the next LSN after each namespace
    /// record, because a rename is ordered with the other namespace changes
    /// where an xattr is not: ZFS's intent log commits every namespace change
    /// at any fsync on the dataset, an xattr only with its own object (or
    /// when the txg syncs), so after a power cut the namespace could be far
    /// ahead of an xattr marker. Older lowers kept the marker as the xattr
    /// `trusted.pavo.applied` on `.pavo`; both are read and the larger wins
    /// (each is a lower bound).
    pub fn applied(&self) -> io::Result<u64> {
        let meta = self.open_path(META_DIR, libc::O_RDONLY | libc::O_DIRECTORY)?;
        let legacy = match sys::getxattrat(meta.as_fd(), c"", APPLIED_XATTR)? {
            Some(v) if v.len() == 8 => u64::from_le_bytes(v.try_into().unwrap()),
            Some(_) => return Err(io::Error::from_raw_os_error(libc::EIO)),
            None => 0,
        };
        Ok(legacy.max(applied_files(meta.as_fd())?.into_iter().max().unwrap_or(0)))
    }

    pub fn set_applied(&self, lsn: u64) -> io::Result<()> {
        let meta = self.open_path(META_DIR, libc::O_RDONLY | libc::O_DIRECTORY)?;
        let mut cur = self.applied_file.lock().unwrap();
        let old = match *cur {
            Some(l) => Some(l),
            None => {
                let mut files = applied_files(meta.as_fd())?;
                files.sort_unstable();
                let keep = files.pop();
                // Only one is ever made; anything else lost to it anyway.
                for f in files {
                    unlink_marker(meta.as_fd(), f)?;
                }
                keep
            }
        };
        let new = marker_name(lsn)?;
        match old {
            Some(o) if o == lsn => {}
            Some(o) => {
                let o = marker_name(o)?;
                // SAFETY: valid C strings and descriptor.
                sys::cvt(unsafe { libc::renameat(meta.as_raw_fd_(), o.as_ptr(), meta.as_raw_fd_(), new.as_ptr()) })?;
            }
            None => {
                // SAFETY: valid C string and descriptor.
                let fd = sys::cvt(unsafe {
                    libc::openat(meta.as_raw_fd_(), new.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, 0o600)
                })?;
                // SAFETY: fresh descriptor we own.
                drop(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) });
                // The file supersedes the xattr (after it: never without one).
                match sys::removexattrat(meta.as_fd(), c"", APPLIED_XATTR) {
                    Err(e) if e.raw_os_error() == Some(libc::ENODATA) => {}
                    r => r?,
                }
            }
        }
        *cur = Some(lsn);
        Ok(())
    }

    /// Makes the xattrs just set on lower objects (an id, a rule-4 mark)
    /// durable no later than the namespace change that follows. Journaling
    /// filesystems keep metadata changes in order. ZFS does not: its intent
    /// log commits every namespace change at any fsync on the dataset, but an
    /// object's attribute and xattr changes only with that object, when it is
    /// itself renamed (`zil_itx_assign`), or when the txg syncs; syncfs
    /// commits the whole intent log. A plain rename needs none of this for
    /// the object it renames.
    pub fn order_xattrs(&self) -> io::Result<()> {
        if self.zfs_pool.is_some() {
            sys::syncfs(self.root_rd.as_fd())?;
        }
        Ok(())
    }

    /// Before the file `dir/name`, open as `fd`, leaves its path with data
    /// changed since the last checkpoint: on ZFS, sets it to the size it
    /// has. ZFS's intent-log replay may grow a file to its block boundary
    /// (`fix_size` in apply.rs), and no record names the file where it is
    /// going. A size change goes into the intent log after the writes, so
    /// their replay ends at the right size by itself. It also touches the
    /// mtime and drops file capabilities, which are put back.
    pub fn log_size(&self, dir: BorrowedFd, name: &CStr, fd: BorrowedFd, st: &libc::stat) -> io::Result<()> {
        if self.zfs_pool.is_none() {
            return Ok(());
        }
        let caps = sys::getxattrat(dir, name, CAPS_XATTR)?;
        sys::ftruncate(fd, st.st_size as u64)?;
        if let Some(v) = caps {
            sys::setxattrat(dir, name, CAPS_XATTR, &v, 0)?;
        }
        sys::utimensat(fd, c"", None, Some((st.st_mtime, st.st_mtime_nsec as _)))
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

/// A sync begun by `Lower::sync_start`: on ZFS, the transaction group that
/// was open then.
#[derive(Debug)]
pub struct PendingSync(Option<u64>);

/// (highest txg, highest committed txg) from the pool's txg history.
fn zfs_txgs(pool: &str) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(format!("/proc/spl/kstat/zfs/{pool}/txgs")).ok()?;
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
}

/// The pool's transaction group open now: once it has synced, everything
/// written before is in the pool's synced state. None when the pool has
/// already been made to sync (no txg history: zfs_txg_history=0).
fn zfs_open_txg(pool: &str) -> io::Result<Option<u64>> {
    if let Some((top, _)) = zfs_txgs(pool) {
        return Ok(Some(top));
    }
    let st = std::process::Command::new("zpool").args(["sync", pool]).status()?;
    if st.success() { Ok(None) } else { Err(io::Error::other(format!("zpool sync {pool}: {st}"))) }
}

fn marker_name(lsn: u64) -> io::Result<CString> {
    let mut n = APPLIED_PREFIX.to_vec();
    n.extend_from_slice(format!("{lsn:016x}").as_bytes());
    cstr(&n)
}

/// The LSNs the applied marker files in `.pavo` name.
fn applied_files(meta: BorrowedFd) -> io::Result<Vec<u64>> {
    let mut out = Vec::new();
    for e in sys::read_dir(meta)? {
        if let Some(hex) = e.name.strip_prefix(APPLIED_PREFIX) {
            let lsn = std::str::from_utf8(hex).ok().filter(|h| h.len() == 16).and_then(|h| u64::from_str_radix(h, 16).ok());
            out.push(lsn.ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?);
        }
    }
    Ok(out)
}

fn unlink_marker(meta: BorrowedFd, lsn: u64) -> io::Result<()> {
    let n = marker_name(lsn)?;
    // SAFETY: valid C string and descriptor.
    sys::cvt(unsafe { libc::unlinkat(meta.as_raw_fd_(), n.as_ptr(), 0) })?;
    Ok(())
}
