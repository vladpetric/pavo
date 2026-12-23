//! The RAM tier for one file: its bytes in a memfd (or its like on a private
//! tmpfs, `sys::ram_file`), and a crc32c for every
//! 4 KiB block (DESIGN.md §10).
//!
//! Invariants, checked by `check_invariants` in tests:
//! * bytes at or beyond `size` read as zero;
//! * every block below `size` that has an entry in `crcs` has that CRC;
//! * a block with no entry is a hole: all zeros, and not allocated in the
//!   memfd, so there are no bits there to flip.
//!
//! All access goes through pread/pwrite on the memfd, never a mapping, so a
//! stray pointer in the daemon cannot scribble on file data.

use crate::sys;
use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};

pub const BLOCK: u64 = 4096;
const BLOCK_USIZE: usize = BLOCK as usize;
const CHUNK_BLOCKS: u64 = 256;

/// Data blocks held by every MemFile in the process: the RAM tier's size.
static RESIDENT: AtomicU64 = AtomicU64::new(0);
/// Source of `MemFile::version`s, unique in the process.
static VERSIONS: AtomicU64 = AtomicU64::new(1);

/// Bytes of file data in the RAM tier (holes and preallocation excluded).
pub fn resident_bytes() -> u64 {
    RESIDENT.load(Ordering::Relaxed) * BLOCK
}

pub fn crc(data: &[u8]) -> u32 {
    crc_fast::checksum(crc_fast::CrcAlgorithm::Crc32Iscsi, data) as u32
}

/// A block whose bytes no longer match their CRC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corrupt {
    pub block: u64,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Corrupt(Corrupt),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// CRCs stored per chunk of 256 blocks. Absent chunk or `None` entry: hole.
#[derive(Default, PartialEq)]
struct Crcs {
    chunks: BTreeMap<u64, Box<[Option<u32>; CHUNK_BLOCKS as usize]>>,
    /// Entries, counted in `RESIDENT` too.
    n: u64,
}

impl Drop for Crcs {
    fn drop(&mut self) {
        RESIDENT.fetch_sub(self.n, Ordering::Relaxed);
    }
}

impl Crcs {
    fn get(&self, block: u64) -> Option<u32> {
        self.chunks.get(&(block / CHUNK_BLOCKS)).and_then(|c| c[(block % CHUNK_BLOCKS) as usize])
    }

    fn set(&mut self, block: u64, v: Option<u32>) {
        let key = block / CHUNK_BLOCKS;
        let idx = (block % CHUNK_BLOCKS) as usize;
        match v {
            Some(c) => {
                let e = &mut self.chunks.entry(key).or_insert_with(|| Box::new([None; CHUNK_BLOCKS as usize]))[idx];
                if e.replace(c).is_none() {
                    self.n += 1;
                    RESIDENT.fetch_add(1, Ordering::Relaxed);
                }
            }
            None => {
                if let Some(chunk) = self.chunks.get_mut(&key) {
                    if chunk[idx].take().is_some() {
                        self.n -= 1;
                        RESIDENT.fetch_sub(1, Ordering::Relaxed);
                    }
                    if chunk.iter().all(Option::is_none) {
                        self.chunks.remove(&key);
                    }
                }
            }
        }
    }

    /// Drops every entry for blocks >= `from`.
    fn truncate(&mut self, from: u64) {
        let key = from / CHUNK_BLOCKS;
        let tail: Vec<u64> = self.chunks.range(key + 1..).map(|(k, _)| *k).collect();
        for k in tail {
            let gone = self.chunks.remove(&k).map_or(0, |c| c.iter().flatten().count() as u64);
            self.n -= gone;
            RESIDENT.fetch_sub(gone, Ordering::Relaxed);
        }
        for b in from..(key + 1) * CHUNK_BLOCKS {
            self.set(b, None);
        }
    }

    fn iter(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.chunks.iter().flat_map(|(k, c)| {
            c.iter().enumerate().filter_map(move |(i, v)| v.map(|crc| (k * CHUNK_BLOCKS + i as u64, crc)))
        })
    }
}

/// The CRCs of a file whose bytes left RAM (`MemFile::into_sums`): its copy
/// elsewhere is checked against them as it is read back.
pub struct Sums {
    crcs: Crcs,
    size: u64,
}

