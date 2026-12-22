//! Applying log records to the lower filesystem: the one code path shared by
//! writeback and recovery.
//!
//! # Why replay is safe
//!
//! Recovery replays the records after the last checkpoint, but writeback may
//! already have applied some of them before the crash. Three rules make the
//! replay exact:
//!
//! 1. **Applied marker.** After each namespace record (create, link, remove,
//!    rename) writeback renames the marker file `.pavo/applied.<LSN>` to the
//!    record's LSN plus one: every namespace record below the marker is
//!    applied (no marker means none is). PAVO assumes the lower filesystem
//!    makes namespace changes durable in order (ext4, XFS and ZFS do; ZFS's
//!    intent log commits them all, in order, at any fsync), so after a crash
//!    the lower namespace is exactly the state after the marker's record, or
//!    at most one namespace record later. The marker is a name, not an xattr,
//!    because ZFS commits an xattr only with its own object: an xattr marker
//!    stayed behind renames that a later fdatasync had made durable, and
//!    recovery re-created their sources (`Lower::applied`). Recovery skips
//!    namespace records up to the marker; the one possibly applied record
//!    after it is decided by its precondition, which is sound for a single
//!    operation:
//!    create needs the name free, remove, link and rename need the source to
//!    be the record's object, rename-over needs the target to be the object it
//!    replaced.
//! 2. **Data is durable before its object moves.** Data records (write,
//!    truncate, fallocate, setattr, xattrs) are replayed from the checkpoint
//!    onward at the path the record names, which is only right if the object
//!    has not moved since. So before writeback moves or unlinks a file whose
//!    data it changed since the last sync, it fdatasyncs it (`Dirty`); a replay
//!    then finds some other object or nothing at the old path and skips.
//! 3. **Directory moves are checkpoints.** Moving a directory changes the
//!    path of everything under it, so writeback syncs the lower filesystem and
//!    checkpoints just before applying such a rename: no earlier record is
//!    ever replayed.
//! 4. **Objects that move are marked.** Replaying an object's older record by
//!    a name it still has, while a newer one named a path it has since left,
//!    would bring back old data or attributes (a file written through one
//!    hard link, then the other, then that other unlinked). So before a
//!    file moves or loses a name it keeps living without, writeback makes its
//!    data durable and stamps `trusted.pavo.lsn` with the LSN; recovery skips
//!    its records below that mark. (Found by the model checker, `formal/`.)
//!    The mark, like an id stamp, must be durable no later than the namespace
//!    change it precedes: a plain rename takes its own object's xattrs along
//!    on every filesystem PAVO supports, anything else (a remove, a link, an
//!    exchange, the object a rename replaces, a directory a create takes
//!    over in place) goes through
//!    `Lower::order_xattrs` first.
//!
//! Objects are identified by `trusted.pavo.id`. Objects PAVO creates carry it
//! from birth (built in `.pavo/staging`, renamed into place). An object that
//! predates PAVO is stamped before any operation moves, links or exchanges it.
//! Under rule 3, an unstamped object at a path a replayed record names is the
//! object that record meant (`Obj::base`).
//!
//! The formal model in `formal/` checks this argument.

use crate::lower::Lower;
use crate::record::{Kind, Obj, Record, Time};
use crate::sys::{self, cstr};
use std::collections::HashMap;
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// Objects whose data writeback changed since the lower filesystem was last
/// synced (rule 2). Recovery does not track this and syncs every file it
/// moves. Each object carries the epoch it was last changed in, so a sync
/// that completes after more records were applied (a ZFS checkpoint,
/// writeback.rs) clears only what was changed before it started.
pub enum Dirty {
    All,
    Set(HashMap<u128, u64>, u64),
}

impl Dirty {
    pub fn new() -> Dirty {
        Dirty::Set(HashMap::new(), 0)
    }

    fn mark(&mut self, obj: Obj) {
        if let Dirty::Set(s, epoch) = self {
            s.insert(obj.id, *epoch);
        }
    }

    fn contains(&self, obj: Obj) -> bool {
        match self {
            Dirty::All => true,
            Dirty::Set(s, _) => s.contains_key(&obj.id),
        }
    }

    /// The lower filesystem was synced.
    pub fn clear(&mut self) {
        if let Dirty::Set(s, _) = self {
            s.clear();
        }
    }

    /// A sync of the lower filesystem starts: returns the epoch to pass to
    /// `synced` once it has completed.
    pub fn sync_started(&mut self) -> u64 {
        match self {
            Dirty::All => 0,
            Dirty::Set(_, epoch) => {
                *epoch += 1;
                *epoch - 1
            }
        }
    }

