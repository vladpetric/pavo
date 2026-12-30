// SPDX-License-Identifier: GPL-2.0

//! What's in RAM, written below at unmount, so the next mount has it.
//!
//! A crash meanwhile mustn't leave half a file under its name, with a time that
//! says it's newer than what it was made from. So it's all copied to a
//! directory of PAVO's first, .pavo/spill; then synced; and then each name in a
//! RamDir is renamed to where it belongs, a file or a whole tree at once. A
//! crash leaves some of them, each whole; what's left in .pavo/spill, the next
//! mount removes.
//!
//! An error then costs what it's about, which was only in RAM and is ignored by
//! git: it's logged, and the rest goes on. For it to cost nothing, the mount is
//! made read-only first: that does all but the renames, and fails if any of it
//! does. umount.pavofs does so.

use core::ptr::NonNull;
use core::sync::atomic::Ordering::*;

use crate::c;
use crate::os::dentry::qstr;
use crate::os::lower::{self, Creating, LowerMnt, LowerRef};
use crate::os::super_block::SuperBlock;
use crate::posix::mode::umode_t;
use crate::util::alloc::Vec;
use crate::util::errno::Errno;
use crate::util::os_str::{OsStr, OsStrExt};

use super::content::{self, copy_meta};
use super::inode::{content_slot, PavoInode};
use super::ram::{names, warn, Name, Ram};
use super::{share, PavoFs};

struct Spill<'a> {
    sb:    &'a SuperBlock<PavoFs>,
    ram:   &'a LowerMnt,
    lower: &'a LowerMnt,
    /// Files with several names: what each is in RAM, and the first copy
    links: Vec<(NonNull<c::inode>, LowerRef)>,
    /// Directories copied, whose times what's put in them changes: outer ones
    /// first
    dirs:  Vec<(LowerRef, LowerRef)>,
    failed: usize,
    /// The first's reason
    why:    Option<Errno>,
    /// To give up when there's little memory, for room to be made
    yields: bool,
    /// That's what it did
    gave_up: bool,
}

/// What's in RAM, copied to .pavo/spill, and on disk: only the names are left
/// to be given.
pub(super) struct Staged {
    /// The directory below, the stage, what's in it, and its name-to-be
    jobs: Vec<(NonNull<c::dentry>, LowerRef, LowerRef, Vec<u8>)>,
}

// SAFETY: dentries, held by it or by the inodes that the Ram keeps
unsafe impl Send for Staged {}

/// All that's in RAM written below, as unmounting does: what can't be is lost,
/// which can only be logged.
pub(super) fn spill(sb: &SuperBlock<PavoFs>, ram: &Ram) {
    let lower = &sb.data().lower;
    let _mounter = lower.as_mounter();
    let mut s = Spill::new(sb, ram);
    let done = match ram.staged.lock().take() {
        Some(staged) => {
            // what stays till they have their names is only in the way
            let _ = s.free(ram);
            s.place(ram, staged)
        }
        // it was never anything else
        None if sb.rdonly() => return,
        None => s.copy(ram).and_then(|staged| {
            let _ = s.free(ram);
            s.place(ram, staged)
        }),
    };
    if let Err(e) = done {
        warn(format_args!("ignored files were not written at unmount: {}", e.to_errno()));
    } else if s.failed > 0 {
        warn(format_args!("{} ignored files were not written at unmount: {}", s.failed, s.why.map_or(0, |e| e.to_errno())));
    }
}

/// All that's in RAM made safe, or an error, and nothing changed: for a mount
/// that's made read-only, so that what's written is still all there is when
/// spill() comes to it. An unmount can't fail; this can, before it.
pub(super) fn save(sb: &SuperBlock<PavoFs>, ram: &Ram) -> Result<(), Errno> {
    let _mounter = sb.data().lower.as_mounter();
    let mut paused = share::pause();
    let mut yields = true;
    loop {
        let mut s = Spill::new(sb, ram);
        s.yields = yields;
        let staged = s.copy(ram).and_then(|staged| s.why.map_or(Ok(staged), Err));
        let gave_up = s.gave_up;
        // the first copies of linked files, held
        drop(s);
        match staged {
            Ok(staged) => {
                *ram.staged.lock() = Some(staged);
                return Ok(());
            }
            Err(e) if !gave_up => {
                undo(sb, ram);
                return Err(e);
            }
            Err(_) => {}
        }
        // Copies free nothing, and the worker can't meanwhile. So it does now,
        // and then there's less to copy. If it can't, it won't the next time.
        // Copies are removed once it has, and without its lock: that takes long,
        // and what's short is memory, not room below
        drop(paused);
        let made = share::make_way();
        drop(share::pause());
        undo(sb, ram);
        made?;
        paused = share::pause();
        yields = unsafe { !c::rust_pavo_no_room() };
    }
}

