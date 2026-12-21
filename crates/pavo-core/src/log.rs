//! The log device (DESIGN.md §6).
//!
//! Layout: superblock slot 0 at byte 0, slot 1 at 4096, then a circular data
//! area of `capacity` bytes. LSNs are byte positions in an endless stream;
//! LSN `l` lives at `DATA + l % capacity`.
//!
//! * Group commit: appends go to a memory buffer; one flusher thread writes
//!   whatever has accumulated and fdatasyncs, then wakes waiters.
//! * Every flush is padded to a block boundary with a Pad record, so a
//!   durable block is never rewritten (no torn rewrite of committed records).
//! * Each record carries its LSN and the log's epoch. The epoch is bumped at
//!   every mount, after recovery, so stale records from before cannot match.
//! * Space between the checkpoint (tail) and the head is in use; appends wait
//!   for writeback to checkpoint when the log is full.

use crate::record::{self, HEADER, Record};
use crate::sys;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

pub const SB_SIZE: u64 = 4096;
pub const DATA: u64 = 2 * SB_SIZE;
pub const BLOCK: u64 = 4096;
const SB_MAGIC: &[u8; 8] = b"PAVOLOG1";
const SB_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub uuid: [u8; 16],
    pub capacity: u64,
    pub seq: u64,
    pub epoch: u32,
    pub clean: bool,
    pub checkpoint: u64,
}

impl Superblock {
    /// What every record of the current epoch carries: this format's
    /// instance (from the uuid) and the epoch.
    pub fn stamp(&self) -> u64 {
        ((u32::from_le_bytes(self.uuid[..4].try_into().unwrap()) as u64) << 32) | self.epoch as u64
    }

    fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; SB_SIZE as usize];
        b[0..8].copy_from_slice(SB_MAGIC);
        b[8..12].copy_from_slice(&SB_VERSION.to_le_bytes());
        b[12..16].copy_from_slice(&(BLOCK as u32).to_le_bytes());
        b[16..32].copy_from_slice(&self.uuid);
        b[32..40].copy_from_slice(&self.capacity.to_le_bytes());
        b[40..48].copy_from_slice(&self.seq.to_le_bytes());
        b[48..52].copy_from_slice(&self.epoch.to_le_bytes());
        b[52..56].copy_from_slice(&(self.clean as u32).to_le_bytes());
        b[56..64].copy_from_slice(&self.checkpoint.to_le_bytes());
        let c = crate::memfile::crc(&b[..64]);
        b[64..68].copy_from_slice(&c.to_le_bytes());
        b
    }

    fn decode(b: &[u8]) -> Option<Superblock> {
        if b.len() < 68 || &b[0..8] != SB_MAGIC {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        if crate::memfile::crc(&b[..64]) != u32_at(64) || u32_at(8) != SB_VERSION || u32_at(12) as u64 != BLOCK {
            return None;
        }
        let sb = Superblock {
            uuid: b[16..32].try_into().unwrap(),
            capacity: u64_at(32),
            seq: u64_at(40),
            epoch: u32_at(48),
            clean: u32_at(52) != 0,
            checkpoint: u64_at(56),
        };
        (sb.capacity >= 16 * BLOCK && sb.capacity % BLOCK == 0).then_some(sb)
    }
}

fn open_dev(path: &Path, direct: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    if direct {
        o.custom_flags(libc::O_DIRECT);
    }
    o.open(path)
}

fn dev_size(f: &File) -> io::Result<u64> {
    let st = sys::fstat(f.as_fd())?;
    if st.st_mode & libc::S_IFMT == libc::S_IFBLK {
        let mut size: u64 = 0;
        // BLKGETSIZE64
        sys::cvt(unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(f), 0x8008_1272, &mut size) })?;
        Ok(size)
    } else {
        Ok(st.st_size as u64)
    }
}

