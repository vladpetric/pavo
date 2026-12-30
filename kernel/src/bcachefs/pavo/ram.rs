// SPDX-License-Identifier: GPL-2.0

//! The RAM layer: a private tmpfs, where ignored files are, beside the
//! directory below, where the rest are. All mounts have the one tmpfs, and its
//! limit is for all of them.
//!
//! An ignored directory is in the tmpfs, with all that's in it. An ignored
//! name in a directory below is in that directory's RamDir: a directory of its
//! own in the tmpfs, made at its first such name, flat under the tmpfs's root.
//! It belongs to our inode for the directory, which it keeps in memory: so
//! moving the directory moves it too, with nothing to do here.
//!
//! No name is in both. A name is made where place() says, after a lookup that
//! found it in neither; what is there already stays where it is.
//!
//! Locks: a directory's RamDir is made and removed under our inode's lock,
//! held for writing, and its names change under it, so a lookup or a listing,
//! which hold it for reading, see them still. Then the table's: read to make or
//! move a name, for the class it's given to be true still when it's there;
//! written to move a directory below, which may change the classes of what's in
//! it. The locks of the two filesystems nest inside.

use core::ffi::{c_int, c_void};
use core::fmt::Write as _;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering::*};

use pin_init::{pin_data, pin_init};

use crate::c;
use crate::locking::{Locked, Mutex};
use crate::new_lock;
use crate::os::lower::{self, Creating, LowerMnt, LowerRef};
use crate::os::posix_acl::{AclType, PosixAcl};
use crate::os::rwsem::RwSem;
use crate::util::alloc::{kbox_new, kbox_pin_init, KBox, KVmalloc, Vec};
use crate::util::errno::{errptr_to_result, ret_to_result_void, Errno};

use super::inode::{class_of, content_slot, groups_of, pin_of, ram_dir_slot};
use super::rules::{groups, moved, parse_line, sort, Dir, Found, Group, Rule, Rules, TEXT_MAX};
use super::{lower_dentry, PavoFs};

/// In the inode number of what's in RAM: the two filesystems number theirs
/// apart, and the same number on one device would be the same file.
pub(super) const INO: u64 = 1 << 62;

/// An inode's pin, of one that has none.
pub(super) const NOWHERE: usize = usize::MAX;

/// The table of ignored names: rules.rs's.
pub(super) struct Table {
    /// Which table it is, and what's been moved since it came: what's known by
    /// another number isn't known
    number: u64,
    text:  Vec<u8, KVmalloc>,
    rules: Vec<Rule, KVmalloc>,
    order: Vec<u32, KVmalloc>,
    groups: Vec<Group, KVmalloc>,
}

impl Table {
    /// The one in the file @name.
    pub(super) fn read(name: &core::ffi::CStr) -> Result<Table, Errno> {
        struct Buf(*mut c_void);
        impl Drop for Buf {
            fn drop(&mut self) {
                unsafe { c::vfree(self.0) }
            }
        }

        let mut buf = Buf(null_mut());
        let mut size = 0;
        let len = unsafe {
            c::kernel_read_file_from_path(name.as_ptr().cast(), 0, &mut buf.0, TEXT_MAX, &mut size,
                                          c::kernel_read_file_id_READING_UNKNOWN)
        };
        ret_to_result_void((len as c_int).min(0))?;
        let bytes: &[u8] = if len == 0 { &[] } else {
            // SAFETY: what it read, into a buffer it allocated
            unsafe { core::slice::from_raw_parts(buf.0.cast(), len as usize) }
        };

        let mut text = Vec::with_capacity_in(bytes.len(), KVmalloc)?;
        for b in bytes {
            text.push(*b)?;
        }
        Table::parse(text)
    }

    /// This one, once the directory @from is @to: None if no repository moves with
    /// it, nor a .gitignore. All other rules stay with the names they are for. EXDEV if
    /// a table can't say it.
    pub(super) fn moved(&self, from: &[u8], to: &[u8]) -> Result<Option<Table>, Errno> {
        let base = self.rules().base_of_both(from, to);
        if !moved(&self.text, from, to, base, |_| Ok::<_, Errno>(()))? {
            return Ok(None);
        }
        if to.contains(&b'\n') {
            return Err(Errno::EXDEV);
        }
        let mut text = Vec::with_capacity_in(self.text.len(), KVmalloc)?;
        moved(&self.text, from, to, base, |piece| piece.iter().try_for_each(|b| text.push(*b)))?;
        let mut t = Table::parse(text)?;
        t.renumber(self.number);
        Ok(Some(t))
    }

