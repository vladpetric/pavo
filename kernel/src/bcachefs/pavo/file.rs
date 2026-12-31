// SPDX-License-Identifier: GPL-2.0

//! Open files. Each has one opened below, its private_data's; data goes through
//! that one, by the kernel's helpers for a file with a backing file
//! (fs/backing-file.c), as overlayfs's does.
//!
//! One that's only for reading has it opened when something needs it, and most
//! never do: what's read is mostly in the page cache of the inode below, where
//! it's copied from with no file. That saves half of what an open and a close
//! cost, and they are most of what a build asks of a filesystem.
//!
//! A write holds our inode's lock around the one below's: it may have to drop
//! our setuid bits first. Our attributes are copied after it, under i_lock
//! (lower::copy_attrs()), so a reader's copy can't put back an older size.
//!
//! The position is ours, but for a directory's, whose positions only the
//! filesystem below understands: its file's is set from ours each time.

use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, Ordering::*};

use cstruct_macros::vtable;

use crate::c;
use crate::os::lower::{self, AsMounter, LowerFile, LowerMnt};
use crate::os::super_block::SuperBlock;
use crate::util::alloc::{kbox_new, KBox, KVmalloc, Vec};
use crate::posix::mode::umode_t;
use crate::types::CStatic;
use crate::util::errno::{Errno, errptr_to_result, loff_to_result, ret_to_result_void};
use crate::util::ffi::{c_char, c_long, c_void};
use crate::util::os_str::{OsStr, OsStrExt};

use super::content::{self, content, content_inode, Reading};
use super::inode::{later_of, maps_of, refresh, PavoInode};
use super::queue::{went, TO_SETTLE};
use super::ram::{self, ram_dir};
use super::{fs_of, lower_dentry, share};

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

/// An open file's private_data: NULL till one is opened below.
struct Open {
    real: Real,
    /// The one that has its contents, if they've moved since it was opened
    moved: AtomicPtr<c::file>,
    /// A directory's RamDir, once a listing has got to it
    ram:   Option<LowerFile>,
    /// What a listing of one has yet to say
    rest:  Option<Rest>,
}

impl Drop for Open {
    fn drop(&mut self) {
        if let Some(moved) = NonNull::new(*self.moved.get_mut()) {
            drop(Real(moved));
        }
    }
}

fn new_open(real: Real) -> Result<KBox<Open>, Errno> {
    Ok(kbox_new(Open { real, moved: AtomicPtr::new(core::ptr::null_mut()), ram: None, rest: None })?)
}

/// @file, being opened, has @real below it from here.
///
/// # Safety
/// @file is one of ours, being opened.
unsafe fn give(file: *mut c::file, real: Real) -> Result<(), Errno> {
    unsafe {
        // O_DIRECT is for the one below to allow: its page cache is the only
        // one
        (*file).f_mode |= (*real.0.as_ptr()).f_mode & c::FMODE_CAN_ODIRECT;
        (*file).private_data = KBox::into_raw(new_open(real)?).cast();
    }
    Ok(())
}

/// @file's private_data, which two threads may be the first to need.
///
/// # Safety
/// @file is ours, live for 'a.
unsafe fn open_slot<'a>(file: *mut c::file) -> &'a AtomicPtr<Open> {
    unsafe { AtomicPtr::from_ptr((&raw mut (*file).private_data).cast()) }
}

/// @file's Open, if it has one.
///
/// # Safety
/// @file is an open file of ours, live for 'a.
unsafe fn opened_below<'a>(file: *mut c::file) -> Option<&'a Open> {
    unsafe { open_slot(file).load(Acquire).as_ref() }
}

/// Where @file's reads have got to.
///
/// # Safety
/// @file is open.
#[inline(always)]
unsafe fn read_to(file: *mut c::file) -> *mut i64 {
    #[cfg(linux_ge = "7.0")]
    unsafe { &raw mut (*file).__bindgen_anon_3.f_ra.prev_pos }
    #[cfg(not(linux_ge = "7.0"))]
    unsafe { c::rust_read_to(file) }
}

/// @file's Open, made if it has none.
///
/// # Safety
/// As opened_below()'s.
unsafe fn open_of<'a>(file: *mut c::file) -> Result<&'a Open, Errno> {
    unsafe {
        if let Some(open) = opened_below(file) {
            return Ok(open);
        }
        let real = open_below(file)?;
        // it goes on where rust_pavo_read_cached() has read to
        *read_to(real.0.as_ptr()) = *read_to(file);
        let new = KBox::into_raw(new_open(real)?);
        // or another thread's, that was faster
        Ok(&*match open_slot(file).compare_exchange(core::ptr::null_mut(), new, AcqRel, Acquire) {
            Ok(_)      => new,
            Err(other) => {
                drop(KBox::from_raw(new));
                other
            }
        })
    }
}

