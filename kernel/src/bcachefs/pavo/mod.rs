// SPDX-License-Identifier: GPL-2.0

//! PAVO, the filesystem: stacked on a directory of another one, which is
//! mounted privately and belongs to PAVO while it is.
//!
//! These are steps 1 and 2 of kernel/DESIGN.md: a file that git ignores is in
//! RAM, in a tmpfs of PAVO's own (ram.rs), and every operation on another goes
//! to the filesystem below. "Below", of one of ours, is wherever it is.
//!
//! What stands for what:
//! - An inode of ours (PavoInode) holds the inode below it, and copies its
//!   attributes, so that a path walk, with its permission checks, stays in
//!   ours. There is one of ours for each below, found by its address.
//! - A dentry of ours with an inode holds the dentry below it, in d_fsdata,
//!   from before it gets its inode until d_iput(). One without an inode
//!   holds nothing: what isn't there has no counterpart.
//! - An open file of ours holds a file opened below, its private_data. Data is
//!   read, written and mapped through that one, and cached only there.
//!
//! What the caller may do is checked here, by the VFS, as on any filesystem.
//! Names are then made and removed below with the caller's credentials, which
//! makes the caller the owner of what's new; files are opened below, and
//! xattrs reached, with the mounter's.

mod content;
mod dir;
mod evict;
mod file;
mod fs_type;
mod inode;
#[allow(dead_code)] // the tests' alone, for now
mod log;
#[cfg(CONFIG_BCACHEFS_TESTS)]
mod log_made_up;
#[cfg(CONFIG_BCACHEFS_TESTS)]
mod log_test;
mod queue;
mod ram;
mod reclass;
#[allow(dead_code)]
mod record;
mod reflink;
mod rules;
mod share;
mod spill;
mod super_block;
mod xattr;

use core::pin::Pin;

use kernel::str::CString;

use crate::c;
use crate::os::lower::LowerMnt;
use crate::os::module::{Quiesced, ThisModule};
use crate::os::super_block::MountedOn;
use crate::util::alloc::KBox;
use crate::util::errno::{ret_to_result_void, Errno};

use ram::Ram;

pub(crate) struct PavoFs {
    lower:    LowerMnt,
    /// Where ignored files are, if a table says which those are
    ram:      Option<Pin<KBox<Ram>>>,
    /// Names that are below later: with "later"
    queue:    Option<Pin<KBox<queue::Queue>>>,
    /// Whether files below with the same contents get the same blocks, and how
    reflinks: reflink::How,
    /// "lowerdir", if it was given: for show_options().
    lowerdir: Option<CString>,
    vfs_sb:   MountedOn<PavoFs>,
}

/// An inode's filesystem.
///
/// # Safety
/// @inode is one of ours, live.
unsafe fn fs_of<'a>(inode: *mut c::inode) -> &'a PavoFs {
    unsafe { &*(*(*inode).i_sb).s_fs_info.cast() }
}

/// The dentry below @d: borrowed, as @d is.
///
/// # Safety
/// @d is a dentry of ours, held, with an inode.
unsafe fn lower_dentry(d: *mut c::dentry) -> *mut c::dentry {
    let lower = unsafe { (*d).d_fsdata };
    debug_assert!(!lower.is_null(), "a dentry with an inode and nothing below it");
    lower.cast()
}

pub(crate) fn init(m: &ThisModule) -> Result<(), Errno> {
    inode::init(m)?;
    share::start()?;
    ret_to_result_void(unsafe { c::rust_pavo_sysfs_make() })?;
    fs_type::register()
}

/// init() undone: each a no-op if it wasn't done.
pub(crate) fn unregister() {
    fs_type::unregister()
}

pub(crate) fn exit(q: &Quiesced<'_>) {
    unsafe { c::rust_pavo_sysfs_remove() };
    share::stop();
    unsafe { c::rust_pavo_mapping_exit() };
    inode::exit(q)
}
