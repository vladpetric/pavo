// SPDX-License-Identifier: GPL-2.0

//! Files below with the same contents, given the same blocks, where the
//! filesystem below can: two work trees' tracked files are mostly the same.
//!
//! It's share.rs's worker that does it, to files that have been written or read,
//! after a while. It names what's in one, and looks for another with that name,
//! which is remembered by its file handle: so it can be renamed, changed or
//! deleted, by anybody, and nothing here need know. What's found is only a hint,
//! then. To act on it is safe because the filesystem compares the two, both
//! locked, before it shares blocks (XFS, btrfs: a dedupe); or, where it can't
//! (ZFS), because what's found is cloned to a file that nobody else has, and that
//! one has the right contents, by its name, or isn't used. Neither changes what
//! is in a file, so a crash at any point does no harm.

use core::sync::atomic::{fence, AtomicU8, Ordering::*};

use crate::c;
use crate::os::lower::{self, Handle, LowerFile, LowerMnt};
use crate::util::errno::{loff_to_result, ret_to_result_void, Errno};

use super::fs_of;
use super::inode::{lower_inode, share_of};
use super::share::{self, Id};

/// How the filesystem below shares blocks, as it's found to.
pub(super) struct How(AtomicU8);

const NOT:    u8 = 0;
const DEDUPE: u8 = 1;
const CLONE:  u8 = 2;

/// One that's only been read isn't looked at if it's larger: all of it is read
/// for that.
const READ_MAX: i64 = 16 << 20;

impl How {
    /// @mnt's, by its root: the most that it could do.
    pub(super) fn new(mnt: &LowerMnt, wanted: bool) -> Self {
        How(AtomicU8::new(if wanted && mnt.has_handles() { DEDUPE } else { NOT }))
    }

    pub(super) fn can(&self) -> bool {
        self.0.load(Relaxed) != NOT
    }
}

/// Whether @inode, whose last user but the caller may be gone, is worth a look:
/// @written to, or read.
///
/// # Safety
/// @inode is ours, a regular file whose name is below.
pub(super) unsafe fn worth(inode: *mut c::inode, written: bool) -> bool {
    unsafe {
        let size = c::i_size_read(lower_inode(inode));
        fs_of(inode).reflinks.can() && size > 0 && (written || size <= READ_MAX)
    }
}

/// # Safety
/// The worker's lock is held, and @inode, a regular file of ours whose name is
/// below. It was at @changes before the caller looked at it first.
pub(super) unsafe fn look(inode: *mut c::inode, changes: u32) -> Result<(), Errno> {
    unsafe {
        let fs = fs_of(inode);
        let (mnt, below) = (&fs.lower, lower_inode(inode));
        let unchanged = || {
            share_of(inode).changes() == changes && !c::rust_open_for_write(inode) && (*inode).__bindgen_anon_1.i_nlink != 0
        };
        if !unchanged() || !fs.reflinks.can() {
            return Ok(());
        }
        let _mounter = mnt.as_mounter();
        let file = lower::open_inode(mnt, below, c::O_RDWR | c::O_LARGEFILE | c::O_NOATIME)?;
        if !lower::can_remap(&file) {
            fs.reflinks.0.store(NOT, Relaxed);
            return Ok(());
        }
        let mut id: Id = [0; 32];
        ret_to_result_void(c::rust_pavo_blob_id(file.as_ptr(), id.as_mut_ptr()))?;
        if !unchanged() {
            return Ok(());
        }

        let me = Handle::of(below)?;
        let Some(other) = share::known_below(&id, mnt.sb(), me)? else { return Ok(()) };
        let r = lower::open_handle(mnt, &other, c::O_RDONLY | c::O_LARGEFILE | c::O_NOATIME).and_then(|from| {
            c::inode_lock(inode);
            fence(SeqCst);
            let r = if unchanged() { same_blocks(fs, inode, &from, &file, &id) } else { Ok(()) };
            c::inode_unlock(inode);
            r
        });
        if r.is_err() {
            // it isn't what it was, or isn't there: this one is
            share::now_below(&id, mnt.sb(), me);
        }
        r
    }
}

/// @file, which is open on what's below @inode, given the blocks of @from.
///
/// # Safety
/// @inode is ours, locked, and nobody has it open for writing.
unsafe fn same_blocks(fs: &super::PavoFs, inode: *mut c::inode, from: &LowerFile, file: &LowerFile, id: &Id)
    -> Result<(), Errno>
{
    unsafe {
        let size = c::i_size_read(lower_inode(inode));
        if c::i_size_read(from.inode()) != size {
            return Err(Errno::ESTALE);
        }
        if fs.reflinks.0.load(Relaxed) == DEDUPE {
            let mut at = 0;
            while at < size {
                match loff_to_result(c::vfs_dedupe_file_range_one(from.as_ptr(), at, file.as_ptr(), at, size - at, 0)) {
                    Ok(0) => return Err(Errno::EIO),
                    Ok(n) => at += n as i64,
                    Err(Errno::EOPNOTSUPP) if at == 0 => {
                        fs.reflinks.0.store(CLONE, Relaxed);
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
            if at > 0 {
                return Ok(());
            }
        }

        let clone = |from: &LowerFile, to: &LowerFile| {
            loff_to_result(c::vfs_clone_file_range(from.as_ptr(), 0, to.as_ptr(), 0, size, 0)).and_then(|n| {
                if n as i64 == size { Ok(()) } else { Err(Errno::EIO) }
            })
        };
        // others may write to what's found, at any time: but not to this
        let ours = lower::tmpfile(&fs.lower)?;
        if let Err(e) = clone(from, &ours) {
            if e == Errno::EOPNOTSUPP || e == Errno::EINVAL {
                fs.reflinks.0.store(NOT, Relaxed);
            }
            return Err(e);
        }
        let mut is: Id = [0; 32];
        ret_to_result_void(c::rust_pavo_blob_id(ours.as_ptr(), is.as_mut_ptr()))?;
        if is != *id {
            return Err(Errno::ESTALE);
        }
        // nor may anybody write by a mapping
        let mapping = (*lower_inode(inode)).i_mapping;
        let Some(_held) = super::content::deny_writers(inode, mapping) else { return Ok(()) };
        let r = share::in_place(fs, inode, |to| {
            loff_to_result(c::vfs_clone_file_range(ours.as_ptr(), 0, to, 0, size, 0)).map(|_| ())
        });
        c::rust_mapping_allow_writable(mapping);
        r
    }
}

