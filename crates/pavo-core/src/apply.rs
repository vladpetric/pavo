//! Applying log records to the lower filesystem: the one code path shared by
//! writeback and recovery.
//!
//! # Why replay is safe
//!
//! Recovery replays every record after the last checkpoint, but the lower
//! filesystem may already contain some of them (writeback applied them, and
//! the lower fs made them durable, before the crash). PAVO assumes the lower
//! filesystem makes metadata operations durable in order (true for ext4,
//! XFS, btrfs and ZFS), so the lower namespace after a crash is the state
//! after some prefix of the applied records.
//!
//! Each record therefore checks a precondition and is skipped when it does
//! not hold:
//!
//! * Objects are identified by `trusted.pavo.id`. Objects PAVO creates carry
//!   it from birth (they are built in `.pavo/staging` and renamed into
//!   place). An object that predates PAVO is stamped before any operation
//!   moves, links or exchanges it.
//! * Hence an unstamped object always sits at the path it had before PAVO
//!   ever touched it, and `Lower::matches` can accept it for a record whose
//!   target is such a base object (`Obj::base`).
//! * Namespace records apply only when the lower state matches what the
//!   overlay saw: create needs the name free; remove, link and rename need
//!   the source to be the record's object; rename-over needs the target to be
//!   the object it replaced. Nothing is ever destroyed that the record did
//!   not name.
//! * Data records (write, truncate, fallocate, setattr, xattrs) are blind
//!   writes on a matched object, so applying them again in order converges.
//!
//! The formal model in `formal/` checks this argument.

use crate::lower::Lower;
use crate::record::{Kind, Obj, Record, Time};
use crate::sys::{self, cstr};
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// How a record was handled.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    /// The lower state did not match the record's precondition.
    Skipped(&'static str),
}

fn is_gone(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
}

