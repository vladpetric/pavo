// SPDX-License-Identifier: GPL-2.0

//! Names: a directory's operations, and its dentries'.

use core::ffi::CStr;
use core::ptr::{null_mut, NonNull};

use cstruct_macros::vtable;

use crate::c;
use crate::os::caller::RawIdmap;
use crate::os::dentry::Dentry;
use crate::os::file::Any;
use crate::os::lower::{self, Creating, LowerRef};
use crate::os::ops::err_ptr_of;
use crate::os::super_block::SuperBlock;
use crate::os::vfs_inode;
use crate::posix::dev::dev_t;
use crate::posix::mode::umode_t;
use crate::types::CStatic;
use crate::util::errno::Errno;

use super::inode::{refresh, PavoInode, StackInodeOps};
use super::{file, fs_of, lower_dentry, PavoFs};

/// @lower put below @dentry, which is about to get its inode.
///
/// # Safety
/// @dentry is one of ours, without an inode yet or a root just made, and no
/// one else's to change.
pub(super) unsafe fn attach(dentry: *mut c::dentry, lower: LowerRef) {
    unsafe {
        debug_assert!((*dentry).d_fsdata.is_null());
        (*dentry).d_fsdata = lower.into_raw().cast();
    }
}

/// What's below @dentry given back.
///
/// # Safety
/// @dentry is one of ours, with no inode, and nobody else using it.
unsafe fn detach(dentry: *mut c::dentry) {
    let lower = unsafe { core::mem::replace(&mut (*dentry).d_fsdata, null_mut()) };
    if let Some(lower) = NonNull::new(lower.cast()) {
        drop(unsafe { LowerRef::adopt(lower) });
    }
}

/// A dentry losing its inode: freed, or its file deleted and nobody else
/// using it, when it stays as the name of nothing.
unsafe extern "C" fn d_iput(dentry: *mut c::dentry, inode: *mut c::inode) {
    unsafe {
        detach(dentry);
        c::iput(inode)
    }
}

pub(super) static DENTRY_OPS: CStatic<c::dentry_operations> = unsafe {
    CStatic::new(c::dentry_operations { d_iput: Some(d_iput), ..::pin_init::zeroed() })
};

fn name_of<'a>(dentry: *mut c::dentry) -> &'a c::qstr {
    // SAFETY: an op's, its directory locked, so its name stays
    unsafe { Dentry::<Any>::borrow_raw(dentry) }.qstr()
}

/// # Safety
/// @inode is one of ours, live.
unsafe fn sb_of<'a>(inode: *mut c::inode) -> &'a SuperBlock<PavoFs> {
    unsafe { SuperBlock::from_raw((*inode).i_sb) }
}

