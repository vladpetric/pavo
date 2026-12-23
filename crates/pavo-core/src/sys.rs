//! Thin, safe wrappers over the Linux system calls PAVO needs that std does not
//! offer. Paths are byte strings; every call is relative to a directory fd.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

pub fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn cvt_l(r: libc::c_long) -> io::Result<libc::c_long> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

pub fn cstr(b: &[u8]) -> io::Result<CString> {
    CString::new(b).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

pub fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

/// openat2(2) confined beneath `dir`: no "..", absolute paths, symlinks or
/// magic links anywhere in `path`.
pub fn openat_beneath(dir: BorrowedFd, path: &[u8], flags: i32, mode: u32) -> io::Result<OwnedFd> {
    let p = if path.is_empty() { cstr(b".")? } else { cstr(path)? };
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.mode = if flags & (libc::O_CREAT | libc::O_TMPFILE) != 0 { mode as u64 } else { 0 };
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
    // SAFETY: valid pointers; the kernel copies `how`.
    let fd = cvt_l(unsafe {
        libc::syscall(libc::SYS_openat2, dir.as_raw_fd(), p.as_ptr(), &how as *const _, size_of::<libc::open_how>())
    })?;
    // SAFETY: fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

pub fn fstatat(dir: BorrowedFd, name: &CStr, flags: i32) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers.
    cvt(unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, flags) })?;
    Ok(st)
}

pub fn fstat(fd: BorrowedFd) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointer.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// A file handle from name_to_handle_at(2): a stable reference to a lower
/// object that survives renames.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Handle {
    pub htype: i32,
    pub bytes: Vec<u8>,
}

#[repr(C)]
struct RawHandle {
    handle_bytes: u32,
    handle_type: i32,
    f_handle: [u8; libc::MAX_HANDLE_SZ as usize],
}

pub fn name_to_handle(dir: BorrowedFd, name: &CStr, flags: i32) -> io::Result<Handle> {
    let mut raw = RawHandle { handle_bytes: libc::MAX_HANDLE_SZ as u32, handle_type: 0, f_handle: [0; 128] };
    let mut mount_id: libc::c_int = 0;
    // SAFETY: raw is a file_handle with MAX_HANDLE_SZ bytes of payload.
    cvt(unsafe {
        libc::name_to_handle_at(dir.as_raw_fd(), name.as_ptr(), (&mut raw as *mut RawHandle).cast(), &mut mount_id, flags)
    })?;
    Ok(Handle { htype: raw.handle_type, bytes: raw.f_handle[..raw.handle_bytes as usize].to_vec() })
}

pub fn open_by_handle(mount_fd: BorrowedFd, h: &Handle, flags: i32) -> io::Result<OwnedFd> {
    let mut raw = RawHandle { handle_bytes: h.bytes.len() as u32, handle_type: h.htype, f_handle: [0; 128] };
    raw.f_handle[..h.bytes.len()].copy_from_slice(&h.bytes);
    // SAFETY: raw is a valid file_handle.
    let fd = cvt(unsafe {
        libc::open_by_handle_at(mount_fd.as_raw_fd(), (&mut raw as *mut RawHandle).cast(), flags | libc::O_CLOEXEC)
    })?;
    // SAFETY: fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// One directory entry from getdents64.
pub struct DirEntry {
    pub name: Vec<u8>,
    pub dtype: u8,
}

/// Reads all entries of an open directory, without "." and "..".
pub fn read_dir(fd: BorrowedFd) -> io::Result<Vec<DirEntry>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // SAFETY: buf is valid for its length.
        let n = cvt_l(unsafe {
            libc::syscall(libc::SYS_getdents64, fd.as_raw_fd(), buf.as_mut_ptr(), buf.len())
        })? as usize;
        if n == 0 {
            return Ok(out);
        }
        let mut off = 0;
        while off + 19 <= n {
            let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen < 20 || off + reclen > n {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let dtype = buf[off + 18];
            let name_bytes = &buf[off + 19..off + reclen];
            let end = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
            let name = &name_bytes[..end];
            if name != b"." && name != b".." {
                out.push(DirEntry { name: name.to_vec(), dtype });
            }
            off += reclen;
        }
    }
}

#[repr(C)]
struct XattrArgs {
    value: u64,
    size: u32,
    flags: u32,
}