    fn parse(text: Vec<u8, KVmalloc>) -> Result<Table, Errno> {
        let mut t = Table { number: 1, text, rules: Vec::new_in(KVmalloc), order: Vec::new_in(KVmalloc), groups: Vec::new_in(KVmalloc) };
        let (mut pos, mut repo) = (0, 0);
        while pos < t.text.len() {
            if let Some(r) = parse_line(&t.text, &mut pos, &mut repo, t.rules.len()) {
                t.rules.push(r)?;
            }
        }
        for _ in 0..t.rules.len() {
            t.order.push(0)?;
        }
        sort(&t.text, &t.rules, &mut t.order);
        let mut all = Vec::new_in(KVmalloc);
        groups(&t.text, &t.rules, &t.order, |g| all.push(g))?;
        t.groups = all;
        Ok(t)
    }

    fn rules(&self) -> Rules<'_> {
        Rules { text: &self.text, rules: &self.rules, order: &self.order, groups: &self.groups }
    }

    /// Whether it says what @other does.
    pub(super) fn same(&self, other: &Table) -> bool {
        self.text[..] == other.text[..]
    }

    /// Anything known of a directory forgotten: it may be elsewhere now, or
    /// this table be @after another.
    pub(super) fn renumber(&mut self, after: u64) {
        self.number = after + 1
    }

    pub(super) fn number(&self) -> u64 {
        self.number
    }

    /// Whether @path is ignored, in a directory whose inode of ours is @dir:
    /// which remembers what its own path says.
    ///
    /// # Safety
    /// @dir is ours, live, and @path what it's at, while this table is held.
    unsafe fn ignored(&self, dir: *mut c::inode, path: &[u8], is_dir: bool) -> bool {
        let (known, groups) = unsafe { (class_of(dir), groups_of(dir)) };
        let was = known.load(Acquire);
        let (class, found) = if was >> 3 == self.number {
            let class = match was & 3 {
                0 => Dir::Mixed,
                1 => Dir::Ignored,
                _ => Dir::Never,
            };
            // they are of the same number: whoever makes another has the lock alone
            let pair = |i: usize| { let v = groups[i].load(Relaxed); [v as u32, (v >> 32) as u32] };
            let ([a, b], [c, d]) = (pair(0), pair(1));
            (class, (was & 4 == 0).then_some([a, b, c, d]))
        } else {
            let slash = path.iter().rposition(|c| *c == b'/').unwrap_or(0);
            let class = self.rules().dir(&path[..slash]);
            let found: Option<Found> = self.rules().found(&path[..slash]);
            let [a, b, c, d] = found.unwrap_or_default();
            groups[0].store(a as u64 | (b as u64) << 32, Relaxed);
            groups[1].store(c as u64 | (d as u64) << 32, Relaxed);
            known.store(self.number << 3 | (found.is_none() as u64) << 2 | class as u64, Release);
            (class, found)
        };
        self.rules().ignored_in(class, found.as_ref(), path, is_dir)
    }
}

/// A directory's ignored names. Freed with our inode for it.
pub(super) struct RamDir {
    /// The directory in the tmpfs
    ram:   LowerRef,
    /// The one below, that it's part of
    below: LowerRef,
    /// It's removed: there's nothing in it, and never will be
    gone:  AtomicBool,
    /// The gone one it's in place of, if there was one: getattr reads them
    /// with no lock, so they are freed together
    _last: Option<KBox<RamDir>>,
}

impl RamDir {
    pub(super) fn dentry(&self) -> *mut c::dentry {
        self.ram.as_ptr()
    }

    pub(super) fn below(&self) -> *mut c::dentry {
        self.below.as_ptr()
    }
}

/// The next RamDir's name: all mounts' are in one tmpfs.
static NEXT: AtomicU64 = AtomicU64::new(0);