/// Writes a fresh log: both superblocks, epoch 1, empty.
pub fn format(path: &Path, capacity: Option<u64>) -> io::Result<Superblock> {
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    let size = dev_size(&f)?;
    let capacity = match capacity {
        Some(c) => {
            let c = c / BLOCK * BLOCK;
            if size < DATA + c {
                if sys::fstat(f.as_fd())?.st_mode & libc::S_IFMT == libc::S_IFBLK {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "device too small for capacity"));
                }
                f.set_len(DATA + c)?;
            }
            c
        }
        None => (size.saturating_sub(DATA)) / BLOCK * BLOCK,
    };
    if capacity < 16 * BLOCK {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "log too small"));
    }
    let mut uuid = [0u8; 16];
    uuid[..8].copy_from_slice(&sys::random_u64().to_le_bytes());
    uuid[8..].copy_from_slice(&sys::random_u64().to_le_bytes());
    let sb = Superblock { uuid, capacity, seq: 1, epoch: 1, clean: true, checkpoint: 0 };
    // Slot 1 gets an older copy so both are valid.
    f.write_all_at(&Superblock { seq: 0, ..sb }.encode(), SB_SIZE)?;
    f.write_all_at(&sb.encode(), 0)?;
    // Wipe the first data blocks so nothing stale looks like epoch 1.
    f.write_all_at(&vec![0u8; (16 * BLOCK) as usize], DATA)?;
    f.sync_all()?;
    Ok(sb)
}

/// Records a checkpoint while no `Log` is running (during recovery).
pub fn write_checkpoint(path: &Path, sb: &Superblock, lsn: u64) -> io::Result<Superblock> {
    let f = open_dev(path, false)?;
    let new = Superblock { seq: sb.seq + 1, checkpoint: lsn, ..*sb };
    f.write_all_at(&new.encode(), (new.seq % 2) * SB_SIZE)?;
    f.sync_data()?;
    Ok(new)
}

/// What `open` found: the superblock and the records after its checkpoint.
pub struct Recovered {
    pub sb: Superblock,
    pub records: Vec<(u64, Record)>,
    /// LSN just past the last valid record.
    pub end: u64,
}

/// Reads the newest valid superblock and every valid record after its
/// checkpoint. Stops at the first record that fails any check.
pub fn recover(path: &Path) -> io::Result<Recovered> {
    let f = open_dev(path, false)?;
    let mut buf = vec![0u8; SB_SIZE as usize];
    let mut best: Option<Superblock> = None;
    for slot in 0..2 {
        f.read_exact_at(&mut buf, slot * SB_SIZE)?;
        if let Some(sb) = Superblock::decode(&buf) {
            if best.is_none_or(|b| sb.seq > b.seq) {
                best = Some(sb);
            }
        }
    }
    let sb = best.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no valid log superblock"))?;
    if dev_size(&f)? < DATA + sb.capacity {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "log device smaller than its superblock says"));
    }
    let mut records = Vec::new();
    // Records of a group whose last record has not been seen yet.
    let mut group: Vec<(u64, Record)> = Vec::new();
    let mut group_start = sb.checkpoint;
    let mut lsn = sb.checkpoint;
    let mut hdr = [0u8; HEADER];
    while lsn - sb.checkpoint + HEADER as u64 <= sb.capacity {
        read_wrapped(&f, sb.capacity, lsn, &mut hdr)?;
        let Ok(len) = Record::peek_len(&hdr, lsn, sb.stamp()) else { break };
        if lsn - sb.checkpoint + len as u64 > sb.capacity {
            break;
        }
        let mut rec = vec![0u8; len];
        read_wrapped(&f, sb.capacity, lsn, &mut rec)?;
        match Record::decode(&rec, lsn, sb.stamp()) {
            Ok(Record::Pad { .. }) if group.is_empty() => {}
            Ok(Record::Pad { .. }) => break,
            Ok(r) => {
                if group.is_empty() {
                    group_start = lsn;
                }
                group.push((lsn, r));
                if Record::flags(&rec) & record::FLAG_CONTINUES == 0 {
                    records.append(&mut group);
                }
            }
            Err(_) => break,
        }
        lsn += len as u64;
    }
    // An incomplete group never happened.
    let end = if group.is_empty() { lsn } else { group_start };
    Ok(Recovered { sb, records, end })
}