const SYS_SETXATTRAT: libc::c_long = 463;
const SYS_GETXATTRAT: libc::c_long = 464;
const SYS_LISTXATTRAT: libc::c_long = 465;
const SYS_REMOVEXATTRAT: libc::c_long = 466;

/// The object an *xattrat call applies to: `dir/name` without following a
/// final symlink, or the fd itself when `name` is empty.
fn at_flags(name: &CStr) -> i32 {
    if name.is_empty() { libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW } else { libc::AT_SYMLINK_NOFOLLOW }
}

pub fn getxattrat(dir: BorrowedFd, name: &CStr, attr: &CStr) -> io::Result<Option<Vec<u8>>> {
    let mut buf = vec![0u8; 256];
    loop {
        let mut args = XattrArgs { value: buf.as_mut_ptr() as u64, size: buf.len() as u32, flags: 0 };
        // SAFETY: valid pointers; args.size bounds the write into buf.
        let r = unsafe {
            libc::syscall(
                SYS_GETXATTRAT,
                dir.as_raw_fd(),
                name.as_ptr(),
                at_flags(name),
                attr.as_ptr(),
                &mut args as *mut XattrArgs,
                size_of::<XattrArgs>(),
            )
        };
        if r >= 0 {
            buf.truncate(r as usize);
            return Ok(Some(buf));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENODATA) => return Ok(None),
            Some(libc::ERANGE) if buf.len() < 65536 * 2 => buf.resize(buf.len() * 4, 0),
            _ => return Err(e),
        }
    }
}

pub fn setxattrat(dir: BorrowedFd, name: &CStr, attr: &CStr, value: &[u8], flags: i32) -> io::Result<()> {
    let args = XattrArgs { value: value.as_ptr() as u64, size: value.len() as u32, flags: flags as u32 };
    // SAFETY: valid pointers.
    cvt_l(unsafe {
        libc::syscall(
            SYS_SETXATTRAT,
            dir.as_raw_fd(),
            name.as_ptr(),
            at_flags(name),
            attr.as_ptr(),
            &args as *const XattrArgs,
            size_of::<XattrArgs>(),
        )
    })?;
    Ok(())
}

pub fn removexattrat(dir: BorrowedFd, name: &CStr, attr: &CStr) -> io::Result<()> {
    // SAFETY: valid pointers.
    cvt_l(unsafe { libc::syscall(SYS_REMOVEXATTRAT, dir.as_raw_fd(), name.as_ptr(), at_flags(name), attr.as_ptr()) })?;
    Ok(())
}

/// The names of all extended attributes, each without its NUL.
pub fn listxattrat(dir: BorrowedFd, name: &CStr) -> io::Result<Vec<Vec<u8>>> {
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: valid pointers; size bounds the write.
        let r = unsafe {
            libc::syscall(SYS_LISTXATTRAT, dir.as_raw_fd(), name.as_ptr(), at_flags(name), buf.as_mut_ptr(), buf.len())
        };
        if r >= 0 {
            buf.truncate(r as usize);
            return Ok(buf.split(|&b| b == 0).filter(|s| !s.is_empty()).map(|s| s.to_vec()).collect());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ERANGE) if buf.len() < 1 << 20 => buf.resize(buf.len() * 4, 0),
            _ => return Err(e),
        }
    }
}

