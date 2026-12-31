// SPDX-License-Identifier: GPL-2.0

//! What lower.rs calls of the VFS, by the names and with the arguments it has
//! from 7.0, for the kernels before: written for 6.12.

use core::ffi::c_void;
use core::ptr::{null_mut, NonNull};

use crate::c;
use crate::os::caller::RawIdmap;
use crate::os::dentry::qstr_name;
use crate::util::errno::{errptr_to_result, Errno};
use crate::util::ffi::{c_char, c_int};
use crate::util::os_str::OsStrExt;

pub use c::{put_fs_context, vfs_link, vfs_unlink};
#[cfg(not(PAVO_NO_MOUNT_LONGTERM))]
pub use c::fc_mount_longterm;

fn errptr<T>(e: Errno) -> *mut T {
    e.to_errno() as isize as *mut T
}

fn is_err<T>(p: *mut T) -> bool {
    NonNull::new(p).is_some_and(|p| errptr_to_result(p).is_err())
}

/// A looked up last component: its bytes, and their number.
unsafe fn bytes(name: *const c::qstr) -> (*const c_char, c_int) {
    let name = unsafe { qstr_name(&*name) }.as_bytes();
    (name.as_ptr().cast(), name.len() as c_int)
}

pub unsafe fn lookup_one_unlocked(idmap: RawIdmap, name: *mut c::qstr, dir: *mut c::dentry) -> *mut c::dentry {
    unsafe {
        let (name, len) = bytes(name);
        c::lookup_one_unlocked(idmap, name, dir, len)
    }
}

/// Not try_lookup_one_len(), which wants the directory locked.
pub unsafe fn try_lookup_noperm(name: *mut c::qstr, dir: *mut c::dentry) -> *mut c::dentry {
    unsafe { c::d_hash_and_lookup(dir, name) }
}

pub unsafe fn vfs_parse_fs_qstr(fc: *mut c::fs_context, key: *const c_char, value: *const c::qstr) -> c_int {
    unsafe {
        let (value, len) = bytes(value);
        c::vfs_parse_fs_string(fc, key, value, len as usize)
    }
}

// ── Names ────────────────────────────────────────────────────────────────

/// @name in @dir, which this locks, if it can be looked up.
pub unsafe fn start_creating(idmap: RawIdmap, dir: *mut c::dentry, name: *mut c::qstr) -> *mut c::dentry {
    unsafe {
        c::rust_inode_lock_parent((*dir).d_inode);
        let (name, len) = bytes(name);
        let d = c::lookup_one(idmap, name, dir, len);
        if is_err(d) {
            c::inode_unlock((*dir).d_inode);
        }
        d
    }
}

pub unsafe fn end_creating(d: *mut c::dentry) {
    unsafe {
        c::inode_unlock((*(*d).d_parent).d_inode);
        c::dput(d);
    }
}

pub unsafe fn start_removing_dentry(dir: *mut c::dentry, d: *mut c::dentry) -> *mut c::dentry {
    unsafe {
        c::rust_inode_lock_parent((*dir).d_inode);
        if !c::rust_d_is_in(d, dir) {
            c::inode_unlock((*dir).d_inode);
            return errptr(Errno::EINVAL);
        }
        c::rust_dget(d)
    }
}

pub unsafe fn end_removing(d: *mut c::dentry) {
    unsafe { end_creating(d) }
}

pub unsafe fn vfs_create(idmap: RawIdmap, d: *mut c::dentry, mode: c::umode_t, _delegated: *mut c_void) -> c_int {
    unsafe { c::vfs_create(idmap, (*(*d).d_parent).d_inode, d, mode, true) }
}

/// If it fails, it has unlocked the directory and put @d.
pub unsafe fn vfs_mkdir(idmap: RawIdmap, dir: *mut c::inode, d: *mut c::dentry, mode: c::umode_t,
                        _delegated: *mut c_void) -> *mut c::dentry {
    unsafe {
        let ret = c::vfs_mkdir(idmap, dir, d, mode);
        if ret != 0 {
            end_creating(d);
            return ret as isize as *mut c::dentry;
        }
        d
    }
}

