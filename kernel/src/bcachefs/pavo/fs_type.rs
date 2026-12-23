// SPDX-License-Identifier: GPL-2.0

//! The filesystem type: `mount -t pavofs DIR MOUNTPOINT`, DIR the directory
//! below.

use core::ffi::CStr;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use kernel::alloc::flags::GFP_KERNEL;
use pin_init::{init, Init};

use crate::c;
use crate::os::fs_context::{FsContext, FsParam};
use crate::os::fs_type::{FsType, FsTypeTable, SuperData};
use crate::os::lower::{LowerMnt, LowerPath};
use crate::os::super_block::{MountedOn, ReconfSuper, Root};
use crate::util::alloc::KBox;
use crate::util::errno::Errno;

use super::inode::PavoInode;
use super::PavoFs;

/// "PAVO", what statfs(2) says it is.
pub(super) const MAGIC: u32 = 0x5041_564f;

pub(super) struct Pavo;

/// A mount's parameters: none yet, in a struct with a size, as it's allocated.
pub(super) struct Params {
    _none: u8,
}

impl SuperData for KBox<PavoFs> {
    type Target = PavoFs;

    fn into_raw(self) -> NonNull<PavoFs> {
        NonNull::new(KBox::into_raw(self)).expect("a box")
    }

    unsafe fn from_raw(p: NonNull<PavoFs>) -> Self {
        unsafe { KBox::from_raw(p.as_ptr()) }
    }

    fn mounted_on(fs: &PavoFs) -> &MountedOn<PavoFs> {
        &fs.vfs_sb
    }
}

crate::module_info!("alias" = "fs-pavofs");

impl FsType for Pavo {
    const NAME: &'static CStr = c"pavofs";
    const FLAGS: i32 = 0;
    // an owner would have to be mapped on its way below, and isn't
    const IDMAP: bool = false;

    type Data = KBox<PavoFs>;
    type Context = Params;
    type Error = Errno;

    fn errno(e: &Errno) -> i32 {
        e.to_errno()
    }

    fn new_context() -> impl Init<Params, Errno> {
        init!(Params { _none: 0 }? Errno)
    }

    /// None of ours: the VFS takes "source", and refuses the rest.
    fn parse_param(_fc: &mut FsContext<Self>, _param: &mut FsParam) -> Result<i32, Errno> {
        Ok(-(c::ENOPARAM as i32))
    }

    fn get_tree(fc: &mut FsContext<Self>) -> Result<Root<Self>, Errno> {
        let Some(source) = fc.source() else {
            return Err(fc.invalf(format_args!("no directory to mount")));
        };
        let lower = LowerMnt::clone(&LowerPath::directory(source)?)?;
        if lower.rdonly() {
            fc.set_sb_flags(c::SB_RDONLY as u32);
        }
        let fs = KBox::new(PavoFs { lower, vfs_sb: MountedOn::new() }, GFP_KERNEL)?;

        let sb = fc.create_super(fs)?;
        let fs = sb.sb().data();
        // SAFETY: the superblock's own LowerMnt holds the one below
        if unsafe { sb.stack_on(fs.lower.sb()) }.is_err() {
            return Err(fc.invalf(format_args!("too many filesystems stacked on each other")));
        }
        sb.set_magic(MAGIC as _);
        sb.set_ops(&super::super_block::SUPER_OPS);
        sb.set_dentry_ops(&super::dir::DENTRY_OPS);
        sb.set_xattr_table(&super::xattr::HANDLERS);

        let lower_root = fs.lower.root();
        sb.fill(PavoInode::get(sb.sb(), unsafe { (*lower_root).d_inode })?)?;
        let root = sb.into_root();
        // SAFETY: the new root's dentry, which nothing else has yet
        unsafe { super::dir::attach(root.dentry().as_ptr(), crate::os::lower::LowerRef::get(lower_root)) };
        Ok(root)
    }

    fn reconfigure(fc: &mut FsContext<Self>, sb: ReconfSuper<'_, PavoFs>) -> Result<(), Errno> {
        if !fc.rdonly() && sb.sb().data().lower.rdonly() {
            return Err(Errno::EROFS);
        }
        if fc.rdonly() && !sb.sb().rdonly() {
            sb.sync()?;
        }
        Ok(())
    }
}

static TYPE: FsTypeTable<Pavo> = FsTypeTable::new();
static REGISTERED: AtomicBool = AtomicBool::new(false);

pub(super) fn register() -> Result<(), Errno> {
    TYPE.register()?;
    REGISTERED.store(true, Relaxed);
    Ok(())
}

pub(super) fn unregister() {
    if REGISTERED.swap(false, Relaxed) {
        TYPE.unregister()
    }
}