/// Resolves the parent of `path`; a missing parent means the record's target
/// no longer exists in this lower state.
fn parent(lower: &Lower, path: &[u8]) -> io::Result<Option<(OwnedFd, std::ffi::CString)>> {
    match lower.parent(path) {
        Ok(p) => Ok(Some(p)),
        Err(e) if is_gone(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn exists(dir: BorrowedFd, name: &CStr) -> io::Result<Option<libc::stat>> {
    match sys::fstatat(dir, name, libc::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(st)),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Stamps a base object with its id before an operation that moves it.
fn stamp(dir: BorrowedFd, name: &CStr, obj: Obj) -> io::Result<()> {
    if obj.base && Lower::get_id(dir, name)?.is_none() {
        Lower::set_id(dir, name, obj.id)?;
    }
    Ok(())
}

fn set_dir_mtime(lower: &Lower, path: &[u8], t: Time) -> io::Result<()> {
    let dir = match path.iter().rposition(|&b| b == b'/') {
        Some(i) => &path[..i],
        None => &b""[..],
    };
    let r = if dir.is_empty() {
        sys::utimensat(lower.root(), c"", None, Some((t.sec, t.nsec)))
    } else {
        match parent(lower, dir)? {
            Some((pd, pn)) => sys::utimensat(pd.as_fd(), &pn, None, Some((t.sec, t.nsec))),
            None => return Ok(()),
        }
    };
    match r {
        Err(e) if is_gone(&e) => Ok(()),
        r => r,
    }
}

fn open_regular(dir: BorrowedFd, name: &CStr) -> io::Result<Option<OwnedFd>> {
    match exists(dir, name)? {
        Some(st) if st.st_mode & libc::S_IFMT == libc::S_IFREG => {}
        _ => return Ok(None),
    }
    // SAFETY: valid C string; dir is a directory descriptor.
    let fd = sys::cvt(unsafe {
        libc::openat(
            std::os::fd::AsRawFd::as_raw_fd(&dir),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    })?;
    // SAFETY: fresh descriptor we own.
    Ok(Some(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) }))
}

fn set_mtime_fd(fd: BorrowedFd, t: Time) -> io::Result<()> {
    sys::utimensat(fd, c"", None, Some((t.sec, t.nsec)))
}

fn staging_name(obj: Obj) -> std::ffi::CString {
    cstr(format!("{:032x}", obj.id).as_bytes()).unwrap()
}

fn remove_any(dir: BorrowedFd, name: &CStr) -> io::Result<()> {
    let fd = std::os::fd::AsRawFd::as_raw_fd(&dir);
    // SAFETY: valid C string.
    if unsafe { libc::unlinkat(fd, name.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOENT) => Ok(()),
        // SAFETY: valid C string.
        Some(libc::EISDIR) => sys::cvt(unsafe { libc::unlinkat(fd, name.as_ptr(), libc::AT_REMOVEDIR) }).map(|_| ()),
        _ => Err(e),
    }
}

pub fn apply(lower: &Lower, rec: &Record) -> io::Result<Outcome> {
    use Outcome::*;
    match rec {
        Record::Pad { .. } => Ok(Skipped("pad")),

        Record::Create { path, obj, kind, mode, uid, gid, rdev, target, mtime, parent_mtime } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if exists(dir.as_fd(), &name)?.is_some() {
                return Ok(Skipped("name taken"));
            }
            let staging = lower.open_path(crate::lower::STAGING, libc::O_PATH | libc::O_DIRECTORY)?;
            let sname = staging_name(*obj);
            let sfd = std::os::fd::AsRawFd::as_raw_fd(&staging);
            remove_any(staging.as_fd(), &sname)?;
            // SAFETY (all calls below): valid C strings and descriptors.
            match kind {
                Kind::File => {
                    let fd = sys::cvt(unsafe {
                        libc::openat(sfd, sname.as_ptr(), libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC, 0o600)
                    })?;
                    unsafe { libc::close(fd) };
                }
                Kind::Dir => {
                    sys::cvt(unsafe { libc::mkdirat(sfd, sname.as_ptr(), 0o700) })?;
                }
                Kind::Symlink => {
                    let t = cstr(target)?;
                    sys::cvt(unsafe { libc::symlinkat(t.as_ptr(), sfd, sname.as_ptr()) })?;
                }
                Kind::Fifo | Kind::Socket | Kind::Char | Kind::Block => {
                    let fmt = match kind {
                        Kind::Fifo => libc::S_IFIFO,
                        Kind::Socket => libc::S_IFSOCK,
                        Kind::Char => libc::S_IFCHR,
                        _ => libc::S_IFBLK,
                    };
                    sys::cvt(unsafe { libc::mknodat(sfd, sname.as_ptr(), fmt | 0o600, *rdev) })?;
                }
            }
            Lower::set_id(staging.as_fd(), &sname, obj.id)?;
            sys::cvt(unsafe { libc::fchownat(sfd, sname.as_ptr(), *uid, *gid, libc::AT_SYMLINK_NOFOLLOW) })?;
            if *kind != Kind::Symlink {
                sys::cvt(unsafe { libc::fchmodat(sfd, sname.as_ptr(), *mode & 0o7777, 0) })?;
            }
            sys::utimensat(staging.as_fd(), &sname, None, Some((mtime.sec, mtime.nsec)))?;
            let r = unsafe {
                libc::renameat2(
                    sfd,
                    sname.as_ptr(),
                    std::os::fd::AsRawFd::as_raw_fd(&dir),
                    name.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            if r < 0 {
                let e = io::Error::last_os_error();
                remove_any(staging.as_fd(), &sname)?;
                if e.raw_os_error() == Some(libc::EEXIST) {
                    return Ok(Skipped("name taken"));
                }
                return Err(e);
            }
            set_dir_mtime(lower, path, *parent_mtime)?;
            Ok(Applied)
        }

        Record::Link { path, obj, newpath, parent_mtime } => {
            let Some((odir, oname)) = parent(lower, path)? else { return Ok(Skipped("source gone")) };
            if !Lower::matches(odir.as_fd(), &oname, *obj)? {
                return Ok(Skipped("source is not the object"));
            }
            let Some((ndir, nname)) = parent(lower, newpath)? else { return Ok(Skipped("parent gone")) };
            if exists(ndir.as_fd(), &nname)?.is_some() {
                return Ok(Skipped("name taken"));
            }
            stamp(odir.as_fd(), &oname, *obj)?;
            // SAFETY: valid C strings and descriptors.
            sys::cvt(unsafe {
                libc::linkat(
                    std::os::fd::AsRawFd::as_raw_fd(&odir),
                    oname.as_ptr(),
                    std::os::fd::AsRawFd::as_raw_fd(&ndir),
                    nname.as_ptr(),
                    0,
                )
            })?;
            set_dir_mtime(lower, newpath, *parent_mtime)?;
            Ok(Applied)
        }

        Record::Remove { path, obj, dir: is_dir, parent_mtime } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            let flags = if *is_dir { libc::AT_REMOVEDIR } else { 0 };
            // SAFETY: valid C string and descriptor.
            sys::cvt(unsafe { libc::unlinkat(std::os::fd::AsRawFd::as_raw_fd(&dir), name.as_ptr(), flags) })?;
            set_dir_mtime(lower, path, *parent_mtime)?;
            Ok(Applied)
        }

        Record::Rename { from, to, obj, replaced, exchange, from_parent_mtime, to_parent_mtime } => {
            let Some((fdir, fname)) = parent(lower, from)? else { return Ok(Skipped("source gone")) };
            if !Lower::matches(fdir.as_fd(), &fname, *obj)? {
                return Ok(Skipped("source is not the object"));
            }
            let Some((tdir, tname)) = parent(lower, to)? else { return Ok(Skipped("target parent gone")) };
            let flags = if *exchange {
                let Some(rep) = replaced else { return Ok(Skipped("exchange without target")) };
                if !Lower::matches(tdir.as_fd(), &tname, *rep)? {
                    return Ok(Skipped("target is not the exchanged object"));
                }
                stamp(tdir.as_fd(), &tname, *rep)?;
                libc::RENAME_EXCHANGE
            } else {
                match replaced {
                    Some(rep) => {
                        if exists(tdir.as_fd(), &tname)?.is_some() && !Lower::matches(tdir.as_fd(), &tname, *rep)? {
                            return Ok(Skipped("target is another object"));
                        }
                        0
                    }
                    None => libc::RENAME_NOREPLACE,
                }
            };
            stamp(fdir.as_fd(), &fname, *obj)?;
            // SAFETY: valid C strings and descriptors.
            let r = unsafe {
                libc::renameat2(
                    std::os::fd::AsRawFd::as_raw_fd(&fdir),
                    fname.as_ptr(),
                    std::os::fd::AsRawFd::as_raw_fd(&tdir),
                    tname.as_ptr(),
                    flags,
                )
            };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EEXIST) {
                    return Ok(Skipped("target is another object"));
                }
                return Err(e);
            }
            set_dir_mtime(lower, from, *from_parent_mtime)?;
            set_dir_mtime(lower, to, *to_parent_mtime)?;
            Ok(Applied)
        }

        Record::SetAttr { path, obj, mode, uid, gid, size, atime, mtime } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            let dfd = std::os::fd::AsRawFd::as_raw_fd(&dir);
            if uid.is_some() || gid.is_some() {
                let u = uid.map(|v| v as libc::uid_t).unwrap_or(u32::MAX);
                let g = gid.map(|v| v as libc::gid_t).unwrap_or(u32::MAX);
                // SAFETY: valid C string.
                sys::cvt(unsafe { libc::fchownat(dfd, name.as_ptr(), u, g, libc::AT_SYMLINK_NOFOLLOW) })?;
            }
            if let Some(m) = mode {
                let st = exists(dir.as_fd(), &name)?.ok_or(io::Error::from_raw_os_error(libc::ENOENT))?;
                if st.st_mode & libc::S_IFMT != libc::S_IFLNK {
                    // SAFETY: valid C string; not a symlink, so following is harmless.
                    sys::cvt(unsafe { libc::fchmodat(dfd, name.as_ptr(), m & 0o7777, 0) })?;
                }
            }
            if let Some(s) = size {
                if let Some(fd) = open_regular(dir.as_fd(), &name)? {
                    sys::ftruncate(fd.as_fd(), *s)?;
                }
            }
            if atime.is_some() || mtime.is_some() {
                sys::utimensat(dir.as_fd(), &name, atime.map(|t| (t.sec, t.nsec)), mtime.map(|t| (t.sec, t.nsec)))?;
            }
            Ok(Applied)
        }

        Record::Write { path, obj, offset, mtime, data } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            let Some(fd) = open_regular(dir.as_fd(), &name)? else { return Ok(Skipped("not a regular file")) };
            sys::pwrite_all(fd.as_fd(), data, *offset)?;
            set_mtime_fd(fd.as_fd(), *mtime)?;
            Ok(Applied)
        }

        Record::Fallocate { path, obj, mode, offset, len, mtime } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            let Some(fd) = open_regular(dir.as_fd(), &name)? else { return Ok(Skipped("not a regular file")) };
            match sys::fallocate(fd.as_fd(), *mode, *offset, *len) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                    emulate_fallocate(fd.as_fd(), *mode, *offset, *len)?;
                }
                Err(e) => return Err(e),
            }
            set_mtime_fd(fd.as_fd(), *mtime)?;
            Ok(Applied)
        }

        Record::SetXattr { path, obj, name: xname, value } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            sys::setxattrat(dir.as_fd(), &name, &cstr(xname)?, value, 0)?;
            Ok(Applied)
        }

        Record::RemoveXattr { path, obj, name: xname } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            match sys::removexattrat(dir.as_fd(), &name, &cstr(xname)?) {
                Err(e) if e.raw_os_error() == Some(libc::ENODATA) => Ok(Skipped("no such xattr")),
                Err(e) => Err(e),
                Ok(()) => Ok(Applied),
            }
        }
    }
}