impl Sums {
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Checks a whole copy, `size` bytes long.
    pub fn verify(&self, src: BorrowedFd, size: u64) -> io::Result<Result<(), Corrupt>> {
        if size != self.size {
            return Ok(Err(Corrupt { block: size.min(self.size) / BLOCK }));
        }
        let mut buf = vec![0u8; CHUNK_BLOCKS as usize * BLOCK_USIZE];
        let mut off = 0u64;
        while off < size {
            let want = ((size - off) as usize).min(buf.len());
            let n = sys::pread(src, &mut buf[..want], off)?;
            if n < want {
                return Ok(Err(Corrupt { block: (off + n as u64) / BLOCK }));
            }
            let chunk = &mut buf[..want.next_multiple_of(BLOCK_USIZE)];
            chunk[want..].fill(0);
            if let Err(c) = self.check(off / BLOCK, chunk) {
                return Ok(Err(c));
            }
            off += want as u64;
        }
        Ok(Ok(()))
    }

    /// Checks whole blocks read back: `data` starts at block `first` and
    /// holds whole blocks, the last one zero-filled past EOF.
    pub fn check(&self, first: u64, data: &[u8]) -> Result<(), Corrupt> {
        for (i, blk) in data.chunks(BLOCK_USIZE).enumerate() {
            let block = first + i as u64;
            let ok = match self.crcs.get(block) {
                None => blk.iter().all(|&b| b == 0),
                Some(c) => crc(blk) == c,
            };
            if !ok {
                return Err(Corrupt { block });
            }
        }
        Ok(())
    }
}

/// Disjoint block ranges, start -> end (exclusive).
#[derive(Default)]
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn insert(&mut self, mut start: u64, mut end: u64) {
        if start >= end {
            return;
        }
        // Absorb every range that overlaps or touches [start, end).
        if let Some((&s, &e)) = self.0.range(..=start).next_back() {
            if e >= start {
                start = s;
                end = end.max(e);
            }
        }
        let inside: Vec<(u64, u64)> = self.0.range(start..=end).map(|(&s, &e)| (s, e)).collect();
        for (s, e) in inside {
            self.0.remove(&s);
            end = end.max(e);
        }
        self.0.insert(start, end);
    }

    fn remove(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let hit: Vec<(u64, u64)> = match self.0.range(..start).next_back() {
            Some((&s, &e)) if e > start => std::iter::once((s, e)).chain(self.0.range(start..end).map(|(&s, &e)| (s, e))).collect(),
            _ => self.0.range(start..end).map(|(&s, &e)| (s, e)).collect(),
        };
        for (s, e) in hit {
            self.0.remove(&s);
            if s < start {
                self.0.insert(s, start);
            }
            if e > end {
                self.0.insert(end, e);
            }
        }
    }

    fn total(&self) -> u64 {
        self.0.iter().map(|(s, e)| e - s).sum()
    }
}

pub struct MemFile {
    /// Created with the first non-zero block: a file of holes (empty, or
    /// only extended) costs no descriptor.
    fd: Option<OwnedFd>,
    size: u64,
    crcs: Crcs,
    /// Blocks fallocated but not written since. They read as zeros and cost
    /// no RAM (the lower filesystem's space is reserved instead); they count
    /// in `allocated`, so writing into them does not grow st_blocks.
    prealloc: Ranges,
    /// Changes with every change of content or size, and differs between
    /// MemFiles: equal versions mean the same unchanged bytes.
    version: u64,
    /// The kernel may be changing the bytes (a passthrough writer): the CRCs
    /// mean nothing, and every operation works on the memfd as it is, until
    /// `rescan`.
    raw: bool,
}

impl MemFile {
    pub fn new() -> io::Result<MemFile> {
        Ok(MemFile {
            fd: None,
            size: 0,
            crcs: Crcs::default(),
            prealloc: Ranges::default(),
            version: VERSIONS.fetch_add(1, Ordering::Relaxed),
            raw: false,
        })
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    fn changed(&mut self) {
        self.version = VERSIONS.fetch_add(1, Ordering::Relaxed);
    }

    /// Records [off, off+len) as allocated (fallocate without punching).
    pub fn preallocate(&mut self, off: u64, len: u64) {
        self.changed();
        self.prealloc.insert(off / BLOCK, off.saturating_add(len).div_ceil(BLOCK));
    }

    fn ensure_fd(&mut self) -> io::Result<BorrowedFd<'_>> {
        if self.fd.is_none() {
            let fd = sys::ram_file()?;
            sys::ftruncate(fd.as_fd(), self.size)?;
            self.fd = Some(fd);
        }
        Ok(self.fd.as_ref().unwrap().as_fd())
    }

