//! A FUSE server library that speaks the kernel protocol on /dev/fuse
//! directly. No libfuse (LGPL) is involved, and mounting uses mount(2), so the
//! server must run as root.
//!
//! A filesystem implements [`Filesystem`]; [`Session`] mounts it and runs one
//! worker thread per cloned /dev/fuse descriptor. Handlers are synchronous and
//! may block; the worker count bounds how many run at once.

pub mod abi;
mod dirbuf;
pub mod request;
mod session;
mod uring;

pub use dirbuf::DirBuf;
pub use session::{Channel, MountOptions, Session, unmount};

use std::ffi::OsStr;
use std::io;
use std::time::Duration;

/// An errno value. Handlers return `Err(Errno(libc::ENOENT))` and the like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Errno(pub i32);

impl Errno {
    pub const EIO: Errno = Errno(libc::EIO);
    pub const ENOSYS: Errno = Errno(libc::ENOSYS);
    pub const ENOENT: Errno = Errno(libc::ENOENT);
}

impl From<io::Error> for Errno {
    fn from(e: io::Error) -> Self {
        Errno(e.raw_os_error().unwrap_or(libc::EIO))
    }
}

impl std::fmt::Display for Errno {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", io::Error::from_raw_os_error(self.0))
    }
}

pub type Result<T> = std::result::Result<T, Errno>;

/// The caller of a request.
#[derive(Clone, Copy, Debug)]
pub struct Ctx {
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timespec {
    pub sec: i64,
    pub nsec: u32,
}

impl Timespec {
    pub fn now() -> Timespec {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: valid out pointer.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
        Timespec { sec: ts.tv_sec, nsec: ts.tv_nsec as u32 }
    }
}

/// Inode attributes as the kernel sees them. `mode` includes the file type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileAttr {
    /// The node id the kernel names the inode by.
    pub ino: u64,
    /// The inode number stat(2) shows, when not the node id (0).
    pub stat_ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: Timespec,
    pub mtime: Timespec,
    pub ctime: Timespec,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
}

impl FileAttr {
    pub fn to_abi(&self) -> abi::Attr {
        abi::Attr {
            ino: if self.stat_ino != 0 { self.stat_ino } else { self.ino },
            size: self.size,
            blocks: self.blocks,
            atime: self.atime.sec as u64,
            mtime: self.mtime.sec as u64,
            ctime: self.ctime.sec as u64,
            atimensec: self.atime.nsec,
            mtimensec: self.mtime.nsec,
            ctimensec: self.ctime.nsec,
            mode: self.mode,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: self.rdev,
            blksize: self.blksize,
            flags: 0,
        }
    }
}

/// A lookup result. Every successful reply carrying an Entry increments the
/// inode's lookup count by one in the kernel; the filesystem must count it
/// too and expect a matching `forget`.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub attr: FileAttr,
    pub generation: u64,
    pub entry_ttl: Duration,
    pub attr_ttl: Duration,
}

impl Entry {
    pub fn to_abi(&self) -> abi::EntryOut {
        abi::EntryOut {
            nodeid: self.attr.ino,
            generation: self.generation,
            entry_valid: self.entry_ttl.as_secs(),
            attr_valid: self.attr_ttl.as_secs(),
            entry_valid_nsec: self.entry_ttl.subsec_nanos(),
            attr_valid_nsec: self.attr_ttl.subsec_nanos(),
            attr: self.attr.to_abi(),
        }
    }
}

/// The result of open, opendir or create.
#[derive(Clone, Copy, Debug, Default)]
pub struct Opened {
    pub fh: u64,
    /// `abi::fopen::*`
    pub flags: u32,
    /// With `abi::fopen::PASSTHROUGH`: an id from [`Channel::backing_open`].
    pub backing_id: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeSet {
    Now,
    At(Timespec),
}

/// A setattr request; `None` fields are left unchanged.
#[derive(Clone, Copy, Debug, Default)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<TimeSet>,
    pub mtime: Option<TimeSet>,
    pub ctime: Option<Timespec>,
    pub fh: Option<u64>,
    /// Clear setuid/setgid as an unprivileged write or chown would.
    pub kill_suidgid: bool,
}

