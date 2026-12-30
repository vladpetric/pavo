// SPDX-License-Identifier: GPL-2.0

//! The filesystem type: `mount -t pavofs DIR MOUNTPOINT`, DIR the directory
//! below; or `mount -t pavofs -o lowerdir=DIR NAME MOUNTPOINT`, to be called
//! NAME in /proc/mounts.
//!
//! With -o rules=FILE, what the table in FILE says is ignored is kept in RAM
//! (ram.rs), at most size=SIZE of it, or half of the machine's: for all mounts
//! together, as the first has it. A remount with
//! rules=FILE reads the table again, and moves what isn't ignored any more below
//! (reclass.rs): it fails, with EBUSY, if some of it can't be, though the table
//! is the new one. /sys/fs/pavofs/mounts says when there should be another. An unmount
//! writes what's in RAM below (spill.rs), unless it was mounted with nospill.

use core::ffi::CStr;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use kernel::alloc::flags::GFP_KERNEL;
use kernel::str::CString;
use pin_init::{init, Init};

use crate::c;
use crate::os::fs_context::{FsContext, FsParam, ParamValue, SameSuper, Shared};
use crate::os::fs_type::{FsType, FsTypeTable, SuperData};
use crate::os::lower::{LowerMnt, LowerPath};
use crate::os::super_block::{MountedOn, ReconfSuper, Root, SuperBlock};
use crate::util::alloc::KBox;
use crate::util::errno::Errno;

use super::inode::PavoInode;
use super::ram::{Ram, Table};
use super::PavoFs;

/// "PAVO", what statfs(2) says it is.
pub(super) const MAGIC: u32 = 0x5041_564f;

pub(super) struct Pavo;

crate::module_param! {
    /// So that each test there is can be one of the queue
    static pavo_later: bool = false;
    perm = 0o644, desc = "Every mount has names below later, as with -o later";
}

/// A mount's parameters.
pub(super) struct Params {
    lowerdir: Option<CString>,
    /// The file with the table of ignored names
    rules:    Option<CString>,
    /// The most that ignored files may take, as tmpfs's size= has it
    size:     Option<CString>,
    /// What's in RAM isn't written below at unmount
    nospill:  bool,
    noshare:  bool,
    /// Names are made and removed below later
    later:    bool,
}

/// A directory mounted twice is one filesystem, as a disk is: two would each
/// miss what's changed through the other.
struct SameDir;

impl SameSuper<Pavo> for SameDir {
    fn same(a: &PavoFs, b: &PavoFs) -> bool {
        a.lower.root() == b.lower.root()
    }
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
    const FLAGS: i32 = c::FS_RENAME_DOES_D_MOVE as i32;
    // an owner would have to be mapped on its way below, and isn't
    const IDMAP: bool = false;

    type Data = KBox<PavoFs>;
    type Context = Params;
    type Error = Errno;

    fn errno(e: &Errno) -> i32 {
        e.to_errno()
    }

    fn new_context() -> impl Init<Params, Errno> {
        init!(Params { lowerdir: None, rules: None, size: None, nospill: false, noshare: false, later: false }? Errno)
    }

    /// What isn't ours is the VFS's: it takes "source", and refuses the rest.
    fn parse_param(fc: &mut FsContext<Self>, param: &mut FsParam) -> Result<i32, Errno> {
        let (key, val) = param.key_value();
        if key == c"noshare" {
            fc.ctx().noshare = true;
            return Ok(0);
        }
        if key == c"later" {
            fc.ctx().later = true;
            return Ok(0);
        }
        if key == c"nospill" {
            fc.ctx().nospill = true;
            return Ok(0);
        }
        let into: fn(&mut Params) -> &mut Option<CString> = match key.to_bytes() {
            b"lowerdir" => |p| &mut p.lowerdir,
            b"rules"    => |p| &mut p.rules,
            b"size"     => |p| &mut p.size,
            _           => return Ok(-(c::ENOPARAM as i32)),
        };
        let ParamValue::Str(val) = val else {
            return Err(fc.invalf(format_args!("an option without its value")));
        };
        let val = core::str::from_utf8(val).map_err(|_| Errno::EINVAL)?;
        *into(fc.ctx()) = Some(CString::try_from_fmt(format_args!("{val}"))?);
        Ok(0)
    }