/// Every record from LSN `from` on, whatever its epoch, while they chain
/// (each starts where the one before ended): for inspecting a log after the
/// fact (`pavo dump-log`). Each comes with its epoch. Stops at the first
/// position holding no valid record, or after a full capacity.
pub fn scan_all(path: &Path, from: u64) -> io::Result<(Superblock, Vec<(u64, u32, Record)>)> {
    let f = open_dev(path, false)?;
    let mut buf = vec![0u8; SB_SIZE as usize];
    let mut best: Option<Superblock> = None;
    for slot in 0..2 {
        f.read_exact_at(&mut buf, slot * SB_SIZE)?;
        if let Some(sb) = Superblock::decode(&buf) {
            if best.is_none_or(|b| sb.seq > b.seq) {
                best = Some(sb);
            }
        }
    }
    let sb = best.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no valid log superblock"))?;
    let mut out = Vec::new();
    let mut lsn = from;
    let mut hdr = [0u8; HEADER];
    while lsn - from + HEADER as u64 <= sb.capacity {
        read_wrapped(&f, sb.capacity, lsn, &mut hdr)?;
        let epoch = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
        let stamp = (sb.stamp() & !0xffff_ffff) | epoch as u64;
        let Ok(len) = Record::peek_len(&hdr, lsn, stamp) else { break };
        let mut rec = vec![0u8; len];
        read_wrapped(&f, sb.capacity, lsn, &mut rec)?;
        match Record::decode(&rec, lsn, stamp) {
            Ok(r) => out.push((lsn, epoch, r)),
            Err(_) => break,
        }
        lsn += len as u64;
    }
    Ok((sb, out))
}

fn read_wrapped(f: &File, cap: u64, lsn: u64, buf: &mut [u8]) -> io::Result<()> {
    let pos = lsn % cap;
    let first = ((cap - pos) as usize).min(buf.len());
    f.read_exact_at(&mut buf[..first], DATA + pos)?;
    if first < buf.len() {
        f.read_exact_at(&mut buf[first..], DATA)?;
    }
    Ok(())
}

/// A block-aligned heap buffer for O_DIRECT writes.
struct Aligned {
    ptr: *mut u8,
    len: usize,
    layout: std::alloc::Layout,
}

impl Aligned {
    fn copy_of(data: &[u8]) -> Aligned {
        let layout = std::alloc::Layout::from_size_align(data.len().max(1), BLOCK as usize).unwrap();
        // SAFETY: non-zero size layout.
        let ptr = unsafe { std::alloc::alloc(layout) };
        assert!(!ptr.is_null(), "out of memory");
        // SAFETY: ptr has room for data.len() bytes.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len()) };
        Aligned { ptr, len: data.len(), layout }
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr is valid for len initialized bytes.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout.
        unsafe { std::alloc::dealloc(self.ptr, self.layout) };
    }
}

struct State {
    /// Encoded records from `pending_start` up to `next`, not yet written.
    pending: Vec<u8>,
    pending_start: u64,
    next: u64,
    durable: u64,
    tail: u64,
    /// Durable-or-pending records not yet applied by writeback, in order.
    queue: VecDeque<Queued>,
    failed: Option<i32>,
    shutdown: bool,
    /// Sum of `Record::space_cost` over the queue.
    pending_space: u64,
}

#[derive(Clone)]
pub struct Queued {
    pub lsn: u64,
    pub end: u64,
    pub record: Arc<Record>,
}

pub struct Log {
    dev: File,
    capacity: u64,
    stamp: u64,
    sb: Mutex<Superblock>,
    state: Mutex<State>,
    /// Wakes the flusher.
    work: Condvar,
    /// Wakes waiters for durability, space, or queue progress.
    progress: Condvar,
    flusher: Mutex<Option<JoinHandle<()>>>,
}

pub type Lsn = u64;

impl Log {
    /// Opens the log for a new epoch starting at `start` (the recovered end,
    /// rounded up to a block): writes a superblock with checkpoint = start and
    /// epoch + 1, and starts the flusher.
    pub fn start(path: &Path, prev: &Superblock, start: u64) -> io::Result<Arc<Log>> {
        let dev = open_dev(path, true).or_else(|_| open_dev(path, false))?;
        let start = start.next_multiple_of(BLOCK);
        let sb = Superblock { seq: prev.seq + 1, epoch: prev.epoch + 1, clean: false, checkpoint: start, ..*prev };
        let log = Arc::new(Log {
            dev,
            capacity: sb.capacity,
            stamp: sb.stamp(),
            sb: Mutex::new(*prev),
            state: Mutex::new(State {
                pending: Vec::new(),
                pending_start: start,
                next: start,
                durable: start,
                tail: start,
                queue: VecDeque::new(),
                failed: None,
                shutdown: false,
                pending_space: 0,
            }),
            work: Condvar::new(),
            progress: Condvar::new(),
            flusher: Mutex::new(None),
        });
        log.write_sb(sb)?;
        let l2 = log.clone();
        *log.flusher.lock().unwrap() = Some(std::thread::Builder::new().name("log-flush".into()).spawn(move || l2.flush_loop())?);
        Ok(log)
    }

