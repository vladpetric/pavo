// SPDX-License-Identifier: GPL-2.0 OR Apache-2.0 OR MIT

//! The log's records and superblock as bytes (../../../LOG.md): what
//! crates/pavo-core's record.rs and log.rs write and read, whose format this is.
//! It uses nothing of the kernel's and allocates nothing, and is tested against
//! those (kernel/tests/log).

pub(super) const BLOCK: u64 = 4096;
/// A record's header, and the least that padding can be.
pub(super) const HEADER: usize = 32;
/// The most data a record has: a longer write is several.
pub(super) const DATA_MAX: usize = 1 << 20;
/// The next record is of the same group: recovery takes all of one, or none.
pub(super) const CONTINUES: u16 = 1;

const MAGIC: u32 = 0x5041_564f;

/// What a file or directory below is known by: its trusted.pavo.id, or that it
/// may have none, being older than the log.
#[derive(Clone, Copy, Default)]
pub(super) struct Obj {
    pub(super) id:   u128,
    pub(super) base: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Time {
    pub(super) sec:  i64,
    pub(super) nsec: u32,
}

/// A change. Paths are what they were when it was made.
#[derive(Clone, Copy)]
pub(super) enum Record<'a> {
    /// Nothing, up to a block's end: @len bytes in all.
    Pad { len: u32 },
    Create { path: &'a [u8], obj: Obj, kind: Kind, mode: u32, uid: u32, gid: u32, rdev: u64, target: &'a [u8], mtime: Time, parent_mtime: Time },
    Remove { path: &'a [u8], obj: Obj, dir: bool, parent_mtime: Time },
    /// Of a file: directories that move aren't logged.
    Rename { from: &'a [u8], to: &'a [u8], obj: Obj, replaced: Option<Obj>, from_parent_mtime: Time, to_parent_mtime: Time },
    SetAttr { path: &'a [u8], obj: Obj, mode: Option<u32>, uid: Option<u32>, gid: Option<u32>, size: Option<u64>, atime: Option<Time>, mtime: Option<Time> },
    /// @size: the file's, after it.
    Write { path: &'a [u8], obj: Obj, offset: u64, mtime: Time, data: &'a [u8], size: u64 },
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum Kind {
    File = 1,
    Dir = 2,
    Symlink = 3,
    Fifo = 4,
    Socket = 5,
    Char = 6,
    Block = 7,
}

/// Bytes put one after another in @buf, or only counted, if there's none.
struct Out<'a> {
    buf: Option<&'a mut [u8]>,
    at:  usize,
}

impl Out<'_> {
    fn raw(&mut self, b: &[u8]) {
        if let Some(buf) = &mut self.buf {
            buf[self.at..][..b.len()].copy_from_slice(b);
        }
        self.at += b.len();
    }
    fn u8(&mut self, v: u8) { self.raw(&[v]) }
    fn u32(&mut self, v: u32) { self.raw(&v.to_le_bytes()) }
    fn u64(&mut self, v: u64) { self.raw(&v.to_le_bytes()) }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.raw(b)
    }
    fn obj(&mut self, o: Obj) {
        self.raw(&o.id.to_le_bytes());
        self.u8(o.base as u8)
    }
    fn time(&mut self, t: Time) {
        self.u64(t.sec as u64);
        self.u32(t.nsec)
    }
    fn opt_u32(&mut self, v: Option<u32>) {
        self.u8(v.is_some() as u8);
        self.u32(v.unwrap_or(0))
    }
    fn opt_u64(&mut self, v: Option<u64>) {
        self.u8(v.is_some() as u8);
        self.u64(v.unwrap_or(0))
    }
    fn opt_time(&mut self, v: Option<Time>) {
        self.u8(v.is_some() as u8);
        self.time(v.unwrap_or_default())
    }
}