/// Whether @file, being opened, can do with none below for now. The open must
/// say what one below would: nothing, for a file or directory that's only
/// read, but of one encrypted, or with O_DIRECT.
///
/// # Safety
/// @file is ours, being opened.
unsafe fn can_wait(file: *mut c::file) -> bool {
    unsafe {
        let inode = (*file).f_inode;
        if (*file).f_mode & c::FMODE_WRITE != 0 || (*file).f_flags & c::O_DIRECT != 0 ||
            (*content_inode(inode)).i_flags & (c::S_ENCRYPTED | c::S_VERITY) != 0
        {
            return false;
        }
        match (*inode).i_mode as u32 & c::S_IFMT {
            c::S_IFDIR => true,
            c::S_IFREG => {
                // fcntl(2) may want O_DIRECT later
                let Some(direct) = fs_of(inode).mnt_of(content(dentry_of(file))).direct() else { return false };
                (*file).f_mode |= direct;
                true
            }
            _ => false,
        }
    }
}

/// give() undone.
///
/// # Safety
/// @file is one of ours, and nobody uses it.
unsafe fn take(file: *mut c::file) {
    if let Some(open) = NonNull::new(unsafe { (*file).private_data.cast::<Open>() }) {
        drop(unsafe { KBox::from_raw(open.as_ptr()) })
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
pub(super) unsafe fn open_tmpfile(mnt: &LowerMnt, file: *mut c::file, dir: *mut c::dentry, mode: umode_t)
    -> Result<Real, Errno>
{
    let path = mnt.path(dir);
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
        give(file, real)?;
        let ret = ret_to_result_void(c::finish_open(file, dentry, Some(is_open)));
        // release() is only for one that was opened
        if (*file).f_mode & c::FMODE_OPENED == 0 {
            take(file);
            (*file).private_data = core::ptr::null_mut();
        }
        ret
    }
}

/// What has @file's contents opened, for it.
///
/// # Safety
/// @file is ours, open or being opened.
unsafe fn open_below(file: *mut c::file) -> Result<Real, Errno> {
    unsafe {
        let fs = fs_of((*file).f_inode);
        let below = content(dentry_of(file));
        let mnt = fs.mnt_of(below);
        let real = opened(c::backing_file_open(file, flags_below(file), &mnt.path(below), fs.lower.cred()))?;
        if (*(*file).f_inode).i_mode as u32 & c::S_IFMT == c::S_IFREG {
            mnt.opened((*real.0.as_ptr()).f_mode);
        }
        Ok(real)
    }
}

unsafe fn is_reg(file: *mut c::file) -> bool {
    unsafe { (*(*file).f_inode).i_mode as u32 & c::S_IFMT == c::S_IFREG }
}

/// What to read @file's data from: the file below, or the object it's in.
///
/// # Safety
/// As real()'s; the caller is Reading, or has the inode locked.
unsafe fn source(file: *mut c::file) -> Result<*mut c::file, Errno> {
    unsafe { share::object((*file).f_inode).map_or_else(|| real(file), |o| Ok(o.file())) }
}

unsafe fn dentry_of(file: *mut c::file) -> *mut c::dentry {
    unsafe { crate::os::file::File::from_raw(file) }.dentry()
}

/// What's been done for a write that found no room.
struct Full {
    went:  u64,
    /// How often others are to make way yet
    tries: u32,
}

impl Full {
    fn of(fs: &super::PavoFs) -> Self {
        Full { went: went(fs), tries: 100 }
    }
}

/// Whether what failed with @e can be tried again: @file's contents had no
/// room in RAM, and are below now; or, if a mapping keeps them there, others'
/// may have gone.
///
/// # Safety
/// @file is an open file of ours, its inode locked, and nobody is Reading it
/// here.
unsafe fn overflowed(file: *mut c::file, e: Errno, full: &mut Full) -> bool {
    if ram::is_full(e) {
        share::full();
        // it may be what's gone, and still below, that takes the room there
        let inode = unsafe { (*file).f_inode };
        if let Some(q) = &unsafe { fs_of(inode) }.queue && q.make_room(core::ptr::null_mut(), &mut full.went) {
            return true;
        }
    }
    if !ram::is_full(e) {
        return false;
    }
    match unsafe { content::overflow(fs_of((*file).f_inode), (*file).f_inode, lower_dentry(dentry_of(file)), false) } {
        Ok(_) => true,
        Err(Errno::EXDEV) if full.tries > 0 => {
            full.tries -= 1;
            share::others_make_way()
        }
        Err(_) => false,
    }
}

/// The file below @file, which has any flags fcntl(2) has changed in @file
/// since.
///
/// # Safety
/// @file is an open file of ours.
unsafe fn real(file: *mut c::file) -> Result<*mut c::file, Errno> {
    unsafe {
        let open = open_of(file)?;
        let mut real = open.real.0.as_ptr();
        if (*real).f_inode != content_inode((*file).f_inode) {
            real = open.moved.load(Acquire);
            if real.is_null() {
                let new = open_below(file)?;
                let ours = new.0.as_ptr();
                // or another thread's, that was faster
                match open.moved.compare_exchange(core::ptr::null_mut(), ours, AcqRel, Acquire) {
                    Ok(_)      => real = core::mem::ManuallyDrop::new(new).0.as_ptr(),
                    Err(other) => real = other,
                }
            }
        }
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

#[cfg(not(linux_ge = "7.0"))]
unsafe extern "C" fn end_write(file: *mut c::file, _pos: i64, _ret: isize) {
    unsafe { refresh((*file).f_inode) }
}

#[cfg(linux_ge = "7.0")]
unsafe extern "C" fn end_write(iocb: *mut c::kiocb, _ret: isize) {
    unsafe { refresh((*(*iocb).ki_filp).f_inode) }
}

unsafe fn ctx(file: *mut c::file) -> c::backing_file_ctx {
    c::backing_file_ctx {
        cred:      unsafe { fs_of((*file).f_inode) }.lower.cred(),
        #[cfg(not(linux_ge = "7.0"))]
        user_file: file,
        accessed:  Some(accessed),
        end_write: Some(end_write),
    }
}

/// Where a splice to or from the file below is, for the VFS to move on.
#[cfg(linux_ge = "7.0")]
#[inline(always)]
fn splice_pos(iocb: &mut c::kiocb) -> *mut c::kiocb {
    iocb
}
#[cfg(not(linux_ge = "7.0"))]
fn splice_pos(iocb: &mut c::kiocb) -> *mut i64 {
    &mut iocb.ki_pos
}

/// @ctx to be told as much, and as, @to is.
///
/// # Safety
/// @to is live.
#[inline(always)]
unsafe fn asked_as(ctx: &mut c::dir_context, to: *mut c::dir_context) {
    #[cfg(linux_ge = "7.0")]
    unsafe {
        ctx.count = (*to).count;
        ctx.dt_flags_mask = (*to).dt_flags_mask;
    }
    // each stops by itself
    #[cfg(not(linux_ge = "7.0"))]
    let _ = (ctx, to);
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

    fn open(_inode: *mut c::inode, file: *mut c::file) -> Result<(), Errno>
    {
        unsafe {
            // done with: the VFS has created and truncated
            (*file).f_flags &= !(c::O_CREAT | c::O_EXCL | c::O_NOCTTY | c::O_TRUNC);
            if (*file).f_mode & c::FMODE_WRITE != 0 && is_reg(file) {
                share::own((*file).f_inode, dentry_of(file), false)?;
            }
            // Only one that's open so can have a mapping that's written to: that
            // keeps it where it is, and msync(2) is told to the file below alone,
            // of which it promises that it's there. So one that's to settle does
            // first
            let both = c::FMODE_READ | c::FMODE_WRITE;
            let inode = (*file).f_inode;
            // and one whose writes are to be durable
            let settles = (*file).f_mode & both == both || (*file).f_flags & c::O_DSYNC != 0;
            if settles && is_reg(file) && later_of(inode).load(Acquire) == TO_SETTLE {
                fs_of(inode).queue.as_ref().expect("a queue").settle_now(dentry_of(file))?;
            }
            if can_wait(file) { Ok(()) } else { give(file, open_below(file)?) }
        }
    };
    fn release(_inode: *mut c::inode, file: *mut c::file) -> Result<(), Errno>
    {
        unsafe {
            if is_reg(file) {
                let writer = (*file).f_mode & c::FMODE_WRITE != 0;
                share::closed((*file).f_inode, writer);
                if let (Some(ram), true) = (&fs_of((*file).f_inode).ram, writer) {
                    ram.touch(dentry_of(file))
                }
            }
            take(file)
        };
        Ok(())
    };
    fn fsync(file: *mut c::file, start: i64, end: i64, datasync: i32) -> Result<(), Errno>
    {
        unsafe {
            let inode = (*file).f_inode;
            let fs = fs_of(inode);
            if let Some(q) = &fs.queue {
                // one that's ignored, and in RAM, needs nothing else to be below
                let in_ram = is_reg(file) && fs.in_ram(lower_dentry(dentry_of(file)));
                if !in_ram || later_of(inode).load(Acquire) == TO_SETTLE {
                    q.drain();
                    q.failed()?;
                }
            }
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
            // in RAM, there's one place to go to: where a listing has been
            if whence == c::SEEK_SET as i32 && offset < 0 && offset & POS != 0 {
                (*file).f_pos = offset;
                return Ok(offset as u64);
            }
            if whence == c::SEEK_CUR as i32 && offset == 0 {
                return Ok((*file).f_pos as u64);
            }
            let real = real(file)?;
            (*real).f_pos = (*file).f_pos.max(0);
            let pos = loff_to_result(c::vfs_llseek(real, offset, whence))?;
            (*file).f_pos = (*real).f_pos;
            Ok(pos)
        }
    }

    fn iterate_shared(file: *mut c::file, ctx: *mut c::dir_context) -> Result<(), Errno> {
        unsafe {
            let real = real(file)?;
            let fs = fs_of((*file).f_inode);
            if (*ctx).pos & (REST_POS | 1 << 61) == REST_POS {
                if let Some(rest) = &(*(*file).private_data.cast::<Open>()).rest {
                    rest.tell(ctx);
                }
                return Ok(());
            }
            if (*ctx).pos == 0 && fs.queue.as_ref().is_some_and(|q| !q.before_listing((*file).f_inode)) {
                return Err(Errno::ENOENT);
            }
            let _mounter = as_mounter(file);
            let below = lower_dentry(crate::os::file::File::from_raw(file).dentry());
            let (in_ram, part) = (fs.in_ram(below), ram_dir((*file).f_inode));
            // what it says is a name's number may not be
            let others = fs.queue.is_some() || fs.ram.as_ref().is_some_and(|ram| ram.dir_moved.load(Acquire));
            if !in_ram && part.is_none() && (*ctx).pos >= 0 && !others {
                // iterate_dir() starts from its file's position, and leaves
                // where it got to in both
                (*real).f_pos = (*ctx).pos;
                return ret_to_result_void(c::iterate_dir(real, ctx));
            }

            // Files may move from RAM to where they are below between two reads of it, and
            // it too: then what's read next would say some again, or leave some out. So
            // all is had at once: what the reader has no room for is kept for it
            if (*ctx).pos != 0 || !in_ram && part.is_none() {
                return list(file, ctx, real, others);
            }
            let open = &mut *(*file).private_data.cast::<Open>();
            open.rest = None;
            let mut told = Told { ctx: core::mem::zeroed(), to: ctx, n: 0, full: false };
            told.ctx.actor = Some(Told::add);
            asked_as(&mut told.ctx, ctx);
            let ret = list(file, (&raw mut told).cast(), real, others);
            (*ctx).pos = told.ctx.pos;
            ret?;
            if told.full {
                let mut all = Rest { ctx: core::mem::zeroed(), names: Vec::new(), each: Vec::new(), err: None };
                all.ctx.actor = Some(Rest::add);
                asked_as(&mut all.ctx, ctx);
                #[cfg(linux_ge = "7.0")]
                { all.ctx.count = i32::MAX }
                let ret = list(file, (&raw mut all).cast(), real, others);
                if ret.is_err() || all.err.is_some() {
                    // no memory for it: from where it is, then
                    return Ok(());
                }
                open.rest = Some(all);
            }
            // or its end
            (*ctx).pos = REST_POS | told.n;
            Ok(())
        }
    }
}

/// The directory @file listed from @ctx's position on, as it is now: @real is what's
/// below it. @others if the numbers that has aren't all those of ours.
///
/// # Safety
/// iterate_shared()'s @file; the caller is the mounter.
unsafe fn list(file: *mut c::file, ctx: *mut c::dir_context, real: *mut c::file, others: bool) -> Result<(), Errno> {
    unsafe {
        let fs = fs_of((*file).f_inode);
        let in_ram = fs.in_ram(lower_dentry(crate::os::file::File::from_raw(file).dentry()));
        if (*ctx).pos >= 0 {
            // its end is when it has no more to say
            loop {
                let (full, some) = if others && !in_ram {
                    Batch::run(file, ctx, real)?
                } else {
                    let l = Listing::run(file, ctx, real, in_ram, 0)?;
                    (l.full, l.some)
                };
                if full || in_ram {
                    return Ok(());
                }
                if !some {
                    break;
                }
            }
            (*ctx).pos = RAM_POS | FIRST_POS;
        }
        let (Some(ram), Some(part)) = (&fs.ram, ram_dir((*file).f_inode)) else { return Ok(()) };
        let open = &mut *(*file).private_data.cast::<Open>();
        // another one, if it was removed and made again
        if !open.ram.as_ref().is_some_and(|f| crate::os::file::File::from_raw(f.as_ptr()).dentry() == part.dentry()) {
            open.ram = Some(lower::open(&ram.mnt, part.dentry(), c::O_RDONLY | c::O_DIRECTORY)?);
        }
        let real = open.ram.as_ref().expect("opened").as_ptr();
        Listing::run(file, ctx, real, true, RAM_POS).map(|_| ())
    }
}

/// A listing passed on, and how much of it was taken.
#[repr(C)]
struct Told {
    ctx:  c::dir_context,
    to:   *mut c::dir_context,
    n:    i64,
    full: bool,
}

impl Told {
    unsafe extern "C" fn add(ctx: *mut c::dir_context, name: *const c_char, len: i32, pos: i64, ino: u64, ty: u32)
        -> bool
    {
        // SAFETY: the head of one
        unsafe {
            let t = &mut *ctx.cast::<Told>();
            (*t.to).pos = pos;
            t.full = !(*t.to).actor.expect("a dir_context's actor")(t.to, name, len, pos, ino, ty);
            t.n += !t.full as i64;
            !t.full
        }
    }
}

/// All of a directory as it was when it was begun to be read, for a reader that takes
/// it in parts.
#[repr(C)]
struct Rest {
    ctx:   c::dir_context,
    /// One after the other
    names: Vec<u8, KVmalloc>,
    each:  Vec<Kept, KVmalloc>,
    err:   Option<Errno>,
}

struct Kept {
    at:  usize,
    len: usize,
    ino: u64,
    ty:  u32,
}

impl Rest {
    unsafe extern "C" fn add(ctx: *mut c::dir_context, name: *const c_char, len: i32, _pos: i64, ino: u64, ty: u32)
        -> bool
    {
        // SAFETY: the head of one
        unsafe {
            let all = &mut *ctx.cast::<Rest>();
            let name = core::slice::from_raw_parts(name.cast::<u8>(), len as usize);
            let at = all.names.len();
            let added = name.iter().try_for_each(|c| all.names.push(*c)).and_then(|()| all.each.push(Kept { at, len: name.len(), ino, ty }));
            all.err = added.err().map(Errno::from);
            all.err.is_none()
        }
    }

    /// What there is from @to's position on.
    ///
    /// # Safety
    /// @to is a reader's.
    unsafe fn tell(&self, to: *mut c::dir_context) {
        unsafe {
            let actor = (*to).actor.expect("a dir_context's actor");
            let from = ((*to).pos & !REST_POS) as usize;
            for (i, k) in self.each.iter().enumerate().skip(from) {
                (*to).pos = REST_POS | i as i64;
                if !actor(to, self.names[k.at..].as_ptr().cast(), k.len as i32, (*to).pos, k.ino, k.ty) {
                    return;
                }
            }
            (*to).pos = REST_POS | self.each.len().max(from) as i64;
        }
    }
}

/// Room in RAM that a mapping leaves for others.
const SPARE: u64 = 16 << 20;

/// In a directory's position: it's in its RamDir. A file's position may be
/// negative, but for the few that are errors.
const RAM_POS: i64 = i64::MIN;
const POS: i64 = i64::MAX;
/// Or in what's kept of it, a number then.
const REST_POS: i64 = RAM_POS | 1 << 62;
/// Where tmpfs's own names start, after "." and "..".
const FIRST_POS: i64 = 2;

/// A listing of a directory below, passed on to one of ours.
#[repr(C)]
struct Listing {
    ctx:    c::dir_context,
    to:     *mut c::dir_context,
    /// The number of our directory's parent
    parent: u64,
    /// Set in what's passed on: the inodes' numbers, and the positions
    ino:    u64,
    pos:    i64,
    /// The reader had no room for more
    full:   bool,
    /// There was something
    some:   bool,
}

impl Listing {
    /// @real listed for @file, from @to's position on.
    ///
    /// # Safety
    /// iterate_shared()'s @file and @to; @real is a directory opened below.
    unsafe fn run(file: *mut c::file, to: *mut c::dir_context, real: *mut c::file, in_ram: bool, pos: i64)
        -> Result<Listing, Errno>
    {
        unsafe {
            let dentry = crate::os::file::File::from_raw(file).dentry();
            let mut l = Listing {
                ctx: core::mem::zeroed(), to,
                parent: (*(*(*dentry).d_parent).d_inode).i_ino as u64,
                ino: if in_ram { fs_of((*file).f_inode).ram.as_ref().map_or(ram::INO, |ram| ram.ino) } else { 0 },
                pos, full: false, some: false,
            };
            l.ctx.actor = Some(Self::add);
            asked_as(&mut l.ctx, to);
            (*real).f_pos = (*to).pos & POS;
            let ret = c::iterate_dir(real, (&raw mut l).cast());
            (*to).pos = l.ctx.pos | pos;
            ret_to_result_void(ret)?;
            Ok(l)
        }
    }

    unsafe extern "C" fn add(ctx: *mut c::dir_context, name: *const c_char, len: i32, pos: i64, ino: u64, ty: u32)
        -> bool
    {
        // SAFETY: the head of run()'s
        unsafe {
            let l = &mut *ctx.cast::<Listing>();
            let up = len == 2 && core::slice::from_raw_parts(name.cast::<u8>(), 2) == b"..";
            let ino = if up { l.parent } else { ino | l.ino };
            let to = (*l.to).actor.expect("a dir_context's actor");
            (*l.to).pos = pos | l.pos;
            let more = to(l.to, name, len, pos | l.pos, ino, ty);
            l.some = true;
            l.full |= !more;
            more
        }
    }
}

/// Some names of a directory below, with a queue, or once a directory was moved: a
/// file that was in the queue has the number that it had in RAM, and so has that
/// directory, and to know it takes a lookup, which can't be had while the directory
/// below is being listed.
#[repr(C)]
struct Batch {
    ctx:   c::dir_context,
    dir:   *mut c::inode,
    /// One after the other
    names: Vec<u8>,
    each:  Vec<Listed>,
    err:   Option<Errno>,
    /// There was something
    some:  bool,
}

struct Listed {
    len: usize,
    pos: i64,
    ino: u64,
    ty:  u32,
}

/// So many at a time.
const BATCH: usize = 64;

impl Batch {
    /// Listing::run() of a directory that isn't in RAM: whether the reader had no
    /// room for more, and whether there was something.
    ///
    /// # Safety
    /// As that one's.
    unsafe fn run(file: *mut c::file, to: *mut c::dir_context, real: *mut c::file) -> Result<(bool, bool), Errno> {
        unsafe {
            let dentry = crate::os::file::File::from_raw(file).dentry();
            let mut b = Batch { ctx: core::mem::zeroed(), dir: (*file).f_inode, names: Vec::new(), each: Vec::new(), err: None, some: false };
            b.ctx.actor = Some(Self::add);
            asked_as(&mut b.ctx, to);
            (*real).f_pos = (*to).pos;
            ret_to_result_void(c::iterate_dir(real, (&raw mut b).cast()))?;
            if let (Some(e), true) = (b.err, b.each.is_empty()) {
                return Err(e);
            }

            let actor = (*to).actor.expect("a dir_context's actor");
            let mut at = 0;
            for l in b.each.iter() {
                let name = &b.names[at..at + l.len];
                at += l.len;
                let ino = match name {
                    b"." => (*(*dentry).d_inode).i_ino as u64,
                    b".." => (*(*(*dentry).d_parent).d_inode).i_ino as u64,
                    _ => number(dentry, name, l),
                };
                (*to).pos = l.pos;
                if !actor(to, name.as_ptr().cast(), l.len as i32, l.pos, ino, l.ty) {
                    return Ok((true, true));
                }
            }
            (*to).pos = b.ctx.pos;
            Ok((false, b.some))
        }
    }

    unsafe extern "C" fn add(ctx: *mut c::dir_context, name: *const c_char, len: i32, pos: i64, ino: u64, ty: u32)
        -> bool
    {
        // SAFETY: the head of run()'s
        unsafe {
            let b = &mut *ctx.cast::<Batch>();
            let name = core::slice::from_raw_parts(name.cast::<u8>(), len as usize);
            // removed, and below for a while yet
            if fs_of(b.dir).queue.as_ref().is_some_and(|q| q.is_gone(b.dir, name)) {
                b.some = true;
                return true;
            }
            if b.each.len() == BATCH {
                return false;
            }
            let was = b.names.len();
            let added = name.iter().try_for_each(|c| b.names.push(*c)).and_then(|()| b.each.push(Listed { len: name.len(), pos, ino, ty }));
            if let Err(e) = added {
                b.names.truncate(was);
                b.err = Some(e.into());
                return false;
            }
            b.some = true;
            true
        }
    }
}

/// What stat(2) says is the number of @name, in our directory @dir, that's @l below.
///
/// # Safety
/// @dir is held, and locked shared; the caller is the mounter.
unsafe fn number(dir: *mut c::dentry, name: &[u8], l: &Listed) -> u64 {
    unsafe {
        let fs = fs_of((*dir).d_inode);
        if l.ty != c::DT_REG && l.ty != c::DT_DIR && l.ty != c::DT_UNKNOWN {
            return l.ino;
        }
        let known = c::rust_pavo_cached_ino(dir, name.as_ptr().cast(), name.len() as u32);
        if known != 0 {
            return known;
        }
        // one that fails is said to be what it's below: stat(2) says why
        let below = lower::LowerRef::lookup(lower_dentry(dir), &crate::os::dentry::qstr(OsStr::from_bytes(name)));
        let Some(inode) = below.as_ref().ok().map(|b| b.inode()).filter(|i| !i.is_null()) else { return l.ino };
        // a moved one is in memory, if its name isn't
        if let Some(ours) = PavoInode::find(SuperBlock::from_raw((*(*dir).d_inode).i_sb), inode) {
            return (*core::ptr::from_ref(&*ours).cast::<c::inode>()).i_ino as u64;
        }
        if fs.queue.is_none() {
            return l.ino;
        }
        match c::rust_pavo_ino(inode, core::ptr::null_mut()) {
            0    => l.ino,
            kept => kept,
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
            let _writing = Writing::lock(file);
            let _reading = Reading::of((*file).f_inode);
            let real = source(file)?;
            let _mounter = as_mounter(file);
            let pos = loff_to_result(c::vfs_llseek(real, offset, whence))?;
            loff_to_result(c::vfs_setpos(file, pos as i64, (*(*(*file).f_inode).i_sb).s_maxbytes))
        }
    }

    fn read_iter(iocb: *mut c::kiocb, iter: *mut c::iov_iter) -> isize {
        unsafe {
            let file = (*iocb).ki_filp;
            let inode = (*file).f_inode;
            let asked = c::rust_iov_iter_count(iter) != 0;
            let (mut done, mut ready) = (0, false);
            // what takes memory, for the reader's own pages or a file below, is had
            // while it isn't Reading: what it reads can go meanwhile, to make room
            loop {
                let reading = Reading::of(inode);
                let shared = share::object(inode);
                if shared.is_some() || opened_below(file).is_none() {
                    let (mut rest, mut fault) = (false, false);
                    done += c::rust_pavo_read_cached(shared.map_or_else(|| content_inode(inode), |o| o.inode()), iocb, iter, &mut rest, &mut fault);
                    if fault {
                        drop(reading);
                        if c::rust_pavo_fault_in(inode, iocb, iter) {
                            continue;
                        }
                        return if done > 0 { done } else { Errno::EFAULT.to_errno() as isize };
                    }
                    if !rest {
                        if asked {
                            accessed(file);
                        }
                        return done;
                    }
                }
                // but of a file below there's nothing to go
                if !ready && (shared.is_some() || fs_of(inode).in_ram(content(dentry_of(file)))) {
                    let shared = shared.is_some();
                    drop(reading);
                    // if it can't, the read says so
                    c::rust_pavo_fault_in(inode, iocb, iter);
                    if !shared {
                        let _ = real(file);
                    }
                    ready = true;
                    continue;
                }
                if let Some(o) = shared {
                    let ret = c::rust_pavo_read_object(o.file(), iocb, iter);
                    accessed(file);
                    return if ret < 0 && done > 0 { done } else { done + ret };
                }
                let ret = ret_len(real(file).map(|real| {
                    c::backing_file_read_iter(real, iter, iocb, (*iocb).ki_flags, &mut ctx(file))
                }));
                return if ret < 0 && done > 0 { done } else { done + ret };
            }
        }
    }

    fn write_iter(iocb: *mut c::kiocb, iter: *mut c::iov_iter) -> isize {
        unsafe {
            let file = (*iocb).ki_filp;
            let fs = fs_of((*file).f_inode);
            // durable means below, and its name
            if (*iocb).ki_flags & c::IOCB_DSYNC as i32 != 0 && later_of((*file).f_inode).load(Acquire) == TO_SETTLE {
                if let Err(e) = fs.queue.as_ref().expect("a queue").settle_now(dentry_of(file)) {
                    return e.to_errno() as isize;
                }
            }
            let _writing = Writing::lock(file);
            let end = (*iocb).ki_pos.saturating_add(c::rust_iov_iter_count(iter) as i64);
            if let Err(e) = content::cap(fs, (*file).f_inode, lower_dentry(dentry_of(file)), end) {
                return e.to_errno() as isize;
            }
            if (*iocb).ki_flags & c::IOCB_NOWAIT as i32 == 0 {
                content::crowded(fs, (*file).f_inode, lower_dentry(dentry_of(file)), (*iocb).ki_pos, c::rust_iov_iter_count(iter) as i64);
            }
            // past the end leaves a hole
            let hole = (*iocb).ki_pos > c::i_size_read((*file).f_inode);
            let mut done = 0;
            let mut full = Full::of(fs_of((*file).f_inode));
            loop {
                let in_ram = fs.in_ram(content(dentry_of(file)));
                let ret = ret_len(real(file).map(|real| {
                    c::backing_file_write_iter(real, iter, iocb, (*iocb).ki_flags, &mut ctx(file))
                }));
                if !in_ram {
                    if let (Some(e), Some(q)) = (Errno::from_ret(ret as i64), &fs.queue) && ram::is_full(e) && q.make_room(core::ptr::null_mut(), &mut full.went) {
                        continue;
                    }
                    return if ret < 0 && done > 0 { done } else { done + ret };
                }
                match Errno::from_ret(ret as i64) {
                    // Part of it: why not the rest, the next one says
                    None if ret > 0 && c::rust_iov_iter_count(iter) > 0 => done += ret,
                    None => {
                        if hole {
                            content::grown(fs, (*file).f_inode, lower_dentry(dentry_of(file)));
                        }
                        return done + ret;
                    }
                    Some(e) if ram::is_full(e) && (*iocb).ki_flags & c::IOCB_NOWAIT as i32 != 0 =>
                        return if done > 0 { done } else { Errno::EAGAIN.to_errno() as isize },
                    Some(e) if overflowed(file, e, &mut full) => {}
                    Some(_) => return if done > 0 { done } else { ret },
                }
            }
        }
    }

    fn splice_read(file: *mut c::file, pos: *mut i64, pipe: *mut c::pipe_inode_info, len: usize, flags: u32)
        -> isize
    {
        unsafe {
            let _reading = Reading::of((*file).f_inode);
            if let Some(o) = share::object((*file).f_inode) {
                let ret = c::rust_pavo_splice_object(o.file(), pos, pipe, len, flags);
                accessed(file);
                return ret;
            }
            ret_len(real(file).map(|real| {
                let mut iocb = sync_kiocb(file, *pos);
                let ret = c::backing_file_splice_read(real, splice_pos(&mut iocb), pipe, len, flags, &mut ctx(file));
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
            let end = (*pos).saturating_add(len as i64);
            if let Err(e) = content::cap(fs_of((*file).f_inode), (*file).f_inode, lower_dentry(dentry_of(file)), end) {
                return e.to_errno() as isize;
            }
            content::crowded(fs_of((*file).f_inode), (*file).f_inode, lower_dentry(dentry_of(file)), *pos, len as i64);
            let mut full = Full::of(fs_of((*file).f_inode));
            loop {
                let ret = ret_len(real(file).map(|real| {
                    let mut iocb = sync_kiocb(file, *pos);
                    let ret = c::backing_file_splice_write(pipe, real, splice_pos(&mut iocb), len, flags, &mut ctx(file));
                    *pos = iocb.ki_pos;
                    ret
                }));
                if !Errno::from_ret(ret as i64).is_some_and(|e| overflowed(file, e, &mut full)) {
                    return ret;
                }
            }
        }
    }

    /// The mapping is of the file below, from here on: its page cache, its
    /// faults.
    fn mmap(file: *mut c::file, vma: *mut c::vm_area_struct) -> Result<(), Errno> {
        unsafe {
            // A fault that finds no room in RAM kills the writer. So a file
            // that has holes there may be no room for goes below first
            let inode = (*file).f_inode;
            if let (Some(ram), true) = (&fs_of(inode).ram, c::rust_vma_may_write_shared(vma)) {
                let dentry = dentry_of(file);
                let holes = (c::i_size_read(inode) as u64).saturating_sub((*inode).i_blocks as u64 * 512);
                // its lock comes before mmap's elsewhere, so it's not waited for
                if ram.mnt.has(content(dentry)) && holes + SPARE > content::room(&ram.mnt) && c::rust_inode_trylock(inode)
                {
                    let _ = content::overflow(fs_of(inode), inode, lower_dentry(dentry), true);
                    c::inode_unlock(inode);
                }
            }
            // One that would see what's written later mustn't be of an object.
            // Nobody has the lock for long who isn't writing, and then there is
            // none; if it can't be had, it's as when contents move below
            if !share::object_now(inode).is_null() && c::rust_vma_shared(vma) {
                for _ in 0..100 {
                    if c::rust_inode_trylock(inode) {
                        let ret = share::own_unwaited(inode);
                        c::inode_unlock(inode);
                        ret?;
                        break;
                    }
                    c::rust_pavo_nap();
                }
            }
            // it's Reading only once it needn't wait
            let map = || {
                let _reading = Reading::of(inode);
                // who moves what it's of has to see it before the kernel does
                while let Some(o) = share::object(inode) {
                    let fs = fs_of(inode);
                    let (was, dentry) = (o.file(), o.dentry());
                    // the mapping holds it
                    let real = opened(c::backing_file_open(file, flags_below(file), &fs.mnt_of(dentry).path(dentry), fs.lower.cred()))?;
                    ret_to_result_void(c::rust_pavo_mapping(real.0.as_ptr(), vma))?;
                    // moved_out() waits for nobody
                    if o.file() == was {
                        return ret_to_result_void(c::backing_file_mmap(real.0.as_ptr(), vma, &mut ctx(file)));
                    }
                }
                let real = real(file)?;
                ret_to_result_void(c::rust_pavo_mapping(real, vma))?;
                ret_to_result_void(c::backing_file_mmap(real, vma, &mut ctx(file)))
            };
            if c::rust_vma_may_write_shared(vma) { maps_of(inode).make(map) } else { map() }
        }
    }

    fn flush(file: *mut c::file, id: *mut c_void) -> Result<(), Errno> {
        unsafe {
            if opened_below(file).is_none() {
                return Ok(());
            }
            let real = real(file)?;
            let Some(flush) = (*(*real).f_op).flush else { return Ok(()) };
            let _mounter = as_mounter(file);
            ret_to_result_void(flush(real, id))
        }
    }

    fn fallocate(file: *mut c::file, mode: i32, offset: i64, len: i64) -> Result<(), Errno> {
        unsafe {
            let _writing = Writing::lock(file);
            ret_to_result_void(c::file_remove_privs(file))?;
            content::cap(fs_of((*file).f_inode), (*file).f_inode, lower_dentry(dentry_of(file)), offset.saturating_add(len))?;
            if mode & !(c::FALLOC_FL_KEEP_SIZE as i32) == 0 {
                content::crowded(fs_of((*file).f_inode), (*file).f_inode, lower_dentry(dentry_of(file)), offset, len);
            }
            let mut full = Full::of(fs_of((*file).f_inode));
            loop {
                let ret = {
                    let real = real(file)?;
                    let _mounter = as_mounter(file);
                    ret_to_result_void(c::vfs_fallocate(real, mode, offset, len))
                };
                refresh((*file).f_inode);
                match ret {
                    Err(e) if overflowed(file, e, &mut full) => {}
                    ret => return ret,
                }
            }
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
            write_range(file_in, file_out, true, Some((pos_out, len as i64)), |real_in, real_out| {
                // between RAM and below, only by the page
                let across = (*(*real_in).f_inode).i_sb != (*(*real_out).f_inode).i_sb;
                let flags = if across { c::COPY_FILE_SPLICE } else { flags };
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
            write_range(file_in, file_out, !dedup, None, |real_in, real_out| {
                // blocks can't be shared between RAM and below: to who asks,
                // that's one filesystem that can't, not two
                if (*(*real_in).f_inode).i_sb != (*(*real_out).f_inode).i_sb {
                    return Err(Errno::EOPNOTSUPP);
                }
                loff_to_result(remap(real_in, pos_in, real_out, pos_out, len, flags))
            })
        }
    }
}

/// @f, with the files below @file_in and @file_out, a write to the second -
/// one that @modifies it, if that drops its setuid bits, and takes memory for
/// what's @written, a position and a length.
///
/// # Safety
/// Both are open files of ours - maybe of two mounts of it, as the VFS asks
/// only that their ops are the same.
unsafe fn write_range<R>(file_in: *mut c::file, file_out: *mut c::file, modifies: bool, written: Option<(i64, i64)>,
                         f: impl Fn(*mut c::file, *mut c::file) -> Result<R, Errno>) -> Result<R, Errno>
{
    unsafe {
        let _writing = Writing::lock(file_out);
        if modifies {
            ret_to_result_void(c::file_remove_privs(file_out))?;
        }
        // it's not said how much, here
        content::cap(fs_of((*file_out).f_inode), (*file_out).f_inode, lower_dentry(dentry_of(file_out)), i64::MAX)?;
        if let Some((pos, len)) = written {
            // no more than there is to copy
            let len = len.min(c::i_size_read((*file_in).f_inode));
            content::crowded(fs_of((*file_out).f_inode), (*file_out).f_inode, lower_dentry(dentry_of(file_out)), pos, len);
        }
        let mut full = Full::of(fs_of((*file_out).f_inode));
        loop {
            let ret = {
                let _reading = Reading::of((*file_in).f_inode);
                let (real_in, real_out) = (source(file_in)?, real(file_out)?);
                let _mounter = as_mounter(file_out);
                f(real_in, real_out)
            };
            refresh((*file_out).f_inode);
            match ret {
                Err(e) if overflowed(file_out, e, &mut full) => {}
                ret => return ret,
            }
        }
    }
}

pub(super) static DIR_OPS: CStatic<c::file_operations, DirFile> = StackFileVTable::<DirFile>::STATIC;
pub(super) static FILE_OPS: CStatic<c::file_operations, DataFile> = StackFileVTable::<DataFile>::STATIC;
