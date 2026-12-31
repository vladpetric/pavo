// SPDX-License-Identifier: GPL-2.0

//! Names: a directory's operations, and its dentries'.

use core::ffi::CStr;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::Ordering::*;

use cstruct_macros::vtable;

use crate::c;
use crate::os::caller::RawIdmap;
use crate::os::dentry::Dentry;
use crate::os::file::Any;
use crate::os::lower::{self, Creating, LowerRef};
use crate::os::ops::err_ptr_of;
use crate::os::super_block::SuperBlock;
use crate::os::vfs_inode;
use crate::posix::dev::dev_t;
use crate::posix::mode::umode_t;
use crate::types::CStatic;
use crate::util::errno::Errno;

use super::inode::{later_of, lower_inode, refresh, PavoInode, StackInodeOps};
use super::content::content_inode;
use super::queue::{went, TO_GO, TO_SETTLE};
use super::ram::{self, ram_dir, Home, PathBuf, Table};
use super::{content, file, fs_of, lower_dentry, PavoFs};

/// @lower put below @dentry, which is about to get its inode.
///
/// # Safety
/// @dentry is one of ours, without an inode yet or a root just made, and no
/// one else's to change.
pub(super) unsafe fn attach(dentry: *mut c::dentry, lower: LowerRef) {
    unsafe {
        debug_assert!((*dentry).d_fsdata.is_null());
        (*dentry).d_fsdata = lower.into_raw().cast();
    }
}

/// @lower put below @dentry in place of what is, which is returned: others may
/// have it still, with no lock.
///
/// # Safety
/// @dentry is ours, with an inode, and its directory is locked for writing.
pub(super) unsafe fn replace(dentry: *mut c::dentry, lower: LowerRef) -> LowerRef {
    unsafe {
        let last = core::ptr::replace(&raw mut (*dentry).d_fsdata, lower.into_raw().cast());
        LowerRef::adopt(NonNull::new(last.cast()).expect("what was below"))
    }
}

/// What's below @dentry given back.
///
/// # Safety
/// @dentry is one of ours, with no inode, and nobody else using it.
unsafe fn detach(dentry: *mut c::dentry) {
    let lower = unsafe { core::mem::replace(&mut (*dentry).d_fsdata, null_mut()) };
    if let Some(lower) = NonNull::new(lower.cast()) {
        drop(unsafe { LowerRef::adopt(lower) });
    }
}

/// A dentry losing its inode: freed, or its file deleted and nobody else
/// using it, when it stays as the name of nothing.
unsafe extern "C" fn d_iput(dentry: *mut c::dentry, inode: *mut c::inode) {
    unsafe {
        detach(dentry);
        c::iput(inode)
    }
}

pub(super) static DENTRY_OPS: CStatic<c::dentry_operations> = unsafe {
    CStatic::new(c::dentry_operations { d_iput: Some(d_iput), ..::pin_init::zeroed() })
};

fn name_of<'a>(dentry: *mut c::dentry) -> &'a c::qstr {
    // SAFETY: an op's, its directory locked, so its name stays
    unsafe { Dentry::<Any>::borrow_raw(dentry) }.qstr()
}

/// # Safety
/// @inode is one of ours, live.
unsafe fn sb_of<'a>(inode: *mut c::inode) -> &'a SuperBlock<PavoFs> {
    unsafe { SuperBlock::from_raw((*inode).i_sb) }
}

