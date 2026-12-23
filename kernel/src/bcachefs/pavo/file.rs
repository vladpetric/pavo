// SPDX-License-Identifier: GPL-2.0

//! Open files. Each has one opened below, its private_data, for its whole
//! life; data goes through that one, by the kernel's helpers for a file with
//! a backing file (fs/backing-file.c), as overlayfs's does.
//!
//! A write holds our inode's lock around the one below's: it may have to drop
//! our setuid bits first. Our attributes are copied after it, under i_lock
//! (lower::copy_attrs()), so a reader's copy can't put back an older size.
//!
//! The position is ours, but for a directory's, whose positions only the
//! filesystem below understands: its file's is set from ours each time.

use core::mem::MaybeUninit;
use core::ptr::NonNull;

use cstruct_macros::vtable;

use crate::c;
use crate::os::lower::AsMounter;
use crate::posix::mode::umode_t;
use crate::types::CStatic;
use crate::util::errno::{Errno, errptr_to_result, loff_to_result, ret_to_result_void};
use crate::util::ffi::{c_long, c_void};

use super::inode::{refresh};
use super::{fs_of, lower_dentry, PavoFs};

/// A file opened below: closed when it drops.
pub(super) struct Real(NonNull<c::file>);

impl Real {
    /// The dentry below that it's open on.
    pub(super) fn dentry(&self) -> *mut c::dentry {
        unsafe { crate::os::file::File::from_raw(self.0.as_ptr()) }.dentry()
    }
}

impl Drop for Real {
    fn drop(&mut self) {
        unsafe { c::fput(self.0.as_ptr()) }
    }
}

fn opened(real: *mut c::file) -> Result<Real, Errno> {
    errptr_to_result(NonNull::new(real).expect("a file, or an error")).map(Real)
}

/// @file, being opened, has @real below it from here.
///
/// # Safety
/// @file is one of ours, being opened.
unsafe fn give(file: *mut c::file, real: Real) {
    unsafe {
        // O_DIRECT is for the one below to allow: its page cache is the only
        // one
        (*file).f_mode |= (*real.0.as_ptr()).f_mode & c::FMODE_CAN_ODIRECT;
        (*file).private_data = core::mem::ManuallyDrop::new(real).0.as_ptr().cast();
    }
}

/// The atime is ours to decide on, by our mount's flags: accessed().
fn flags_below(file: *mut c::file) -> i32 {
    unsafe { ((*file).f_flags | c::O_NOATIME) as i32 }
}

/// A file with no name, in the directory below @dir: for @file, being opened.
///
/// # Safety
/// @file is ours, being opened; @dir a dentry below, held.
pub(super) unsafe fn open_tmpfile(fs: &PavoFs, file: *mut c::file, dir: *mut c::dentry, mode: umode_t)
    -> Result<Real, Errno>
{
    let path = fs.lower.path(dir);
    // its owner is the caller
    unsafe { opened(c::backing_tmpfile_open(file, flags_below(file), &path, mode.0, c::rust_current_cred())) }
}

/// @file open, on @dentry, which has its inode, with @real below it.
///
/// # Safety
/// ->tmpfile()'s: @file is ours, being opened.
pub(super) unsafe fn finish_tmpfile(file: *mut c::file, dentry: *mut c::dentry, real: Real) -> Result<(), Errno> {
    /// In place of open(): it's opened already.
    unsafe extern "C" fn is_open(_: *mut c::inode, _: *mut c::file) -> i32 {
        0
    }

    unsafe {
        give(file, real);
        let ret = ret_to_result_void(c::finish_open(file, dentry, Some(is_open)));
        // release() is only for one that was opened
        if (*file).f_mode & c::FMODE_OPENED == 0 {
            drop(Real(NonNull::new((*file).private_data.cast()).expect("give()'s")));
            (*file).private_data = core::ptr::null_mut();
        }
        ret
    }
}

/// The file below @file, which has any flags fcntl(2) has changed in @file
/// since.
///
/// # Safety
/// @file is an open file of ours.
unsafe fn real(file: *mut c::file) -> Result<*mut c::file, Errno> {
    unsafe {
        let real: *mut c::file = (*file).private_data.cast();
        if ((*file).f_flags ^ (*real).f_flags) & !c::O_NOATIME != 0 {
            ret_to_result_void(c::rust_backing_file_setfl(real, (*file).f_flags))?;
        }
        Ok(real)
    }
}

