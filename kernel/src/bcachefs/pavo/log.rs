// SPDX-License-Identifier: GPL-2.0

//! The log (../../../LOG.md): a file below that's as long as it will ever be, all of
//! it written once. Two superblocks, and then records, around and around: a
//! record is at its LSN, modulo the capacity.
//!
//! The writer is in shim.c. Here is what's in what it writes.

use core::ffi::c_void;
use core::ptr::NonNull;

use crate::c;
use crate::locking::{Locked, Mutex};
use crate::new_lock;
use crate::util::alloc::{kbox_pin_init, KBox};
use crate::util::errno::{errptr_to_result, ret_to_result_void, Errno};

use pin_init::{pin_data, pin_init};

use super::record::{self, Record, Superblock, BLOCK, CONTINUES};

type Block = [u8; BLOCK as usize];

/// shim.c's, and the file it writes to, held.
struct Writer {
    raw:  NonNull<c::pavo_log>,
    file: NonNull<c::file>,
}

// SAFETY: it locks for itself
unsafe impl Send for Writer {}
unsafe impl Sync for Writer {}

impl Drop for Writer {
    /// All that's appended is written first.
    fn drop(&mut self) {
        unsafe {
            c::rust_pavo_log_stop(self.raw.as_ptr());
            c::fput(self.file.as_ptr())
        }
    }
}

#[pin_data]
pub(super) struct Log {
    writer: Writer,
    stamp:  u64,
    #[pin]
    sb:     Locked<Mutex, Superblock>,
}

fn crc(b: &[u8]) -> u32 {
    unsafe { c::rust_crc32c(b.as_ptr().cast(), b.len()) }
}

unsafe extern "C" fn pad(buf: *mut c_void, len: u32, lsn: u64, stamp: u64) {
    // SAFETY: the writer's buffer, with room for it, zeros
    let buf = unsafe { core::slice::from_raw_parts_mut(buf.cast::<u8>(), len as usize) };
    Record::Pad { len }.encode(buf, stamp, 0);
    record::place(buf, lsn, crc);
}

/// A block for one read or write: vmalloc()'s, as the writer's are.
struct Page(NonNull<Block>);

impl Page {
    fn new() -> Result<Self, Errno> {
        Ok(Page(NonNull::new(unsafe { c::rust_vzalloc(BLOCK as _) }.cast()).ok_or(Errno::ENOMEM)?))
    }

    fn bytes(&mut self) -> &mut Block {
        unsafe { self.0.as_mut() }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        unsafe { c::vfree(self.0.as_ptr().cast()) }
    }
}

/// @sb in its place, and on disk.
fn write(file: NonNull<c::file>, sb: &Superblock) -> Result<(), Errno> {
    let mut page = Page::new()?;
    sb.encode(page.bytes(), crc);
    ret_to_result_void(unsafe { c::rust_pavo_log_block(file.as_ptr(), sb.slot() * BLOCK, page.0.as_ptr().cast(), true) })
}

impl Log {
    /// The log in @file, which recovery is done with: records go on from its
    /// checkpoint.
    ///
    /// # Safety
    /// @file is an open file, live.
    pub(super) unsafe fn start(file: NonNull<c::file>) -> Result<core::pin::Pin<KBox<Log>>, Errno> {
        let mut page = Page::new()?;
        let mut newest: Option<Superblock> = None;
        for slot in 0..2 {
            ret_to_result_void(unsafe { c::rust_pavo_log_block(file.as_ptr(), slot * BLOCK, page.0.as_ptr().cast(), false) })?;
            if let Some(sb) = Superblock::decode(page.bytes(), crc) && newest.is_none_or(|n| sb.seq > n.seq) {
                newest = Some(sb);
            }
        }
        let was = newest.ok_or(Errno::EINVAL)?;
        let size = unsafe { c::i_size_read((*file.as_ptr()).f_inode) } as u64;
        // records of it would be recovery's
        if !was.clean || was.checkpoint % BLOCK != 0 || size < was.capacity + 2 * BLOCK {
            return Err(Errno::EINVAL);
        }
        let sb = Superblock { seq: was.seq + 1, epoch: was.epoch + 1, clean: false, ..was };
        // before any record of this epoch: or none of them would count
        write(file, &sb)?;
        let raw = errptr_to_result(NonNull::new(unsafe {
            c::rust_pavo_log_start(file.as_ptr(), sb.capacity, sb.checkpoint, sb.stamp(), Some(pad))
        }).expect("a log, or an error"))?;
        unsafe { c::rust_get_file(file.as_ptr()) };
        let (writer, stamp) = (Writer { raw, file }, sb.stamp());
        kbox_pin_init(pin_init!(Log { writer, stamp, sb <- new_lock!(sb, "pavofs log") }? Errno))
    }

    /// @records after all there is, of which recovery has all or none: returns
    /// where they end, for wait(). It waits if the log is full.
    pub(super) fn append(&self, records: &[Record<'_>]) -> Result<u64, Errno> {
        let len: usize = records.iter().map(|r| r.len()).sum();
        let mut lsn = 0;
        let buf = unsafe { c::rust_pavo_log_reserve(self.writer.raw.as_ptr(), len as u32, &mut lsn) };
        let buf = errptr_to_result(NonNull::new(buf).expect("room, or an error"))?;
        // SAFETY: it's ours till it's committed
        let mut rest = unsafe { core::slice::from_raw_parts_mut(buf.as_ptr().cast::<u8>(), len) };
        let end = lsn + len as u64;
        for (i, r) in records.iter().enumerate() {
            let (this, after) = rest.split_at_mut(r.len());
            r.encode(this, self.stamp, if i + 1 < records.len() { CONTINUES } else { 0 });
            record::place(this, lsn, crc);
            lsn += this.len() as u64;
            rest = after;
        }
        unsafe { c::rust_pavo_log_commit(self.writer.raw.as_ptr(), len as u32) };
        Ok(end)
    }

    /// All before @lsn is on disk after.
    pub(super) fn wait(&self, lsn: u64) -> Result<(), Errno> {
        ret_to_result_void(unsafe { c::rust_pavo_log_wait(self.writer.raw.as_ptr(), lsn) })
    }

    pub(super) fn durable(&self) -> u64 {
        unsafe { c::rust_pavo_log_durable(self.writer.raw.as_ptr()) }
    }

    /// All before @lsn, where a record begins that's durable or the next, is on the
    /// filesystem below for good: its room is given back. @clean: and nothing is
    /// after it.
    pub(super) fn checkpoint(&self, lsn: u64, clean: bool) -> Result<(), Errno> {
        let mut sb = self.sb.lock();
        if lsn <= sb.checkpoint && clean == sb.clean {
            return Ok(());
        }
        let new = Superblock { seq: sb.seq + 1, checkpoint: lsn, clean, ..*sb };
        write(self.writer.file, &new)?;
        *sb = new;
        drop(sb);
        unsafe { c::rust_pavo_log_tail(self.writer.raw.as_ptr(), lsn) };
        Ok(())
    }
}
