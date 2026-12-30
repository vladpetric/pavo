// SPDX-License-Identifier: GPL-2.0

//! What's in RAM and isn't ignored any more, moved below: when a mount gets
//! another table. Git cares about it from then on, so it has to be there after
//! a crash; when resettle() is done it is, but for what it says.
//!
//! A file is moved as a rename to a name that isn't ignored moves it, but that
//! the name stays. A directory in RAM gets one below in its place, and is that
//! one's RamDir from then on: so what's in it is still ignored, or is moved in
//! turn. Nothing is made meanwhile by the old table: whoever makes a name reads
//! the table till it's there.
//!
//! Not moved, and counted: a file that's mapped to be written to, or has several
//! names, and what there's no room for.

use core::ptr::NonNull;
use core::sync::atomic::Ordering::*;

use crate::c;
use crate::os::lower::{self, Creating, LowerRef};
use crate::os::super_block::SuperBlock;
use crate::posix::mode::umode_t;
use crate::util::alloc::Vec;
use crate::util::errno::Errno;

use super::content::{copy_meta, settle};
use super::inode::{rebase, refresh};
use super::ram::{self, names, ram_dir, warn, PathBuf, Ram};
use super::spill::name;
use super::{lower_dentry, PavoFs};

/// A directory's inode, held.
struct Held(NonNull<c::inode>);

impl Drop for Held {
    fn drop(&mut self) {
        unsafe { c::iput(self.0.as_ptr()) }
    }
}

/// An inode's lock.
struct Lock(*mut c::inode);

impl Lock {
    /// # Safety
    /// @inode is held for as long, and locks are taken from the root down.
    unsafe fn new(inode: *mut c::inode) -> Self {
        unsafe { c::inode_lock(inode) };
        Lock(inode)
    }

    /// Of a directory something in which is locked next.
    ///
    /// # Safety
    /// As new()'s.
    unsafe fn parent(dir: *mut c::inode) -> Self {
        unsafe { c::rust_inode_lock_parent(dir) };
        Lock(dir)
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { c::inode_unlock(self.0) }
    }
}

/// All that's in RAM of @sb's and that its table doesn't say is ignored, moved
/// below, and on disk. How many couldn't be.
pub(super) fn resettle(sb: &SuperBlock<PavoFs>, ram: &Ram) -> Result<usize, Errno> {
    let fs = sb.data();
    let mut left: Vec<Held> = Vec::new();
    ram.each_dir(|dir| {
        unsafe { c::ihold(dir) };
        left.push(Held(NonNull::new(dir).expect("an inode")))
    })?;

    let (mut moved, mut failed, mut why) = (0usize, 0usize, None);
    while let Some(dir) = left.pop() {
        let Some(d) = (unsafe { ram_dir(dir.0.as_ptr()) }) else { continue };
        // one that's removed meanwhile had nothing left in it, whatever fails for that
        let removed = || unsafe { (*(*d.dentry()).d_inode).i_flags } & c::S_DEAD != 0;
        let entries = match unsafe { names(&ram.mnt, d.dentry()) } {
            Err(_) if removed() => continue,
            r => r?,
        };
        for e in entries.iter() {
            match unsafe { one(sb, fs, ram, dir.0.as_ptr(), &e.name) } {
                Ok(None) => {}
                Ok(Some(made)) => {
                    moved += 1;
                    if let Some(made) = made {
                        left.push(made)?;
                    }
                }
                Err(_) if removed() => break,
                Err(e) => {
                    failed += 1;
                    why.get_or_insert(e);
                }
            }
            unsafe { c::bch2_cond_resched() };
        }
    }
    if moved != 0 {
        fs.lower.sync()?;
    }
    if let Some(e) = why {
        warn(format_args!("{failed} files that aren't ignored any more are still only in RAM: {}", e.to_errno()));
    }
    Ok(failed)
}

/// The dentry of ours for the directory @dir, by the path of the one below: it
/// may not be in memory, though its inode is.
unsafe fn dentry_for(sb: &SuperBlock<PavoFs>, dir: *mut c::inode) -> Result<LowerRef, Errno> {
    unsafe {
        let (mut root, mut buf) = (PathBuf::new()?, PathBuf::new()?);
        let top = root.path(sb.data().lower.root())?.len();
        let d = ram_dir(dir).ok_or(Errno::ESTALE)?;
        let mut at = LowerRef::get((*sb.as_ptr()).s_root);
        for part in buf.path(d.below())?[top..].split(|c| *c == b'/').filter(|p| !p.is_empty()) {
            at = LowerRef::lookup(at.as_ptr(), &name(part))?;
            if at.inode().is_null() {
                return Err(Errno::ESTALE);
            }
        }
        if at.inode() == dir { Ok(at) } else { Err(Errno::ESTALE) }
    }
}

