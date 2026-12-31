// SPDX-License-Identifier: GPL-2.0

//! Contents apart from their name. A file's are where its name is, until they
//! are moved: a file in RAM that has no room to grow goes on in one below that
//! has no name, its name staying in the tmpfs. That one has all but the name
//! and the link count: data, attributes, xattrs. It's an O_TMPFILE, so a crash
//! or the last close of a deleted file frees it, and it's linked where it
//! belongs if it gets a name below after all.
//!
//! They are moved with our inode locked, which every write holds. Readers
//! don't: they are counted in our inode, and the pages in RAM are freed when
//! there are none. Nobody waits for that: a reader may want memory, which there
//! may be none of till the worker frees some, of other files. A shared mapping that
//! can be written is of the old file for good, so a file with one can't be moved.

use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, Ordering::*};

use crate::c;
use crate::os::lower::{self, no_idmap, Creating, LowerFile, LowerMnt, LowerRef};
use crate::os::posix_acl::{AclType, PosixAcl};
use crate::util::alloc::{kbox_new, KBox, Vec};
use crate::util::errno::{errptr_to_result, loff_to_result, ret_to_result_void, Errno};

use super::inode::{content_slot, later_of, lower_inode, maps_of, readers_of, refresh};
use super::ram::{self, Home};
use super::{lower_dentry, share, PavoFs};

pub(super) struct Content {
    file: LowerFile,
    /// What was below its name and our inode before they got a name below,
    /// kept for who found them there with no lock
    was:  AtomicPtr<c::dentry>,
}

impl Drop for Content {
    fn drop(&mut self) {
        if let Some(was) = NonNull::new(*self.was.get_mut()) {
            // the dentry holds its inode, but our inode had a reference too
            unsafe {
                let inode = (*was.as_ptr()).d_inode;
                drop(LowerRef::adopt(was));
                c::iput(inode);
            }
        }
    }
}

/// Our inode's pointer to its contents, if they were moved. Set once.
pub(super) type Slot = AtomicPtr<Content>;

/// # Safety
/// The slot's inode is being evicted.
pub(super) unsafe fn free_slot(slot: &Slot) {
    if let Some(d) = NonNull::new(slot.swap(null_mut(), AcqRel)) {
        drop(unsafe { KBox::from_raw(d.as_ptr()) });
    }
}

/// What has the contents and attributes of @dentry's file: a dentry below.
///
/// # Safety
/// @dentry is ours, held, with an inode.
pub(super) unsafe fn content(dentry: *mut c::dentry) -> *mut c::dentry {
    unsafe {
        match content_slot((*dentry).d_inode).load(Acquire).as_ref() {
            Some(moved) => moved.dentry(),
            None        => lower_dentry(dentry),
        }
    }
}

/// The inode of content().
///
/// # Safety
/// @inode is ours, held.
pub(super) unsafe fn content_inode(inode: *mut c::inode) -> *mut c::inode {
    unsafe {
        match content_slot(inode).load(Acquire).as_ref() {
            Some(moved) => (*moved.dentry()).d_inode,
            None        => lower_inode(inode),
        }
    }
}

impl Content {
    pub(super) fn dentry(&self) -> *mut c::dentry {
        unsafe { crate::os::file::File::from_raw(self.file.as_ptr()) }.dentry()
    }
}

/// A read of a file's contents, which stay where they were found until it
/// drops.
pub(super) struct Reading<'a>(i32, Option<&'a AtomicU32>);

impl<'a> Reading<'a> {
    /// Of an object that the caller has a use of.
    pub(super) fn start() -> Self {
        Reading(unsafe { c::rust_pavo_read_lock() }, None)
    }

    /// Of what @inode has, its own or an object's.
    ///
    /// # Safety
    /// @inode is ours, live for 'a.
    pub(super) unsafe fn of(inode: *mut c::inode) -> Self {
        let readers = unsafe { readers_of(inode) };
        readers.fetch_add(1, SeqCst);
        // before it looks where that is: being_read()'s other half
        fence(SeqCst);
        Reading(unsafe { c::rust_pavo_read_lock() }, Some(readers))
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        unsafe { c::rust_pavo_read_unlock(self.0) }
        if let Some(readers) = self.1 {
            readers.fetch_sub(1, Release);
        }
    }
}

/// Whether somebody may be reading what @inode had before the caller changed
/// where that is. Once it's false, nobody is, or will be.
///
/// # Safety
/// @inode is ours, held.
pub(super) unsafe fn being_read(inode: *mut c::inode) -> bool {
    fence(SeqCst);
    unsafe { readers_of(inode) }.load(Acquire) != 0
}

