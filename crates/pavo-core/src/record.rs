//! Log records: the logical changes PAVO makes durable before replying, and
//! that writeback (and recovery) apply to the lower filesystem in LSN order.
//!
//! Every record names its target by path, as the path was when the change was
//! made. Replayed in order, the lower namespace passes through exactly the
//! states the overlay did, so each path resolves to the right object. Each
//! record also carries the target's identity (`Obj`) so that replay can tell
//! whether a change already reached the lower filesystem (see apply.rs).
//!
//! Wire format (little endian):
//!   header: magic u32, crc u32, lsn u64, epoch u32, len u32, kind u16,
//!           flags u16, instance u32   (32 bytes)
//! `epoch` and `instance` come from the log's `stamp` (log.rs): records
//! written under another epoch, or by an earlier format of the device, never
//! validate.
//!   body:   kind-specific fields; byte strings are u32 length + bytes.
//! `crc` is crc32c over everything after it, `len` covers header and body.

use crate::memfile::crc;

pub const MAGIC: u32 = 0x5041_564f; // "PAVO"
/// Header flag: the next record belongs to the same atomic group. Recovery
/// keeps a group only when its last record (without this flag) is valid.
pub const FLAG_CONTINUES: u16 = 1;
pub const HEADER: usize = 32;
/// The largest record we write or accept: a 1 MiB write plus metadata.
pub const MAX_RECORD: usize = (1 << 20) + 64 * 1024 + 2 * 4096;

/// Identity of a lower object: a 128-bit id stamped on it as the
/// `trusted.pavo.id` xattr, and whether it may still be an unstamped object
/// that predates PAVO (see apply.rs for the matching rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Obj {
    pub id: u128,
    pub base: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Time {
    pub sec: i64,
    pub nsec: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    File = 1,
    Dir = 2,
    Symlink = 3,
    Fifo = 4,
    Socket = 5,
    Char = 6,
    Block = 7,
}

impl Kind {
    pub fn from_mode(mode: u32) -> Option<Kind> {
        Some(match mode & libc::S_IFMT {
            libc::S_IFREG => Kind::File,
            libc::S_IFDIR => Kind::Dir,
            libc::S_IFLNK => Kind::Symlink,
            libc::S_IFIFO => Kind::Fifo,
            libc::S_IFSOCK => Kind::Socket,
            libc::S_IFCHR => Kind::Char,
            libc::S_IFBLK => Kind::Block,
            _ => return None,
        })
    }

    fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            1 => Kind::File,
            2 => Kind::Dir,
            3 => Kind::Symlink,
            4 => Kind::Fifo,
            5 => Kind::Socket,
            6 => Kind::Char,
            7 => Kind::Block,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// Padding to a block boundary; carries nothing.
    Pad { len: u32 },
    Create {
        path: Vec<u8>,
        obj: Obj,
        kind: Kind,
        /// Permission bits only.
        mode: u32,
        uid: u32,
        gid: u32,
        rdev: u64,
        /// Symlink target; empty otherwise.
        target: Vec<u8>,
        mtime: Time,
        parent_mtime: Time,
    },
    Link { path: Vec<u8>, obj: Obj, newpath: Vec<u8>, parent_mtime: Time },
    /// Unlink (or rmdir when `dir`).
    Remove { path: Vec<u8>, obj: Obj, dir: bool, parent_mtime: Time },
    Rename {
        from: Vec<u8>,
        to: Vec<u8>,
        obj: Obj,
        /// The object at `to` before the rename, if any.
        replaced: Option<Obj>,
        /// RENAME_EXCHANGE.
        exchange: bool,
        /// A directory changes place (the source, or for an exchange either
        /// side), so every path below it changes: writeback checkpoints
        /// before applying it (see apply.rs).
        moves_dir: bool,
        from_parent_mtime: Time,
        to_parent_mtime: Time,
    },
    SetAttr {
        path: Vec<u8>,
        obj: Obj,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<Time>,
        mtime: Option<Time>,
    },
    /// `size`: the file's size after the write. Applying the record puts the
    /// lower file at that size, should it have another: ZFS's intent-log
    /// replay can grow a file to its block boundary after a power cut
    /// (OpenZFS #19274). None in logs from before it was added.
    Write { path: Vec<u8>, obj: Obj, offset: u64, mtime: Time, data: Vec<u8>, size: Option<u64> },
    Fallocate { path: Vec<u8>, obj: Obj, mode: i32, offset: u64, len: u64, mtime: Time, size: Option<u64> },
    SetXattr { path: Vec<u8>, obj: Obj, name: Vec<u8>, value: Vec<u8> },
    RemoveXattr { path: Vec<u8>, obj: Obj, name: Vec<u8> },
}