#[pin_data]
pub(super) struct Ram {
    pub(super) mnt:   LowerMnt,
    #[pin]
    pub(super) table: Locked<RwSem, Table>,
    /// Our inodes that know what nothing else does: those with a RamDir, and
    /// files in RAM whose contents aren't. A reference is held on each, till
    /// the directory or the file's last name goes
    #[pin]
    pinned:           Locked<Mutex, Vec<Pinned>>,
    /// What's in RAM is left to go with it at unmount
    pub(super) spill: bool,
    /// Set in its files' numbers: INO, and some that another mount's haven't, as
    /// a file may keep its number when it's below
    pub(super) ino:   u64,
    /// Files with the same contents have them once: share.rs
    pub(super) share: bool,
    /// All that's in RAM as it's below already, of a mount made read-only
    #[pin]
    pub(super) staged: Locked<Mutex, Option<super::spill::Staged>>,
    /// What tells of a change to what the table is made from
    touched: AtomicPtr<c::pavo_touched>,
    /// A .git has been made in RAM, in a directory that's ignored till there's a
    /// table that knows of it
    git_in_ram: AtomicBool,
    /// A directory has been moved below, and keeps the number that it had here: a
    /// listing below says another
    pub(super) dir_moved: AtomicBool,
    /// The last field, for it to be after @mnt
    leaves: Leaves,
}

/// Whether it's being unmounted, till it's dropped: then its memory is free soon.
struct Leaves(AtomicBool);

impl Drop for Leaves {
    fn drop(&mut self) {
        if *self.0.get_mut() {
            unsafe { c::rust_pavo_leaves(false) }
        }
    }
}

struct Pinned(NonNull<c::inode>);

// SAFETY: an inode held, which any thread may put
unsafe impl Send for Pinned {}

/// Where a name is, or is to be.
#[derive(Clone, Copy)]
pub(super) struct Home<'a> {
    pub(super) mnt: &'a LowerMnt,
    /// The directory it's in, on @mnt: held as long as our directory is locked
    pub(super) dir: *mut c::dentry,
}

impl Ram {
    pub(super) fn new(size: Option<&core::ffi::CStr>, table: Table, spill: bool, share: bool) -> Result<core::pin::Pin<KBox<Ram>>, Errno> {
        let mnt = LowerMnt::store(size)?;
        kbox_pin_init(pin_init!(Ram {
            mnt,
            table <- new_lock!(table, "pavofs table"),
            pinned <- new_lock!(Vec::new(), "pavofs pinned"),
            spill,
            ino: INO | (unsafe { c::rust_pavo_random() } as u64 & 0x3fff_ffff) << 32,
            share,
            staged <- new_lock!(None, "pavofs staged"),
            touched: AtomicPtr::new(null_mut()),
            git_in_ram: AtomicBool::new(false),
            dir_moved: AtomicBool::new(false),
            leaves: Leaves(AtomicBool::new(false)),
        }? Errno))
    }

    /// It's being unmounted, from here on: nobody is killed for want of memory
    /// while that gets on.
    pub(super) fn leaves(&self) {
        if !self.leaves.0.swap(true, Relaxed) {
            unsafe { c::rust_pavo_leaves(true) }
        }
    }

    /// Told of, from here on, as the mount @dev's: until quiet().
    pub(super) fn tell(&self, dev: c::dev_t) -> Result<(), Errno> {
        let t = NonNull::new(unsafe { c::rust_pavo_touched_new(dev) }).ok_or(Errno::ENOMEM)?;
        self.touched.store(t.as_ptr(), Release);
        Ok(())
    }

    pub(super) fn quiet(&self) {
        unsafe { c::rust_pavo_touched_free(self.touched.swap(null_mut(), AcqRel)) }
    }

    /// @dentry's file, or name, has changed: that may mean another table.
    ///
    /// # Safety
    /// @dentry is ours, held.
    pub(super) unsafe fn touch(&self, dentry: *mut c::dentry) {
        unsafe {
            if c::rust_pavo_makes_rules(dentry) {
                if c::rust_pavo_is_git(dentry) && self.mnt.has(lower_dentry(dentry)) {
                    self.git_in_ram.store(true, Relaxed);
                }
                self.touch_path(PathBuf::new().as_mut().ok().and_then(|b| b.path(dentry).ok()))
            }
        }
    }

    /// What's at @path has changed, and what's in it: all, if that's None.
    pub(super) fn touch_path(&self, path: Option<&[u8]>) {
        let (at, len) = path.map_or((core::ptr::null(), 0), |p| (p.as_ptr(), p.len()));
        unsafe { c::rust_pavo_touch(self.touched.load(Acquire), at.cast(), len) }
    }

