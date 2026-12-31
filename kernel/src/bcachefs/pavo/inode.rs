// SPDX-License-Identifier: GPL-2.0

//! An inode, over the one below it; and what's done to one by itself: its
//! attributes, ACLs, file attributes and symlink target. Names are dir.rs's,
//! data file.rs's.

use core::ffi::{c_int, c_void};
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering::*};

use cstruct_macros::vtable;
use pin_init::{pin_data, pin_init};

use crate::c;
use crate::os::caller::RawIdmap;
use crate::os::lower::{self, no_idmap};
use crate::os::module::{Quiesced, ThisModule};
use crate::os::ops::err_ptr_of;
use crate::os::posix_acl::AclType;
use crate::os::slab::KmemCache;
use crate::os::super_block::{IsInode, SuperBlock};
use crate::os::vfs_inode::{Live, New, NewInode, VfsInode};
use crate::posix::dev::dev_t;
use crate::posix::mode::umode_t;
use crate::types::CStatic;
use crate::util::alloc::Flags;
use crate::util::errno::{Errno, ret_to_result_void};
use crate::util::ffi::c_char;
use crate::util::refcount::RefGuard;

use super::content::{self, content, content_inode};
use super::queue;
use super::ram::{self, ram_dir};
use super::share::{self, Share};
use super::{dir, file, fs_of, lower_dentry, PavoFs};

#[repr(C)]
#[pin_data]
pub(crate) struct PavoInode<St = Live> {
    #[pin]
    v:     VfsInode<PavoFs, St>,
    /// The inode below: held from when this is made until it's evicted. It
    /// changes once at most, by rebase(), and the first is held as long.
    lower: AtomicPtr<c::inode>,
    /// A directory's part in RAM, if it's below and has one: ram.rs's
    ram_dir: ram::Slot,
    /// Its contents, if they aren't the inode below's: content.rs's
    content: content::Slot,
    /// Where it is among the inodes the RAM layer keeps in memory, or NOWHERE:
    /// under their lock
    pin:     AtomicUsize,
    /// Of a directory, what the table of ignored names says of its path, and
    /// that table's number: ram.rs's
    class:   AtomicU64,
    /// And the rules that names in it are matched with, by the same table
    groups:  [AtomicU64; 2],
    /// Shared mappings to write to, being made or kept from it: content.rs's
    maps:    content::Maps,
    /// Who reads its contents, now: content.rs's Reading
    readers: AtomicU32,
    /// Whether it's to be below, or gone from there, later: queue.rs's
    later:   AtomicU8,
    /// Of a directory, how many names the queue is to make or remove in it
    pending: AtomicU32,
    /// Its data, if other files have the same: share.rs's
    share:   Share,
}

unsafe impl<St> Send for PavoInode<St> {}
unsafe impl<St> Sync for PavoInode<St> {}

static INODE_CACHE: KmemCache<PavoInode<New>> = KmemCache::new();

crate::is_inode!(PavoInode { v }: PavoFs, INODE_CACHE);

pub(super) fn init(_: &ThisModule) -> Result<(), Errno> {
    Ok(INODE_CACHE.create(c"pavofs_inode", c::SLAB_RECLAIM_ACCOUNT | c::SLAB_ACCOUNT)?)
}

pub(super) fn exit(q: &Quiesced<'_>) {
    INODE_CACHE.destroy(q)
}

/// The inode below @inode.
///
/// # Safety
/// @inode is one of ours: held, or read under RCU, which frees both.
pub(super) unsafe fn lower_inode(inode: *mut c::inode) -> *mut c::inode {
    unsafe { (*inode.cast::<PavoInode>()).lower.load(Acquire) }
}

/// PavoInode's groups.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn groups_of<'a>(inode: *mut c::inode) -> &'a [AtomicU64; 2] {
    unsafe { &(*inode.cast::<PavoInode>()).groups }
}

/// PavoInode's class.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn class_of<'a>(inode: *mut c::inode) -> &'a AtomicU64 {
    unsafe { &(*inode.cast::<PavoInode>()).class }
}

/// PavoInode's maps.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn maps_of<'a>(inode: *mut c::inode) -> &'a content::Maps {
    unsafe { &(*inode.cast::<PavoInode>()).maps }
}