/// Whether a lower error is permanent: retrying the record can never
/// succeed. The overlay checks the lower filesystem's limits up front, so
/// these should not happen; when one does, writeback reports it and moves on
/// rather than blocking every writer behind a record it can never apply.
pub fn is_permanent(rec: &Record, e: &io::Error) -> bool {
    match e.raw_os_error() {
        Some(libc::EFBIG | libc::E2BIG | libc::ENAMETOOLONG | libc::EINVAL | libc::EOPNOTSUPP | libc::ERANGE | libc::EMLINK) => true,
        // A full xattr block is permanent for that inode; a full disk is not.
        Some(libc::ENOSPC) => matches!(rec, Record::SetXattr { .. }),
        _ => false,
    }
}

/// Appends a line to `.pavo/divergence`: the lower filesystem now differs
/// from what the overlay acknowledged.
pub fn report_divergence(lower: &Lower, lsn: u64, rec: &Record, e: &io::Error) {
    let mut line = format!("lsn {lsn}: {e}: {rec:?}");
    line.truncate(2000);
    line.push('\n');
    log::error!("DIVERGENCE: the lower filesystem refused a logged change: {line}");
    let r = sys::openat_beneath(lower.root(), b".pavo/divergence", libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND, 0o600)
        .and_then(|fd| sys::pwrite_all(fd.as_fd(), line.as_bytes(), 0).and_then(|()| sys::fdatasync(fd.as_fd())));
    if let Err(e) = r {
        log::error!("cannot record divergence: {e}");
    }
}

/// Punch-hole and zero-range on a lower filesystem that lacks them: write
/// zeros. The result reads the same; only allocation differs.
fn emulate_fallocate(fd: BorrowedFd, mode: i32, offset: u64, len: u64) -> io::Result<()> {
    if mode & (libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_ZERO_RANGE) == 0 {
        return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }
    let size = sys::fstat(fd)?.st_size as u64;
    let keep = mode & libc::FALLOC_FL_KEEP_SIZE != 0;
    let end = if keep { (offset + len).min(size) } else { offset + len };
    let zeros = vec![0u8; 1 << 20];
    let mut pos = offset;
    while pos < end {
        let n = ((end - pos) as usize).min(zeros.len());
        sys::pwrite_all(fd, &zeros[..n], pos)?;
        pos += n as u64;
    }
    Ok(())
}