    /// Whether @dentry given another name may be another table: it's one that touch()
    /// tells of, or a directory with such in it. One in RAM has none that count: but
    /// a repository made in one is there till a table says that it is one.
    ///
    /// # Safety
    /// @dentry is ours, held.
    pub(super) unsafe fn tells(&self, dentry: *mut c::dentry) -> bool {
        unsafe {
            c::rust_pavo_makes_rules(dentry) ||
                is_dir(dentry) && (self.git_in_ram.load(Relaxed) || !self.mnt.has(lower_dentry(dentry)))
        }
    }

    /// @dir's RamDir, made if it has none.
    ///
    /// # Safety
    /// @dir is a directory of ours over @below, which isn't in RAM, locked for
    /// writing.
    pub(super) unsafe fn dir_for(&self, dir: *mut c::inode, below: *mut c::dentry) -> Result<*mut c::dentry, Errno> {
        if let Some(d) = unsafe { ram_dir(dir) } {
            return Ok(d.dentry());
        }

        let mut name = Name::new();
        name.number("", NEXT.fetch_add(1, Relaxed))?;
        unsafe {
            let _mounter = self.mnt.as_mounter();
            let q = crate::os::dentry::qstr(name.as_os_str());
            let ram = Creating::start(&self.mnt, self.mnt.root(), &q)?.mkdir(crate::posix::mode::umode_t(0o777))?;
            // an error from here leaves an empty directory in the tmpfs, which
            // nobody finds
            let mut new = kbox_new(RamDir {
                ram, below: LowerRef::get(below), gone: AtomicBool::new(false), _last: None,
            })?;
            inherit(&self.mnt, &new, dir)?;
            self.pin(dir)?;

            let d = new.dentry();
            let slot = ram_dir_slot(dir);
            new._last = NonNull::new(slot.load(Relaxed)).map(|last| KBox::from_raw(last.as_ptr()));
            slot.store(KBox::into_raw(new), Release);
            Ok(d)
        }
    }

    /// The directory @was, in RAM, in @from there, made the RamDir of @dir,
    /// which it was below: @new is about to be.
    ///
    /// # Safety
    /// @dir is a directory of ours, locked, and so is the one it's in.
    pub(super) unsafe fn adopt(&self, dir: *mut c::inode, from: *mut c::dentry, was: &LowerRef, new: &LowerRef)
        -> Result<(), Errno>
    {
        let mut name = Name::new();
        name.number("", NEXT.fetch_add(1, Relaxed))?;
        unsafe {
            let part = kbox_new(RamDir {
                ram: LowerRef::get(was.as_ptr()), below: LowerRef::get(new.as_ptr()), gone: AtomicBool::new(false), _last: None,
            })?;
            self.pin(dir)?;
            let _mounter = self.mnt.as_mounter();
            let q = crate::os::dentry::qstr(name.as_os_str());
            if let Err(e) = lower::rename(&self.mnt, from, was.as_ptr(), self.mnt.root(), &q, 0) {
                self.unpin(dir);
                return Err(e);
            }
            // it was in RAM till now, so it never had one
            ram_dir_slot(dir).store(KBox::into_raw(part), Release);
        }
        Ok(())
    }

    /// inherit(), for a RamDir that's there already: a file made in it has the
    /// wrong group at worst.
    ///
    /// # Safety
    /// @dir is a directory of ours, locked.
    pub(super) unsafe fn inherited(&self, dir: *mut c::inode) {
        if let Some(Err(e)) = unsafe { ram_dir(dir).map(|d| inherit(&self.mnt, d, dir)) } {
            warn(format_args!("a directory's group or default ACL isn't its ignored files': {}", e.to_errno()));
        }
    }

    /// @f called with every inode that has a RamDir.
    pub(super) fn each_dir<E>(&self, mut f: impl FnMut(*mut c::inode) -> Result<(), E>) -> Result<(), E> {
        self.pinned.lock().iter().map(|p| p.0.as_ptr()).filter(|i| unsafe { ram_dir(*i) }.is_some()).try_for_each(|i| f(i))
    }

    /// @inode kept in memory till unpin().
    ///
    /// # Safety
    /// @inode is ours, held.
    pub(super) unsafe fn pin(&self, inode: *mut c::inode) -> Result<(), Errno> {
        let mut pinned = self.pinned.lock();
        unsafe {
            let at = pin_of(inode);
            if at.load(Relaxed) == NOWHERE {
                pinned.push(Pinned(NonNull::new(inode).expect("an inode")))?;
                at.store(pinned.len() - 1, Relaxed);
                c::ihold(inode);
            }
        }
        Ok(())
    }