    fn get_tree(fc: &mut FsContext<Self>) -> Result<Root<Self>, Errno> {
        let lowerdir = fc.ctx().lowerdir.take();
        let Some(dir) = lowerdir.as_deref().or(fc.source()) else {
            return Err(fc.invalf(format_args!("no directory to mount")));
        };
        let lower = LowerMnt::clone(&LowerPath::directory(dir)?)?;
        if lower.rdonly() {
            fc.set_sb_flags(c::SB_RDONLY as u32);
        }
        let rules = fc.ctx().rules.take();
        let table = rules.as_deref().map(Table::read).transpose()?;
        let size = fc.ctx().size.take();
        let (spill, share) = (!fc.ctx().nospill, !fc.ctx().noshare);
        let ram = table.map(|t| Ram::new(size.as_deref(), t, spill, share)).transpose().inspect_err(|e| {
            if *e == Errno::EBUSY {
                fc.errorfc(format_args!("size: PAVO's mounts share one limit, and it's another"));
            }
        })?;
        let queue = if (fc.ctx().later || pavo_later.get()) && ram.is_some() { Some(super::queue::Queue::new()?) } else { None };
        let fs = KBox::new(PavoFs { queue, reflinks: super::reflink::How::new(&lower, share), lower, ram, lowerdir, vfs_sb: MountedOn::new() }, GFP_KERNEL)?;

        // SAFETY: the LowerMnt's kern_unmount() waits for one, before the
        // mount and then the box are freed
        let sb = match unsafe { fc.share_super::<SameDir>(fs) }? {
            Shared::New(sb) => sb,
            Shared::Found(sb) => {
                if fc.rdonly() != sb.sb().rdonly() {
                    fc.errorfc(format_args!("already mounted, but not the same as to read-only"));
                    return Err(Errno::EBUSY);
                }
                // none given is whatever it has
                if let Some(rules) = &rules {
                    let table = Table::read(rules)?;
                    if !sb.sb().data().ram.as_ref().is_some_and(|ram| ram.table.read().same(&table)) {
                        fc.errorfc(format_args!("already mounted, with other rules: a remount changes them"));
                        return Err(Errno::EBUSY);
                    }
                }
                return Ok(sb.into_root());
            }
        };
        let fs = sb.sb().data();
        if fs.ram.is_some() && !fc.rdonly() {
            super::spill::clean(&fs.lower)?;
        }
        // SAFETY: the superblock's own LowerMnt holds the one below
        if unsafe { sb.stack_on(fs.lower.sb(), fs.queue.is_some()) }.is_err() {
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
        // last: an error from here on is an unmount, which takes it back
        let sb = unsafe { (*root.dentry().as_ptr()).d_sb };
        let fs = unsafe { SuperBlock::<PavoFs>::from_raw(sb) }.data();
        super::share::mounting(sb, fs.lower.sb(), fs.ram.is_some())?;
        if let Some(ram) = &fs.ram {
            ram.tell(unsafe { (*sb).s_dev })?;
        }
        Ok(root)
    }

    fn unmounting(sb: &SuperBlock<PavoFs>) {
        if let Some(ram) = &sb.data().ram {
            ram.leaves();
        }
        if let Some(q) = &sb.data().queue {
            q.stop();
        }
        super::share::unmounting(sb.as_ptr(), sb.data().lower.sb());
        if let Some(ram) = &sb.data().ram {
            ram.quiet();
            crate::os::lower::on_worker(|| {
                if ram.spill {
                    super::spill::spill(sb, ram);
                }
                ram.release()
            })
        }
    }

    fn reconfigure(fc: &mut FsContext<Self>, sb: ReconfSuper<'_, PavoFs>) -> Result<(), Errno> {
        if let Some(q) = &sb.sb().data().queue {
            q.drain();
            q.failed()?;
        }
        let rules = fc.ctx().rules.take();
        if let Some(file) = &rules {
            let Some(ram) = &sb.sb().data().ram else {
                return Err(fc.invalf(format_args!("mounted without rules, so it has no place in RAM")));
            };
            let mut new = Table::read(file)?;
            let mut table = ram.table.write();
            new.renumber(table.number());
            *table = new;
        }
        if !fc.rdonly() && sb.sb().data().lower.rdonly() {
            return Err(Errno::EROFS);
        }
        let sb = sb.sb();
        let kept = sb.data().ram.as_ref().filter(|ram| ram.spill);
        if fc.rdonly() && !sb.rdonly() {
            sb.data().lower.sync()?;
            // the VFS has seen to it that nobody writes
            if let Some(ram) = kept {
                super::spill::save(sb, ram).inspect_err(|e| {
                    if *e == Errno::ENOSPC {
                        fc.errorfc(format_args!("no room below for the ignored files that are in RAM"));
                    }
                })?;
            }
        } else if let (Some(ram), true) = (kept, sb.rdonly() && !fc.rdonly()) {
            super::spill::undo(sb, ram);
        }
        // a table that came while it was read-only, too
        if let (Some(ram), true) = (&sb.data().ram, !fc.rdonly() && (rules.is_some() || sb.rdonly())) {
            if super::reclass::resettle(sb, ram)? != 0 {
                fc.errorfc(format_args!("files that aren't ignored any more are still only in RAM: see the kernel's log"));
                return Err(Errno::EBUSY);
            }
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