/// PavoInode's readers.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn readers_of<'a>(inode: *mut c::inode) -> &'a AtomicU32 {
    unsafe { &(*inode.cast::<PavoInode>()).readers }
}

/// PavoInode's later: 0, TO_SETTLE, or TO_GO.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn later_of<'a>(inode: *mut c::inode) -> &'a AtomicU8 {
    unsafe { &(*inode.cast::<PavoInode>()).later }
}

/// PavoInode's pending.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn pending_of<'a>(inode: *mut c::inode) -> &'a AtomicU32 {
    unsafe { &(*inode.cast::<PavoInode>()).pending }
}

/// PavoInode's share.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn share_of<'a>(inode: *mut c::inode) -> &'a Share {
    unsafe { &(*inode.cast::<PavoInode>()).share }
}

/// PavoInode's pin.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn pin_of<'a>(inode: *mut c::inode) -> &'a AtomicUsize {
    unsafe { &(*inode.cast::<PavoInode>()).pin }
}

/// @inode is over @lower from here on, which has its contents already, and a
/// name below in place of the one in RAM: content.rs's settle(). The reference
/// on the one before is the caller's.
///
/// # Safety
/// @inode is ours, and it and the directory of its one name are locked.
pub(super) unsafe fn rebase(inode: *mut c::inode, lower: *mut c::inode, same_ino: bool) {
    unsafe {
        c::ihold(lower);
        // found by the new one's address from here on: another name for it can
        // be made only once the locks are dropped
        c::rust_remove_inode_hash(inode);
        (*inode.cast::<PavoInode>()).lower.store(lower, Release);
        if !same_ino {
            (*inode).i_ino = (*lower).i_ino;
        }
        c::rust_insert_inode_hash(inode, lower as usize as _);
        refresh(inode);
        acls_changed(inode);
    }
}

/// Where @inode's RamDir is kept.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn ram_dir_slot<'a>(inode: *mut c::inode) -> &'a ram::Slot {
    unsafe { &(*inode.cast::<PavoInode>()).ram_dir }
}

/// Where @inode's contents are, if they aren't the inode below's.
///
/// # Safety
/// @inode is one of ours, live for 'a.
pub(super) unsafe fn content_slot<'a>(inode: *mut c::inode) -> &'a content::Slot {
    unsafe { &(*inode.cast::<PavoInode>()).content }
}

/// @inode's attributes, from the one below.
///
/// # Safety
/// @inode is one of ours, held.
pub(super) unsafe fn refresh(inode: *mut c::inode) {
    unsafe {
        let with = ram_dir(inode).map_or(null_mut(), |d| (*d.dentry()).d_inode);
        share_of(inode).steady(|| {
            let named = if later_of(inode).load(Acquire) == queue::TO_GO { null_mut() } else { lower_inode(inode) };
            lower::copy_attrs(inode, content_inode(inode), named, with)
        })
    }
}

/// The ACLs below @inode may have changed: what the VFS keeps of them with ours
/// is forgotten. After the change, so what's read since is what it is now.
///
/// # Safety
/// @inode is one of ours, held.
pub(super) unsafe fn acls_changed(inode: *mut c::inode) {
    unsafe { c::forget_all_cached_acls(inode) }
}

/// The hash's test, of an inode of ours: whether it's over @lower.
unsafe extern "C" fn is_over(inode: *mut c::inode, lower: *mut c_void) -> c_int {
    (unsafe { lower_inode(inode) } == lower.cast()) as c_int
}