/// save() undone, for what's in RAM to change again.
pub(super) fn undo(sb: &SuperBlock<PavoFs>, ram: &Ram) {
    let lower = &sb.data().lower;
    let _mounter = lower.as_mounter();
    drop(ram.staged.lock().take());
    if let Err(e) = clean(lower) {
        // the next one to stage anything, or to mount, tries again
        warn(format_args!(".pavo/spill can't be removed: {}", e.to_errno()));
    }
    // contents that are below had a name there, and will have one again
    ram.contents_linkable()
}

/// What a crash left of a spill removed.
pub(super) fn clean(lower: &LowerMnt) -> Result<(), Errno> {
    let _mounter = lower.as_mounter();
    unsafe {
        let Some(dir) = existing(lower.root(), b".pavo")? else { return Ok(()) };
        match existing(dir.as_ptr(), b"spill")? {
            Some(old) => remove_tree(lower, dir.as_ptr(), old)?,
            None      => return Ok(()),
        }
        // others may have put something there
        let _ = lower::remove(lower, lower.root(), dir.as_ptr(), true);
        Ok(())
    }
}

impl<'a> Spill<'a> {
    fn new(sb: &'a SuperBlock<PavoFs>, ram: &'a Ram) -> Self {
        Spill { sb, ram: &ram.mnt, lower: &sb.data().lower, links: Vec::new(), dirs: Vec::new(), failed: 0, why: None, yields: false, gave_up: false }
    }

    fn fail(&mut self, e: Errno) {
        self.failed += 1;
        self.why.get_or_insert(e);
    }

    /// EAGAIN if it's to give up, or has: from then on it takes no memory,
    /// which there's none of till the worker is let go on.
    fn go_on(&mut self) -> Result<(), Errno> {
        self.gave_up = self.gave_up || self.yields && unsafe { c::rust_pavo_wanted() };
        if self.gave_up { Err(Errno::EAGAIN) } else { Ok(()) }
    }

    /// All of it copied, and synced.
    fn copy(&mut self, ram: &Ram) -> Result<Staged, Errno> {
        // our inodes hold both dentries of each till release()
        let mut jobs: Vec<(NonNull<c::dentry>, LowerRef, LowerRef, Vec<u8>)> = Vec::new();
        let mut stage = None;
        for (dir, below) in ram.dirs()?.iter() {
            self.go_on()?;
            for e in unsafe { names(self.ram, dir.as_ptr())? } {
                self.go_on()?;
                let stage = match &stage {
                    Some(stage) => stage,
                    None => stage.insert(self.stage()?),
                };
                let mut tmp = Name::new();
                tmp.number("", jobs.len() as u64)?;
                let copied = unsafe {
                    LowerRef::cached(dir.as_ptr(), &name(&e.name)).and_then(|from| from.ok_or(Errno::ENOENT))
                        .and_then(|from| self.tree(from, stage, tmp.as_os_str().as_bytes()))
                };
                match copied {
                    Ok(new) => {
                        let stage = unsafe { LowerRef::get(stage.as_ptr()) };
                        jobs.push((*below, stage, new, e.name))?
                    }
                    Err(e) => self.fail(e),
                }
            }
        }

        while let Some((from, new)) = self.dirs.pop() {
            if let Err(e) = unsafe { copy_meta(from.as_ptr(), self.lower, new.as_ptr(), None) } {
                self.fail(e);
            }
        }
        if stage.is_some() {
            self.lower.sync()?;
        }
        Ok(Staged { jobs })
    }