mod tag {
    pub const PAD: u16 = 1;
    pub const CREATE: u16 = 2;
    pub const LINK: u16 = 3;
    pub const REMOVE: u16 = 4;
    pub const RENAME: u16 = 5;
    pub const SETATTR: u16 = 6;
    pub const WRITE: u16 = 7;
    pub const FALLOCATE: u16 = 8;
    pub const SETXATTR: u16 = 9;
    pub const REMOVEXATTR: u16 = 10;
    /// As WRITE and FALLOCATE, with the size after.
    pub const WRITE_SIZED: u16 = 11;
    pub const FALLOCATE_SIZED: u16 = 12;
}

struct Enc(Vec<u8>);

impl Enc {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn obj(&mut self, o: Obj) {
        self.0.extend_from_slice(&o.id.to_le_bytes());
        self.u8(o.base as u8);
    }
    fn time(&mut self, t: Time) {
        self.i64(t.sec);
        self.u32(t.nsec);
    }
    fn opt_u32(&mut self, v: Option<u32>) {
        self.u8(v.is_some() as u8);
        self.u32(v.unwrap_or(0));
    }
    fn opt_u64(&mut self, v: Option<u64>) {
        self.u8(v.is_some() as u8);
        self.u64(v.unwrap_or(0));
    }
    fn opt_time(&mut self, v: Option<Time>) {
        self.u8(v.is_some() as u8);
        self.time(v.unwrap_or_default());
    }
}

/// Why a record failed to decode. Recovery stops at the first one.
#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Short,
    BadMagic,
    BadLength,
    BadCrc,
    WrongLsn { expected: u64, found: u64 },
    WrongEpoch,
    BadBody,
}

struct Dec<'a> {
    b: &'a [u8],
}

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.b.len() < n {
            return Err(DecodeError::BadBody);
        }
        let (a, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DecodeError::BadBody),
        }
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64, DecodeError> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<Vec<u8>, DecodeError> {
        let n = self.u32()? as usize;
        Ok(self.take(n)?.to_vec())
    }
    fn path(&mut self) -> Result<Vec<u8>, DecodeError> {
        let p = self.bytes()?;
        if !valid_path(&p) {
            return Err(DecodeError::BadBody);
        }
        Ok(p)
    }
    fn obj(&mut self) -> Result<Obj, DecodeError> {
        let id = u128::from_le_bytes(self.take(16)?.try_into().unwrap());
        Ok(Obj { id, base: self.bool()? })
    }
    fn time(&mut self) -> Result<Time, DecodeError> {
        let sec = self.i64()?;
        let nsec = self.u32()?;
        if nsec >= 1_000_000_000 {
            return Err(DecodeError::BadBody);
        }
        Ok(Time { sec, nsec })
    }
    fn opt<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, DecodeError>) -> Result<Option<T>, DecodeError> {
        let present = self.bool()?;
        let v = f(self)?;
        Ok(present.then_some(v))
    }
}

/// A path relative to the lower root: non-empty components separated by
/// single '/', no "." or "..", no leading or trailing '/'.
pub fn valid_path(p: &[u8]) -> bool {
    !p.is_empty()
        && p.len() < 4096
        && !p.contains(&0)
        && p.split(|&b| b == b'/').all(|c| !c.is_empty() && c != b"." && c != b".." && c.len() <= 255)
}