/// Keeps shared mappings that can be written to off a file that's being moved:
/// they'd be of the old one, and what's written through them lost. The kernel's
/// own way, mapping_deny_writable(), is only good for those there are: it's our
/// file that's asked when another is made, and not the one below.
pub(super) struct Maps {
    /// Being made
    making: AtomicU32,
    moving: AtomicBool,
}

impl Maps {
    pub(super) fn new() -> Self {
        Maps { making: AtomicU32::new(0), moving: AtomicBool::new(false) }
    }

    /// @f, which makes one, when the file isn't being moved: that takes no lock
    /// that the caller has, as mmap's.
    pub(super) fn make<R>(&self, f: impl FnOnce() -> R) -> R {
        loop {
            self.making.fetch_add(1, SeqCst);
            if !self.moving.load(SeqCst) {
                break;
            }
            self.making.fetch_sub(1, SeqCst);
            unsafe { c::rust_pavo_nap() };
        }
        let r = f();
        self.making.fetch_sub(1, SeqCst);
        r
    }

    /// None is being made till this drops. Nobody may wait for readers with it: one
    /// may want the lock of mmap's that who waits here in make() has.
    fn hold(&self) -> Held<'_> {
        self.moving.store(true, SeqCst);
        unsafe { c::rust_pavo_waits(true) };
        while self.making.load(SeqCst) != 0 {
            unsafe { c::rust_pavo_nap() };
        }
        unsafe { c::rust_pavo_waits(false) };
        Held(self)
    }
}

pub(super) struct Held<'a>(&'a Maps);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.moving.store(false, SeqCst);
    }
}

/// Whether anybody has @mapping mapped, or will have by an mmap() that found it
/// before the caller moved what's there, and waited for readers.
pub(super) unsafe fn mapped(mapping: *mut c::address_space) -> bool {
    unsafe { c::rust_pavo_mapped(mapping, false) }
}

/// Nobody can write by a mapping to @mapping, what's below @inode, till
/// rust_mapping_allow_writable(); nor is one made of @inode till this drops. None
/// if somebody can.
///
/// # Safety
/// @inode is ours, held and locked.
pub(super) unsafe fn deny_writers<'a>(inode: *mut c::inode, mapping: *mut c::address_space) -> Option<Held<'a>> {
    unsafe {
        let held = maps_of(inode).hold();
        (!c::rust_pavo_mapped(mapping, true) && c::rust_mapping_deny_writable(mapping) == 0).then_some(held)
    }
}

/// The contents of the file @inode, in RAM, moved below: whether the RAM is free
/// now, or is later, if somebody reads it. EXDEV if a mapping
/// keeps them where they are; ENOSPC if there's no room there either.
///
/// # Safety
/// @inode is ours, held and locked, and @from what's below it, by its name in
/// RAM. The caller has no lock of a mapping's: this writes below.
pub(super) unsafe fn overflow(fs: &PavoFs, inode: *mut c::inode, from: *mut c::dentry) -> Result<bool, Errno> {
    unsafe {
        let Some(ram) = &fs.ram else { return Err(Errno::ENOSPC) };
        if !content_slot(inode).load(Acquire).is_null() || !fs.in_ram(from) || (*inode).i_mode as u32 & c::S_IFMT != c::S_IFREG {
            return Err(Errno::ENOSPC);
        }
        // from here on nobody can make a mapping to write to, if nobody has, till
        // it would be of the new one
        let mapping = (*(*from).d_inode).i_mapping;
        let Some(held) = deny_writers(inode, mapping) else { return Err(Errno::EXDEV) };
        // one that's to settle is made where it will be
        let near = if later_of(inode).load(Acquire) == super::queue::TO_SETTLE { directory_of(inode) } else { None };
        let moved = copy(&ram.mnt, from, inode, &fs.lower, near.as_ref().map(|d| lower_dentry(d.as_ptr())).filter(|d| !fs.in_ram(*d))).and_then(|(old, new)| {
            Ok((old, kbox_new(Content { file: new, was: AtomicPtr::new(null_mut()) })?, share::new_left()?))
        });
        let (old, new, left) = match moved {
            Ok(moved) => moved,
            Err(e) => {
                c::rust_mapping_allow_writable(mapping);
                return Err(e);
            }
        };
        // Found through our inode alone, from here on. But not one that's been
        // deleted: who has it open holds the inode, and it goes with them
        if (*inode).__bindgen_anon_1.i_nlink != 0 {
            if let Err(e) = ram.pin(inode) {
                c::rust_mapping_allow_writable(mapping);
                return Err(e);
            }
        }
        content_slot(inode).store(KBox::into_raw(new), Release);
        drop(held);
        refresh(inode);
        Ok(share::disown(inode, old, left))
    }
}