impl SetAttr {
    pub fn from_abi(a: &abi::SetattrIn) -> SetAttr {
        use abi::fattr::*;
        let v = a.valid;
        let has = |bit| v & bit != 0;
        let time = |set, now, sec, nsec| {
            if has(now) {
                Some(TimeSet::Now)
            } else if has(set) {
                Some(TimeSet::At(Timespec { sec: sec as i64, nsec }))
            } else {
                None
            }
        };
        SetAttr {
            mode: has(MODE).then_some(a.mode),
            uid: has(UID).then_some(a.uid),
            gid: has(GID).then_some(a.gid),
            size: has(SIZE).then_some(a.size),
            atime: time(ATIME, ATIME_NOW, a.atime, a.atimensec),
            mtime: time(MTIME, MTIME_NOW, a.mtime, a.mtimensec),
            ctime: has(CTIME).then_some(Timespec { sec: a.ctime as i64, nsec: a.ctimensec }),
            fh: has(FH).then_some(a.fh),
            kill_suidgid: has(KILL_SUIDGID),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Statfs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}

/// The answer to getxattr/listxattr: the size when the caller asked for it
/// (size 0), the data otherwise.
#[derive(Debug)]
pub enum Xattr {
    Size(u32),
    Data(Vec<u8>),
}

/// What the filesystem asks for at INIT.
#[derive(Clone, Copy, Debug)]
pub struct InitConfig {
    /// `abi::init_flags::*` the filesystem wants; only those the kernel
    /// offers are granted.
    pub want: u64,
    pub max_write: u32,
    pub max_background: u16,
    pub congestion_threshold: u16,
    pub time_gran: u32,
    /// For FUSE_PASSTHROUGH: 1 when backing files are on a non-stacked fs.
    pub max_stack_depth: u32,
    /// With FUSE_OVER_IO_URING: ring entries (each a thread) per CPU queue.
    pub uring_slots: usize,
    /// How long the kernel may cache a name `lookup` did not find (ENOENT
    /// goes out as an entry with node id 0). Zero: not at all. Only for a
    /// filesystem whose namespace changes through the mount alone; the
    /// kernel drops a cached miss when it creates the name.
    pub negative_ttl: std::time::Duration,
}

impl Default for InitConfig {
    fn default() -> Self {
        use abi::init_flags::*;
        InitConfig {
            want: ASYNC_READ
                | ATOMIC_O_TRUNC
                | BIG_WRITES
                | PARALLEL_DIROPS
                | DO_READDIRPLUS
                | READDIRPLUS_AUTO
                | CACHE_SYMLINKS
                | MAX_PAGES
                | ASYNC_DIO
                | INIT_EXT,
            max_write: 1 << 20,
            max_background: 64,
            congestion_threshold: 48,
            time_gran: 1,
            max_stack_depth: 0,
            uring_slots: 2,
            negative_ttl: std::time::Duration::ZERO,
        }
    }
}

/// What INIT negotiated.
#[derive(Clone, Copy, Debug)]
pub struct InitInfo {
    pub kernel_minor: u32,
    pub offered: u64,
    pub granted: u64,
}

/// A FUSE filesystem. Every method has a default that answers ENOSYS (or a
/// harmless success for flush/release), so a filesystem implements what it
/// supports. Methods run concurrently on worker threads.
#[allow(unused_variables)]
pub trait Filesystem: Send + Sync + 'static {
    fn init_config(&self) -> InitConfig {
        InitConfig::default()
    }
    fn init(&self, info: &InitInfo) {}
    fn destroy(&self) {}

    fn lookup(&self, ctx: &Ctx, parent: u64, name: &OsStr) -> Result<Entry> {
        Err(Errno::ENOSYS)
    }
    fn forget(&self, ino: u64, nlookup: u64) {}
    fn getattr(&self, ctx: &Ctx, ino: u64, fh: Option<u64>) -> Result<(FileAttr, Duration)> {
        Err(Errno::ENOSYS)
    }
    fn setattr(&self, ctx: &Ctx, ino: u64, set: &SetAttr) -> Result<(FileAttr, Duration)> {
        Err(Errno::ENOSYS)
    }
    fn readlink(&self, ctx: &Ctx, ino: u64) -> Result<Vec<u8>> {
        Err(Errno::ENOSYS)
    }
    fn mknod(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, rdev: u32, umask: u32) -> Result<Entry> {
        Err(Errno::ENOSYS)
    }
    fn mkdir(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, umask: u32) -> Result<Entry> {
        Err(Errno::ENOSYS)
    }
    fn unlink(&self, ctx: &Ctx, parent: u64, name: &OsStr) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn rmdir(&self, ctx: &Ctx, parent: u64, name: &OsStr) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn symlink(&self, ctx: &Ctx, parent: u64, name: &OsStr, target: &[u8]) -> Result<Entry> {
        Err(Errno::ENOSYS)
    }
    fn rename(&self, ctx: &Ctx, parent: u64, name: &OsStr, newparent: u64, newname: &OsStr, flags: u32) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn link(&self, ctx: &Ctx, ino: u64, newparent: u64, newname: &OsStr) -> Result<Entry> {
        Err(Errno::ENOSYS)
    }
    fn open(&self, ctx: &Ctx, ino: u64, flags: u32) -> Result<Opened> {
        Err(Errno::ENOSYS)
    }
    /// Appends at most `size` bytes to `out`; fewer means end of file.
    fn read(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, size: u32, out: &mut Vec<u8>) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn write(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, data: &[u8], write_flags: u32, flags: u32) -> Result<u32> {
        Err(Errno::ENOSYS)
    }
    fn flush(&self, ctx: &Ctx, ino: u64, fh: u64, lock_owner: u64) -> Result<()> {
        Ok(())
    }
    fn release(&self, ctx: &Ctx, ino: u64, fh: u64, flags: u32) -> Result<()> {
        Ok(())
    }
    fn fsync(&self, ctx: &Ctx, ino: u64, fh: u64, datasync: bool) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn opendir(&self, ctx: &Ctx, ino: u64, flags: u32) -> Result<Opened> {
        Ok(Opened::default())
    }
    /// Fills `out` with entries after cookie `offset`.
    fn readdir(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, out: &mut DirBuf) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    /// Like readdir, but each entry other than "." and ".." carries an Entry,
    /// and adding one successfully increments that inode's lookup count.
    fn readdirplus(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, out: &mut DirBuf) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn releasedir(&self, ctx: &Ctx, ino: u64, fh: u64) -> Result<()> {
        Ok(())
    }
    fn fsyncdir(&self, ctx: &Ctx, ino: u64, fh: u64, datasync: bool) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn statfs(&self, ctx: &Ctx, ino: u64) -> Result<Statfs> {
        Err(Errno::ENOSYS)
    }
    /// `setxattr_flags` is fuse_setxattr_in's (`abi::SETXATTR_ACL_KILL_SGID`),
    /// 0 unless the filesystem asked for FUSE_SETXATTR_EXT.
    fn setxattr(&self, ctx: &Ctx, ino: u64, name: &OsStr, value: &[u8], flags: u32, setxattr_flags: u32) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn getxattr(&self, ctx: &Ctx, ino: u64, name: &OsStr, size: u32) -> Result<Xattr> {
        Err(Errno::ENOSYS)
    }
    fn listxattr(&self, ctx: &Ctx, ino: u64, size: u32) -> Result<Xattr> {
        Err(Errno::ENOSYS)
    }
    fn removexattr(&self, ctx: &Ctx, ino: u64, name: &OsStr) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn access(&self, ctx: &Ctx, ino: u64, mask: u32) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn create(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, umask: u32, flags: u32) -> Result<(Entry, Opened)> {
        Err(Errno::ENOSYS)
    }
    fn fallocate(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, length: u64, mode: u32) -> Result<()> {
        Err(Errno::ENOSYS)
    }
    fn lseek(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, whence: u32) -> Result<u64> {
        Err(Errno::ENOSYS)
    }
    fn syncfs(&self, ctx: &Ctx, ino: u64) -> Result<()> {
        Err(Errno::ENOSYS)
    }
}