unsafe fn as_mounter<'a>(file: *mut c::file) -> AsMounter<'a> {
    unsafe { fs_of((*file).f_inode) }.lower.as_mounter()
}

unsafe extern "C" fn accessed(file: *mut c::file) {
    unsafe {
        if (*file).f_flags & c::O_NOATIME == 0 {
            // whose relatime goes by our mtime and ctime, copied when a write
            // ends
            c::touch_atime(c::rust_file_path(file));
        }
    }
}

unsafe extern "C" fn end_write(iocb: *mut c::kiocb, _ret: isize) {
    unsafe { refresh((*(*iocb).ki_filp).f_inode) }
}

unsafe fn ctx(file: *mut c::file) -> c::backing_file_ctx {
    c::backing_file_ctx {
        cred:      unsafe { fs_of((*file).f_inode) }.lower.cred(),
        accessed:  Some(accessed),
        end_write: Some(end_write),
    }
}

/// An inode of ours, locked for a write to it: inode_lock().
struct Writing(*mut c::inode);

impl Writing {
    unsafe fn lock(file: *mut c::file) -> Self {
        unsafe {
            let inode = (*file).f_inode;
            c::inode_lock(inode);
            Writing(inode)
        }
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        unsafe { c::inode_unlock(self.0) }
    }
}

/// A synchronous kiocb of @file at @pos: splice's.
unsafe fn sync_kiocb(file: *mut c::file, pos: i64) -> c::kiocb {
    let mut k = MaybeUninit::uninit();
    unsafe {
        c::init_sync_kiocb(k.as_mut_ptr(), file);
        let mut k = k.assume_init();
        k.ki_pos = pos;
        k
    }
}

/// A Result, as a call that returns a length does.
fn ret_len(r: Result<isize, Errno>) -> isize {
    r.unwrap_or_else(|e| e.to_errno() as isize)
}

crate::vfs_ops! {
    /// file_operations for a file with one open below. The bodies here are
    /// for every kind.
    pub(super) trait StackFileOps for c::file_operations, StackFileVTable<T: StackFileOps> = T, |ops| {
        ops.setlease = Some(c::rust_generic_setlease);
        if T::DIR {
            ops.read = Some(c::generic_read_dir);
        }
    };
    const DIR: bool = false;

    fn open(inode: *mut c::inode, file: *mut c::file) -> Result<(), Errno>
    {
        unsafe {
            // done with: the VFS has created and truncated
            (*file).f_flags &= !(c::O_CREAT | c::O_EXCL | c::O_NOCTTY | c::O_TRUNC);
            let fs = fs_of(inode);
            let path = fs.lower.path(lower_dentry(crate::os::file::File::from_raw(file).dentry()));
            let real = opened(c::backing_file_open(file, flags_below(file), &path, fs.lower.cred()))?;
            give(file, real);
        }
        Ok(())
    };
    fn release(_inode: *mut c::inode, file: *mut c::file) -> Result<(), Errno>
    {
        drop(Real(NonNull::new(unsafe { (*file).private_data }.cast()).expect("an open file's")));
        Ok(())
    };
    fn fsync(file: *mut c::file, start: i64, end: i64, datasync: i32) -> Result<(), Errno>
    {
        unsafe {
            let real = real(file)?;
            let _mounter = as_mounter(file);
            ret_to_result_void(c::vfs_fsync_range(real, start, end, datasync))
        }
    };
    fn llseek(file: *mut c::file, offset: i64, whence: i32) -> Result<u64, Errno>;

    fn iterate_shared(file: *mut c::file, ctx: *mut c::dir_context) -> Result<(), Errno>;

    fn read_iter(iocb: *mut c::kiocb, iter: *mut c::iov_iter) -> isize;
    fn write_iter(iocb: *mut c::kiocb, iter: *mut c::iov_iter) -> isize;
    fn splice_read(file: *mut c::file, pos: *mut i64, pipe: *mut c::pipe_inode_info, len: usize, flags: u32)
        -> isize;
    fn splice_write(pipe: *mut c::pipe_inode_info, file: *mut c::file, pos: *mut i64, len: usize, flags: u32)
        -> isize;
    fn mmap(file: *mut c::file, vma: *mut c::vm_area_struct) -> Result<(), Errno>;
    fn flush(file: *mut c::file, id: *mut c_void) -> Result<(), Errno>;
    fn fallocate(file: *mut c::file, mode: i32, offset: i64, len: i64) -> Result<(), Errno>
        => extern (file: *mut c::file, mode: i32, offset: i64, len: i64) -> c_long
    {
        crate::os::ops::IntoRaw::into_raw(T::fallocate(file, mode, offset, len))
    };
    fn fadvise(file: *mut c::file, offset: i64, len: i64, advice: i32) -> Result<(), Errno>;
    fn copy_file_range(file_in: *mut c::file, pos_in: i64, file_out: *mut c::file, pos_out: i64, len: usize,
                       flags: u32) -> isize;
    fn remap_file_range(file_in: *mut c::file, pos_in: i64, file_out: *mut c::file, pos_out: i64, len: i64,
                        flags: u32) -> Result<u64, Errno>;
}