pub fn readlinkat(dir: BorrowedFd, name: &CStr) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: valid pointers.
    let n = unsafe { libc::readlinkat(dir.as_raw_fd(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

pub fn pread(fd: BorrowedFd, buf: &mut [u8], off: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: valid buffer.
        let n = unsafe {
            libc::pread(fd.as_raw_fd(), buf[done..].as_mut_ptr().cast(), buf.len() - done, (off + done as u64) as i64)
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            break;
        }
        done += n as usize;
    }
    Ok(done)
}

pub fn pwrite_all(fd: BorrowedFd, buf: &[u8], off: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        // SAFETY: valid buffer.
        let n = unsafe {
            libc::pwrite(fd.as_raw_fd(), buf[done..].as_ptr().cast(), buf.len() - done, (off + done as u64) as i64)
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        done += n as usize;
    }
    Ok(())
}

pub fn ftruncate(fd: BorrowedFd, size: u64) -> io::Result<()> {
    // SAFETY: plain syscall.
    cvt(unsafe { libc::ftruncate(fd.as_raw_fd(), size as i64) })?;
    Ok(())
}

pub fn fallocate(fd: BorrowedFd, mode: i32, off: u64, len: u64) -> io::Result<()> {
    // SAFETY: plain syscall.
    cvt(unsafe { libc::fallocate(fd.as_raw_fd(), mode, off as i64, len as i64) })?;
    Ok(())
}

/// A new nameless file in RAM. On a private tmpfs, mounted nowhere, because
/// Linux 7.3 refuses files on its internal mounts, where memfds live, as
/// FUSE passthrough backing files. A memfd without the right to mount
/// (tests that do not run as root).
pub fn ram_file() -> io::Result<OwnedFd> {
    static TMPFS: std::sync::OnceLock<Option<OwnedFd>> = std::sync::OnceLock::new();
    match TMPFS.get_or_init(|| private_tmpfs().ok()) {
        Some(mnt) => {
            // SAFETY: valid descriptor and C string.
            let fd = cvt(unsafe {
                libc::openat(mnt.as_raw_fd(), c".".as_ptr(), libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC, 0o600)
            })?;
            // SAFETY: fresh descriptor we own.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
        None => {
            // SAFETY: valid name.
            let fd = cvt(unsafe { libc::memfd_create(c"pavo".as_ptr(), libc::MFD_CLOEXEC) })?;
            // SAFETY: fresh descriptor we own.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }
}

/// A detached tmpfs mount without limits, as memfds have none; it goes with
/// the last descriptor on it.
fn private_tmpfs() -> io::Result<OwnedFd> {
    const FSCONFIG_SET_STRING: libc::c_uint = 1;
    const FSCONFIG_CMD_CREATE: libc::c_uint = 6;
    const CLOEXEC: libc::c_uint = 1; // FSOPEN_CLOEXEC and FSMOUNT_CLOEXEC
    let null = std::ptr::null::<libc::c_char>();
    let fd = |r: libc::c_long| -> io::Result<OwnedFd> {
        // SAFETY: fresh descriptor we own.
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) }) }
    };
    // SAFETY (all calls below): valid C strings and descriptors.
    let fs = fd(unsafe { libc::syscall(libc::SYS_fsopen, c"tmpfs".as_ptr(), CLOEXEC) })?;
    for (k, v) in [(c"source", c"pavo"), (c"size", c"0"), (c"nr_inodes", c"0"), (c"mode", c"0700")] {
        cvt_l(unsafe { libc::syscall(libc::SYS_fsconfig, fs.as_raw_fd(), FSCONFIG_SET_STRING, k.as_ptr(), v.as_ptr(), 0) })?;
    }
    cvt_l(unsafe { libc::syscall(libc::SYS_fsconfig, fs.as_raw_fd(), FSCONFIG_CMD_CREATE, null, null, 0) })?;
    fd(unsafe { libc::syscall(libc::SYS_fsmount, fs.as_raw_fd(), CLOEXEC, 0) })
}

pub fn syncfs(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: plain syscall.
    cvt(unsafe { libc::syncfs(fd.as_raw_fd()) })?;
    Ok(())
}

pub fn fdatasync(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: plain syscall.
    cvt(unsafe { libc::fdatasync(fd.as_raw_fd()) })?;
    Ok(())
}

pub fn utimensat(dir: BorrowedFd, name: &CStr, atime: Option<(i64, u32)>, mtime: Option<(i64, u32)>) -> io::Result<()> {
    let ts = |t: Option<(i64, u32)>| match t {
        Some((s, n)) => libc::timespec { tv_sec: s, tv_nsec: n as i64 },
        None => libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
    };
    let times = [ts(atime), ts(mtime)];
    let flags = if name.is_empty() { libc::AT_EMPTY_PATH } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: valid pointers.
    cvt(unsafe { libc::utimensat(dir.as_raw_fd(), name.as_ptr(), times.as_ptr(), flags) })?;
    Ok(())
}

pub fn random_u64() -> u64 {
    let mut v = 0u64;
    // SAFETY: valid buffer.
    let n = unsafe { libc::getrandom((&mut v as *mut u64).cast(), 8, 0) };
    assert_eq!(n, 8, "getrandom");
    v
}