impl PavoInode {
    /// The inode over @lower, which the caller holds: there already, or made.
    pub(super) fn get(sb: &SuperBlock<PavoFs>, lower: *mut c::inode) -> Result<RefGuard<Self>, Errno> {
        // one mounted under ours has a superblock of its own, and isn't
        // reached; and casefolding would need ours to fold names as it does
        if unsafe { (*lower).i_flags } & c::S_CASEFOLD != 0 {
            return Err(Errno::EREMOTE);
        }

        let hash = lower as usize as u64;
        if let Some(found) = Self::find(sb, lower) {
            return Ok(found);
        }

        // given back by evict(), whether or not this one is the one used
        unsafe { c::ihold(lower) };
        let held = NonNull::new(lower).expect("an inode");
        let Some(mut new) = NewInode::<PavoInode>::alloc_uncached(sb, Flags::empty(), pin_init!(PavoInode::<New> {
            v <- VfsInode::new(sb, Flags::empty()),
            lower: AtomicPtr::new(held.as_ptr()),
            ram_dir: ram::Slot::new(null_mut()),
            content: content::Slot::new(null_mut()),
            pin: AtomicUsize::new(ram::NOWHERE),
            class: AtomicU64::new(0),
            groups: [AtomicU64::new(0), AtomicU64::new(0)],
            maps: content::Maps::new(),
            readers: AtomicU32::new(0),
            later: AtomicU8::new(0),
            pending: AtomicU32::new(0),
            share: Share::new(),
        }? Errno)) else {
            unsafe { c::iput(lower) };
            return Err(Errno::ENOMEM);
        };
        let in_ram = sb.data().ram.as_ref().is_some_and(|ram| unsafe { (*lower).i_sb } == ram.mnt.sb());
        new.fill(lower, if in_ram { sb.data().ram.as_ref().map_or(ram::INO, |ram| ram.ino) } else { 0 });
        if !in_ram && sb.data().queue.is_some() {
            let kept = unsafe { c::rust_pavo_ino(lower, null_mut()) };
            if kept != 0 {
                new.v.set_ino(kept);
            }
        }
        let inode = new.insert(hash, is_over, lower.cast())?;
        // What fill() copied may have been changed through the one before, till
        // that was gone, as it has to be for this one to be found
        unsafe {
            let ours = core::ptr::from_ref(&*inode).cast_mut().cast();
            refresh(ours);
            if !(*lower).i_acl.is_null() {
                c::forget_cached_acl(ours, AclType::Access as i32);
            }
        }
        Ok(inode)
    }

    /// The one over @lower, if it's in memory.
    pub(super) fn find(sb: &SuperBlock<PavoFs>, lower: *mut c::inode) -> Option<RefGuard<Self>> {
        let found = unsafe { c::ilookup5(sb.as_ptr(), lower as usize as _, Some(is_over), lower.cast()) };
        // SAFETY: ilookup5()'s reference
        NonNull::new(found).map(|found| unsafe { RefGuard::adopt(found.cast::<PavoInode>().as_ref()) })
    }

    /// The VFS's last use of it.
    pub(super) fn evict(&self) {
        self.vfs().truncate_pages_final();
        self.vfs().clear();
        unsafe {
            share::evicted(self.vfs().as_ptr(), &self.share);
            ram::free_slot(&self.ram_dir);
            content::free_slot(&self.content);
            c::iput(self.lower.load(Relaxed))
        }
    }
}

impl PavoInode<New> {
    /// Made what @lower is, before anything else can find it.
    /// Its number has @ino_bits set.
    fn fill(&mut self, lower: *mut c::inode, ino_bits: u64) {
        let v = &mut self.v;
        unsafe {
            v.set_ino((*lower).i_ino as u64 | ino_bits);
            (*v.as_ptr()).i_blkbits = (*lower).i_blkbits;
            (*v.as_ptr()).i_rdev = (*lower).i_rdev;
            lower::copy_attrs(v.as_ptr(), lower, lower, null_mut());
        }
        unsafe { v.no_acl_as(lower) };

        let mode = v.mode();
        // SAFETY: tables of ours, for inodes of ours
        unsafe {
            if mode.is_dir() {
                v.set_op_tables(&DIR_INODE_OPS, &file::DIR_OPS);
            } else if mode.0 as u32 & c::S_IFMT == c::S_IFLNK {
                v.set_op_tables(&SYMLINK_INODE_OPS, &file::FILE_OPS);
                // one short enough to be in the inode below, which is held,
                // is followed without a call
                #[cfg(linux_ge = "7.0")]
                { (*v.as_ptr()).__bindgen_anon_5.i_link = (*lower).__bindgen_anon_5.i_link }
                #[cfg(not(linux_ge = "7.0"))]
                c::rust_same_link(v.as_ptr(), lower);
            } else {
                v.set_op_tables(&FILE_INODE_OPS, &file::FILE_OPS);
                if !mode.is_reg() {
                    v.init_special();
                }
            }
        }
    }
}