    /// The sync that returned `epoch` completed: what was changed before it
    /// started is durable.
    pub fn synced(&mut self, epoch: u64) {
        if let Dirty::Set(s, _) = self {
            s.retain(|_, e| *e > epoch);
        }
    }
}

/// Rules 2 and 4: before the object at `dir/name` moves (or, with
/// `only_if_linked`, loses a name while keeping another), make its data
/// durable and mark it with `lsn`, so recovery never replays its older
/// records by a name it still has. True when it set a mark.
fn sync_file(lower: &Lower, dir: BorrowedFd, name: &CStr, obj: Obj, dirty: &Dirty, only_if_linked: bool, lsn: u64) -> io::Result<bool> {
    let st = match exists(dir, name)? {
        Some(st) if !only_if_linked || st.st_nlink > 1 || st.st_mode & libc::S_IFMT == libc::S_IFDIR => st,
        _ => return Ok(false),
    };
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFDIR {
        return Ok(false);
    }
    // The data first: the mark must never be durable ahead of what it vouches
    // for, and the journal may commit the xattr before a later fdatasync.
    if dirty.contains(obj) && kind == libc::S_IFREG {
        // SAFETY: valid C string and descriptor.
        let fd = sys::cvt(unsafe {
            libc::openat(std::os::fd::AsRawFd::as_raw_fd(&dir), name.as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        })?;
        // SAFETY: fresh descriptor we own.
        let fd: OwnedFd = unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) };
        lower.log_size(dir, name, fd.as_fd(), &st)?;
        sys::fdatasync(fd.as_fd())?;
    }
    let size = (kind == libc::S_IFREG).then_some(st.st_size as u64);
    match lower.set_obj_lsn(dir, name, lsn, size) {
        // Some filesystems refuse xattrs on symlinks. There, a symlink's old
        // attribute change can replay after a crash; ext4 and xfs allow it.
        Err(e) if kind == libc::S_IFLNK && matches!(e.raw_os_error(), Some(libc::EPERM | libc::ENOTSUP)) => Ok(false),
        r => r.map(|()| true),
    }
}

/// Applies one record and, for namespace records, advances the applied
/// marker (rule 1). The caller handles rule 3 (`Record::moves_dir`).
pub fn apply(lower: &Lower, lsn: u64, rec: &Record, dirty: &mut Dirty) -> io::Result<Outcome> {
    let out = apply_one(lower, lsn, rec, dirty)?;
    match rec {
        Record::Write { obj, .. } | Record::Fallocate { obj, .. } | Record::SetAttr { obj, size: Some(_), .. }
            if out == Outcome::Applied =>
        {
            dirty.mark(*obj)
        }
        _ => {}
    }
    if rec.is_namespace() {
        lower.set_applied(lsn + 1)?;
    }
    Ok(out)
}

/// How a record was handled.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    /// The lower state did not match the record's precondition.
    Skipped(&'static str),
}

/// A path that no longer leads where the record went: a component is
/// missing, is not a directory, or is now a symlink (paths resolve without
/// following symlinks, and a record's parents were directories when it was
/// logged: a later, already applied record replaced one).
/// Puts the file at the size the overlay had after the record. It already
/// is, unless the lower filesystem grew it behind our back: ZFS's intent-log
/// replay extends a file to its block boundary when it replays a whole-block
/// write into the file's last partial block after a power cut (OpenZFS PR
/// #19274, not in 2.4; the power-cut test found it over a ZFS lower).
fn fix_size(fd: BorrowedFd, size: Option<u64>) -> io::Result<()> {
    if let Some(s) = size {
        if sys::fstat(fd)?.st_size as u64 != s {
            sys::ftruncate(fd, s)?;
        }
    }
    Ok(())
}