pub(super) struct DirFile;
pub(super) struct DataFile;

#[vtable]
impl StackFileOps for DirFile {
    const DIR: bool = true;

    fn llseek(file: *mut c::file, offset: i64, whence: i32) -> Result<u64, Errno> {
        // the VFS holds our position, and nothing else moves the one below
        unsafe {
            let real = real(file)?;
            (*real).f_pos = (*file).f_pos;
            let pos = loff_to_result(c::vfs_llseek(real, offset, whence))?;
            (*file).f_pos = (*real).f_pos;
            Ok(pos)
        }
    }

    fn iterate_shared(file: *mut c::file, ctx: *mut c::dir_context) -> Result<(), Errno> {
        unsafe {
            let real = real(file)?;
            // iterate_dir() starts from its file's position, and leaves
            // where it got to in both
            (*real).f_pos = (*ctx).pos;
            let _mounter = as_mounter(file);
            ret_to_result_void(c::iterate_dir(real, ctx))
        }
    }
}

#[vtable]
impl StackFileOps for DataFile {
    fn llseek(file: *mut c::file, offset: i64, whence: i32) -> Result<u64, Errno> {
        unsafe {
            // these need nothing the filesystem below knows better
            if whence != c::SEEK_DATA as i32 && whence != c::SEEK_HOLE as i32 {
                return loff_to_result(c::generic_file_llseek(file, offset, whence));
            }
            // where the one below is doesn't matter, but as what this moves
            let real = real(file)?;
            let _writing = Writing::lock(file);
            let _mounter = as_mounter(file);
            let pos = loff_to_result(c::vfs_llseek(real, offset, whence))?;
            loff_to_result(c::vfs_setpos(file, pos as i64, (*(*(*file).f_inode).i_sb).s_maxbytes))
        }
    }

    fn read_iter(iocb: *mut c::kiocb, iter: *mut c::iov_iter) -> isize {
        unsafe {
            let file = (*iocb).ki_filp;
            ret_len(real(file).map(|real| {
                c::backing_file_read_iter(real, iter, iocb, (*iocb).ki_flags, &mut ctx(file))
            }))
        }
    }

    fn write_iter(iocb: *mut c::kiocb, iter: *mut c::iov_iter) -> isize {
        unsafe {
            let file = (*iocb).ki_filp;
            let _writing = Writing::lock(file);
            ret_len(real(file).map(|real| {
                c::backing_file_write_iter(real, iter, iocb, (*iocb).ki_flags, &mut ctx(file))
            }))
        }
    }

    fn splice_read(file: *mut c::file, pos: *mut i64, pipe: *mut c::pipe_inode_info, len: usize, flags: u32)
        -> isize
    {
        unsafe {
            ret_len(real(file).map(|real| {
                let mut iocb = sync_kiocb(file, *pos);
                let ret = c::backing_file_splice_read(real, &mut iocb, pipe, len, flags, &mut ctx(file));
                *pos = iocb.ki_pos;
                ret
            }))
        }
    }