    /// The memory of all that copy() has copied: it's on disk, and only its names
    /// are left to be given, which takes some. For an unmount, after which it'd
    /// be gone, whatever has its name or not: but for what files of other mounts
    /// have too.
    fn free(&self, ram: &Ram) -> Result<(), Errno> {
        let mut left: Vec<LowerRef> = Vec::new();
        for (dir, _) in ram.dirs()?.iter() {
            left.push(unsafe { LowerRef::get(dir.as_ptr()) })?;
        }
        while let Some(dir) = left.pop() {
            for e in unsafe { names(self.ram, dir.as_ptr())? } {
                let Some(d) = (unsafe { LowerRef::cached(dir.as_ptr(), &name(&e.name))? }) else { continue };
                if e.is_dir {
                    left.push(d)?;
                } else if unsafe { (*d.inode()).i_mode } as u32 & c::S_IFMT == c::S_IFREG {
                    // one that's shared is kept in memory, so it's found
                    let ours = PavoInode::find(self.sb, d.inode());
                    let raw = ours.as_ref().map(|i| core::ptr::from_ref(&**i).cast_mut().cast());
                    unsafe {
                        // another mount's file that had this may be mapped still
                        if raw.is_none_or(|i| share::let_go(i)) && !content::mapped((*d.inode()).i_mapping) {
                            c::rust_pavo_free_pages(d.inode());
                        }
                        c::rust_pavo_got_on();
                    }
                }
            }
        }
        Ok(())
    }

    /// What copy() has copied given its names.
    fn place(&mut self, ram: &Ram, staged: Staged) -> Result<(), Errno> {
        if staged.jobs.is_empty() {
            return Ok(());
        }
        // the directories below change when names are put in them, but a build
        // may go by their times, so they get those they were seen to have
        let mut times: Vec<(NonNull<c::dentry>, c::timespec64)> = Vec::new();
        for (dir, below) in ram.dirs()?.iter() {
            let mtime = |d: &NonNull<c::dentry>| unsafe { c::inode_get_mtime((*d.as_ptr()).d_inode) };
            times.push((*below, lower::later(mtime(below), mtime(dir))))?;
        }
        for (below, stage, new, to) in staged.jobs.iter() {
            let moved = unsafe {
                lower::rename(self.lower, stage.as_ptr(), new.as_ptr(), below.as_ptr(), &name(to), c::RENAME_NOREPLACE)
            };
            if let Err(e) = moved {
                self.fail(e);
            }
            unsafe { c::rust_pavo_got_on() };
        }
        for (below, mtime) in times.iter() {
            let mut attr: c::iattr = unsafe { core::mem::zeroed() };
            attr.ia_valid = c::ATTR_FORCE | c::ATTR_MTIME | c::ATTR_MTIME_SET;
            attr.ia_mtime = *mtime;
            let _ = unsafe { lower::change(self.lower, below.as_ptr(), &mut attr) };
        }
        drop(staged);
        clean(self.lower)
    }

    /// An empty .pavo/spill.
    fn stage(&self) -> Result<LowerRef, Errno> {
        clean(self.lower)?;
        unsafe {
            let root = self.lower.root();
            let dir = match existing(root, b".pavo")? {
                Some(dir) => dir,
                None => Creating::start(self.lower, root, &name(b".pavo"))?.mkdir(umode_t(0o700))?,
            };
            Creating::start(self.lower, dir.as_ptr(), &name(b"spill"))?.mkdir(umode_t(0o700))
        }
    }

    /// @from, with all that's in it, copied to @dir as @to. What fails in it
    /// is left out.
    unsafe fn tree(&mut self, from: LowerRef, dir: &LowerRef, to: &[u8]) -> Result<LowerRef, Errno> {
        unsafe {
            let top = self.one(&from, dir, to)?;
            if !is_dir(&from) {
                return Ok(top);
            }
            let mut left: Vec<(LowerRef, LowerRef)> = Vec::new();
            left.push((from, LowerRef::get(top.as_ptr())))?;
            while let Some((from, new)) = left.pop() {
                self.go_on()?;
                for e in names(self.ram, from.as_ptr())? {
                    self.go_on()?;
                    let Some(child) = LowerRef::cached(from.as_ptr(), &name(&e.name))? else { continue };
                    match self.one(&child, &new, &e.name) {
                        Ok(made) if e.is_dir => left.push((child, made))?,
                        Ok(_)  => {}
                        Err(e) => self.fail(e),
                    }
                }
                self.dirs.push((from, new))?;
            }
            Ok(top)
        }
    }

