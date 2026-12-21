//! Parsing of kernel requests. Every length comes from the kernel, but nothing
//! here trusts it: a short or malformed message becomes `Err(EIO)`, never a
//! panic or an out-of-bounds read. The fuzz target in `fuzz/` drives `parse`.

use crate::abi::{self, Pod, read_pod};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

/// A parsed request. Borrowed slices point into the read buffer.
#[derive(Debug)]
pub enum Op<'a> {
    Init(abi::InitIn),
    Destroy,
    Lookup { name: &'a OsStr },
    Forget { nlookup: u64 },
    BatchForget { items: Vec<abi::ForgetOne> },
    Getattr { fh: Option<u64> },
    Setattr(abi::SetattrIn),
    Readlink,
    Symlink { name: &'a OsStr, target: &'a [u8] },
    Mknod { name: &'a OsStr, mode: u32, rdev: u32, umask: u32 },
    Mkdir { name: &'a OsStr, mode: u32, umask: u32 },
    Unlink { name: &'a OsStr },
    Rmdir { name: &'a OsStr },
    Rename { name: &'a OsStr, newdir: u64, newname: &'a OsStr, flags: u32 },
    Link { oldnodeid: u64, newname: &'a OsStr },
    Open { flags: u32, open_flags: u32 },
    Read(abi::ReadIn),
    Write { arg: abi::WriteIn, data: &'a [u8] },
    Statfs,
    Release(abi::ReleaseIn),
    Fsync(abi::FsyncIn),
    Setxattr { name: &'a OsStr, value: &'a [u8], flags: u32, setxattr_flags: u32 },
    Getxattr { name: &'a OsStr, size: u32 },
    Listxattr { size: u32 },
    Removexattr { name: &'a OsStr },
    Flush(abi::FlushIn),
    Opendir { flags: u32 },
    Readdir(abi::ReadIn),
    Readdirplus(abi::ReadIn),
    Releasedir(abi::ReleaseIn),
    Fsyncdir(abi::FsyncIn),
    Access { mask: u32 },
    Create { name: &'a OsStr, arg: abi::CreateIn },
    Interrupt { unique: u64 },
    Fallocate(abi::FallocateIn),
    Lseek(abi::LseekIn),
    CopyFileRange(abi::CopyFileRangeIn),
    Syncfs,
    /// Anything else; answered with ENOSYS.
    Unsupported(u32),
}

#[derive(Debug)]
pub struct Request<'a> {
    pub header: abi::InHeader,
    pub op: Op<'a>,
}

/// Why a request could not be parsed.
#[derive(Debug, PartialEq, Eq)]
pub enum Malformed {
    /// Truncated, inconsistent or otherwise invalid: answered with EIO.
    Invalid,
    /// A name longer than NAME_MAX (255) but within FUSE's limit (1024):
    /// the kernel leaves this check to the filesystem.
    NameTooLong,
}

use Malformed::Invalid;

struct Cursor<'a> {
    buf: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn fetch<T: Pod>(&mut self) -> Result<T, Malformed> {
        if self.buf.len() < size_of::<T>() {
            return Err(Invalid);
        }
        let v = read_pod(self.buf);
        self.buf = &self.buf[size_of::<T>()..];
        Ok(v)
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.buf.len() < n {
            return Err(Invalid);
        }
        let (a, b) = self.buf.split_at(n);
        self.buf = b;
        Ok(a)
    }

    /// A NUL-terminated string; the NUL is consumed and not returned.
    fn cstr(&mut self) -> Result<&'a [u8], Malformed> {
        let end = self.buf.iter().position(|&b| b == 0).ok_or(Invalid)?;
        let s = &self.buf[..end];
        self.buf = &self.buf[end + 1..];
        Ok(s)
    }

    /// A path component: non-empty, no '/', not longer than NAME_MAX.
    fn name(&mut self) -> Result<&'a OsStr, Malformed> {
        let s = self.cstr()?;
        if s.is_empty() || s.len() > 1024 || s.contains(&b'/') {
            return Err(Invalid);
        }
        if s.len() > 255 {
            return Err(Malformed::NameTooLong);
        }
        Ok(OsStr::from_bytes(s))
    }
}

/// Parses one message as read from /dev/fuse.
pub fn parse(msg: &[u8]) -> Result<Request<'_>, Malformed> {
    parse_with(msg, false)
}

/// Parses with the layouts INIT settled on: `setxattr_ext` is whether
/// FUSE_SETXATTR_EXT was granted.
pub fn parse_with(msg: &[u8], setxattr_ext: bool) -> Result<Request<'_>, Malformed> {
    let mut c = Cursor { buf: msg };
    let header: abi::InHeader = c.fetch()?;
    if header.len as usize != msg.len() {
        return Err(Invalid);
    }
    use abi::opcode::*;
    let op = match header.opcode {
        INIT => Op::Init(read_pod(c.bytes(c.buf.len().min(size_of::<abi::InitIn>()))?)),
        DESTROY => Op::Destroy,
        LOOKUP => Op::Lookup { name: c.name()? },
        FORGET => Op::Forget { nlookup: c.fetch::<abi::ForgetIn>()?.nlookup },
        BATCH_FORGET => {
            let arg: abi::BatchForgetIn = c.fetch()?;
            let count = arg.count as usize;
            if count > c.buf.len() / size_of::<abi::ForgetOne>() {
                return Err(Invalid);
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                items.push(c.fetch()?);
            }
            Op::BatchForget { items }
        }
        GETATTR => {
            let arg: abi::GetattrIn = c.fetch()?;
            Op::Getattr { fh: (arg.getattr_flags & abi::GETATTR_FH != 0).then_some(arg.fh) }
        }
        SETATTR => Op::Setattr(c.fetch()?),
        READLINK => Op::Readlink,
        SYMLINK => {
            let name = c.name()?;
            let target = c.cstr()?;
            if target.is_empty() || target.len() >= 4096 {
                return Err(Invalid);
            }
            Op::Symlink { name, target }
        }
        MKNOD => {
            let arg: abi::MknodIn = c.fetch()?;
            Op::Mknod { name: c.name()?, mode: arg.mode, rdev: arg.rdev, umask: arg.umask }
        }
        MKDIR => {
            let arg: abi::MkdirIn = c.fetch()?;
            Op::Mkdir { name: c.name()?, mode: arg.mode, umask: arg.umask }
        }
        UNLINK => Op::Unlink { name: c.name()? },
        RMDIR => Op::Rmdir { name: c.name()? },
        RENAME => {
            let arg: abi::RenameIn = c.fetch()?;
            Op::Rename { name: c.name()?, newdir: arg.newdir, newname: c.name()?, flags: 0 }
        }
        RENAME2 => {
            let arg: abi::Rename2In = c.fetch()?;
            Op::Rename { name: c.name()?, newdir: arg.newdir, newname: c.name()?, flags: arg.flags }
        }
        LINK => {
            let arg: abi::LinkIn = c.fetch()?;
            Op::Link { oldnodeid: arg.oldnodeid, newname: c.name()? }
        }
        OPEN => {
            let arg: abi::OpenIn = c.fetch()?;
            Op::Open { flags: arg.flags, open_flags: arg.open_flags }
        }
        READ => Op::Read(c.fetch()?),
        WRITE => {
            let arg: abi::WriteIn = c.fetch()?;
            let data = c.bytes(arg.size as usize)?;
            Op::Write { arg, data }
        }
        STATFS => Op::Statfs,
        RELEASE => Op::Release(c.fetch()?),
        FSYNC => Op::Fsync(c.fetch()?),
        SETXATTR => {
            let (size, flags, setxattr_flags) = if setxattr_ext {
                let arg: abi::SetxattrIn = c.fetch()?;
                (arg.size, arg.flags, arg.setxattr_flags)
            } else {
                let arg: abi::SetxattrInCompat = c.fetch()?;
                (arg.size, arg.flags, 0)
            };
            let name = xattr_name(c.cstr()?)?;
            let value = c.bytes(size as usize)?;
            Op::Setxattr { name, value, flags, setxattr_flags }
        }
        GETXATTR => {
            let arg: abi::GetxattrIn = c.fetch()?;
            Op::Getxattr { name: xattr_name(c.cstr()?)?, size: arg.size }
        }
        LISTXATTR => Op::Listxattr { size: c.fetch::<abi::GetxattrIn>()?.size },
        REMOVEXATTR => Op::Removexattr { name: xattr_name(c.cstr()?)? },
        FLUSH => Op::Flush(c.fetch()?),
        OPENDIR => Op::Opendir { flags: c.fetch::<abi::OpenIn>()?.flags },
        READDIR => Op::Readdir(c.fetch()?),
        READDIRPLUS => Op::Readdirplus(c.fetch()?),
        RELEASEDIR => Op::Releasedir(c.fetch()?),
        FSYNCDIR => Op::Fsyncdir(c.fetch()?),
        ACCESS => Op::Access { mask: c.fetch::<abi::AccessIn>()?.mask },
        CREATE => {
            let arg: abi::CreateIn = c.fetch()?;
            Op::Create { name: c.name()?, arg }
        }
        INTERRUPT => Op::Interrupt { unique: c.fetch::<abi::InterruptIn>()?.unique },
        FALLOCATE => Op::Fallocate(c.fetch()?),
        LSEEK => Op::Lseek(c.fetch()?),
        COPY_FILE_RANGE => Op::CopyFileRange(c.fetch()?),
        SYNCFS => Op::Syncfs,
        other => Op::Unsupported(other),
    };
    Ok(Request { header, op })
}

fn xattr_name(s: &[u8]) -> Result<&OsStr, Malformed> {
    if s.is_empty() || s.len() > 255 {
        return Err(Invalid);
    }
    Ok(OsStr::from_bytes(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::as_bytes;

    fn msg(opcode: u32, nodeid: u64, body: &[u8]) -> Vec<u8> {
        let h = abi::InHeader {
            len: (size_of::<abi::InHeader>() + body.len()) as u32,
            opcode,
            unique: 7,
            nodeid,
            ..Default::default()
        };
        let mut v = as_bytes(&h).to_vec();
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn lookup_name() {
        let m = msg(abi::opcode::LOOKUP, 1, b"foo\0");
        let r = parse(&m).unwrap();
        assert!(matches!(r.op, Op::Lookup { name } if name == "foo"));
    }

    #[test]
    fn rejects_bad_names() {
        for body in [&b"\0"[..], b"a/b\0", b"noterm"] {
            assert!(parse(&msg(abi::opcode::LOOKUP, 1, body)).is_err());
        }
        let long = [b'x'; 256];
        let mut body = long.to_vec();
        body.push(0);
        assert_eq!(parse(&msg(abi::opcode::LOOKUP, 1, &body)).unwrap_err(), Malformed::NameTooLong);
        let mut body = [b'x'; 1025].to_vec();
        body.push(0);
        assert_eq!(parse(&msg(abi::opcode::LOOKUP, 1, &body)).unwrap_err(), Malformed::Invalid);
    }

    #[test]
    fn rename2_names() {
        let arg = abi::Rename2In { newdir: 5, flags: 1, padding: 0 };
        let mut body = as_bytes(&arg).to_vec();
        body.extend_from_slice(b"a\0b\0");
        let m = msg(abi::opcode::RENAME2, 2, &body);
        match parse(&m).unwrap().op {
            Op::Rename { name, newdir, newname, flags } => {
                assert_eq!((name.as_bytes(), newdir, newname.as_bytes(), flags), (&b"a"[..], 5, &b"b"[..], 1));
            }
            op => panic!("{op:?}"),
        }
    }

    #[test]
    fn write_data_bounds() {
        let arg = abi::WriteIn { size: 10, ..Default::default() };
        let mut body = as_bytes(&arg).to_vec();
        body.extend_from_slice(b"short");
        assert!(parse(&msg(abi::opcode::WRITE, 2, &body)).is_err());
    }

    #[test]
    fn length_mismatch() {
        let mut m = msg(abi::opcode::STATFS, 1, b"");
        m.push(0);
        assert!(parse(&m).is_err());
    }

    #[test]
    fn batch_forget_count_bounds() {
        let arg = abi::BatchForgetIn { count: u32::MAX, dummy: 0 };
        assert!(parse(&msg(abi::opcode::BATCH_FORGET, 0, as_bytes(&arg))).is_err());
    }
}