/// @dentry, in @dir, made by @make below: given its inode, over the new one.
///
/// # Safety
/// An op's: both ours, @dir locked, @dentry without an inode.
unsafe fn make(dir: *mut c::inode, dentry: *mut c::dentry,
               make: impl FnOnce(&mut Creating<'_>) -> Result<LowerRef, Errno>) -> Result<(), Errno>
{
    unsafe {
        let mut new = Creating::start(&fs_of(dir).lower, lower_dentry((*dentry).d_parent), name_of(dentry))?;
        let lower = make(&mut new)?;
        // It's there now, whatever happens: the caller is told of an error,
        // and a later lookup finds it
        let inode = PavoInode::get(sb_of(dir), lower.inode())?;
        // a link's inode was ours before, and has one link more
        refresh(vfs_ptr(&inode));
        refresh(dir);
        attach(dentry, lower);
        c::d_instantiate(dentry, vfs_inode::into_raw(inode));
    }
    Ok(())
}

fn vfs_ptr(inode: &PavoInode) -> *mut c::inode {
    core::ptr::from_ref(inode).cast_mut().cast()
}

/// # Safety
/// An op's: both ours, @dir and @dentry's inode locked.
unsafe fn remove(dir: *mut c::inode, dentry: *mut c::dentry, is_dir: bool) -> Result<(), Errno> {
    unsafe {
        let ret = lower::remove(&fs_of(dir).lower, lower_dentry((*dentry).d_parent), lower_dentry(dentry), is_dir);
        // what's below @dentry goes when the VFS takes its inode
        refresh((*dentry).d_inode);
        refresh(dir);
        ret
    }
}

pub(super) struct DirOps;

#[vtable]
impl StackInodeOps for DirOps {
    fn lookup(dir: *mut c::inode, dentry: *mut c::dentry, _flags: u32) -> *mut c::dentry {
        unsafe {
            let lower = match LowerRef::lookup(lower_dentry((*dentry).d_parent), name_of(dentry)) {
                Ok(lower) => lower,
                Err(e)    => return err_ptr_of(e),
            };
            let inode = lower.inode();
            if inode.is_null() {
                return c::d_splice_alias(null_mut(), dentry);
            }
            let inode = match PavoInode::get(sb_of(dir), inode) {
                Ok(inode) => inode,
                Err(e)    => return err_ptr_of(e),
            };
            attach(dentry, lower);
            let alias = c::d_splice_alias(vfs_inode::into_raw(inode), dentry);
            // an error, or a directory that has a dentry already: that one is
            // used, with what's below it, and @dentry never gets the inode
            if !alias.is_null() {
                detach(dentry);
            }
            alias
        }
    }

    fn create(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t) -> Result<(), Errno> {
        unsafe { make(dir, dentry, |new| new.create(mode)) }
    }

    fn mkdir(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t) -> Result<(), Errno> {
        unsafe { make(dir, dentry, |new| new.mkdir(mode)) }
    }

    fn mknod(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t, dev: dev_t)
        -> Result<(), Errno>
    {
        unsafe { make(dir, dentry, |new| new.mknod(mode, crate::os::kernel::dev_to_kernel(dev))) }
    }

    fn symlink(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, target: &CStr) -> Result<(), Errno> {
        unsafe { make(dir, dentry, |new| new.symlink(target)) }
    }

    fn link(old: *mut c::dentry, dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe { make(dir, dentry, |new| new.link(lower_dentry(old))) }
    }

    fn unlink(dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe { remove(dir, dentry, false) }
    }

    fn rmdir(dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe { remove(dir, dentry, true) }
    }

    /// The VFS moves our dentries after, and what's below each with it, as
    /// the VFS below has moved its own.
    fn rename(_idmap: RawIdmap, old_dir: *mut c::inode, old: *mut c::dentry, new_dir: *mut c::inode,
              new: *mut c::dentry, flags: u32) -> Result<(), Errno>
    {
        unsafe {
            let ret = lower::rename(&fs_of(old_dir).lower,
                                    lower_dentry((*old).d_parent), lower_dentry(old),
                                    lower_dentry((*new).d_parent), name_of(new), flags);
            refresh(old_dir);
            refresh(new_dir);
            refresh((*old).d_inode);
            if !(*new).d_inode.is_null() {
                refresh((*new).d_inode);
            }
            ret
        }
    }

    fn tmpfile(_idmap: RawIdmap, dir: *mut c::inode, file: *mut c::file, mode: umode_t) -> Result<(), Errno> {
        unsafe {
            let fs = fs_of(dir);
            let _write = fs.lower.want_write()?;
            let dentry = crate::os::file::File::from_raw(file).dentry();
            let real = file::open_tmpfile(fs, file, lower_dentry((*dentry).d_parent), mode)?;

            let lower = LowerRef::get(real.dentry());
            let inode = PavoInode::get(sb_of(dir), lower.inode())?;
            c::d_mark_tmpfile(file, vfs_ptr(&inode));
            attach(dentry, lower);
            c::d_instantiate(dentry, vfs_inode::into_raw(inode));
            file::finish_tmpfile(file, dentry, real)
        }
    }
}