fn is_gone(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP))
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
/// True when it set one.
fn stamp(dir: BorrowedFd, name: &CStr, obj: Obj) -> io::Result<bool> {
    if obj.base && Lower::get_id(dir, name)?.is_none() {
        Lower::set_id(dir, name, obj.id)?;
        return Ok(true);
    }
    Ok(false)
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

fn apply_one(lower: &Lower, lsn: u64, rec: &Record, dirty: &Dirty) -> io::Result<Outcome> {
    use Outcome::*;
    // Rule 4: an object record below the object's lsn mark is already durable.
    let marked = |dir: BorrowedFd, name: &CStr| -> io::Result<bool> { Ok(lsn < lower.obj_lsn(dir, name)?) };
    // A data or size record below the mark: the file is put back at its size
    // as of the mark, which the lower filesystem may have grown behind our
    // back since (fix_size). Not at the record's own size: that is right
    // only as of the record, and an object's records come in pieces (a
    // write into a new block is two), so a skipped record's size would cut
    // off what later skipped ones wrote (the crash test found it).
    let below_mark = |dir: BorrowedFd, name: &CStr| -> io::Result<bool> {
        let (mark, size) = lower.obj_mark(dir, name)?;
        if lsn >= mark {
            return Ok(false);
        }
        if let Some(fd) = open_regular(dir, name)? {
            fix_size(fd.as_fd(), size)?;
        }
        Ok(true)
    };
    match rec {
        Record::Pad { .. } => Ok(Skipped("pad")),

        Record::Create { path, obj, kind, mode, uid, gid, rdev, target, mtime, parent_mtime } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if let Some(st) = exists(dir.as_fd(), &name)? {
                if Lower::matches(dir.as_fd(), &name, *obj)? {
                    return Ok(Skipped("already created"));
                }
                // Anything else here is a stale copy of an ignored object
                // (the overlay saw the name free, and replay is exact up to
                // one operation, rule 1). A directory keeps its contents and
                // takes over the identity, its attributes reset as a fresh
                // create would have them (the records after this one set the
                // xattrs it has); anything else is replaced.
                if st.st_mode & libc::S_IFMT == libc::S_IFDIR && *kind == Kind::Dir {
                    for x in sys::listxattrat(dir.as_fd(), &name)? {
                        if !x.starts_with(crate::lower::RESERVED_PREFIX) {
                            match sys::removexattrat(dir.as_fd(), &name, &cstr(&x)?) {
                                Err(e) if e.raw_os_error() == Some(libc::ENODATA) => {}
                                r => r?,
                            }
                        }
                    }
                    let dfd = std::os::fd::AsRawFd::as_raw_fd(&dir);
                    // SAFETY: valid C string and descriptor.
                    sys::cvt(unsafe { libc::fchownat(dfd, name.as_ptr(), *uid, *gid, libc::AT_SYMLINK_NOFOLLOW) })?;
                    // SAFETY: as above.
                    sys::cvt(unsafe { libc::fchmodat(dfd, name.as_ptr(), *mode & 0o7777, 0) })?;
                    sys::utimensat(dir.as_fd(), &name, None, Some((mtime.sec, mtime.nsec)))?;
                    // The id last: with it, a replay takes the directory as
                    // created and leaves it alone. And before the marker,
                    // since no rename carries this id along (rule 4).
                    Lower::set_id(dir.as_fd(), &name, obj.id)?;
                    lower.order_xattrs()?;
                    set_dir_mtime(lower, path, *parent_mtime)?;
                    return Ok(Applied);
                }
                remove_tree(dir.as_fd(), &name)?;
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
            if stamp(odir.as_fd(), &oname, *obj)? {
                lower.order_xattrs()?;
            }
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
            if !*is_dir && sync_file(lower, dir.as_fd(), &name, *obj, dirty, true, lsn)? {
                lower.order_xattrs()?;
            }
            if *is_dir {
                // The overlay saw it empty; what remains in the lower copy are
                // stale ignored objects.
                remove_tree(dir.as_fd(), &name)?;
            } else {
                // SAFETY: valid C string and descriptor.
                sys::cvt(unsafe { libc::unlinkat(std::os::fd::AsRawFd::as_raw_fd(&dir), name.as_ptr(), 0) })?;
            }
            set_dir_mtime(lower, path, *parent_mtime)?;
            Ok(Applied)
        }

        Record::Rename { from, to, obj, replaced, exchange, from_parent_mtime, to_parent_mtime, .. } => {
            let Some((fdir, fname)) = parent(lower, from)? else { return Ok(Skipped("source gone")) };
            if !Lower::matches(fdir.as_fd(), &fname, *obj)? {
                return Ok(Skipped("source is not the object"));
            }
            let Some((tdir, tname)) = parent(lower, to)? else { return Ok(Skipped("target parent gone")) };
            // Xattrs set on the replaced or exchanged object, which ZFS does
            // not commit with the rename (Lower::order_xattrs).
            let mut order = false;
            let flags = if *exchange {
                let Some(rep) = replaced else { return Ok(Skipped("exchange without target")) };
                if !Lower::matches(tdir.as_fd(), &tname, *rep)? {
                    return Ok(Skipped("target is not the exchanged object"));
                }
                order |= stamp(tdir.as_fd(), &tname, *rep)?;
                order |= sync_file(lower, tdir.as_fd(), &tname, *rep, dirty, false, lsn)?;
                libc::RENAME_EXCHANGE
            } else {
                match replaced {
                    Some(rep) => {
                        if exists(tdir.as_fd(), &tname)?.is_some() && !Lower::matches(tdir.as_fd(), &tname, *rep)? {
                            return Ok(Skipped("target is another object"));
                        }
                        order |= sync_file(lower, tdir.as_fd(), &tname, *rep, dirty, true, lsn)?;
                        0
                    }
                    None => libc::RENAME_NOREPLACE,
                }
            };
            let own = stamp(fdir.as_fd(), &fname, *obj)? | sync_file(lower, fdir.as_fd(), &fname, *obj, dirty, false, lsn)?;
            // A plain rename commits its own object's xattrs on ZFS; an
            // exchange does not (TX_RENAME_EXCHANGE).
            if order || (own && *exchange) {
                lower.order_xattrs()?;
            }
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
            let skip = if size.is_some() { below_mark(dir.as_fd(), &name)? } else { marked(dir.as_fd(), &name)? };
            if skip {
                return Ok(Skipped("below the object's lsn mark"));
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

        Record::Write { path, obj, offset, mtime, data, size } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            if below_mark(dir.as_fd(), &name)? {
                return Ok(Skipped("below the object's lsn mark"));
            }
            let Some(fd) = open_regular(dir.as_fd(), &name)? else { return Ok(Skipped("not a regular file")) };
            sys::pwrite_all(fd.as_fd(), data, *offset)?;
            fix_size(fd.as_fd(), *size)?;
            set_mtime_fd(fd.as_fd(), *mtime)?;
            Ok(Applied)
        }

        Record::Fallocate { path, obj, mode, offset, len, mtime, size } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            if below_mark(dir.as_fd(), &name)? {
                return Ok(Skipped("below the object's lsn mark"));
            }
            let Some(fd) = open_regular(dir.as_fd(), &name)? else { return Ok(Skipped("not a regular file")) };
            match sys::fallocate(fd.as_fd(), *mode, *offset, *len) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                    emulate_fallocate(fd.as_fd(), *mode, *offset, *len)?;
                }
                Err(e) => return Err(e),
            }
            fix_size(fd.as_fd(), *size)?;
            set_mtime_fd(fd.as_fd(), *mtime)?;
            Ok(Applied)
        }

        Record::SetXattr { path, obj, name: xname, value } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            if marked(dir.as_fd(), &name)? {
                return Ok(Skipped("below the object's lsn mark"));
            }
            sys::setxattrat(dir.as_fd(), &name, &cstr(xname)?, value, 0)?;
            Ok(Applied)
        }

        Record::RemoveXattr { path, obj, name: xname } => {
            let Some((dir, name)) = parent(lower, path)? else { return Ok(Skipped("parent gone")) };
            if !Lower::matches(dir.as_fd(), &name, *obj)? {
                return Ok(Skipped("not the object"));
            }
            if marked(dir.as_fd(), &name)? {
                return Ok(Skipped("below the object's lsn mark"));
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
        // A full xattr block is permanent for that inode, and so is an
        // allocation the overlay should have refused; a full disk under
        // writes is not.
        Some(libc::ENOSPC) => matches!(rec, Record::SetXattr { .. } | Record::Fallocate { .. }),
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

/// Removes `dir/name` and, for a directory, everything below it. Missing is
/// fine.
pub fn remove_tree(dir: BorrowedFd, name: &CStr) -> io::Result<()> {
    let raw = std::os::fd::AsRawFd::as_raw_fd(&dir);
    // SAFETY: valid C string.
    if unsafe { libc::unlinkat(raw, name.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOENT) => return Ok(()),
        Some(libc::EISDIR) => {}
        _ => return Err(e),
    }
    let sub = sys::openat_beneath(dir, name.to_bytes(), libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    for e in sys::read_dir(sub.as_fd())? {
        remove_tree(sub.as_fd(), &cstr(&e.name)?)?;
    }
    // SAFETY: valid C string.
    sys::cvt(unsafe { libc::unlinkat(raw, name.as_ptr(), libc::AT_REMOVEDIR) })?;
    Ok(())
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