    fn write_sb(&self, sb: Superblock) -> io::Result<()> {
        let mut cur = self.sb.lock().unwrap();
        let slot = sb.seq % 2;
        let buf = Aligned::copy_of(&sb.encode());
        self.dev.write_all_at(buf.as_slice(), slot * SB_SIZE)?;
        sys::fdatasync(self.dev.as_fd())?;
        *cur = sb;
        Ok(())
    }

    pub fn uuid(&self) -> [u8; 16] {
        self.sb.lock().unwrap().uuid
    }

    /// Appends a record; returns its end LSN, to pass to `wait_durable`.
    /// Blocks while the log is full.
    pub fn append(&self, rec: Record) -> io::Result<Lsn> {
        self.append_group(vec![rec])
    }

    /// Appends records that recovery keeps all or none of.
    pub fn append_group(&self, recs: Vec<Record>) -> io::Result<Lsn> {
        // Encode once at a provisional LSN to learn the sizes; the LSN is
        // patched in under the lock.
        let n = recs.len();
        let mut encoded: Vec<Vec<u8>> = recs
            .iter()
            .enumerate()
            .map(|(i, r)| r.encode_with(0, self.stamp, if i + 1 < n { record::FLAG_CONTINUES } else { 0 }))
            .collect();
        let total: u64 = encoded.iter().map(|b| b.len() as u64).sum();
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(e) = st.failed {
                return Err(io::Error::from_raw_os_error(e));
            }
            // Room for the records plus the largest pad a flush can add.
            if st.next + total + 2 * BLOCK <= st.tail + self.capacity {
                for (b, rec) in encoded.iter_mut().zip(recs) {
                    let lsn = st.next;
                    Record::set_lsn(b, lsn);
                    st.pending.extend_from_slice(b);
                    st.next += b.len() as u64;
                    let end = st.next;
                    st.pending_space += rec.space_cost();
                    st.queue.push_back(Queued { lsn, end, record: Arc::new(rec) });
                }
                self.work.notify_one();
                return Ok(st.next);
            }
            if total + 2 * BLOCK > self.capacity {
                return Err(io::Error::from_raw_os_error(libc::EFBIG));
            }
            st = self.progress.wait(st).unwrap();
        }
    }

    /// The LSN after everything appended so far.
    pub fn head(&self) -> Lsn {
        self.state.lock().unwrap().next
    }

    pub fn wait_durable(&self, lsn: Lsn) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        while st.durable < lsn {
            if let Some(e) = st.failed {
                return Err(io::Error::from_raw_os_error(e));
            }
            self.work.notify_one();
            st = self.progress.wait(st).unwrap();
        }
        Ok(())
    }

    fn flush_loop(&self) {
        loop {
            let (buf, start) = {
                let mut st = self.state.lock().unwrap();
                while st.pending.is_empty() && !st.shutdown {
                    st = self.work.wait(st).unwrap();
                }
                if st.pending.is_empty() {
                    return;
                }
                let start = st.pending_start;
                let mut buf = std::mem::take(&mut st.pending);
                let end = start + buf.len() as u64;
                let mut pad = end.next_multiple_of(BLOCK) - end;
                if pad != 0 && pad < HEADER as u64 {
                    pad += BLOCK;
                }
                if pad != 0 {
                    buf.extend_from_slice(&Record::Pad { len: pad as u32 }.encode(end, self.stamp));
                }
                st.next = end + pad;
                st.pending_start = st.next;
                (buf, start)
            };
            let r = self.write_wrapped(start, &buf).and_then(|()| sys::fdatasync(self.dev.as_fd()));
            let mut st = self.state.lock().unwrap();
            match r {
                Ok(()) => st.durable = start + buf.len() as u64,
                Err(e) => {
                    log::error!("log write failed: {e}; the filesystem is now read-only");
                    st.failed = Some(sys::errno(&e));
                }
            }
            self.progress.notify_all();
            if st.failed.is_some() {
                return;
            }
        }
    }

    fn write_wrapped(&self, lsn: u64, data: &[u8]) -> io::Result<()> {
        debug_assert_eq!(lsn % BLOCK, 0);
        debug_assert_eq!(data.len() as u64 % BLOCK, 0);
        let pos = lsn % self.capacity;
        let first = ((self.capacity - pos) as usize).min(data.len());
        let a = Aligned::copy_of(&data[..first]);
        self.dev.write_all_at(a.as_slice(), DATA + pos)?;
        if first < data.len() {
            let b = Aligned::copy_of(&data[first..]);
            self.dev.write_all_at(b.as_slice(), DATA)?;
        }
        Ok(())
    }

    /// Waits until a durable record is queued (or `shutdown`), then returns
    /// up to `max` of the oldest durable queued records without removing them.
    pub fn next_durable(&self, max: usize, timeout: std::time::Duration) -> Vec<Queued> {
        let mut st = self.state.lock().unwrap();
        let ready = |st: &State| st.queue.front().is_some_and(|q| q.end <= st.durable);
        if !ready(&st) && !st.shutdown {
            st = self.progress.wait_timeout_while(st, timeout, |s| !ready(s) && !s.shutdown).unwrap().0;
        }
        st.queue.iter().take_while(|q| q.end <= st.durable).take(max).cloned().collect()
    }

    /// Writeback applied the first `n` queued records.
    pub fn applied(&self, n: usize) {
        let mut st = self.state.lock().unwrap();
        let freed: u64 = st.queue.drain(..n).map(|q| q.record.space_cost()).sum();
        st.pending_space -= freed;
        self.progress.notify_all();
    }

    /// Lower-filesystem space the queued records may still consume.
    pub fn pending_space(&self) -> u64 {
        self.state.lock().unwrap().pending_space
    }

    /// Waits until writeback has applied every record before `lsn`.
    pub fn wait_applied(&self, lsn: Lsn) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(e) = st.failed {
                return Err(io::Error::from_raw_os_error(e));
            }
            let applied = st.queue.front().map(|q| q.lsn).unwrap_or(st.next);
            if applied >= lsn {
                return Ok(());
            }
            self.work.notify_one();
            st = self.progress.wait(st).unwrap();
        }
    }

    /// The LSN up to which writeback has applied everything: the start of the
    /// oldest unapplied record, or the durable end when none is queued.
    pub fn applied_lsn(&self) -> Lsn {
        let st = self.state.lock().unwrap();
        st.queue.front().map(|q| q.lsn).unwrap_or(st.durable.min(st.next))
    }

    pub fn is_drained(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.queue.is_empty() && st.pending.is_empty() && st.durable >= st.next
    }

    /// Records a checkpoint: everything before `lsn` is applied and durable
    /// in the lower filesystem. Frees that log space.
    pub fn checkpoint(&self, lsn: Lsn, clean: bool) -> io::Result<()> {
        let sb = {
            let cur = self.sb.lock().unwrap();
            if lsn == cur.checkpoint && clean == cur.clean {
                return Ok(());
            }
            Superblock { seq: cur.seq + 1, checkpoint: lsn, clean, ..*cur }
        };
        self.write_sb(sb)?;
        let mut st = self.state.lock().unwrap();
        st.tail = lsn;
        self.progress.notify_all();
        Ok(())
    }

    pub fn checkpoint_lsn(&self) -> Lsn {
        self.sb.lock().unwrap().checkpoint
    }

    pub fn failed(&self) -> bool {
        self.state.lock().unwrap().failed.is_some()
    }

    /// Stops the flusher after it has written everything pending.
    pub fn shutdown(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.shutdown = true;
            self.work.notify_all();
            self.progress.notify_all();
        }
        if let Some(h) = self.flusher.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    /// Wakes anything waiting in `next_durable`.
    pub fn kick(&self) {
        self.progress.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Obj, Time};

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("pavo-log-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    fn write_rec(i: u64, n: usize) -> Record {
        Record::Write {
            path: format!("f{i}").into_bytes(),
            obj: Obj { id: i as u128, base: false },
            offset: i,
            mtime: Time::default(),
            data: vec![(i % 251) as u8; n],
            size: Some(i + n as u64),
        }
    }

    #[test]
    fn append_recover_and_wrap() {
        let p = tmp("wrap");
        let sb = format(&p, Some(64 * BLOCK)).unwrap();
        let mut sb = sb;
        let mut start = 0;
        let mut i = 0u64;
        // Several epochs, each appending more than fits, checkpointing as it
        // goes, so the data area wraps many times.
        for _epoch in 0..5 {
            let log = Log::start(&p, &sb, start).unwrap();
            let mut expect = Vec::new();
            for _ in 0..300 {
                let rec = write_rec(i, (i as usize * 37) % 3000);
                let end = log.append(rec.clone()).unwrap();
                expect.push(rec);
                i += 1;
                if i % 3 == 0 {
                    log.wait_durable(end).unwrap();
                }
                // Writeback: apply all but the last 5, checkpoint.
                let q = log.next_durable(usize::MAX, std::time::Duration::ZERO);
                if q.len() > 5 {
                    let n = q.len() - 5;
                    log.applied(n);
                    expect.drain(..n);
                    log.checkpoint(log.applied_lsn(), false).unwrap();
                }
            }
            log.wait_durable(log.head()).unwrap();
            log.shutdown();
            drop(log);
            let r = recover(&p).unwrap();
            let got: Vec<Record> = r.records.into_iter().map(|(_, r)| r).collect();
            assert_eq!(got, expect);
            sb = r.sb;
            start = r.end;
        }
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn torn_tail_stops_recovery() {
        let p = tmp("torn");
        let sb = format(&p, Some(64 * BLOCK)).unwrap();
        let log = Log::start(&p, &sb, 0).unwrap();
        let mut ends = Vec::new();
        for i in 0..20 {
            let end = log.append(write_rec(i, 500)).unwrap();
            log.wait_durable(end).unwrap();
            ends.push(end);
        }
        log.shutdown();
        drop(log);
        // Corrupt a byte inside record 10.
        let f = OpenOptions::new().read(true).write(true).open(&p).unwrap();
        let r = recover(&p).unwrap();
        let (lsn10, _) = r.records[10];
        f.write_all_at(&[0xff], DATA + lsn10 % (64 * BLOCK) + 40).unwrap();
        let r = recover(&p).unwrap();
        assert_eq!(r.records.len(), 10);
        assert_eq!(r.end, lsn10);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn reformat_hides_old_records() {
        let p = tmp("reformat");
        for round in 0..2 {
            let sb = format(&p, Some(64 * BLOCK)).unwrap();
            let log = Log::start(&p, &sb, 0).unwrap();
            // Round 0 writes more than round 1, so round 1's records end
            // where old ones of the same epoch and LSN range continue.
            for i in 0..(if round == 0 { 40 } else { 5 }) {
                let end = log.append(write_rec(i, 3000)).unwrap();
                log.wait_durable(end).unwrap();
            }
            log.shutdown();
        }
        assert_eq!(recover(&p).unwrap().records.len(), 5);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn torn_group_is_dropped_whole() {
        let p = tmp("group");
        let sb = format(&p, Some(64 * BLOCK)).unwrap();
        let log = Log::start(&p, &sb, 0).unwrap();
        log.append(write_rec(0, 100)).unwrap();
        let end = log.append_group(vec![write_rec(1, 100), write_rec(2, 100), write_rec(3, 100)]).unwrap();
        log.wait_durable(end).unwrap();
        log.shutdown();
        drop(log);
        let r = recover(&p).unwrap();
        assert_eq!(r.records.len(), 4);
        // Corrupt the group's last record: the whole group goes.
        let (lsn3, _) = r.records[3];
        let f = OpenOptions::new().read(true).write(true).open(&p).unwrap();
        f.write_all_at(&[0xff], DATA + lsn3 + 40).unwrap();
        let r = recover(&p).unwrap();
        assert_eq!(r.records.len(), 1);
        // The end is past record 0 (and any pad after it) but before the
        // dropped group, whose first record started where record 0's pad ends.
        let rec0_end = r.records[0].0 + write_rec(0, 100).encode(0, 0).len() as u64;
        assert!(r.end >= rec0_end && r.end < lsn3, "end {} rec0_end {rec0_end} lsn3 {lsn3}", r.end);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn full_log_blocks_until_checkpoint() {
        let p = tmp("full");
        let sb = format(&p, Some(16 * BLOCK)).unwrap();
        let log = Log::start(&p, &sb, 0).unwrap();
        let l2 = log.clone();
        let writer = std::thread::spawn(move || {
            for i in 0..100 {
                l2.append(write_rec(i, 3000)).unwrap();
            }
        });
        let mut applied = 0;
        while applied < 100 {
            let q = log.next_durable(usize::MAX, std::time::Duration::from_millis(50));
            if !q.is_empty() {
                applied += q.len();
                log.applied(q.len());
                log.checkpoint(log.applied_lsn(), false).unwrap();
            }
        }
        writer.join().unwrap();
        log.shutdown();
        std::fs::remove_file(&p).unwrap();
    }
}