impl Record<'_> {
    fn tag(&self) -> u16 {
        match self {
            Record::Pad { .. }     => 1,
            Record::Create { .. }  => 2,
            Record::Remove { .. }  => 4,
            Record::Rename { .. }  => 5,
            Record::SetAttr { .. } => 6,
            // with the size after it
            Record::Write { .. }   => 11,
        }
    }

    fn body(&self, e: &mut Out<'_>) {
        match *self {
            // the caller's buffer is zeros
            Record::Pad { len } => e.at += len as usize - HEADER,
            Record::Create { path, obj, kind, mode, uid, gid, rdev, target, mtime, parent_mtime } => {
                e.bytes(path);
                e.obj(obj);
                e.u8(kind as u8);
                e.u32(mode);
                e.u32(uid);
                e.u32(gid);
                e.u64(rdev);
                e.bytes(target);
                e.time(mtime);
                e.time(parent_mtime)
            }
            Record::Remove { path, obj, dir, parent_mtime } => {
                e.bytes(path);
                e.obj(obj);
                e.u8(dir as u8);
                e.time(parent_mtime)
            }
            Record::Rename { from, to, obj, replaced, from_parent_mtime, to_parent_mtime } => {
                e.bytes(from);
                e.bytes(to);
                e.obj(obj);
                e.u8(replaced.is_some() as u8);
                e.obj(replaced.unwrap_or_default());
                // neither an exchange, nor of a directory
                e.u8(0);
                e.u8(0);
                e.time(from_parent_mtime);
                e.time(to_parent_mtime)
            }
            Record::SetAttr { path, obj, mode, uid, gid, size, atime, mtime } => {
                e.bytes(path);
                e.obj(obj);
                e.opt_u32(mode);
                e.opt_u32(uid);
                e.opt_u32(gid);
                e.opt_u64(size);
                e.opt_time(atime);
                e.opt_time(mtime)
            }
            Record::Write { path, obj, offset, mtime, data, size } => {
                e.bytes(path);
                e.obj(obj);
                e.u64(offset);
                e.time(mtime);
                e.bytes(data);
                e.u64(size)
            }
        }
    }

    /// How long it is, header and all.
    pub(super) fn len(&self) -> usize {
        let mut e = Out { buf: None, at: HEADER };
        self.body(&mut e);
        e.at
    }

    /// It in @buf, which is as long as it is, and zeros; still without what
    /// place() gives it.
    pub(super) fn encode(&self, buf: &mut [u8], stamp: u64, flags: u16) {
        let len = buf.len();
        let mut e = Out { buf: Some(buf), at: 0 };
        e.u32(MAGIC);
        e.at = 16;
        e.u32(stamp as u32);
        e.u32(len as u32);
        e.raw(&self.tag().to_le_bytes());
        e.raw(&flags.to_le_bytes());
        e.u32((stamp >> 32) as u32);
        self.body(&mut e);
        debug_assert!(e.at == len);
    }
}

/// The encoded record @buf given its place in the log, @lsn, and its checksum: @crc
/// is a CRC-32C of bytes.
pub(super) fn place(buf: &mut [u8], lsn: u64, crc: impl Fn(&[u8]) -> u32) {
    buf[8..16].copy_from_slice(&lsn.to_le_bytes());
    let sum = crc(&buf[8..]);
    buf[4..8].copy_from_slice(&sum.to_le_bytes());
}

/// How much padding a flush that ends at @end has: up to a block's end, and room
/// for a header.
pub(super) fn padding(end: u64) -> u64 {
    let pad = end.next_multiple_of(BLOCK) - end;
    if pad != 0 && pad < HEADER as u64 { pad + BLOCK } else { pad }
}

/// The newer of the log's two first blocks says what's in the rest.
#[derive(Clone, Copy)]
pub(super) struct Superblock {
    pub(super) uuid:       [u8; 16],
    /// Of what comes after the two: records are at their LSN, modulo it
    pub(super) capacity:   u64,
    pub(super) seq:        u64,
    /// One more at every mount: records of another aren't this one's
    pub(super) epoch:      u32,
    pub(super) clean:      bool,
    /// All before it is on the filesystem below, for good
    pub(super) checkpoint: u64,
}

impl Superblock {
    /// What every record of its has: which log, and which mount.
    pub(super) fn stamp(&self) -> u64 {
        (u32::from_le_bytes([self.uuid[0], self.uuid[1], self.uuid[2], self.uuid[3]]) as u64) << 32 | self.epoch as u64
    }

    /// Which of the two blocks it goes to.
    pub(super) fn slot(&self) -> u64 {
        self.seq % 2
    }

    /// It in @b, a block of zeros.
    pub(super) fn encode(&self, b: &mut [u8], crc: impl Fn(&[u8]) -> u32) {
        let mut e = Out { buf: Some(&mut *b), at: 0 };
        e.raw(b"PAVOLOG1");
        e.u32(1);
        e.u32(BLOCK as u32);
        e.raw(&self.uuid);
        e.u64(self.capacity);
        e.u64(self.seq);
        e.u32(self.epoch);
        e.u32(self.clean as u32);
        e.u64(self.checkpoint);
        let sum = crc(&b[..64]);
        b[64..68].copy_from_slice(&sum.to_le_bytes());
    }

    /// What @b has, if that's one.
    pub(super) fn decode(b: &[u8], crc: impl Fn(&[u8]) -> u32) -> Option<Self> {
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let u64_at = |o: usize| u32_at(o) as u64 | (u32_at(o + 4) as u64) << 32;
        if b.len() < 68 || &b[..8] != b"PAVOLOG1" || u32_at(8) != 1 || u32_at(12) as u64 != BLOCK || crc(&b[..64]) != u32_at(64) {
            return None;
        }
        let mut uuid = [0; 16];
        uuid.copy_from_slice(&b[16..32]);
        let sb = Superblock {
            uuid, capacity: u64_at(32), seq: u64_at(40), epoch: u32_at(48), clean: u32_at(52) != 0, checkpoint: u64_at(56),
        };
        (sb.capacity >= 16 * BLOCK && sb.capacity % BLOCK == 0).then_some(sb)
    }
}