/// The name @entry in @dir's RamDir moved below, if it isn't ignored: None if it
/// is, or isn't there any more; with the directory it is, if it's one.
///
/// # Safety
/// @dir is an inode of ours, held.
unsafe fn one(sb: &SuperBlock<PavoFs>, fs: &PavoFs, ram: &Ram, dir: *mut c::inode, entry: &[u8])
    -> Result<Option<Option<Held>>, Errno>
{
    unsafe {
        let parent = dentry_for(sb, dir)?;
        let child = LowerRef::lookup(parent.as_ptr(), &name(entry))?;
        let inode = child.inode();
        if inode.is_null() {
            return Ok(None);
        }

        let _dir_lock = Lock::parent(dir);
        let _lock = Lock::new(inode);
        let c = child.as_ptr();
        // another may have moved or removed it, before the locks
        if (*c).d_parent != parent.as_ptr() || (*c).d_hash.pprev.is_null() || (*c).d_inode != inode || !fs.in_ram(lower_dentry(c)) ||
            fs.in_ram(lower_dentry(parent.as_ptr()))
        {
            return Ok(None);
        }
        let table = ram.table.read();
        if fs.ignored_as(&table, c, c) {
            return Ok(None);
        }

        let made = match (*inode).i_mode as u32 & c::S_IFMT {
            c::S_IFREG => {
                settle(fs, c, c, fs.below(parent.as_ptr()), true)?;
                None
            }
            c::S_IFDIR => {
                directory(fs, ram, parent.as_ptr(), c)?;
                c::ihold(inode);
                Some(Held(NonNull::new(inode).expect("an inode")))
            }
            _ => {
                other(fs, parent.as_ptr(), c)?;
                None
            }
        };
        refresh(inode);
        refresh(dir);
        Ok(Some(made))
    }
}

/// The directory @d, in RAM, in a @parent that's below: one made there in its
/// place, whose RamDir it is.
///
/// # Safety
/// Both are ours, their inodes locked.
unsafe fn directory(fs: &PavoFs, ram: &Ram, parent: *mut c::dentry, d: *mut c::dentry) -> Result<(), Errno> {
    unsafe {
        let inode = (*d).d_inode;
        let was = LowerRef::get(lower_dentry(d));
        let _mounter = fs.lower.as_mounter();
        let home = fs.below(parent);
        let new = Creating::start(home.mnt, home.dir, &(*d).__bindgen_anon_1.d_name)?.mkdir(umode_t(0o700))?;
        let done = copy_meta(was.as_ptr(), home.mnt, new.as_ptr(), None)
            .and_then(|()| ram.adopt(inode, fs.home_of(parent, was.as_ptr())?.dir, &was, &new));
        if let Err(e) = done {
            let _ = lower::remove(home.mnt, home.dir, new.as_ptr(), true);
            return Err(e);
        }
        // the RamDir holds what was below, for who reads it without a lock
        let old = super::inode::lower_inode(inode);
        // It keeps its number, as who walks it may look twice whether it's the same:
        // nothing else gets that, as the RamDir holds what had it, and our inode
        // stays in memory for as long
        ram.dir_moved.store(true, Release);
        rebase(inode, new.inode(), true);
        c::iput(old);
        drop(super::dir::replace(d, new));
        ram.inherited(inode);
        Ok(())
    }
}

/// @d, neither a file nor a directory, in RAM: made again below. Our inode for it
/// goes with the name in RAM, and who looks it up gets another.
///
/// # Safety
/// As directory()'s.
unsafe fn other(fs: &PavoFs, parent: *mut c::dentry, d: *mut c::dentry) -> Result<(), Errno> {
    unsafe {
        let was = LowerRef::get(lower_dentry(d));
        let inode = was.inode();
        if (*inode).__bindgen_anon_1.i_nlink != 1 {
            return Err(Errno::EMLINK);
        }
        let _mounter = fs.lower.as_mounter();
        let home = fs.below(parent);
        let start = || Creating::start(home.mnt, home.dir, &(*d).__bindgen_anon_1.d_name);
        let new = if (*inode).i_mode as u32 & c::S_IFMT == c::S_IFLNK {
            lower::with_link(was.as_ptr(), |target| start()?.symlink(target))?
        } else {
            start()?.mknod(umode_t((*inode).i_mode), (*inode).i_rdev)?
        };
        let from = fs.home_of(parent, was.as_ptr())?;
        copy_meta(was.as_ptr(), home.mnt, new.as_ptr(), None)?;
        lower::remove(from.mnt, from.dir, was.as_ptr(), false)?;
        c::d_drop(d);
        Ok(())
    }
}