    /// pin() undone, if it was done.
    ///
    /// # Safety
    /// @inode is ours, and the caller holds it too.
    pub(super) unsafe fn unpin(&self, inode: *mut c::inode) {
        let mut pinned = self.pinned.lock();
        unsafe {
            let at = pin_of(inode).swap(NOWHERE, Relaxed);
            if at == NOWHERE {
                return;
            }
            pinned.swap_remove(at);
            if let Some(moved) = pinned.get(at) {
                pin_of(moved.0.as_ptr()).store(at, Relaxed);
            }
            drop(pinned);
            c::iput(inode)
        }
    }

    /// Contents below, whose names there were removed again, able to have one:
    /// as an O_TMPFILE's are till its first.
    pub(super) fn contents_linkable(&self) {
        for p in self.pinned.lock().iter() {
            if let Some(moved) = unsafe { content_slot(p.0.as_ptr()).load(Acquire).as_ref() } {
                unsafe { c::rust_make_linkable((*moved.dentry()).d_inode) }
            }
        }
    }

    /// Our inodes let go of, for the filesystem to be unmounted: nothing else
    /// uses it any more. What's in RAM goes: with the tmpfs, or, if other
    /// mounts are using that, by itself.
    pub(super) fn release(&self) {
        if !self.mnt.take_store() {
            let _mounter = self.mnt.as_mounter();
            let cleared = self.dirs().and_then(|dirs| {
                dirs.iter().try_for_each(|(ram, _)| unsafe {
                    super::spill::remove_tree(&self.mnt, self.mnt.root(), LowerRef::get(ram.as_ptr()))
                })
            });
            if let Err(e) = cleared {
                warn(format_args!("files stay in RAM until the last unmount: {}", e.to_errno()));
            }
        }
        loop {
            // iput() can't be under the lock: it evicts
            let Some(p) = self.pinned.lock().pop() else { return };
            unsafe {
                c::iput(p.0.as_ptr());
                c::rust_pavo_got_on()
            }
        }
    }

    /// Every RamDir, with the directory below it's part of: for unmount,
    /// when no more are made.
    pub(super) fn dirs(&self) -> Result<Vec<(NonNull<c::dentry>, NonNull<c::dentry>)>, Errno> {
        let mut all = Vec::new();
        for p in self.pinned.lock().iter() {
            let Some(d) = (unsafe { ram_dir(p.0.as_ptr()) }) else { continue };
            all.push((NonNull::new(d.dentry()).expect("a dentry"),
                      NonNull::new(d.below.as_ptr()).expect("a dentry")))?;
        }
        Ok(all)
    }