    /// Copies the first `size` bytes of `src` in, checksumming as it goes.
    /// Blocks of zeros stay holes.
    pub fn copy_from(src: BorrowedFd, size: u64) -> io::Result<MemFile> {
        match Self::copy_checked(src, size, None) {
            Ok(m) => Ok(m),
            Err(Error::Io(e)) => Err(e),
            Err(Error::Corrupt(_)) => unreachable!("nothing to check against"),
        }
    }

    /// As `copy_from`, checking each block against `sums` if given.
    pub fn copy_checked(src: BorrowedFd, size: u64, sums: Option<&Sums>) -> Result<MemFile, Error> {
        let mut m = MemFile::new()?;
        m.size = size;
        let mut buf = vec![0u8; 256 * BLOCK_USIZE];
        let mut off = 0u64;
        while off < size {
            let want = ((size - off) as usize).min(buf.len());
            let n = sys::pread(src, &mut buf[..want], off)?;
            if n < want {
                // The lower file shrank under us; what is missing reads as zeros.
                buf[n..want].fill(0);
            }
            let chunk = &mut buf[..want.next_multiple_of(BLOCK_USIZE)];
            chunk[want..].fill(0);
            if let Some(s) = sums {
                s.check(off / BLOCK, chunk).map_err(Error::Corrupt)?;
            }
            for (i, blk) in chunk.chunks(BLOCK_USIZE).enumerate() {
                let block = off / BLOCK + i as u64;
                if blk.iter().all(|&b| b == 0) {
                    continue;
                }
                let len = ((size - block * BLOCK) as usize).min(BLOCK_USIZE);
                sys::pwrite_all(m.ensure_fd()?, &blk[..len], block * BLOCK)?;
                m.crcs.set(block, Some(crc(blk)));
            }
            off += want as u64;
        }
        Ok(m)
    }