// ── The operations ───────────────────────────────────────────────────────

crate::vfs_ops! {
    /// inode_operations for an inode over another. The bodies here are for
    /// every kind; a directory's are its table's.
    pub(crate) trait StackInodeOps for c::inode_operations, StackInodeVTable<T: StackInodeOps> = T;

    fn getattr(_idmap: RawIdmap, path: *const c::path, stat: &mut c::kstat, request_mask: u32, flags: u32)
        -> Result<(), Errno>
    {
        unsafe { getattr((*path).dentry, stat, request_mask, flags) }
    };
    fn setattr(idmap: RawIdmap, dentry: *mut c::dentry, attr: *mut c::iattr) -> Result<(), Errno>
    {
        unsafe { setattr(idmap, dentry, &mut *attr) }
    };
    fn listxattr(dentry: *mut c::dentry, buf: *mut c_char, size: usize) -> isize
    {
        // as the caller, who may not be shown all there are
        unsafe { super::xattr::list(content(dentry), buf, size) }
    };
    fn get_inode_acl(inode: *mut c::inode, ty: i32, rcu: bool) -> *mut c::posix_acl
    {
        // The VFS keeps it with our inode, till acls_changed()
        if rcu {
            return err_ptr_of(Errno::ECHILD);
        }
        unsafe { c::get_inode_acl(content_inode(inode), ty).cast() }
    };
    fn set_acl(_idmap: RawIdmap, dentry: *mut c::dentry, acl: *mut c::posix_acl, ty: i32) -> Result<(), Errno>
    {
        unsafe { set_acl(dentry, acl, ty) }
    };
    fn fileattr_get(dentry: *mut c::dentry, fa: &mut c::file_kattr) -> Result<(), Errno>
    {
        ret_to_result_void(unsafe { c::vfs_fileattr_get(content(dentry), fa) })
    };
    fn fileattr_set(_idmap: RawIdmap, dentry: *mut c::dentry, fa: &mut c::file_kattr) -> Result<(), Errno>
    {
        unsafe {
            let inode = (*dentry).d_inode;
            // with some flags, nothing can be named or made there after
            if let Some(q) = &fs_of(inode).queue {
                q.settle_locked(dentry, null_mut()).map_err(|e| if e == Errno::ESTALE { Errno::EBUSY } else { e })?;
                if (*inode).i_mode as u32 & c::S_IFMT == c::S_IFDIR {
                    q.finish_in(inode)?;
                }
            }
            let _write = fs_of(inode).mnt_of(content(dentry)).want_write()?;
            let ret = c::vfs_fileattr_set(no_idmap(), content(dentry), fa);
            refresh(inode);
            ret_to_result_void(ret)
        }
    };
    #[cfg(not(linux_ge = "7.0"))]
    fn update_time(inode: *mut c::inode, times: i32) -> Result<(), Errno>
    {
        // as below: times is what it's called for, S_ATIME and the others
        if times as u32 == c::fs_update_time_FS_UPD_ATIME {
            unsafe {
                lower::update_atime(content_inode(inode));
                refresh(inode);
            }
        }
        Ok(())
    };
    #[cfg(linux_ge = "7.0")]
    fn update_time(inode: *mut c::inode, ty: u32, flags: u32) -> Result<(), Errno>
    {
        // ctime and mtime change below, with the data
        if ty != c::fs_update_time_FS_UPD_ATIME {
            return Ok(());
        }
        if flags & c::IOCB_NOWAIT as u32 != 0 {
            return Err(Errno::EAGAIN);
        }
        unsafe {
            lower::update_atime(content_inode(inode));
            refresh(inode);
        }
        Ok(())
    };

    fn fiemap(inode: *mut c::inode, info: *mut c::fiemap_extent_info, start: u64, len: u64)
        -> Result<(), Errno>;
    fn get_link(dentry: *mut c::dentry, inode: *mut c::inode, done: *mut c::delayed_call) -> *const c_char;

    fn lookup(dir: *mut c::inode, dentry: *mut c::dentry, _flags: u32) -> *mut c::dentry;
    #[cfg(linux_ge = "7.3")]
    fn create(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t) -> Result<(), Errno>;
    #[cfg(not(linux_ge = "7.3"))]
    fn create(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t) -> Result<(), Errno>
        => from (idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t, _excl: bool) { (idmap, dir, dentry, mode) };
    fn link(old: *mut c::dentry, dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno>;
    fn unlink(dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno>;
    fn symlink(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, target: &core::ffi::CStr)
        -> Result<(), Errno>;
    fn mkdir(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t) -> Result<(), Errno>;
    fn rmdir(dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno>;
    fn mknod(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t, dev: dev_t)
        -> Result<(), Errno>;
    fn rename(_idmap: RawIdmap, old_dir: *mut c::inode, old: *mut c::dentry, new_dir: *mut c::inode,
              new: *mut c::dentry, flags: u32) -> Result<(), Errno>;
    fn tmpfile(_idmap: RawIdmap, dir: *mut c::inode, file: *mut c::file, mode: umode_t) -> Result<(), Errno>;
}

/// stat(2)'s, from below: it alone knows a creation time, its blocks once
/// allocated, and what a mapping changed. The device is ours.
///
/// # Safety
/// @dentry is one of ours, held.
unsafe fn getattr(dentry: *mut c::dentry, stat: &mut c::kstat, request_mask: u32, flags: u32) -> Result<(), Errno> {
    unsafe {
        let inode = (*dentry).d_inode;
        let (fs, below) = (fs_of(inode), content(dentry));
        share_of(inode).steady(|| {
            ret_to_result_void(c::vfs_getattr_nosec(&fs.mnt_of(below).path(below), stat, request_mask, flags))
        })?;
        stat.dev = (*(*inode).i_sb).s_dev;
        if fs.in_ram(below) {
            // a huge page to the tmpfs, and programs that make a buffer of that size
            // copy everything once more
            stat.blksize = (*(*inode).i_sb).s_blocksize as u32;
        }
        if request_mask & c::STATX_BTIME != 0 && (*inode).i_mode as u32 & c::S_IFMT == c::S_IFREG {
            // when it was made, wherever it has been since
            if fs.in_ram(lower_dentry(dentry)) {
                if below != lower_dentry(dentry) {
                    stat.btime = content::btime(fs, lower_dentry(dentry))?;
                }
            } else if fs.queue.is_some() {
                c::rust_pavo_ino((*below).d_inode, &mut stat.btime);
            }
        }
        // the name's, which stays when the contents move
        stat.ino = (*inode).i_ino as u64;
        if fs.in_ram(lower_dentry(dentry)) || later_of(inode).load(Acquire) == queue::TO_GO {
            stat.nlink = (*inode).__bindgen_anon_1.i_nlink;
        } else if let Some(d) = ram_dir(inode) {
            let with = (*d.dentry()).d_inode;
            stat.mtime = lower::later(stat.mtime, c::inode_get_mtime(with));
            stat.ctime = lower::later(stat.ctime, c::inode_get_ctime(with));
            stat.nlink = lower::both_nlink(stat.nlink, (*with).__bindgen_anon_1.i_nlink);
        }
    }
    Ok(())
}

/// @attr's changes, checked here for the caller, made below.
///
/// # Safety
/// @dentry is one of ours, held, its inode locked: the VFS's.
unsafe fn setattr(idmap: RawIdmap, dentry: *mut c::dentry, attr: &mut c::iattr) -> Result<(), Errno> {
    unsafe {
        ret_to_result_void(c::setattr_prepare(idmap, dentry, core::ptr::from_mut(attr).cast()))?;

        let inode = (*dentry).d_inode;
        if attr.ia_valid & c::ATTR_SIZE != 0 {
            share::own(inode, dentry, true)?;
        }
        let lower = content_inode(inode);
        let mut attr = core::ptr::read(attr);
        // the VFS has made a mode of these; below, it does again, and takes
        // one or the other
        if attr.ia_valid & (c::ATTR_KILL_SUID | c::ATTR_KILL_SGID) != 0 {
            attr.ia_valid &= !c::ATTR_MODE;
        }
        // the file is ours; and no O_TRUNC goes below, which ATTR_OPEN would
        // say had
        attr.ia_valid &= !(c::ATTR_FILE | c::ATTR_OPEN);

        let fs = fs_of(inode);
        let write = fs.mnt_of(content(dentry)).want_write()?;
        let size = attr.ia_valid & c::ATTR_SIZE != 0;
        if size {
            // ETXTBSY for one that's being run from below
            ret_to_result_void(c::get_write_access(lower))?;
        }
        c::inode_lock(lower);
        let ret = c::notify_change(no_idmap(), content(dentry), (&raw mut attr).cast(), null_mut());
        c::inode_unlock(lower);
        if size {
            c::put_write_access(lower);
        }
        // one filesystem's at a time: what follows takes the other's
        drop(write);
        let ret = ret_to_result_void(ret).and_then(|()| {
            let (Some(ram), Some(d)) = (&fs.ram, ram_dir(inode)) else { return Ok(()) };
            lower::copy_attrs(inode, lower, lower, null_mut());
            ram::inherit(&ram.mnt, d, inode)?;
            // the times it's given are those of both
            attr.ia_valid &= c::ATTR_ATIME | c::ATTR_ATIME_SET | c::ATTR_MTIME | c::ATTR_MTIME_SET;
            if attr.ia_valid == 0 {
                return Ok(());
            }
            attr.ia_valid |= c::ATTR_FORCE;
            let _mounter = ram.mnt.as_mounter();
            lower::change(&ram.mnt, d.dentry(), &mut attr)
        });
        refresh(inode);
        if size && ret.is_ok() {
            content::grown(fs, inode, lower_dentry(dentry));
        }
        // a mode is part of an ACL
        acls_changed(inode);
        ret
    }
}

/// # Safety
/// @dentry is one of ours, held; @acl an ACL, or NULL.
unsafe fn set_acl(dentry: *mut c::dentry, acl: *mut c::posix_acl, ty: i32) -> Result<(), Errno> {
    let name = if ty == AclType::Access as i32 {
        c"system.posix_acl_access"
    } else {
        c"system.posix_acl_default"
    }.as_ptr().cast();

    unsafe {
        let inode = (*dentry).d_inode;
        let fs = fs_of(inode);
        content::cap(fs, inode, lower_dentry(dentry), i64::MAX)?;
        let lower = content(dentry);
        let write = fs.mnt_of(lower).want_write()?;
        let ret = if acl.is_null() {
            c::vfs_remove_acl(no_idmap(), lower, name)
        } else {
            c::vfs_set_acl(no_idmap(), lower, name, acl.cast())
        };
        drop(write);
        acls_changed(inode);
        if let (0, Some(ram), Some(d)) = (ret, &fs.ram, ram_dir(inode)) {
            ram::inherit(&ram.mnt, d, inode)?;
        }
        refresh(inode);
        ret_to_result_void(ret)
    }
}

pub(super) struct FileInodeOps;
pub(super) struct SymlinkOps;

#[vtable]
impl StackInodeOps for FileInodeOps {
    fn fiemap(inode: *mut c::inode, info: *mut c::fiemap_extent_info, start: u64, len: u64) -> Result<(), Errno> {
        unsafe {
            let lower = content_inode(inode);
            let fiemap = (*(*lower).i_op).fiemap.ok_or(Errno::EOPNOTSUPP)?;
            ret_to_result_void(fiemap(lower, info, start, len))
        }
    }
}

#[vtable]
impl StackInodeOps for SymlinkOps {
    fn get_link(dentry: *mut c::dentry, _inode: *mut c::inode, done: *mut c::delayed_call) -> *const c_char {
        // an RCU walk, which mustn't block
        if dentry.is_null() {
            return err_ptr_of::<c_char, _>(Errno::ECHILD);
        }
        unsafe { c::vfs_get_link(lower_dentry(dentry), done) }
    }
}

static DIR_INODE_OPS: CStatic<c::inode_operations, dir::DirOps> = StackInodeVTable::<dir::DirOps>::STATIC;
static FILE_INODE_OPS: CStatic<c::inode_operations, FileInodeOps> = StackInodeVTable::<FileInodeOps>::STATIC;
static SYMLINK_INODE_OPS: CStatic<c::inode_operations, SymlinkOps> = StackInodeVTable::<SymlinkOps>::STATIC;