    /// Whether moving the directory @old, below, to @path would leave a file
    /// in RAM that isn't ignored there, @but for those that it says needn't be.
    ///
    /// # Safety
    /// @old is held, and the table's lock for writing.
    pub(super) unsafe fn declassifies(&self, table: &Table, old: *mut c::dentry, path: &[u8], but: impl Fn(*mut c::dentry, &[u8]) -> bool)
        -> Result<bool, Errno>
    {
        // what's in them can't change, nor any be made or go: all of that
        // reads the table
        let mut inside: Vec<(NonNull<c::dentry>, NonNull<c::dentry>)> = Vec::new();
        for (ram, below) in self.dirs()?.iter() {
            if unsafe { c::is_subdir(below.as_ptr(), old) } {
                inside.push((*below, *ram))?;
            }
        }
        if inside.is_empty() {
            return Ok(false);
        }

        let (mut a, mut b) = (PathBuf::new()?, PathBuf::new()?);
        let top = unsafe { a.path(old)? }.len();
        let mut full: Vec<u8> = Vec::new();
        for (below, ram) in inside.iter() {
            full.clear();
            let rest = &unsafe { b.path(below.as_ptr())? }[top..];
            for c in path.iter().chain(rest).chain(b"/") {
                full.push(*c)?;
            }
            let dir = full.len();
            let class = table.rules().dir(&full[..dir - 1]);
            let found = table.rules().found(&full[..dir - 1]);
            for name in unsafe { names(&self.mnt, ram.as_ptr())? }.iter() {
                full.truncate(dir);
                for c in name.name.iter() {
                    full.push(*c)?;
                }
                if !table.rules().ignored_in(class, found.as_ref(), &full, name.is_dir) && !but(ram.as_ptr(), &name.name) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// @dir's RamDir, if it has one that isn't gone.
///
/// # Safety
/// @dir is an inode of ours, live for 'a.
pub(super) unsafe fn ram_dir<'a>(dir: *mut c::inode) -> Option<&'a RamDir> {
    let d = unsafe { ram_dir_slot(dir).load(Acquire).as_ref() }?;
    (!d.gone.load(Acquire)).then_some(d)
}

/// What a file made in a directory has from it, given to its RamDir: its
/// group, if it's setgid, and its default ACL. Whether the caller may is asked
/// of our directory, so this one lets everyone.
///
/// # Safety
/// @dir is ours, locked, and @d its RamDir.
pub(super) unsafe fn inherit(mnt: &LowerMnt, d: &RamDir, dir: *mut c::inode) -> Result<(), Errno> {
    unsafe {
        let _mounter = mnt.as_mounter();
        let mut attr: c::iattr = core::mem::zeroed();
        attr.ia_valid = c::ATTR_FORCE | c::ATTR_MODE | c::ATTR_GID;
        attr.ia_mode = (*dir).i_mode & (c::S_IFMT | c::S_ISGID) as u16 | 0o777;
        *attr.__bindgen_anon_2.ia_gid.as_mut() = (*dir).i_gid;
        lower::change(mnt, d.dentry(), &mut attr)?;

        let below = super::inode::lower_inode(dir);
        let acl = c::get_inode_acl(below, AclType::Default as i32);
        // a filesystem without ACLs has none to give
        let acl = match NonNull::new(acl).map(errptr_to_result) {
            Some(Ok(acl)) => Some(PosixAcl::from_raw(acl.cast())),
            _             => None,
        };
        lower::set_default_acl(mnt, d.dentry(), acl.as_ref())
    }
}

/// @dir's RamDir removed, as @dir is about to be: ENOTEMPTY if there's
/// something in it.
///
/// # Safety
/// @dir is a directory of ours, locked for writing.
pub(super) unsafe fn remove_dir(fs: &PavoFs, dir: *mut c::inode) -> Result<(), Errno> {
    let (Some(ram), Some(d)) = (&fs.ram, unsafe { ram_dir(dir) }) else { return Ok(()) };
    unsafe {
        let _mounter = ram.mnt.as_mounter();
        lower::remove(&ram.mnt, ram.mnt.root(), d.dentry(), true)?;
    }
    // if @dir stays after all, dir_for() makes another
    d.gone.store(true, Release);
    unsafe { ram.unpin(dir) };
    Ok(())
}

/// @inode's last name may have gone: then nothing finds its contents again but
/// who has it open.
///
/// # Safety
/// @inode is ours, held, and its attributes refreshed.
pub(super) unsafe fn name_gone(fs: &PavoFs, inode: *mut c::inode) {
    let Some(ram) = &fs.ram else { return };
    unsafe {
        if (*inode).__bindgen_anon_1.i_nlink == 0 {
            super::share::unwanted(inode);
        }
        if (*inode).__bindgen_anon_1.i_nlink == 0 &&
            (!content_slot(inode).load(Acquire).is_null() || super::share::object(inode).is_some())
        {
            ram.unpin(inode)
        }
    }
}

impl PavoFs {
    /// The filesystem that @lower, a dentry below one of ours, is on.
    ///
    /// # Safety
    /// @lower is held.
    pub(super) unsafe fn mnt_of(&self, lower: *mut c::dentry) -> &LowerMnt {
        match &self.ram {
            Some(ram) if unsafe { ram.mnt.has(lower) } => &ram.mnt,
            _ => &self.lower,
        }
    }

    /// Whether @lower is in RAM.
    ///
    /// # Safety
    /// @lower is held.
    pub(super) unsafe fn in_ram(&self, lower: *mut c::dentry) -> bool {
        self.ram.as_ref().is_some_and(|ram| unsafe { ram.mnt.has(lower) })
    }

    /// Where @victim, which is below a name in @dir, is.
    ///
    /// # Safety
    /// @dir is a directory's dentry of ours, its inode locked, and @victim
    /// is held.
    pub(super) unsafe fn home_of(&self, dir: *mut c::dentry, victim: *mut c::dentry) -> Result<Home<'_>, Errno> {
        unsafe {
            let lower = lower_dentry(dir);
            if self.in_ram(victim) && !self.in_ram(lower) {
                let d = ram_dir((*dir).d_inode).ok_or(Errno::ESTALE)?;
                return Ok(Home { mnt: self.mnt_of(victim), dir: d.dentry() });
            }
            Ok(Home { mnt: self.mnt_of(lower), dir: lower })
        }
    }

    /// Where a name about to be made in @dir would be if it were durable.
    ///
    /// # Safety
    /// As home_of()'s.
    pub(super) unsafe fn below(&self, dir: *mut c::dentry) -> Home<'_> {
        let lower = unsafe { lower_dentry(dir) };
        Home { mnt: unsafe { self.mnt_of(lower) }, dir: lower }
    }

    /// Whether @dentry may be in RAM under the name of @name: it's ignored, or
    /// in a directory that is.
    ///
    /// # Safety
    /// Both are ours, and held.
    pub(super) unsafe fn ignored_as(&self, table: &Table, dentry: *mut c::dentry, name: *mut c::dentry) -> bool {
        unsafe {
            self.in_ram(lower_dentry((*name).d_parent)) || PathBuf::new().is_ok_and(|mut buf| {
                buf.path(name).is_ok_and(|path| {
                    table.ignored((*(*name).d_parent).d_inode, path, is_dir(dentry))
                })
            })
        }
    }

    /// Where the name @dentry, about to be made, goes, by @table: which is
    /// None if there's no RAM layer.
    ///
    /// # Safety
    /// @dentry is ours, its directory locked for writing.
    pub(super) unsafe fn place(&self, table: Option<&Table>, dentry: *mut c::dentry, is_dir: bool)
        -> Result<Home<'_>, Errno>
    {
        unsafe {
            let dir = (*dentry).d_parent;
            let below = self.below(dir);
            let (Some(ram), Some(table)) = (&self.ram, table) else { return Ok(below) };
            if self.in_ram(below.dir) {
                return Ok(below);
            }
            let ignored = |path: &[u8]| table.ignored((*dir).d_inode, path, is_dir);
            // most are short, and room for a long one costs more than the rest
            let mut short = [0; 200];
            let ignored = match path_in(dentry, &mut short) {
                Err(Errno::ENAMETOOLONG) => PathBuf::new()?.path(dentry).map(ignored),
                r => r.map(ignored),
            };
            match ignored {
                Ok(true) => {}
                // one too long to be matched is durable, which is always right
                Ok(false) | Err(Errno::ENAMETOOLONG) => return Ok(below),
                Err(e) => return Err(e),
            }
            match ram.dir_for((*dir).d_inode, below.dir) {
                Ok(dir) => Ok(Home { mnt: &ram.mnt, dir }),
                // full: the disk is behind it
                Err(e) if is_full(e) => Ok(below),
                Err(e) => Err(e),
            }
        }
    }
}

/// @dentry's name.
///
/// # Safety
/// It's held, and its directory locked for as long.
pub(super) unsafe fn name_bytes<'a>(dentry: *mut c::dentry) -> &'a [u8] {
    use crate::util::os_str::OsStrExt;
    unsafe { crate::os::dentry::qstr_name(&(*dentry).__bindgen_anon_1.d_name) }.as_bytes()
}

/// Whether @dentry is a directory's.
///
/// # Safety
/// It's ours, held.
pub(super) unsafe fn is_dir(dentry: *mut c::dentry) -> bool {
    unsafe {
        let inode = (*dentry).d_inode;
        !inode.is_null() && (*inode).i_mode as u32 & c::S_IFMT == c::S_IFDIR
    }
}

/// Whether @e says there's no room, in the tmpfs.
pub(super) fn is_full(e: Errno) -> bool {
    e == Errno::ENOSPC || e == Errno::ENOMEM
}

/// Room for a path.
pub(super) struct PathBuf(KBox<[u8; c::PATH_MAX as usize]>);

impl PathBuf {
    pub(super) fn new() -> Result<Self, Errno> {
        Ok(PathBuf(unsafe { crate::util::alloc::kbox_new_uninit()?.assume_init() }))
    }

    /// @dentry's path in its filesystem, with no slash at the start.
    ///
    /// # Safety
    /// @dentry is held.
    pub(super) unsafe fn path(&mut self, dentry: *mut c::dentry) -> Result<&[u8], Errno> {
        unsafe { path_in(dentry, &mut self.0[..]) }
    }
}

/// @dentry's path in its filesystem, with no slash at the start, in @buf.
///
/// # Safety
/// @dentry is held.
unsafe fn path_in(dentry: *mut c::dentry, buf: &mut [u8]) -> Result<&[u8], Errno> {
    let p = unsafe { c::dentry_path_raw(dentry, buf.as_mut_ptr().cast(), buf.len() as c_int) };
    let p = errptr_to_result(NonNull::new(p).expect("a path, or an error"))?;
    let p = unsafe { core::ffi::CStr::from_ptr(p.as_ptr().cast()) }.to_bytes();
    Ok(p.strip_prefix(b"/").unwrap_or(p))
}

/// To the log, as a warning.
pub(super) fn warn(args: core::fmt::Arguments<'_>) {
    if let Ok(s) = kernel::str::CString::try_from_fmt(args) {
        crate::os::printk::printk_line(b"\x014pavofs: ", s.to_bytes())
    }
}

/// A short name being written.
pub(super) struct Name([u8; 32], usize);

impl Name {
    pub(super) fn new() -> Self {
        Name([0; 32], 0)
    }

    /// @prefix and @n.
    pub(super) fn number(&mut self, prefix: &str, n: u64) -> Result<(), Errno> {
        write!(self, "{prefix}{n:x}").map_err(|_| Errno::ENAMETOOLONG)
    }

    pub(super) fn as_os_str(&self) -> &crate::util::os_str::OsStr {
        crate::util::os_str::OsStrExt::from_bytes(&self.0[..self.1])
    }
}

impl core::fmt::Write for Name {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.0.get_mut(self.1..self.1 + s.len()).ok_or(core::fmt::Error)?;
        room.copy_from_slice(s.as_bytes());
        self.1 += s.len();
        Ok(())
    }
}

/// A name in a directory.
pub(super) struct Entry {
    pub(super) name:   Vec<u8>,
    pub(super) is_dir: bool,
}

/// All the names in @dir, a directory on @mnt.
///
/// # Safety
/// @dir is held.
pub(super) unsafe fn names(mnt: &LowerMnt, dir: *mut c::dentry) -> Result<Vec<Entry>, Errno> {
    #[repr(C)]
    struct Names {
        ctx:   c::dir_context,
        names: Vec<Entry>,
        err:   Option<Errno>,
        some:  bool,
    }

    unsafe extern "C" fn add(ctx: *mut c::dir_context, name: *const crate::util::ffi::c_char, len: c_int,
                             _pos: i64, _ino: u64, ty: u32) -> bool
    {
        // SAFETY: the head of names()'s
        let all = unsafe { &mut *ctx.cast::<Names>() };
        let name = unsafe { core::slice::from_raw_parts(name.cast::<u8>(), len as usize) };
        all.some = true;
        unsafe { c::rust_pavo_still_looks() };
        if name == b"." || name == b".." {
            return true;
        }
        let mut e = Entry { name: Vec::new(), is_dir: ty == c::DT_DIR };
        let r = name.iter().try_for_each(|b| e.name.push(*b)).and_then(|()| all.names.push(e));
        all.err = r.err().map(Errno::from);
        all.err.is_none()
    }

    unsafe {
        let _mounter = mnt.as_mounter();
        let file = lower::open(mnt, dir, c::O_RDONLY | c::O_DIRECTORY)?;
        let mut all = Names { ctx: core::mem::zeroed(), names: Vec::new(), err: None, some: false };
        all.ctx.actor = Some(add);
        loop {
            all.some = false;
            ret_to_result_void(c::iterate_dir(file.as_ptr(), (&raw mut all).cast()))?;
            if let Some(e) = all.err {
                return Err(e);
            }
            if !all.some {
                return Ok(all.names);
            }
        }
    }
}

/// Our inode's pointer to its RamDir, freed with it.
pub(super) type Slot = AtomicPtr<RamDir>;

/// # Safety
/// The slot's inode is being evicted.
pub(super) unsafe fn free_slot(slot: &Slot) {
    if let Some(d) = NonNull::new(slot.swap(null_mut(), AcqRel)) {
        drop(unsafe { KBox::from_raw(d.as_ptr()) });
    }
}