/// @dentry, in @dir, made by @make below, where place() says: given its inode,
/// over the new one.
///
/// # Safety
/// An op's: both ours, @dir locked, @dentry without an inode.
/// With a queue, it can be @later that it's below.
unsafe fn make(dir: *mut c::inode, dentry: *mut c::dentry, is_dir: bool, later: bool,
               make: impl Fn(&mut Creating<'_>) -> Result<LowerRef, Errno>) -> Result<(), Errno>
{
    unsafe {
        let fs = fs_of(dir);
        let below = fs.below((*dentry).d_parent);
        let make_in = |home: Home<'_>| make(&mut Creating::start(home.mnt, home.dir, name_of(dentry))?);
        let mut seen = went(fs);
        if let Some(q) = &fs.queue {
            q.made_way_of_dir(dir, ram::name_bytes(dentry))?;
        }
        let table = fs.ram.as_ref().map(|ram| ram.table.read());
        let mut home = fs.place(table.as_deref(), dentry, is_dir)?;
        let mut queued = false;
        if let (Some(q), Some(ram)) = (&fs.queue, &fs.ram) && later && !fs.in_ram(home.dir) && q.has_room(fs) && !c::rust_pavo_at_once((*home.dir).d_inode) && !c::rust_pavo_at_once(dir) &&
            let Ok(dir) = ram.dir_for(dir, home.dir)
        {
            home = Home { mnt: &ram.mnt, dir };
            queued = true;
        }
        let make_below = || {
            if let Some(q) = &fs.queue {
                q.made_way(dir, ram::name_bytes(dentry))?;
            }
            make_in(fs.below((*dentry).d_parent))
        };

        let lower = match if home.dir == below.dir { make_below() } else { make_in(home) } {
            // the disk is behind the RAM
            Err(e) if ram::is_full(e) && home.dir != below.dir => make_below(),
            r => r,
        };
        let lower = match lower {
            Err(e) if ram::is_full(e) && fs.queue.as_ref().is_some_and(|q| q.make_room(dir, &mut seen)) => make_below()?,
            r => r?,
        };
        finish(dir, dentry, lower)?;
        if queued && fs.in_ram(lower_dentry(dentry)) {
            later_of((*dentry).d_inode).store(TO_SETTLE, Release);
            fs.queue.as_ref().expect("a queue").made(dentry);
        }
        touched(fs, dentry);
        Ok(())
    }
}

/// @dentry made, removed, or given another name.
///
/// # Safety
/// It's ours, held.
unsafe fn touched(fs: &PavoFs, dentry: *mut c::dentry) {
    if let Some(ram) = &fs.ram {
        unsafe { ram.touch(dentry) }
    }
}

/// @dentry, in @dir, given its inode, over @lower, which was just made.
///
/// # Safety
/// As make()'s.
unsafe fn finish(dir: *mut c::inode, dentry: *mut c::dentry, lower: LowerRef) -> Result<(), Errno> {
    unsafe {
        // It's there now, whatever happens: the caller is told of an error,
        // and a later lookup finds it
        let inode = PavoInode::get(sb_of(dir), lower.inode())?;
        // a link's inode was ours before, and has one link more
        refresh(vfs_ptr(&inode));
        refresh(dir);
        attach(dentry, lower);
        c::d_instantiate(dentry, vfs_inode::into_raw(inode));
    }
    Ok(())
}

fn vfs_ptr(inode: &PavoInode) -> *mut c::inode {
    core::ptr::from_ref(inode).cast_mut().cast()
}

/// @inode, whose one name in @dir the queue removes below, is what it will be.
///
/// # Safety
/// remove()'s.
unsafe fn gone(dir: *mut c::inode, inode: *mut c::inode) {
    unsafe {
        later_of(inode).store(TO_GO, Release);
        c::rust_pavo_changed(content_inode(inode), false);
        c::rust_pavo_changed(lower_inode(dir), true);
        refresh(inode);
        refresh(dir);
    }
}

/// # Safety
/// An op's: both ours, @dir and @dentry's inode locked.
unsafe fn remove(dir: *mut c::inode, dentry: *mut c::dentry, is_dir: bool) -> Result<(), Errno> {
    unsafe {
        let (fs, victim) = (fs_of(dir), lower_dentry(dentry));
        if let Some(q) = &fs.queue {
            let inode = (*dentry).d_inode;
            if is_dir {
                if !fs.in_ram(victim) && !q.empty() {
                    if !q.is_empty_dir(dentry) {
                        return Err(Errno::ENOTEMPTY);
                    }
                    ram::remove_dir(fs, inode)?;
                    if q.remove(dentry, true).is_ok() {
                        gone(dir, inode);
                        touched(fs, dentry);
                        return Ok(());
                    }
                    q.emptied(inode, true)?;
                }
            } else if !fs.in_ram(victim) && (*inode).i_mode as u32 & c::S_IFMT == c::S_IFREG && (*inode).__bindgen_anon_1.i_nlink == 1 &&
                q.remove(dentry, false).is_ok()
            {
                gone(dir, inode);
                ram::name_gone(fs, inode);
                touched(fs, dentry);
                return Ok(());
            }
        }
        let victim = lower_dentry(dentry);
        if is_dir {
            ram::remove_dir(fs, (*dentry).d_inode)?;
        }
        let home = fs.home_of((*dentry).d_parent, victim)?;
        let ret = lower::remove(home.mnt, home.dir, victim, is_dir);
        // what's below @dentry goes when the VFS takes its inode
        refresh((*dentry).d_inode);
        ram::name_gone(fs, (*dentry).d_inode);
        refresh(dir);
        touched(fs, dentry);
        ret
    }
}

/// Whether @name in @dir, in RAM, is to be below, whatever its path.
fn to_settle(sb: &SuperBlock<PavoFs>, dir: *mut c::dentry, name: &[u8]) -> bool {
    if sb.data().queue.is_none() {
        return false;
    }
    // the queue holds the inode
    unsafe {
        LowerRef::lookup(dir, &super::spill::name(name)).ok().filter(|d| !d.inode().is_null())
            .and_then(|d| PavoInode::find(sb, d.inode()))
            .is_some_and(|i| later_of(vfs_ptr(&i)).load(Acquire) == TO_SETTLE)
    }
}

/// The file or directory @old given the name of @new: rename(2). Our own
/// dentries move before the table is let go of, or somebody could go by a
/// directory's old path when it's in its new place: so not by the VFS, after.
///
/// # Safety
/// rename()'s: ours, locked as the VFS does.
unsafe fn move_name(fs: &PavoFs, old: *mut c::dentry, new: *mut c::dentry, flags: u32) -> Result<(), Errno> {
    unsafe {
        let (from, onto) = (lower_dentry(old), (*new).d_inode);
        let (is_dir, onto_dir) = (ram::is_dir(old), ram::is_dir(new));
        let Some(ram) = &fs.ram else {
            lower::rename(&fs.lower, lower_dentry((*old).d_parent), from,
                          lower_dentry((*new).d_parent), name_of(new), flags)?;
            moved(old, new, flags);
            return Ok(());
        };

        // What's below a directory changes class with it, so nothing may be
        // made there meanwhile
        let exchange = flags & c::RENAME_EXCHANGE != 0;
        let (mut shared, mut alone) = (None, None);
        // the table that's right once a directory with rules in it has moved
        let mut then = None;
        let table: &Table = if is_dir || exchange && onto_dir {
            let alone = alone.insert(ram.table.write());
            let number = alone.number();
            alone.renumber(number);
            for (d, to) in [(old, new), (new, old)] {
                let moves = d == old || exchange;
                if moves && !exchange && !fs.in_ram(lower_dentry(d)) {
                    then = alone.moved(PathBuf::new()?.path(d)?, PathBuf::new()?.path(to)?)?;
                }
                if moves && ram::is_dir(d) && !fs.in_ram(lower_dentry(d)) &&
                    ram.declassifies(then.as_ref().unwrap_or(alone), lower_dentry(d), PathBuf::new()?.path(to)?, |dir, name| to_settle(sb_of((*old).d_inode), dir, name))?
                {
                    return Err(Errno::EXDEV);
                }
            }
            alone
        } else {
            shared.insert(ram.table.read())
        };

        let at = fs.home_of((*old).d_parent, from)?;
        if exchange {
            // each has to be able to be where the other is
            let to = fs.home_of((*new).d_parent, lower_dentry(new))?;
            let stays = |d, dir| {
                fs.in_ram(lower_dentry(d)) == fs.in_ram(dir) &&
                    (!fs.in_ram(dir) || fs.ignored_as(table, d, if d == old { new } else { old }))
            };
            if !stays(old, to.dir) || !stays(new, at.dir) {
                return Err(Errno::EXDEV);
            }
            lower::rename(at.mnt, at.dir, from, to.dir, name_of(new), flags)?;
            moved(old, new, flags);
            return Ok(());
        }

        // one below stays there, whatever its new name; one in RAM can only if
        // the name is ignored
        let in_ram = fs.in_ram(from);
        let to = if in_ram { fs.place(Some(table), new, is_dir)? } else { fs.below((*new).d_parent) };
        if in_ram != fs.in_ram(to.dir) {
            // nor is there a way to leave a whiteout
            if !in_ram || flags & c::RENAME_WHITEOUT != 0 {
                return Err(Errno::EXDEV);
            }
            // out of RAM: it replaces one below, and then one in RAM is left
            content::settle(fs, old, new, to, fs.queue.is_none())?;
            if !onto.is_null() && fs.in_ram(lower_dentry(new)) {
                let home = fs.home_of((*new).d_parent, lower_dentry(new))?;
                lower::remove(home.mnt, home.dir, lower_dentry(new), false)?;
            }
            moved(old, new, flags);
            return Ok(());
        }

        // What it replaces may be in the other one: gone first, then, so a
        // crash between the two leaves none. It's a file, or a directory that
        // has to be empty in both
        if onto_dir {
            ram::remove_dir(fs, onto)?;
        }
        if !onto.is_null() {
            let victim = lower_dentry(new);
            if fs.in_ram(victim) != in_ram {
                let home = fs.home_of((*new).d_parent, victim)?;
                lower::remove(home.mnt, home.dir, victim, onto_dir)?;
            }
        }
        // the VFS has looked: there was nothing, if there mustn't be
        lower::rename(at.mnt, at.dir, from, to.dir, name_of(new), flags & !c::RENAME_NOREPLACE)?;
        if let (Some(alone), Some(then)) = (&mut alone, then) {
            **alone = then;
        }
        moved(old, new, flags);
        Ok(())
    }
}

/// Our dentries, after a rename below. What's below each goes with it, as the
/// VFS has moved the ones there.
///
/// # Safety
/// rename()'s, done.
unsafe fn moved(old: *mut c::dentry, new: *mut c::dentry, flags: u32) {
    unsafe {
        if flags & c::RENAME_EXCHANGE != 0 {
            #[cfg(linux_ge = "7.0")]
            c::d_exchange(old, new);
            #[cfg(not(linux_ge = "7.0"))]
            c::rust_d_exchange(old, new)
        } else {
            c::d_move(old, new)
        }
    }
}

pub(super) struct DirOps;

#[vtable]
impl StackInodeOps for DirOps {
    fn lookup(dir: *mut c::inode, dentry: *mut c::dentry, _flags: u32) -> *mut c::dentry {
        unsafe {
            let in_ram = ram_dir(dir).map_or(Ok(None), |d| LowerRef::cached(d.dentry(), name_of(dentry)));
            let fs = fs_of(dir);
            if matches!(in_ram, Ok(None)) && let Some(q) = &fs.queue && q.is_gone(dir, ram::name_bytes(dentry)) {
                return c::d_splice_alias(null_mut(), dentry);
            }
            let lower = in_ram.and_then(|found| match found {
                Some(lower) => Ok(lower),
                None        => LowerRef::lookup(lower_dentry((*dentry).d_parent), name_of(dentry)),
            });
            let lower = match lower {
                Ok(lower) => lower,
                Err(e)    => return err_ptr_of(e),
            };
            let inode = lower.inode();
            if inode.is_null() {
                return c::d_splice_alias(null_mut(), dentry);
            }
            let inode = match PavoInode::get(sb_of(dir), inode) {
                Ok(inode) => inode,
                Err(e)    => return err_ptr_of(e),
            };
            attach(dentry, lower);
            let alias = c::d_splice_alias(vfs_inode::into_raw(inode), dentry);
            // an error, or a directory that has a dentry already: that one is
            // used, with what's below it, and @dentry never gets the inode
            if !alias.is_null() {
                detach(dentry);
            }
            alias
        }
    }

    fn create(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t) -> Result<(), Errno> {
        unsafe {
            make(dir, dentry, false, true, |new| new.create(mode))?;
            // nobody has given it any yet, so its first write needn't ask
            c::rust_inode_has_no_xattr(lower_dentry(dentry).as_ref().expect("made").d_inode);
            c::rust_inode_has_no_xattr((*dentry).d_inode);
        }
        Ok(())
    }

    fn mkdir(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t) -> Result<(), Errno> {
        unsafe { make(dir, dentry, true, false, |new| new.mkdir(mode)) }
    }

    fn mknod(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, mode: umode_t, dev: dev_t)
        -> Result<(), Errno>
    {
        unsafe { make(dir, dentry, false, false, |new| new.mknod(mode, crate::os::kernel::dev_to_kernel(dev))) }
    }

    fn symlink(_idmap: RawIdmap, dir: *mut c::inode, dentry: *mut c::dentry, target: &CStr) -> Result<(), Errno> {
        unsafe { make(dir, dentry, false, false, |new| new.symlink(target)) }
    }

    fn link(old: *mut c::dentry, dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe {
            let fs = fs_of(dir);
            if let Some(q) = &fs.queue {
                if later_of((*old).d_inode).load(Acquire) == TO_SETTLE {
                    q.settle_locked(old, dir)?;
                }
                q.made_way(dir, ram::name_bytes(dentry))?;
            }
            let table = fs.ram.as_ref().map(|ram| ram.table.read());
            // a link is where its file is: one below may have an ignored
            // name, but one in RAM no other, nor one below a name in a
            // directory that's only in RAM
            let old = lower_dentry(old);
            let home = if fs.in_ram(old) { fs.place(table.as_deref(), dentry, false)? } else { fs.below((*dentry).d_parent) };
            if fs.in_ram(old) != fs.in_ram(home.dir) {
                return Err(Errno::EXDEV);
            }
            let lower = Creating::start(home.mnt, home.dir, name_of(dentry))?.link(old)?;
            finish(dir, dentry, lower)
        }
    }

    fn unlink(dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe { remove(dir, dentry, false) }
    }

    fn rmdir(dir: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe { remove(dir, dentry, true) }
    }

    fn rename(_idmap: RawIdmap, old_dir: *mut c::inode, old: *mut c::dentry, new_dir: *mut c::inode,
              new: *mut c::dentry, flags: u32) -> Result<(), Errno>
    {
        unsafe {
            let fs = fs_of(old_dir);
            // What's gone from where it goes is gone there first. All else can wait: a
            // directory takes with it what's to be done in it
            if let Some(q) = &fs.queue {
                q.made_way(new_dir, ram::name_bytes(new))?;
                if ram::is_dir(new) {
                    q.emptied((*new).d_inode, true)?;
                }
                if flags & !c::RENAME_NOREPLACE != 0 {
                    for (d, dir) in [(old, old_dir), (new, new_dir)] {
                        if !(*d).d_inode.is_null() && later_of((*d).d_inode).load(Acquire) == TO_SETTLE {
                            q.settle_locked(d, dir)?;
                        }
                    }
                }
            }
            // by both names it has had, or both have, once it's done
            let tells = fs.ram.as_ref().is_some_and(|ram| ram.tells(old) || flags & c::RENAME_EXCHANGE != 0 && ram.tells(new));
            let mut buf = if tells { PathBuf::new().ok() } else { None };
            let was = buf.as_mut().and_then(|b| b.path(old).ok());
            let ret = move_name(fs, old, new, flags);
            // one that's in RAM still has an ignored name now, and stays
            if ret.is_ok() && later_of((*old).d_inode).load(Acquire) == TO_SETTLE {
                later_of((*old).d_inode).store(0, Release);
            }
            if let Some(ram) = &fs.ram && ret.is_ok() && (tells || ram.tells(old)) {
                if tells {
                    ram.touch_path(was);
                }
                ram.touch_path(PathBuf::new().as_mut().ok().and_then(|b| b.path(old).ok()));
            }
            refresh(old_dir);
            refresh(new_dir);
            refresh((*old).d_inode);
            if !(*new).d_inode.is_null() {
                refresh((*new).d_inode);
                ram::name_gone(fs_of(old_dir), (*new).d_inode);
            }
            ret
        }
    }

    fn tmpfile(_idmap: RawIdmap, dir: *mut c::inode, file: *mut c::file, mode: umode_t) -> Result<(), Errno> {
        unsafe {
            let fs = fs_of(dir);
            let dentry = crate::os::file::File::from_raw(file).dentry();
            // it has no name to say, so it's durable where that can be
            let home = fs.below((*dentry).d_parent);
            let _write = home.mnt.want_write()?;
            let real = file::open_tmpfile(home.mnt, file, home.dir, mode)?;

            let lower = LowerRef::get(real.dentry());
            let inode = PavoInode::get(sb_of(dir), lower.inode())?;
            c::d_mark_tmpfile(file, vfs_ptr(&inode));
            attach(dentry, lower);
            c::d_instantiate(dentry, vfs_inode::into_raw(inode));
            file::finish_tmpfile(file, dentry, real)
        }
    }
}