/// The pages of @old, a file in RAM of @ram's that nobody reads any more, freed:
/// whether they are.
///
/// # Safety
/// It's what a file of ours had that has its data elsewhere now.
pub(super) unsafe fn free_pages(ram: &ram::Ram, old: *mut c::file) -> bool {
    unsafe {
        // one that was written to for the first time, mostly
        if (*(*old).f_inode).i_blocks == 0 {
            return true;
        }
        // One that only reads a mapping of it goes on seeing the old pages:
        // kept, then, till our inode goes
        if mapped((*(*old).f_inode).i_mapping) {
            return false;
        }
        let mode = c::FALLOC_FL_PUNCH_HOLE | c::FALLOC_FL_KEEP_SIZE;
        let _mounter = ram.mnt.as_mounter();
        // if it fails, they're freed later
        c::vfs_fallocate(old, mode as i32, 0, i64::MAX & !(c::PAGE_SIZE as i64 - 1)) == 0
    }
}

/// The file @old, in RAM, given the name @new below, which isn't ignored: it's
/// on disk before it has it, and replaces what has it in one step. Then its
/// name in RAM is removed. EXDEV if it can't be moved.
///
/// # Safety
/// rename()'s: ours, both directories and @old's inode locked; @home is where
/// a file goes that is @new.
/// Not @durable, it's on disk when others are that are made there, and looks as
/// it did: its number and ctime stay.
pub(super) unsafe fn settle(fs: &PavoFs, old: *mut c::dentry, new: *mut c::dentry, home: Home<'_>, durable: bool)
    -> Result<(), Errno>
{
    unsafe {
        let inode = (*old).d_inode;
        // another name of it would be left in RAM
        if (*inode).i_mode as u32 & c::S_IFMT != c::S_IFREG || (*inode).__bindgen_anon_1.i_nlink != 1 {
            return Err(Errno::EXDEV);
        }
        let ctime = c::inode_get_ctime(inode);
        if fs.in_ram(content(old)) {
            overflow(fs, inode, lower_dentry(old))?;
        } else {
            share::own_locked(inode, old)?;
        }
        let moved = &*content_slot(inode).load(Acquire);

        // The file is the caller's or not, but the VFS has let it be moved
        let _mounter = home.mnt.as_mounter();
        if durable {
            ret_to_result_void(c::vfs_fsync(moved.file.as_ptr(), 0))?;
        } else {
            // one that has no xattrs gives it another number, some day
            let _ = c::rust_pavo_keep_ino(moved.dentry(), (*inode).i_ino as u64, btime(fs, lower_dentry(old))?);
        }
        let name = *crate::os::dentry::d_name(new);
        let onto = NonNull::new((*new).d_inode).map(|_| lower_dentry(new)).filter(|d| !fs.in_ram(*d));
        let link = |name: &c::qstr| Creating::start(home.mnt, home.dir, name)?.link(moved.dentry());
        let named = if onto.is_none() {
            link(&name)?
        } else {
            // nothing sees this name but a crash
            let mut tmp = ram::Name::new();
            tmp.number(".pavo.", (*(*moved.dentry()).d_inode).i_ino as u64)?;
            let named = link(&crate::os::dentry::qstr(tmp.as_os_str()))?;
            if let Err(e) = lower::rename(home.mnt, home.dir, named.as_ptr(), home.dir, &name, 0) {
                let _ = lower::remove(home.mnt, home.dir, named.as_ptr(), false);
                c::rust_make_linkable((*moved.dentry()).d_inode);
                return Err(e);
            }
            named
        };

        // From here it's done, whatever happens: the name in RAM is one that
        // the VFS is about to forget
        let from = fs.home_of((*old).d_parent, lower_dentry(old))?;
        if let Err(e) = lower::remove(from.mnt, from.dir, lower_dentry(old), false) {
            ram::warn(format_args!("a moved file's old name stays in RAM: {}", e.to_errno()));
        }
        if !durable {
            let below = (*moved.dentry()).d_inode;
            c::rust_pavo_set_times(below, c::inode_get_mtime(below), ctime);
        }
        later_of(inode).store(0, Release);
        super::inode::rebase(inode, (*moved.dentry()).d_inode, !durable);
        moved.was.store(super::dir::replace(old, named).into_raw(), Release);
        // found below, now
        if let Some(ram) = &fs.ram {
            ram.unpin(inode);
        }
        Ok(())
    }
}

/// The directory of ours that @inode has a name in.
///
/// # Safety
/// @inode is ours, held.
unsafe fn directory_of(inode: *mut c::inode) -> Option<LowerRef> {
    unsafe {
        let name = LowerRef::adopt(NonNull::new(c::d_find_any_alias(inode))?);
        Some(LowerRef::adopt(NonNull::new(c::dget_parent(name.as_ptr()))?))
    }
}

/// A copy of the file @from, on @mnt, with no name, on @to, in the directory @near
/// there: both, open. Its
/// contents are those of @ours, the inode of ours over it, which may share them,
/// if that isn't NULL.
///
/// # Safety
/// @from is a regular file's, held, that nobody writes to, and @ours too.
pub(super) unsafe fn copy(mnt: &LowerMnt, from: *mut c::dentry, ours: *mut c::inode, to: &LowerMnt, near: Option<*mut c::dentry>)
    -> Result<(LowerFile, LowerFile), Errno>
{
    unsafe {
        let _mounter = to.as_mounter();
        let new = lower::tmpfile_in(to, near.unwrap_or(to.root()))?;
        Ok((copy_to(mnt, from, ours, to, &new)?, new))
    }
}

/// copy(), to @new, a file on @to that nobody else uses and has nothing in it:
/// what was read, open.
///
/// # Safety
/// copy()'s; the caller has the mounter's credentials.
pub(super) unsafe fn copy_to(mnt: &LowerMnt, from: *mut c::dentry, ours: *mut c::inode, to: &LowerMnt, new: &LowerFile)
    -> Result<LowerFile, Errno>
{
    unsafe {
        // an object's data may be moved meanwhile, by another of its files; its own
        // isn't, as it's locked
        let _reading = Reading::start();
        let data = if ours.is_null() { None } else { share::object(ours) }.map_or(from, |o| o.dentry());
        let old = lower::open(mnt, data, c::O_RDWR | c::O_LARGEFILE | c::O_NOATIME)?;

        let size = c::i_size_read((*from).d_inode);
        copy_data(old.as_ptr(), new.as_ptr(), size)?;
        copy_meta(from, to, crate::os::file::File::from_raw(new.as_ptr()).dentry(), Some(size))?;
        Ok(old)
    }
}

/// @size bytes of the file @old copied to @new, which has none there: but for
/// holes.
///
/// # Safety
/// Both are open files below, and nobody writes to @old.
pub(super) unsafe fn copy_data(old: *mut c::file, new: *mut c::file, size: i64) -> Result<(), Errno> {
    unsafe {
        let mut pos = 0;
        while pos < size {
            // ENXIO: nothing but a hole from here on
            let data = match loff_to_result(c::vfs_llseek(old, pos, c::SEEK_DATA as i32)) {
                Err(e) if e == Errno::ENXIO => break,
                r => r? as i64,
            };
            let hole = loff_to_result(c::vfs_llseek(old, data, c::SEEK_HOLE as i32))? as i64;
            pos = data;
            while pos < hole {
                // without memory if there's none, or with a little at a time
                let low = c::rust_pavo_low();
                let len = (hole - pos).min(4 << 20) as usize;
                let direct = if low { c::rust_pavo_copy_direct(old, new, pos, len) } else { 0 };
                let n = if direct > 0 { direct } else { c::vfs_copy_file_range(old, pos, new, pos, len, c::COPY_FILE_SPLICE) };
                ret_to_result_void((n as i32).min(0))?;
                if low && direct <= 0 && n > 0 {
                    ret_to_result_void(c::rust_pavo_flush(new, pos, n as usize))?;
                }
                if n == 0 {
                    return Err(Errno::EIO);
                }
                pos += n as i64;
                c::rust_pavo_got_on();
                if c::rust_pavo_killed() {
                    return Err(Errno::EINTR);
                }
            }
        }
        Ok(())
    }
}

/// All else that @from has, but its name, given to @new, on @to: owner, mode,
/// xattrs, ACLs, times, and @size.
///
/// # Safety
/// Both are held, and nobody changes them; the caller has the mounter's
/// credentials.
pub(super) unsafe fn copy_meta(from: *mut c::dentry, to: &LowerMnt, new: *mut c::dentry, size: Option<i64>)
    -> Result<(), Errno>
{
    unsafe {
        let inode = (*from).d_inode;
        let made = (*new).d_inode;
        let mut attr: c::iattr = core::mem::zeroed();
        if (*inode).i_uid.val != (*made).i_uid.val || (*inode).i_gid.val != (*made).i_gid.val {
            attr.ia_valid |= c::ATTR_UID | c::ATTR_GID;
            *attr.__bindgen_anon_1.ia_uid.as_mut() = (*inode).i_uid;
            *attr.__bindgen_anon_2.ia_gid.as_mut() = (*inode).i_gid;
        }
        // Only if it ends with a hole: ext4 takes one cut to nothing for a file
        // that's being replaced, and writes it out when it's closed
        if let Some(size) = size && size != c::i_size_read(made) {
            attr.ia_valid |= c::ATTR_SIZE;
            attr.ia_size = size;
        }
        if attr.ia_valid != 0 {
            attr.ia_valid |= c::ATTR_FORCE;
            lower::change(to, new, &mut attr)?;
        }

        let write = to.want_write()?;
        copy_xattrs(from, new)?;
        // not among the xattrs: they aren't stored as they're shown
        for (ty, name) in [(AclType::Access, c"system.posix_acl_access"), (AclType::Default, c"system.posix_acl_default")] {
            if let Some(Ok(acl)) = NonNull::new(c::get_inode_acl(inode, ty as i32)).map(errptr_to_result) {
                let acl = PosixAcl::from_raw(acl.cast());
                ret_to_result_void(c::vfs_set_acl(no_idmap(), new, name.as_ptr().cast(), acl.as_raw().cast()))?;
            } else if ty == AclType::Access && let Some(Ok(acl)) = NonNull::new(c::get_inode_acl(made, ty as i32)).map(errptr_to_result) {
                // its directory's, that @from had no more
                drop(PosixAcl::from_raw(acl.cast()));
                ret_to_result_void(c::vfs_remove_acl(no_idmap(), new, name.as_ptr().cast()))?;
            }
        }
        drop(write);

        // what changes neither of the two before: a chown drops setuid
        let mut attr: c::iattr = core::mem::zeroed();
        attr.ia_valid = c::ATTR_FORCE | c::ATTR_ATIME | c::ATTR_ATIME_SET | c::ATTR_MTIME | c::ATTR_MTIME_SET;
        // a symlink has none to change
        if (*inode).i_mode as u32 & c::S_IFMT != c::S_IFLNK {
            attr.ia_valid |= c::ATTR_MODE;
        }
        attr.ia_mode = (*inode).i_mode;
        attr.ia_atime = c::inode_get_atime(inode);
        attr.ia_mtime = c::inode_get_mtime(inode);
        lower::change(to, new, &mut attr)
    }
}

/// # Safety
/// copy_meta()'s.
unsafe fn copy_xattrs(from: *mut c::dentry, new: *mut c::dentry) -> Result<(), Errno> {
    unsafe {
        let len = c::vfs_listxattr(from, null_mut(), 0);
        if len <= 0 {
            return match Errno::from_ret(len as i64) {
                Some(e) if e != Errno::EOPNOTSUPP => Err(e),
                _ => Ok(()),
            };
        }
        let mut list = Vec::from_elem(0u8, len as usize)?;
        let len = c::vfs_listxattr(from, list.as_mut_ptr().cast(), list.len());
        ret_to_result_void((len as i32).min(0))?;
        let mut value: Vec<u8> = Vec::new();
        for name in list[..len as usize].split_inclusive(|b| *b == 0) {
            // an ACL has been copied; SELinux's label is by where a file is, and the
            // filesystem there gives it one
            if name.starts_with(b"system.posix_acl_") || name == b"security.selinux\0" {
                continue;
            }
            let name = name.as_ptr().cast();
            let len = c::vfs_getxattr(no_idmap(), from, name, null_mut(), 0);
            ret_to_result_void((len as i32).min(0))?;
            if value.len() < len as usize {
                value = Vec::from_elem(0u8, len as usize)?;
            }
            let len = c::vfs_getxattr(no_idmap(), from, name, value.as_mut_ptr().cast(), value.len());
            ret_to_result_void((len as i32).min(0))?;
            ret_to_result_void(c::vfs_setxattr(no_idmap(), new, name, value.as_ptr().cast(), len as usize, 0))?;
        }
        Ok(())
    }
}

/// When @dentry, below or in RAM, was made: 0 if it doesn't say.
///
/// # Safety
/// It's held.
pub(super) unsafe fn btime(fs: &PavoFs, dentry: *mut c::dentry) -> Result<c::timespec64, Errno> {
    unsafe {
        let mut st: c::kstat = core::mem::zeroed();
        ret_to_result_void(c::vfs_getattr_nosec(&fs.mnt_of(dentry).path(dentry), &mut st, c::STATX_BTIME, 0))?;
        Ok(st.btime)
    }
}

/// As much of a file that's to settle is in RAM: it goes on below, which says
/// then if it has no room.
pub(super) const TO_SETTLE_MAX: i64 = 256 << 10;

/// @inode, with @end for its size or more, if it's to settle and that's too much:
/// its contents moved below.
///
/// # Safety
/// As overflow()'s, @lower what's below its name.
pub(super) unsafe fn cap(fs: &PavoFs, inode: *mut c::inode, lower: *mut c::dentry, end: i64) -> Result<(), Errno> {
    unsafe {
        if end <= TO_SETTLE_MAX || later_of(inode).load(Acquire) != super::queue::TO_SETTLE || !content_slot(inode).load(Acquire).is_null() {
            return Ok(());
        }
        let mut seen = super::queue::went(fs);
        loop {
            match overflow(fs, inode, lower) {
                Err(e) if ram::is_full(e) && fs.queue.as_ref().is_some_and(|q| q.make_room(null_mut(), &mut seen)) => {}
                r => return r.map(|_| ()),
            }
        }
    }
}

/// @inode, before @len bytes at @pos of it are written: its contents go below if
/// memory goes faster than the worker makes room, as it moves nothing that's open to
/// write to. So who writes goes on as fast as the disk does. One that can't go stays.
/// It's looked at each MiB.
///
/// # Safety
/// As grown()'s.
pub(super) unsafe fn crowded(fs: &PavoFs, inode: *mut c::inode, lower: *mut c::dentry, pos: i64, len: i64) {
    unsafe {
        let end = pos.saturating_add(len);
        if pos >> 20 == end >> 20 || !c::rust_pavo_behind(len as u64) {
            return;
        }
        let size = (c::i_size_read(inode) as u64).max(end as u64);
        if fs.in_ram(lower) && content_slot(inode).load(Acquire).is_null() && share::object(inode).is_none() && room(&fs.lower) > size + HOLES {
            let _ = overflow(fs, inode, lower);
        }
    }
}

/// More of a file than this that's holes isn't for RAM: a write to a hole there
/// takes a folio as large as the file has room for, up to 2 MiB, of zeros.
const HOLES: u64 = 64 << 20;

/// Room in RAM that a file with holes leaves for others, or as much as it has.
const SPARE: u64 = 16 << 20;

/// @inode has grown, maybe by a hole: it goes below if it has too much of them,
/// or more than there's room for, or stays if it can't.
///
/// # Safety
/// @inode is ours, a regular file, held and locked, @lower what's below its
/// name, and the caller isn't Reading.
pub(super) unsafe fn grown(fs: &PavoFs, inode: *mut c::inode, lower: *mut c::dentry) {
    unsafe {
        let holes = (c::i_size_read(inode) as u64).saturating_sub((*inode).i_blocks as u64 * 512);
        // A mapping keeps it where it is: then there has to be room for what's
        // written by that, and for others
        let much = || holes > HOLES || holes != 0 && fs.ram.as_ref().is_some_and(|ram| holes + holes.min(SPARE) > room(&ram.mnt));
        if fs.in_ram(lower) && content_slot(inode).load(Acquire).is_null() && share::object(inode).is_none() && much() {
            let _ = overflow(fs, inode, lower);
        }
    }
}

/// The room left in RAM, in bytes.
pub(super) fn room(mnt: &LowerMnt) -> u64 {
    room_of(mnt).0
}

/// Whether it's less than an eighth of all there is.
pub(super) fn little_room(mnt: &LowerMnt) -> bool {
    let (left, all) = room_of(mnt);
    left < all / 8
}

pub(super) fn room_of(mnt: &LowerMnt) -> (u64, u64) {
    let mut st: c::kstatfs = unsafe { core::mem::zeroed() };
    let ret = unsafe { c::vfs_statfs(&mnt.path(mnt.root()), (&raw mut st).cast()) };
    if ret != 0 { (0, 0) } else { (st.f_bavail as u64 * st.f_bsize as u64, st.f_blocks as u64 * st.f_bsize as u64) }
}