impl Record {
    /// A one-line form for logs: byte strings as text when they are, data
    /// as its length and an FNV-1a hash. Which write went where is what
    /// matters there.
    pub fn summary(&self) -> String {
        let mut s = match self {
            Record::Write { path, obj, offset, data, size, .. } => {
                let h = data.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3));
                format!(
                    "Write {{ path: {:?}, obj: {obj:?}, offset: {offset}, len: {}, size: {size:?}, fnv: {h:016x} }}",
                    String::from_utf8_lossy(path),
                    data.len()
                )
            }
            r => format!("{r:?}"),
        };
        // Byte lists that are text, as text: `[97, 47, 98]` -> `"a/b"`.
        let mut out = String::with_capacity(s.len());
        while let Some(i) = s.find('[') {
            out.push_str(&s[..i]);
            let rest = &s[i..];
            let j = rest.find(']').unwrap_or(rest.len() - 1);
            let bytes: Option<Vec<u8>> = rest[1..j].split(", ").map(|x| x.parse::<u8>().ok()).collect();
            match bytes {
                Some(b) if !b.is_empty() && b.iter().all(|c| (0x20..0x7f).contains(c)) => {
                    out.push_str(&format!("{:?}", String::from_utf8_lossy(&b)))
                }
                _ => out.push_str(&rest[..=j]),
            }
            s = rest[j + 1..].to_string();
        }
        out.push_str(&s);
        if out.len() > 600 {
            let mut k = 600;
            while !out.is_char_boundary(k) {
                k -= 1;
            }
            out.truncate(k);
            out.push_str("...");
        }
        out
    }

    /// Records that change which object a name refers to. Writeback records
    /// each one's LSN in the lower filesystem as it applies it (apply.rs).
    pub fn is_namespace(&self) -> bool {
        matches!(self, Record::Create { .. } | Record::Link { .. } | Record::Remove { .. } | Record::Rename { .. })
    }

    /// Bytes of lower-filesystem space applying this record may consume (an
    /// upper bound): the overlay reserves it before accepting the change, so
    /// writeback never meets a full disk the overlay did not foresee.
    pub fn space_cost(&self) -> u64 {
        const BLOCK: u64 = 4096;
        match self {
            Record::Write { data, .. } => (data.len() as u64).next_multiple_of(BLOCK) + BLOCK,
            Record::Fallocate { mode, len, .. } if mode & (libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_ZERO_RANGE) == 0 => {
                len.next_multiple_of(BLOCK) + BLOCK
            }
            Record::Create { target, .. } => BLOCK + target.len() as u64,
            Record::Link { .. } | Record::Rename { .. } => BLOCK,
            Record::SetXattr { value, .. } => BLOCK + value.len() as u64,
            _ => 0,
        }
    }

    /// A rename that moves a directory: writeback syncs the lower filesystem
    /// and checkpoints before applying it.
    /// The objects the record touches: its own, and one it replaces.
    pub fn objs(&self) -> [Option<Obj>; 2] {
        match self {
            Record::Pad { .. } => [None, None],
            Record::Rename { obj, replaced, .. } => [Some(*obj), *replaced],
            Record::Create { obj, .. }
            | Record::Link { obj, .. }
            | Record::Remove { obj, .. }
            | Record::SetAttr { obj, .. }
            | Record::Write { obj, .. }
            | Record::Fallocate { obj, .. }
            | Record::SetXattr { obj, .. }
            | Record::RemoveXattr { obj, .. } => [Some(*obj), None],
        }
    }

    pub fn moves_dir(&self) -> bool {
        matches!(self, Record::Rename { moves_dir: true, .. })
    }

    fn tag(&self) -> u16 {
        match self {
            Record::Pad { .. } => tag::PAD,
            Record::Create { .. } => tag::CREATE,
            Record::Link { .. } => tag::LINK,
            Record::Remove { .. } => tag::REMOVE,
            Record::Rename { .. } => tag::RENAME,
            Record::SetAttr { .. } => tag::SETATTR,
            Record::Write { size: None, .. } => tag::WRITE,
            Record::Write { .. } => tag::WRITE_SIZED,
            Record::Fallocate { size: None, .. } => tag::FALLOCATE,
            Record::Fallocate { .. } => tag::FALLOCATE_SIZED,
            Record::SetXattr { .. } => tag::SETXATTR,
            Record::RemoveXattr { .. } => tag::REMOVEXATTR,
        }
    }

    /// Encodes with the given LSN and stamp (instance << 32 | epoch). A Pad's
    /// body is zeros.
    pub fn encode(&self, lsn: u64, stamp: u64) -> Vec<u8> {
        self.encode_with(lsn, stamp, 0)
    }

    pub fn encode_with(&self, lsn: u64, stamp: u64, flags: u16) -> Vec<u8> {
        let mut e = Enc(vec![0u8; HEADER]);
        match self {
            Record::Pad { len } => e.0.resize(*len as usize, 0),
            Record::Create { path, obj, kind, mode, uid, gid, rdev, target, mtime, parent_mtime } => {
                e.bytes(path);
                e.obj(*obj);
                e.u8(*kind as u8);
                e.u32(*mode);
                e.u32(*uid);
                e.u32(*gid);
                e.u64(*rdev);
                e.bytes(target);
                e.time(*mtime);
                e.time(*parent_mtime);
            }
            Record::Link { path, obj, newpath, parent_mtime } => {
                e.bytes(path);
                e.obj(*obj);
                e.bytes(newpath);
                e.time(*parent_mtime);
            }
            Record::Remove { path, obj, dir, parent_mtime } => {
                e.bytes(path);
                e.obj(*obj);
                e.u8(*dir as u8);
                e.time(*parent_mtime);
            }
            Record::Rename { from, to, obj, replaced, exchange, moves_dir, from_parent_mtime, to_parent_mtime } => {
                e.bytes(from);
                e.bytes(to);
                e.obj(*obj);
                e.u8(replaced.is_some() as u8);
                e.obj(replaced.unwrap_or(Obj { id: 0, base: false }));
                e.u8(*exchange as u8);
                e.u8(*moves_dir as u8);
                e.time(*from_parent_mtime);
                e.time(*to_parent_mtime);
            }
            Record::SetAttr { path, obj, mode, uid, gid, size, atime, mtime } => {
                e.bytes(path);
                e.obj(*obj);
                e.opt_u32(*mode);
                e.opt_u32(*uid);
                e.opt_u32(*gid);
                e.opt_u64(*size);
                e.opt_time(*atime);
                e.opt_time(*mtime);
            }
            Record::Write { path, obj, offset, mtime, data, size } => {
                e.bytes(path);
                e.obj(*obj);
                e.u64(*offset);
                e.time(*mtime);
                e.bytes(data);
                if let Some(s) = size {
                    e.u64(*s);
                }
            }
            Record::Fallocate { path, obj, mode, offset, len, mtime, size } => {
                e.bytes(path);
                e.obj(*obj);
                e.u32(*mode as u32);
                e.u64(*offset);
                e.u64(*len);
                e.time(*mtime);
                if let Some(s) = size {
                    e.u64(*s);
                }
            }
            Record::SetXattr { path, obj, name, value } => {
                e.bytes(path);
                e.obj(*obj);
                e.bytes(name);
                e.bytes(value);
            }
            Record::RemoveXattr { path, obj, name } => {
                e.bytes(path);
                e.obj(*obj);
                e.bytes(name);
            }
        }
        let mut b = e.0;
        let len = b.len() as u32;
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[8..16].copy_from_slice(&lsn.to_le_bytes());
        b[16..20].copy_from_slice(&(stamp as u32).to_le_bytes());
        b[28..32].copy_from_slice(&((stamp >> 32) as u32).to_le_bytes());
        b[20..24].copy_from_slice(&len.to_le_bytes());
        b[24..26].copy_from_slice(&self.tag().to_le_bytes());
        b[26..28].copy_from_slice(&flags.to_le_bytes());
        let c = crc(&b[8..]);
        b[4..8].copy_from_slice(&c.to_le_bytes());
        b
    }

    /// Rewrites the LSN of an encoded record and its CRC.
    pub fn set_lsn(b: &mut [u8], lsn: u64) {
        b[8..16].copy_from_slice(&lsn.to_le_bytes());
        let c = crc(&b[8..]);
        b[4..8].copy_from_slice(&c.to_le_bytes());
    }

    /// Validates the header in `buf` (which must hold at least HEADER bytes)
    /// and returns the record length.
    pub fn peek_len(buf: &[u8], lsn: u64, stamp: u64) -> Result<usize, DecodeError> {
        if buf.len() < HEADER {
            return Err(DecodeError::Short);
        }
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        if magic != MAGIC {
            return Err(DecodeError::BadMagic);
        }
        let found = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        if found != lsn {
            return Err(DecodeError::WrongLsn { expected: lsn, found });
        }
        if u32::from_le_bytes(buf[16..20].try_into().unwrap()) != stamp as u32
            || u32::from_le_bytes(buf[28..32].try_into().unwrap()) != (stamp >> 32) as u32
        {
            return Err(DecodeError::WrongEpoch);
        }
        let len = u32::from_le_bytes(buf[20..24].try_into().unwrap()) as usize;
        if !(HEADER..=MAX_RECORD).contains(&len) {
            return Err(DecodeError::BadLength);
        }
        Ok(len)
    }

    /// The header flags of an encoded record (validate it with `decode`).
    pub fn flags(buf: &[u8]) -> u16 {
        u16::from_le_bytes([buf[26], buf[27]])
    }

    /// Decodes one whole record (`buf.len()` must equal its length).
    pub fn decode(buf: &[u8], lsn: u64, stamp: u64) -> Result<Record, DecodeError> {
        let len = Record::peek_len(buf, lsn, stamp)?;
        if buf.len() != len {
            return Err(DecodeError::BadLength);
        }
        let stored = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        if crc(&buf[8..]) != stored {
            return Err(DecodeError::BadCrc);
        }
        let t = u16::from_le_bytes(buf[24..26].try_into().unwrap());
        let mut d = Dec { b: &buf[HEADER..] };
        let r = match t {
            tag::PAD => return Ok(Record::Pad { len: len as u32 }),
            tag::CREATE => {
                let path = d.path()?;
                let obj = d.obj()?;
                let kind = Kind::from_u8(d.u8()?).ok_or(DecodeError::BadBody)?;
                Record::Create {
                    path,
                    obj,
                    kind,
                    mode: d.u32()?,
                    uid: d.u32()?,
                    gid: d.u32()?,
                    rdev: d.u64()?,
                    target: d.bytes()?,
                    mtime: d.time()?,
                    parent_mtime: d.time()?,
                }
            }
            tag::LINK => Record::Link { path: d.path()?, obj: d.obj()?, newpath: d.path()?, parent_mtime: d.time()? },
            tag::REMOVE => Record::Remove { path: d.path()?, obj: d.obj()?, dir: d.bool()?, parent_mtime: d.time()? },
            tag::RENAME => {
                let from = d.path()?;
                let to = d.path()?;
                let obj = d.obj()?;
                let has = d.bool()?;
                let rep = d.obj()?;
                Record::Rename {
                    from,
                    to,
                    obj,
                    replaced: has.then_some(rep),
                    exchange: d.bool()?,
                    moves_dir: d.bool()?,
                    from_parent_mtime: d.time()?,
                    to_parent_mtime: d.time()?,
                }
            }
            tag::SETATTR => Record::SetAttr {
                path: d.path()?,
                obj: d.obj()?,
                mode: d.opt(|d| d.u32())?,
                uid: d.opt(|d| d.u32())?,
                gid: d.opt(|d| d.u32())?,
                size: d.opt(|d| d.u64())?,
                atime: d.opt(|d| d.time())?,
                mtime: d.opt(|d| d.time())?,
            },
            tag::WRITE | tag::WRITE_SIZED => Record::Write {
                path: d.path()?,
                obj: d.obj()?,
                offset: d.u64()?,
                mtime: d.time()?,
                data: d.bytes()?,
                size: if t == tag::WRITE_SIZED { Some(d.u64()?) } else { None },
            },
            tag::FALLOCATE | tag::FALLOCATE_SIZED => Record::Fallocate {
                path: d.path()?,
                obj: d.obj()?,
                mode: d.u32()? as i32,
                offset: d.u64()?,
                len: d.u64()?,
                mtime: d.time()?,
                size: if t == tag::FALLOCATE_SIZED { Some(d.u64()?) } else { None },
            },
            tag::SETXATTR => Record::SetXattr { path: d.path()?, obj: d.obj()?, name: d.bytes()?, value: d.bytes()? },
            tag::REMOVEXATTR => Record::RemoveXattr { path: d.path()?, obj: d.obj()?, name: d.bytes()? },
            _ => return Err(DecodeError::BadBody),
        };
        if !d.b.is_empty() {
            return Err(DecodeError::BadBody);
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_show_paths_as_text_and_data_as_a_hash() {
        let obj = Obj { id: 7, base: false };
        let w = Record::Write { path: b"a/f1".to_vec(), obj, offset: 3, mtime: Time::default(), data: vec![0, 1, 2], size: Some(6) };
        let s = w.summary();
        assert!(s.contains(r#"path: "a/f1""#) && s.contains("len: 3") && s.contains("fnv: "), "{s}");
        let l = Record::Link { path: b"a/f1".to_vec(), obj, newpath: b"a/x.o".to_vec(), parent_mtime: Time::default() };
        let s = l.summary();
        assert!(s.contains(r#""a/f1""#) && s.contains(r#""a/x.o""#), "{s}");
        // Binary bytes stay a list.
        let x = Record::SetXattr { path: b"p".to_vec(), obj, name: b"user.a".to_vec(), value: vec![0, 200] };
        assert!(x.summary().contains("[0, 200]"));
    }

    fn samples() -> Vec<Record> {
        let o = Obj { id: 0x1234_5678_9abc_def0_1122_3344_5566_7788, base: true };
        let t = Time { sec: 1_700_000_000, nsec: 123 };
        vec![
            Record::Create {
                path: b"a/b".to_vec(),
                obj: o,
                kind: Kind::Symlink,
                mode: 0o777,
                uid: 1,
                gid: 2,
                rdev: 0,
                target: b"../x".to_vec(),
                mtime: t,
                parent_mtime: t,
            },
            Record::Link { path: b"a".to_vec(), obj: o, newpath: b"c".to_vec(), parent_mtime: t },
            Record::Remove { path: b"a".to_vec(), obj: o, dir: true, parent_mtime: t },
            Record::Rename {
                from: b"x".to_vec(),
                to: b"y/z".to_vec(),
                obj: o,
                replaced: Some(Obj { id: 9, base: false }),
                exchange: false,
                moves_dir: true,
                from_parent_mtime: t,
                to_parent_mtime: t,
            },
            Record::SetAttr {
                path: b"f".to_vec(),
                obj: o,
                mode: Some(0o4755),
                uid: None,
                gid: Some(5),
                size: Some(1 << 40),
                atime: None,
                mtime: Some(t),
            },
            Record::Write { path: b"f".to_vec(), obj: o, offset: 77, mtime: t, data: vec![1, 2, 3], size: Some(80) },
            Record::Fallocate { path: b"f".to_vec(), obj: o, mode: 3, offset: 1, len: 2, mtime: t, size: Some(9) },
            // As logs from before sizes were recorded have them.
            Record::Write { path: b"f".to_vec(), obj: o, offset: 77, mtime: t, data: vec![1, 2, 3], size: None },
            Record::Fallocate { path: b"f".to_vec(), obj: o, mode: 3, offset: 1, len: 2, mtime: t, size: None },
            Record::SetXattr { path: b"f".to_vec(), obj: o, name: b"user.a".to_vec(), value: vec![] },
            Record::RemoveXattr { path: b"f".to_vec(), obj: o, name: b"user.a".to_vec() },
        ]
    }

    #[test]
    fn roundtrip() {
        for r in samples() {
            let b = r.encode(4096, 3);
            assert_eq!(Record::decode(&b, 4096, 3).unwrap(), r);
            let mut moved = r.encode(1, 3);
            Record::set_lsn(&mut moved, 4096);
            assert_eq!(moved, b);
        }
        let pad = Record::Pad { len: 100 };
        assert_eq!(Record::decode(&pad.encode(0, 0), 0, 0).unwrap(), pad);
    }

    #[test]
    fn rejects_corruption() {
        for r in samples() {
            let b = r.encode(8192, 1);
            assert_eq!(Record::decode(&b, 4096, 1), Err(DecodeError::WrongLsn { expected: 4096, found: 8192 }));
            assert_eq!(Record::decode(&b, 8192, 2), Err(DecodeError::WrongEpoch));
            assert_eq!(Record::decode(&b, 8192, (7 << 32) | 1), Err(DecodeError::WrongEpoch));
            // Every single-bit flip after the magic is caught by the CRC (or
            // an earlier header check), never decoded into something else.
            for i in 4 * 8..b.len() * 8 {
                let mut c = b.clone();
                c[i / 8] ^= 1 << (i % 8);
                assert!(Record::decode(&c, 8192, 1).is_err(), "bit {i} of {r:?}");
            }
        }
    }

    #[test]
    fn paths() {
        assert!(valid_path(b"a/b/c"));
        for p in [&b""[..], b"/a", b"a/", b"a//b", b"a/./b", b"..", b"a\0b"] {
            assert!(!valid_path(p), "{p:?}");
        }
    }
}