    pub fn size(&self) -> u64 {
        match (&self.fd, self.raw) {
            (Some(fd), true) => sys::fstat(fd.as_fd()).map_or(self.size, |st| st.st_size as u64),
            _ => self.size,
        }
    }

    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.fd.as_ref().map(|f| f.as_fd())
    }

    /// Bytes of data held (what evicting the file would free).
    pub fn resident(&self) -> u64 {
        self.crcs.n * BLOCK
    }

    /// Allocated bytes, for st_blocks.
    pub fn allocated(&self) -> u64 {
        let mem = match &self.fd {
            Some(fd) => sys::fstat(fd.as_fd()).map(|st| st.st_blocks as u64 * 512).unwrap_or(0),
            None => 0,
        };
        mem + self.prealloc.total() * BLOCK
    }

    /// Reads one whole block (zeros past EOF and in holes) and verifies it.
    fn read_block(&self, block: u64, buf: &mut [u8; BLOCK_USIZE]) -> Result<(), Error> {
        match self.crcs.get(block) {
            None => {
                buf.fill(0);
                Ok(())
            }
            Some(expect) => {
                let fd = self.fd.as_ref().expect("a block with a CRC has a memfd");
                let n = sys::pread(fd.as_fd(), buf, block * BLOCK)?;
                buf[n..].fill(0);
                if crc(buf) != expect {
                    return Err(Error::Corrupt(Corrupt { block }));
                }
                Ok(())
            }
        }
    }

    /// Writes one whole block, as far as `size` reaches, and records its CRC.
    /// An all-zero block becomes a hole.
    fn write_block(&mut self, block: u64, buf: &[u8; BLOCK_USIZE]) -> io::Result<()> {
        let start = block * BLOCK;
        if buf.iter().all(|&b| b == 0) {
            if let (Some(_), Some(fd)) = (self.crcs.get(block), &self.fd) {
                sys::fallocate(
                    fd.as_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    start,
                    BLOCK,
                )?;
            }
            self.crcs.set(block, None);
            return Ok(());
        }
        let len = ((self.size.saturating_sub(start)) as usize).min(BLOCK_USIZE);
        debug_assert!(buf[len..].iter().all(|&b| b == 0), "data beyond EOF");
        sys::pwrite_all(self.ensure_fd()?, &buf[..len], start)?;
        self.crcs.set(block, Some(crc(buf)));
        Ok(())
    }

    /// Appends the bytes in [off, off+len) to `out`, verified. Reads past EOF
    /// return fewer bytes.
    pub fn read(&self, off: u64, len: u32, out: &mut Vec<u8>) -> Result<(), Error> {
        if self.raw {
            let size = self.size();
            if off < size {
                let start = out.len();
                out.resize(start + ((size - off) as usize).min(len as usize), 0);
                let n = sys::pread(self.raw_fd(), &mut out[start..], off)?;
                out.truncate(start + n);
            }
            return Ok(());
        }
        if off >= self.size {
            return Ok(());
        }
        let end = (off + len as u64).min(self.size);
        let mut blk = [0u8; BLOCK_USIZE];
        let mut pos = off;
        while pos < end {
            let block = pos / BLOCK;
            let in_off = (pos % BLOCK) as usize;
            let n = ((end - pos) as usize).min(BLOCK_USIZE - in_off);
            self.read_block(block, &mut blk)?;
            out.extend_from_slice(&blk[in_off..in_off + n]);
            pos += n as u64;
        }
        Ok(())
    }

    /// Writes `data` at `off`, growing the file as needed. A partial block is
    /// verified before new bytes are merged into it.
    pub fn write(&mut self, off: u64, data: &[u8]) -> Result<(), Error> {
        self.changed();
        if data.is_empty() {
            return Ok(());
        }
        let end = off.checked_add(data.len() as u64).ok_or(io::Error::from_raw_os_error(libc::EFBIG))?;
        if self.raw {
            sys::pwrite_all(self.raw_fd(), data, off)?;
            self.prealloc.remove(off / BLOCK, end.div_ceil(BLOCK));
            return Ok(());
        }
        if end > self.size {
            if let Some(fd) = &self.fd {
                sys::ftruncate(fd.as_fd(), end)?;
            }
            self.size = end;
        }
        self.prealloc.remove(off / BLOCK, end.div_ceil(BLOCK));
        let mut blk = [0u8; BLOCK_USIZE];
        let mut pos = off;
        let mut src = data;
        while !src.is_empty() {
            let block = pos / BLOCK;
            let in_off = (pos % BLOCK) as usize;
            let n = src.len().min(BLOCK_USIZE - in_off);
            if n == BLOCK_USIZE {
                blk.copy_from_slice(&src[..n]);
            } else {
                self.read_block(block, &mut blk)?;
                blk[in_off..in_off + n].copy_from_slice(&src[..n]);
            }
            self.write_block(block, &blk)?;
            pos += n as u64;
            src = &src[n..];
        }
        Ok(())
    }

    /// Sets the size. Shrinking zeroes the tail of the new last block and
    /// frees everything beyond it.
    pub fn truncate(&mut self, size: u64) -> Result<(), Error> {
        self.changed();
        if self.raw {
            sys::ftruncate(self.raw_fd(), size)?;
            self.prealloc.remove(size.div_ceil(BLOCK), u64::MAX);
            self.size = size;
            return Ok(());
        }
        if size < self.size {
            let last = size / BLOCK;
            if size % BLOCK != 0 {
                let mut blk = [0u8; BLOCK_USIZE];
                self.read_block(last, &mut blk)?;
                blk[(size % BLOCK) as usize..].fill(0);
                self.size = size;
                self.write_block(last, &blk)?;
                self.crcs.truncate(last + 1);
            } else {
                self.crcs.truncate(last);
            }
        }
        if let Some(fd) = &self.fd {
            sys::ftruncate(fd.as_fd(), size)?;
        }
        if size < self.size {
            self.prealloc.remove(size.div_ceil(BLOCK), u64::MAX);
        }
        self.size = size;
        Ok(())
    }

    /// Zeroes [off, off+len) within the file, punching whole blocks out
    /// (preallocated ones too).
    pub fn zero_range(&mut self, off: u64, len: u64) -> Result<(), Error> {
        self.changed();
        self.prealloc.remove(off.div_ceil(BLOCK), off.saturating_add(len) / BLOCK);
        if self.raw {
            let end = off.saturating_add(len).min(self.size());
            if end > off {
                sys::fallocate(self.raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, off, end - off)?;
            }
            return Ok(());
        }
        let end = off.saturating_add(len).min(self.size);
        let mut pos = off;
        let mut blk = [0u8; BLOCK_USIZE];
        while pos < end {
            let block = pos / BLOCK;
            let in_off = (pos % BLOCK) as usize;
            let n = ((end - pos) as usize).min(BLOCK_USIZE - in_off);
            if n == BLOCK_USIZE {
                blk.fill(0);
            } else {
                self.read_block(block, &mut blk)?;
                blk[in_off..in_off + n].fill(0);
            }
            self.write_block(block, &blk)?;
            pos += n as u64;
        }
        Ok(())
    }

    /// Next data or hole at or after `off`, for SEEK_DATA / SEEK_HOLE.
    pub fn seek(&self, off: u64, data: bool) -> Option<u64> {
        if self.raw {
            let whence = if data { libc::SEEK_DATA } else { libc::SEEK_HOLE };
            // SAFETY: plain syscall on our descriptor.
            let r = unsafe { libc::lseek(std::os::fd::AsRawFd::as_raw_fd(&self.raw_fd()), off as i64, whence) };
            return (r >= 0).then_some(r as u64);
        }
        if off >= self.size {
            return None;
        }
        let mut block = off / BLOCK;
        let last = (self.size - 1) / BLOCK;
        while block <= last {
            let is_data = self.crcs.get(block).is_some();
            if is_data == data {
                return Some((block * BLOCK).max(off));
            }
            block += 1;
        }
        // Only holes left: the implicit hole at EOF.
        if data { None } else { Some(self.size) }
    }

    /// The stored CRC of a block; None for a hole.
    pub fn block_crc(&self, block: u64) -> Option<u32> {
        self.crcs.get(block)
    }

    /// A block as stored, without verification (for repair).
    pub fn raw_block(&self, block: u64) -> io::Result<[u8; BLOCK_USIZE]> {
        let mut buf = [0u8; BLOCK_USIZE];
        if let Some(fd) = &self.fd {
            let n = sys::pread(fd.as_fd(), &mut buf, block * BLOCK)?;
            buf[n..].fill(0);
        }
        Ok(buf)
    }

    /// Replaces a block's bytes (and CRC) with known-good ones.
    pub fn put_block(&mut self, block: u64, data: &[u8; BLOCK_USIZE]) -> io::Result<()> {
        self.changed();
        self.write_block(block, data)
    }

    /// Replaces a block's CRC, when the bytes are known good and the CRC was
    /// the corrupt part.
    pub fn set_block_crc(&mut self, block: u64, data: &[u8; BLOCK_USIZE]) {
        self.changed();
        self.crcs.set(block, Some(crc(data)));
    }

    /// Test hook: changes a block's stored CRC, behind the data's back.
    #[doc(hidden)]
    pub fn corrupt_crc(&mut self, block: u64) {
        self.changed();
        if let Some(c) = self.crcs.get(block) {
            self.crcs.set(block, Some(c ^ 1));
        }
    }

    /// Whether `src` (`size` bytes long) holds exactly this file's bytes:
    /// every block's CRC matches, and every hole is zeros there.
    pub fn same_as(&self, src: BorrowedFd, size: u64) -> io::Result<bool> {
        if size != self.size {
            return Ok(false);
        }
        let mut buf = vec![0u8; CHUNK_BLOCKS as usize * BLOCK_USIZE];
        let mut off = 0u64;
        while off < size {
            let want = ((size - off) as usize).min(buf.len());
            let n = sys::pread(src, &mut buf[..want], off)?;
            if n < want {
                return Ok(false);
            }
            let chunk = &mut buf[..want.next_multiple_of(BLOCK_USIZE)];
            chunk[want..].fill(0);
            for (i, blk) in chunk.chunks(BLOCK_USIZE).enumerate() {
                let want_crc = self.crcs.get(off / BLOCK + i as u64);
                let zeros = blk.iter().all(|&b| b == 0);
                if (zeros && want_crc.is_some()) || (!zeros && want_crc != Some(crc(blk))) {
                    return Ok(false);
                }
            }
            off += want as u64;
        }
        Ok(true)
    }

    /// The memfd, created if need be, for passthrough.
    pub fn backing_fd(&mut self) -> io::Result<BorrowedFd<'_>> {
        self.ensure_fd()
    }

    /// A passthrough writer may now change the bytes behind our back: no
    /// CRCs until `rescan`.
    pub fn set_raw(&mut self) -> io::Result<()> {
        self.changed();
        self.ensure_fd()?;
        self.raw = true;
        Ok(())
    }

    pub fn is_raw(&self) -> bool {
        self.raw
    }

    fn raw_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_ref().expect("raw mode has a memfd").as_fd()
    }

    /// Takes the size and bytes from the memfd as they are now (after
    /// passthrough writes): every block's CRC recomputed, all-zero blocks
    /// punched out, preallocation dropped where data now is. True when the
    /// content or size differs from what the CRCs said before.
    pub fn rescan(&mut self) -> io::Result<bool> {
        self.changed();
        self.raw = false;
        let Some(fd) = &self.fd else { return Ok(false) };
        let size = sys::fstat(fd.as_fd())?.st_size as u64;
        let raw = std::os::fd::AsRawFd::as_raw_fd(fd);
        let mut crcs = Crcs::default();
        let mut blk = [0u8; BLOCK_USIZE];
        let mut pos = 0u64;
        while pos < size {
            // SAFETY (both): plain syscalls on our descriptor.
            let data = unsafe { libc::lseek(raw, pos as i64, libc::SEEK_DATA) };
            if data < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ENXIO) {
                    break; // only the hole at EOF is left
                }
                return Err(e);
            }
            let hole = unsafe { libc::lseek(raw, data, libc::SEEK_HOLE) };
            let end = if hole < 0 { size } else { (hole as u64).min(size) };
            let mut b = data as u64 / BLOCK;
            while b * BLOCK < end {
                let n = sys::pread(fd.as_fd(), &mut blk, b * BLOCK)?;
                blk[n..].fill(0);
                if blk.iter().all(|&x| x == 0) {
                    sys::fallocate(fd.as_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, b * BLOCK, BLOCK)?;
                } else {
                    crcs.set(b, Some(crc(&blk)));
                    self.prealloc.remove(b, b + 1);
                }
                b += 1;
            }
            pos = b * BLOCK;
        }
        let changed = crcs != self.crcs || size != self.size;
        self.crcs = crcs;
        self.prealloc.remove(size.div_ceil(BLOCK), u64::MAX);
        self.size = size;
        Ok(changed)
    }

    /// Gives up the bytes, keeping only the CRCs (they no longer count as
    /// resident).
    pub fn into_sums(mut self) -> Sums {
        let mut crcs = std::mem::take(&mut self.crcs);
        RESIDENT.fetch_sub(crcs.n, Ordering::Relaxed);
        crcs.n = 0;
        Sums { crcs, size: self.size }
    }

    /// Writes the file into `dst` (holes stay holes), verifying each block.
    pub fn write_to(&self, dst: BorrowedFd) -> Result<(), Error> {
        let mut blk = [0u8; BLOCK_USIZE];
        for (block, _) in self.crcs.iter() {
            self.read_block(block, &mut blk)?;
            let len = ((self.size - block * BLOCK) as usize).min(BLOCK_USIZE);
            sys::pwrite_all(dst, &blk[..len], block * BLOCK)?;
        }
        sys::ftruncate(dst, self.size)?;
        Ok(())
    }

    /// Verifies every block. Returns the corrupt ones.
    pub fn scrub(&self) -> io::Result<Vec<Corrupt>> {
        let mut bad = Vec::new();
        let mut blk = [0u8; BLOCK_USIZE];
        for (block, _) in self.crcs.iter() {
            match self.read_block(block, &mut blk) {
                Ok(()) => {}
                Err(Error::Corrupt(c)) => bad.push(c),
                Err(Error::Io(e)) => return Err(e),
            }
        }
        Ok(bad)
    }

    /// Test hook: flips one bit in the stored bytes, behind the CRC's back.
    #[doc(hidden)]
    pub fn flip_bit(&self, byte: u64, bit: u8) -> io::Result<()> {
        let fd = self.fd.as_ref().ok_or(io::Error::from_raw_os_error(libc::EINVAL))?;
        let mut b = [0u8; 1];
        sys::pread(fd.as_fd(), &mut b, byte)?;
        b[0] ^= 1 << bit;
        sys::pwrite_all(fd.as_fd(), &b, byte)
    }

    #[cfg(test)]
    fn check_invariants(&self) {
        let mut blk = [0u8; BLOCK_USIZE];
        let blocks = self.size.div_ceil(BLOCK);
        for b in 0..blocks {
            let n = match &self.fd {
                Some(fd) => sys::pread(fd.as_fd(), &mut blk, b * BLOCK).unwrap(),
                None => 0,
            };
            blk[n..].fill(0);
            match self.crcs.get(b) {
                Some(c) => assert_eq!(crc(&blk), c, "block {b}"),
                None => assert!(blk.iter().all(|&x| x == 0), "hole block {b} not zero"),
            }
        }
        assert!(self.crcs.iter().all(|(b, _)| b < blocks), "crc beyond EOF");
        assert_eq!(self.crcs.iter().count() as u64, self.crcs.n, "entry count");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_match_a_bitmap() {
        let mut seed = 0x5eed_u64;
        for _ in 0..200 {
            let mut r = Ranges::default();
            let mut model = [false; 96];
            for _ in 0..40 {
                let a = rng(&mut seed) % 96;
                let b = (a + rng(&mut seed) % 24).min(96);
                let insert = rng(&mut seed) % 2 == 0;
                if insert {
                    r.insert(a, b);
                } else {
                    r.remove(a, b);
                }
                model[a as usize..b as usize].fill(insert);
                let mut prev_end = None;
                for (&s, &e) in &r.0 {
                    assert!(s < e);
                    // Disjoint and never touching: inserts merge neighbours,
                    // removals only shrink.
                    assert!(prev_end.is_none_or(|p| p < s));
                    prev_end = Some(e);
                }
                let want: Vec<bool> = (0..96).map(|b| r.0.range(..=b).next_back().is_some_and(|(_, &e)| e > b)).collect();
                assert_eq!(&want[..], &model[..]);
                assert_eq!(r.total(), model.iter().filter(|&&x| x).count() as u64);
            }
        }
    }

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// Random writes, truncates and zero ranges against a Vec<u8> model.
    #[test]
    fn model_check() {
        for seed0 in 1..40u64 {
            let mut seed = seed0.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut m = MemFile::new().unwrap();
            let mut model: Vec<u8> = Vec::new();
            for _ in 0..200 {
                match rng(&mut seed) % 4 {
                    0 | 1 => {
                        let off = rng(&mut seed) % 40000;
                        let len = (rng(&mut seed) % 9000) as usize;
                        let byte = (rng(&mut seed) % 3) as u8; // zeros too
                        let data = vec![byte; len];
                        m.write(off, &data).unwrap();
                        let end = off as usize + len;
                        if model.len() < end {
                            model.resize(end, 0);
                        }
                        model[off as usize..end].copy_from_slice(&data);
                    }
                    2 => {
                        let size = rng(&mut seed) % 45000;
                        m.truncate(size).unwrap();
                        model.resize(size as usize, 0);
                    }
                    _ => {
                        let off = rng(&mut seed) % 45000;
                        let len = rng(&mut seed) % 20000;
                        m.zero_range(off, len).unwrap();
                        let s = (off as usize).min(model.len());
                        let e = ((off + len) as usize).min(model.len());
                        model[s..e].fill(0);
                    }
                }
                m.check_invariants();
                assert_eq!(m.size(), model.len() as u64);
                let mut out = Vec::new();
                m.read(0, model.len() as u32 + 100, &mut out).unwrap();
                assert_eq!(out, model);
            }
        }
    }

    #[test]
    fn detects_bit_flip() {
        let mut m = MemFile::new().unwrap();
        m.write(0, &[7u8; 10000]).unwrap();
        m.flip_bit(5000, 3).unwrap();
        let mut out = Vec::new();
        assert!(matches!(m.read(4096, 10, &mut out), Err(Error::Corrupt(Corrupt { block: 1 }))));
        // Merging into the corrupt block is refused too.
        assert!(matches!(m.write(4100, b"x"), Err(Error::Corrupt(_))));
        assert_eq!(m.scrub().unwrap(), vec![Corrupt { block: 1 }]);
        // Other blocks still read.
        out.clear();
        m.read(0, 4096, &mut out).unwrap();
        assert_eq!(out, vec![7u8; 4096]);
    }

    #[test]
    fn same_as_and_write_to() {
        let mut m = MemFile::new().unwrap();
        m.write(5000, &[3u8; 9000]).unwrap();
        m.truncate(20000).unwrap();
        let dst = sys::ram_file().unwrap();
        m.write_to(dst.as_fd()).unwrap();
        assert!(m.same_as(dst.as_fd(), 20000).unwrap());
        assert!(!m.same_as(dst.as_fd(), 20001).unwrap(), "size differs");
        // A hole that is not zeros there, and a changed data byte.
        sys::pwrite_all(dst.as_fd(), b"x", 100).unwrap();
        assert!(!m.same_as(dst.as_fd(), 20000).unwrap());
        sys::pwrite_all(dst.as_fd(), b"\0", 100).unwrap();
        sys::pwrite_all(dst.as_fd(), b"x", 6000).unwrap();
        assert!(!m.same_as(dst.as_fd(), 20000).unwrap());
        // Short source.
        sys::ftruncate(dst.as_fd(), 10000).unwrap();
        assert!(!m.same_as(dst.as_fd(), 20000).unwrap());
    }

    #[test]
    fn rescan_follows_writes_behind_its_back() {
        let mut m = MemFile::new().unwrap();
        m.write(0, &[1u8; 3 * 4096]).unwrap();
        m.preallocate(5 * 4096, 4 * 4096);
        let fd = m.backing_fd().unwrap().try_clone_to_owned().unwrap();
        let mut model = vec![1u8; 3 * 4096];
        // Zeros over data, data in a hole and in preallocation, a longer file.
        sys::pwrite_all(fd.as_fd(), &[0u8; 4096], 4096).unwrap();
        model[4096..8192].fill(0);
        sys::pwrite_all(fd.as_fd(), b"tail", 6 * 4096 + 10).unwrap();
        model.resize(6 * 4096 + 14, 0);
        model[6 * 4096 + 10..].copy_from_slice(b"tail");
        assert!(m.rescan().unwrap(), "changed");
        assert!(!m.rescan().unwrap(), "unchanged since");
        m.check_invariants();
        assert_eq!(m.size(), model.len() as u64);
        let mut out = Vec::new();
        m.read(0, model.len() as u32, &mut out).unwrap();
        assert_eq!(out, model);
        assert_eq!(m.block_crc(1), None, "the zeroed block is a hole again");
        assert_eq!(m.resident(), 3 * 4096);
        // Shorter, behind its back too.
        sys::ftruncate(fd.as_fd(), 100).unwrap();
        m.rescan().unwrap();
        m.check_invariants();
        assert_eq!(m.size(), 100);
        assert_eq!(m.allocated(), 4096);
        // A file with no memfd yet has nothing to rescan.
        let mut e = MemFile::new().unwrap();
        e.rescan().unwrap();
        assert_eq!(e.size(), 0);
    }

    #[test]
    fn raw_mode_works_on_the_memfd_until_rescanned() {
        let mut m = MemFile::new().unwrap();
        m.write(0, &[1u8; 2 * 4096]).unwrap();
        m.set_raw().unwrap();
        let fd = m.fd().unwrap().try_clone_to_owned().unwrap();
        let mut model = vec![1u8; 2 * 4096];
        // The kernel writes, and so do we, with no CRCs in the way.
        sys::pwrite_all(fd.as_fd(), b"kernel", 100).unwrap();
        model[100..106].copy_from_slice(b"kernel");
        assert_eq!(m.size(), model.len() as u64);
        m.write(4000, b"pavod").unwrap();
        model[4000..4005].copy_from_slice(b"pavod");
        sys::pwrite_all(fd.as_fd(), b"far", 40000).unwrap();
        model.resize(40003, 0);
        model[40000..].copy_from_slice(b"far");
        assert_eq!(m.size(), 40003);
        assert_eq!(m.seek(9000, true), Some(36864), "data at the block of 40000");
        m.zero_range(50, 4096).unwrap();
        model[50..4146].fill(0);
        let mut out = Vec::new();
        m.read(0, 50000, &mut out).unwrap();
        assert_eq!(out, model);
        m.truncate(30000).unwrap();
        model.truncate(30000);
        m.rescan().unwrap();
        assert!(!m.is_raw());
        m.check_invariants();
        out.clear();
        m.read(0, 50000, &mut out).unwrap();
        assert_eq!(out, model);
    }

    #[test]
    fn sums_check_what_is_read_back() {
        let mut m = MemFile::new().unwrap();
        m.write(5000, &[3u8; 9000]).unwrap();
        let dst = sys::ram_file().unwrap();
        m.write_to(dst.as_fd()).unwrap();
        let sums = m.into_sums();
        assert_eq!(sums.size(), 14000);
        assert_eq!(sums.verify(dst.as_fd(), 14000).unwrap(), Ok(()));
        assert!(sums.verify(dst.as_fd(), 14001).unwrap().is_err());
        let back = MemFile::copy_checked(dst.as_fd(), 14000, Some(&sums)).unwrap();
        back.check_invariants();
        let mut out = Vec::new();
        back.read(0, 14000, &mut out).unwrap();
        assert_eq!(&out[5000..], &[3u8; 9000][..]);
        // A flipped byte in the copy, in a data block and in a hole.
        for at in [6000u64, 10] {
            let mut b = [0u8; 1];
            sys::pread(dst.as_fd(), &mut b, at).unwrap();
            sys::pwrite_all(dst.as_fd(), &[b[0] ^ 4], at).unwrap();
            let r = MemFile::copy_checked(dst.as_fd(), 14000, Some(&sums));
            assert!(matches!(r, Err(Error::Corrupt(Corrupt { block })) if block == at / BLOCK));
            sys::pwrite_all(dst.as_fd(), &b, at).unwrap();
        }
    }

    #[test]
    fn sparse_huge_offset() {
        let mut m = MemFile::new().unwrap();
        let off = 1u64 << 40;
        m.write(off, b"hello").unwrap();
        assert_eq!(m.size(), off + 5);
        assert_eq!(m.seek(0, true), Some(off & !(BLOCK - 1)));
        assert_eq!(m.seek(0, false), Some(0));
        let mut out = Vec::new();
        m.read(off - 2, 10, &mut out).unwrap();
        assert_eq!(out, b"\0\0hello");
        assert!(m.allocated() <= 2 * BLOCK);
    }
}
