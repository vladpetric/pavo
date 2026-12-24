// SPDX-License-Identifier: GPL-2.0

//! Extended attributes: all below, whatever their namespace. The VFS has
//! checked the caller may; below it's the mounter's credentials that ask, as a
//! write by anyone drops a file's capabilities.

use core::ffi::c_void;

use crate::c;
use crate::os::caller::RawIdmap;
use crate::os::lower::no_idmap;
use crate::types::CStatic;
use crate::util::ffi::c_char;

use super::inode::{acls_changed, refresh};
use super::content::content;
use super::fs_of;

unsafe extern "C" fn get(_handler: *const c::xattr_handler, dentry: *mut c::dentry, inode: *mut c::inode,
                         name: *const c_char, buf: *mut c_void, size: usize) -> i32
{
    unsafe {
        let _mounter = fs_of(inode).lower.as_mounter();
        c::vfs_getxattr(no_idmap(), content(dentry), name, buf, size) as i32
    }
}

unsafe extern "C" fn set(_handler: *const c::xattr_handler, _idmap: RawIdmap, dentry: *mut c::dentry,
                         inode: *mut c::inode, name: *const c_char, value: *const c_void, size: usize,
                         flags: i32) -> i32
{
    unsafe {
        let lower = fs_of(inode).mnt_of(content(dentry));
        let _write = match lower.want_write() {
            Ok(w)  => w,
            Err(e) => return e.to_errno(),
        };
        let _mounter = lower.as_mounter();
        // NULL: removed
        let ret = if value.is_null() {
            c::vfs_removexattr(no_idmap(), content(dentry), name)
        } else {
            c::vfs_setxattr(no_idmap(), content(dentry), name, value, size, flags)
        };
        refresh(inode);
        // some filesystems have a name of their own for them
        acls_changed(inode);
        ret
    }
}

/// Every name: a prefix they all have.
static HANDLER: CStatic<c::xattr_handler> = unsafe {
    CStatic::new(c::xattr_handler {
        prefix: c"".as_ptr().cast(),
        get:    Some(get),
        set:    Some(set),
        ..::pin_init::zeroed()
    })
};

pub(super) static HANDLERS: CStatic<[*const c::xattr_handler; 2]> = unsafe {
    CStatic::new([(&raw const HANDLER).cast(), core::ptr::null()])
};