    /// @from copied to @dir as @to: of a directory, only itself, its owner,
    /// mode and times left for later.
    unsafe fn one(&mut self, from: &LowerRef, dir: &LowerRef, to: &[u8]) -> Result<LowerRef, Errno> {
        unsafe {
            let inode = NonNull::new(from.inode()).ok_or(Errno::ENOENT)?;
            let mode = (*inode.as_ptr()).i_mode;
            let linked = (*inode.as_ptr()).__bindgen_anon_1.i_nlink > 1 && !is_dir(from);
            let start = || Creating::start(self.lower, dir.as_ptr(), &name(to));

            if linked {
                if let Some((_, first)) = self.links.iter().find(|(i, _)| *i == inode) {
                    return start()?.link(first.as_ptr());
                }
            }
            let new = match mode as u32 & c::S_IFMT {
                c::S_IFDIR => return start()?.mkdir(umode_t(0o700)),
                c::S_IFREG => {
                    let ours = PavoInode::find(self.sb, inode.as_ptr());
                    let moved = ours.as_ref().and_then(|i| {
                        content_slot(core::ptr::from_ref(&**i).cast_mut().cast()).load(Acquire).as_ref()
                    });
                    let raw = ours.as_ref().map_or(core::ptr::null_mut(), |i| core::ptr::from_ref(&**i).cast_mut().cast());
                    match moved {
                        // it's below already, but for its name, and its data, if
                        // that's shared
                        Some(moved) => {
                            share::own_locked(raw, from.as_ptr())?;
                            start()?.link(moved.dentry())?
                        }
                        None => {
                            let (old, file) = content::copy(self.ram, from.as_ptr(), raw, self.lower, None)?;
                            let new = start().and_then(|mut at| at.link(crate::os::file::File::from_raw(file.as_ptr()).dentry()));
                            // it may be removed again before the mount has returned
                            old.close();
                            file.close();
                            new?
                        }
                    }
                }
                kind => {
                    let new = if kind == c::S_IFLNK {
                        lower::with_link(from.as_ptr(), |target| start()?.symlink(target))?
                    } else {
                        start()?.mknod(umode_t(mode), (*inode.as_ptr()).i_rdev)?
                    };
                    copy_meta(from.as_ptr(), self.lower, new.as_ptr(), None)?;
                    new
                }
            };
            if linked {
                self.links.push((inode, LowerRef::get(new.as_ptr())))?;
            }
            Ok(new)
        }
    }
}

pub(super) fn name(of: &[u8]) -> c::qstr {
    qstr(OsStr::from_bytes(of))
}

fn is_dir(d: &LowerRef) -> bool {
    let inode = d.inode();
    !inode.is_null() && unsafe { (*inode).i_mode } as u32 & c::S_IFMT == c::S_IFDIR
}

/// The directory @what in @dir, if there is one.
///
/// # Safety
/// @dir is a directory's dentry, held.
unsafe fn existing(dir: *mut c::dentry, what: &[u8]) -> Result<Option<LowerRef>, Errno> {
    let d = unsafe { LowerRef::lookup(dir, &name(what))? };
    Ok(is_dir(&d).then_some(d))
}

/// The directory @victim, in @dir, removed with all in it.
///
/// # Safety
/// Both are held; nobody else uses what's in @victim.
pub(super) unsafe fn remove_tree(mnt: &LowerMnt, dir: *mut c::dentry, victim: LowerRef) -> Result<(), Errno> {
    unsafe {
        let mut left: Vec<(LowerRef, LowerRef)> = Vec::new();
        left.push((LowerRef::get(dir), victim))?;
        while let Some((parent, d)) = left.pop() {
            let mut inside: Vec<LowerRef> = Vec::new();
            for e in names(mnt, d.as_ptr())? {
                let child = LowerRef::lookup(d.as_ptr(), &name(&e.name))?;
                if is_dir(&child) {
                    inside.push(child)?;
                } else {
                    lower::remove(mnt, d.as_ptr(), child.as_ptr(), false)?;
                    // the worker may wait for this to be done, and others for it
                    c::rust_pavo_got_on();
                }
            }
            if inside.is_empty() {
                lower::remove(mnt, parent.as_ptr(), d.as_ptr(), true)?;
                continue;
            }
            // again once they're gone
            let me = LowerRef::get(d.as_ptr());
            left.push((parent, d))?;
            for child in inside {
                left.push((LowerRef::get(me.as_ptr()), child))?;
            }
        }
        Ok(())
    }
}