pub unsafe fn vfs_mknod(idmap: RawIdmap, dir: *mut c::inode, d: *mut c::dentry, mode: c::umode_t, dev: c::dev_t,
                        _delegated: *mut c_void) -> c_int {
    unsafe { c::vfs_mknod(idmap, dir, d, mode, dev) }
}

pub unsafe fn vfs_symlink(idmap: RawIdmap, dir: *mut c::inode, d: *mut c::dentry, target: *const c_char,
                          _delegated: *mut c_void) -> c_int {
    unsafe { c::vfs_symlink(idmap, dir, d, target) }
}

pub unsafe fn vfs_rmdir(idmap: RawIdmap, dir: *mut c::inode, d: *mut c::dentry, _delegated: *mut c_void) -> c_int {
    unsafe { c::vfs_rmdir(idmap, dir, d) }
}

// ── Renames ──────────────────────────────────────────────────────────────

#[allow(non_camel_case_types)]
pub struct renamedata {
    pub mnt_idmap:  RawIdmap,
    pub old_parent: *mut c::dentry,
    pub new_parent: *mut c::dentry,
    pub flags:      u32,
    old:            *mut c::dentry,
    new:            *mut c::dentry,
}

/// Both directories locked, and @old still in its own. 0, or an error, with
/// nothing locked.
pub unsafe fn start_renaming_dentry(rd: &mut renamedata, _lookup: c_int, old: *mut c::dentry, name: *mut c::qstr)
    -> c_int
{
    unsafe {
        // the ancestor of the one that's the other's, if one is: it can't be moved
        // into itself, nor something put in its place
        let trap = c::lock_rename(rd.old_parent, rd.new_parent);
        if is_err(trap) {
            return trap as isize as c_int;
        }
        let unlock = |e: c_int| { c::unlock_rename(rd.old_parent, rd.new_parent); e };
        if !c::rust_d_is_in(old, rd.old_parent) || old == trap {
            return unlock(Errno::EINVAL.to_errno());
        }
        let (name, len) = bytes(name);
        let new = c::lookup_one(rd.mnt_idmap, name, rd.new_parent, len);
        if is_err(new) {
            return unlock(new as isize as c_int);
        }
        // vfs_rename() leaves these to who calls it
        let there = !(*new).d_inode.is_null();
        let e = if rd.flags & c::RENAME_NOREPLACE != 0 && there {
            Errno::EEXIST
        } else if rd.flags & c::RENAME_EXCHANGE != 0 && !there {
            Errno::ENOENT
        } else if new == trap {
            if rd.flags & c::RENAME_EXCHANGE != 0 { Errno::EINVAL } else { Errno::ENOTEMPTY }
        } else {
            rd.old = c::rust_dget(old);
            rd.new = new;
            return 0;
        };
        c::dput(new);
        unlock(e.to_errno())
    }
}

pub unsafe fn vfs_rename(rd: &mut renamedata) -> c_int {
    unsafe {
        let mut r: c::renamedata = core::mem::zeroed();
        r.old_mnt_idmap = rd.mnt_idmap;
        r.old_dir       = (*rd.old_parent).d_inode;
        r.old_dentry    = rd.old;
        r.new_mnt_idmap = rd.mnt_idmap;
        r.new_dir       = (*rd.new_parent).d_inode;
        r.new_dentry    = rd.new;
        r.delegated_inode = null_mut();
        r.flags         = rd.flags;
        c::vfs_rename(&mut r)
    }
}

pub unsafe fn end_renaming(rd: &mut renamedata) {
    unsafe {
        c::unlock_rename(rd.old_parent, rd.new_parent);
        c::dput(rd.old);
        c::dput(rd.new);
    }
}

// ── Attributes ───────────────────────────────────────────────────────────

pub unsafe fn generic_update_time(inode: *mut c::inode, ty: u32, _flags: u32) -> c_int {
    unsafe { c::generic_update_time(inode, ty as c_int) }
}
