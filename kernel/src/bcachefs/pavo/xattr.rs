// SPDX-License-Identifier: GPL-2.0

//! Extended attributes: all below, whatever their namespace. The VFS has
//! checked the caller may; below it's the mounter's credentials that ask, as a
//! write by anyone drops a file's capabilities.

use core::ffi::c_void;

use crate::c;
use crate::os::caller::RawIdmap;
use crate::os::lower::no_idmap;
use crate::types::CStatic;
use crate::util::errno::Errno;
use crate::util::ffi::c_char;

use super::inode::{acls_changed, refresh};
use super::content::{cap, content};
use super::{fs_of, lower_dentry};

/// The queue's own: what it's for is only what's below.
const OURS: &[u8] = b"trusted.pavo.";

unsafe fn is_ours(name: *const c_char) -> bool {
    unsafe { core::ffi::CStr::from_ptr(name.cast()) }.to_bytes().starts_with(OURS)
}

/// listxattr(2)'s, of @dentry, below, but for OURS.
///
/// # Safety
/// @dentry is held, and @buf has room for @size.
pub(super) unsafe fn list(dentry: *mut c::dentry, buf: *mut c_char, size: usize) -> isize {
    unsafe {
        let len = c::vfs_listxattr(dentry, buf, size);
        if len <= 0 || size == 0 {
            return len;
        }
        let names = core::slice::from_raw_parts_mut(buf.cast::<u8>(), len as usize);
        let (mut from, mut to) = (0, 0);
        while from < names.len() {
            let n = names[from..].iter().position(|b| *b == 0).map_or(names.len() - from, |n| n + 1);
            if !names[from..].starts_with(OURS) {
                names.copy_within(from..from + n, to);
                to += n;
            }
            from += n;
        }
        to as isize
    }
}

unsafe extern "C" fn get(_handler: *const c::xattr_handler, dentry: *mut c::dentry, inode: *mut c::inode,
                         name: *const c_char, buf: *mut c_void, size: usize) -> i32
{
    unsafe {
        if is_ours(name) {
            return Errno::ENODATA.to_errno();
        }
        let _mounter = fs_of(inode).lower.as_mounter();
        c::vfs_getxattr(no_idmap(), content(dentry), name, buf, size) as i32
    }
}

unsafe extern "C" fn set(_handler: *const c::xattr_handler, _idmap: RawIdmap, dentry: *mut c::dentry,
                         inode: *mut c::inode, name: *const c_char, value: *const c_void, size: usize,
                         flags: i32) -> i32
{
    unsafe {
        if is_ours(name) {
            return Errno::EPERM.to_errno();
        }
        // there's more room for them in RAM than there may be below
        if let Err(e) = cap(fs_of(inode), inode, lower_dentry(dentry), i64::MAX) {
            return e.to_errno();
        }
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