    /// Not iter_file_splice_write() on our file: it would take the pipe's lock
    /// inside the freeze protection of the filesystem below, which the file
    /// below's own takes outside.
    fn splice_write(pipe: *mut c::pipe_inode_info, file: *mut c::file, pos: *mut i64, len: usize, flags: u32)
        -> isize
    {
        unsafe {
            let _writing = Writing::lock(file);
            ret_len(real(file).map(|real| {
                let mut iocb = sync_kiocb(file, *pos);
                let ret = c::backing_file_splice_write(pipe, real, &mut iocb, len, flags, &mut ctx(file));
                *pos = iocb.ki_pos;
                ret
            }))
        }
    }

    /// The mapping is of the file below, from here on: its page cache, its
    /// faults.
    fn mmap(file: *mut c::file, vma: *mut c::vm_area_struct) -> Result<(), Errno> {
        unsafe {
            let real = real(file)?;
            ret_to_result_void(c::backing_file_mmap(real, vma, &mut ctx(file)))
        }
    }

    fn flush(file: *mut c::file, id: *mut c_void) -> Result<(), Errno> {
        unsafe {
            let real = real(file)?;
            let Some(flush) = (*(*real).f_op).flush else { return Ok(()) };
            let _mounter = as_mounter(file);
            ret_to_result_void(flush(real, id))
        }
    }

    fn fallocate(file: *mut c::file, mode: i32, offset: i64, len: i64) -> Result<(), Errno> {
        unsafe {
            let _writing = Writing::lock(file);
            let real = real(file)?;
            ret_to_result_void(c::file_remove_privs(file))?;
            let ret = {
                let _mounter = as_mounter(file);
                c::vfs_fallocate(real, mode, offset, len)
            };
            refresh((*file).f_inode);
            ret_to_result_void(ret)
        }
    }

    fn fadvise(file: *mut c::file, offset: i64, len: i64, advice: i32) -> Result<(), Errno> {
        unsafe {
            let real = real(file)?;
            let _mounter = as_mounter(file);
            ret_to_result_void(c::vfs_fadvise(real, offset, len, advice))
        }
    }

    fn copy_file_range(file_in: *mut c::file, pos_in: i64, file_out: *mut c::file, pos_out: i64, len: usize,
                       flags: u32) -> isize
    {
        ret_len(unsafe {
            write_range(file_in, file_out, true, |real_in, real_out| {
                let ret = c::vfs_copy_file_range(real_in, pos_in, real_out, pos_out, len, flags);
                Errno::from_ret(ret as i64).map_or(Ok(ret), Err)
            })
        })
    }

    fn remap_file_range(file_in: *mut c::file, pos_in: i64, file_out: *mut c::file, pos_out: i64, len: i64,
                        flags: u32) -> Result<u64, Errno>
    {
        if flags & !(c::REMAP_FILE_DEDUP | c::REMAP_FILE_ADVISORY) != 0 {
            return Err(Errno::EINVAL);
        }
        let dedup = flags & c::REMAP_FILE_DEDUP != 0;
        let remap = if dedup { c::vfs_dedupe_file_range_one } else { c::vfs_clone_file_range };
        // a dedupe changes nothing that's in the file
        unsafe {
            write_range(file_in, file_out, !dedup, |real_in, real_out| {
                loff_to_result(remap(real_in, pos_in, real_out, pos_out, len, flags))
            })
        }
    }
}

/// @f, with the files below @file_in and @file_out, a write to the second -
/// one that @modifies it, if that drops its setuid bits.
///
/// # Safety
/// Both are open files of ours - maybe of two mounts of it, as the VFS asks
/// only that their ops are the same.
unsafe fn write_range<R>(file_in: *mut c::file, file_out: *mut c::file, modifies: bool,
                         f: impl FnOnce(*mut c::file, *mut c::file) -> Result<R, Errno>) -> Result<R, Errno>
{
    unsafe {
        let _writing = Writing::lock(file_out);
        let (real_in, real_out) = (real(file_in)?, real(file_out)?);
        if modifies {
            ret_to_result_void(c::file_remove_privs(file_out))?;
        }
        let ret = {
            let _mounter = as_mounter(file_out);
            f(real_in, real_out)
        };
        refresh((*file_out).f_inode);
        ret
    }
}

pub(super) static DIR_OPS: CStatic<c::file_operations, DirFile> = StackFileVTable::<DirFile>::STATIC;
pub(super) static FILE_OPS: CStatic<c::file_operations, DataFile> = StackFileVTable::<DataFile>::STATIC;
