// SPDX-License-Identifier: GPL-2.0

//! The RAM layer: a private tmpfs, where ignored files are, beside the
//! directory below, where the rest are.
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

use super::inode::ram_dir_slot;
use super::rules::{parse_line, Rule, Rules, TEXT_MAX};
use super::{lower_dentry, PavoFs};

/// In the inode number of what's in RAM: the two filesystems number theirs
/// apart, and the same number on one device would be the same file.
pub(super) const INO: u64 = 1 << 62;

/// The table of ignored names: rules.rs's.
pub(super) struct Table {
    text:  Vec<u8, KVmalloc>,
    rules: Vec<Rule, KVmalloc>,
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

        let mut t = Table { text: Vec::with_capacity_in(bytes.len(), KVmalloc)?, rules: Vec::new_in(KVmalloc) };
        for b in bytes {
            t.text.push(*b)?;
        }
        let mut pos = 0;
        while pos < t.text.len() {
            if let Some(r) = parse_line(&t.text, &mut pos) {
                t.rules.push(r)?;
            }
        }
        Ok(t)
    }

    pub(super) fn ignored(&self, path: &[u8], is_dir: bool) -> bool {
        Rules { text: &self.text, rules: &self.rules }.ignored(path, is_dir)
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
}

#[pin_data]
pub(super) struct Ram {
    pub(super) mnt:   LowerMnt,
    #[pin]
    pub(super) table: Locked<RwSem, Table>,
    /// Our inodes that have a RamDir: a reference held on each
    #[pin]
    dirs:             Locked<Mutex, Vec<Pinned>>,
    /// The next RamDir's name
    next:             AtomicU64,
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
    pub(super) fn new(size: &core::ffi::CStr, table: Table) -> Result<core::pin::Pin<KBox<Ram>>, Errno> {
        let mnt = LowerMnt::tmpfs(size)?;
        kbox_pin_init(pin_init!(Ram {
            mnt,
            table <- new_lock!(table, "pavofs table"),
            dirs <- new_lock!(Vec::new(), "pavofs dirs"),
            next: AtomicU64::new(0),
        }? Errno))
    }

    /// @dir's RamDir, made if it has none.
    ///
    /// # Safety
    /// @dir is a directory of ours over @below, which isn't in RAM, locked for
    /// writing.
    unsafe fn dir_for(&self, dir: *mut c::inode, below: *mut c::dentry) -> Result<*mut c::dentry, Errno> {
        if let Some(d) = unsafe { ram_dir(dir) } {
            return Ok(d.dentry());
        }

        let mut name = Name([0; 16], 0);
        write!(name, "{:x}", self.next.fetch_add(1, Relaxed)).map_err(|_| Errno::ENAMETOOLONG)?;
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
            self.dirs.lock().push(Pinned(NonNull::new(dir).expect("an inode")))?;
            c::ihold(dir);

            let d = new.dentry();
            let slot = ram_dir_slot(dir);
            new._last = NonNull::new(slot.load(Relaxed)).map(|last| KBox::from_raw(last.as_ptr()));
            slot.store(KBox::into_raw(new), Release);
            Ok(d)
        }
    }

    /// Our inodes let go of, for the filesystem to be unmounted: nothing else
    /// uses it any more.
    pub(super) fn release(&self) {
        loop {
            // iput() can't be under the lock: it evicts
            let Some(p) = self.dirs.lock().pop() else { return };
            unsafe { c::iput(p.0.as_ptr()) }
        }
    }

    /// Whether moving the directory @old, below, to @path would leave a file
    /// in RAM that isn't ignored there.
    ///
    /// # Safety
    /// @old is held, and the table's lock for writing.
    pub(super) unsafe fn declassifies(&self, table: &Table, old: *mut c::dentry, path: &[u8]) -> Result<bool, Errno> {
        // what's in them can't change, nor any be made or go: all of that
        // reads the table
        let mut inside: Vec<(NonNull<c::dentry>, NonNull<c::dentry>)> = Vec::new();
        for p in self.dirs.lock().iter() {
            let Some(d) = (unsafe { ram_dir(p.0.as_ptr()) }) else { continue };
            if unsafe { c::is_subdir(d.below.as_ptr(), old) } {
                inside.push((NonNull::new(d.below.as_ptr()).expect("a dentry"),
                             NonNull::new(d.dentry()).expect("a dentry")))?;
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
            for name in unsafe { names(&self.mnt, ram.as_ptr())? }.iter() {
                full.truncate(dir);
                for c in name.name.iter() {
                    full.push(*c)?;
                }
                if !table.ignored(&full, name.is_dir) {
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
    let mut dirs = ram.dirs.lock();
    let at = dirs.iter().position(|p| p.0.as_ptr() == dir);
    let pinned = at.map(|at| dirs.swap_remove(at));
    drop(dirs);
    if let Some(p) = pinned {
        // the caller has @dir too
        unsafe { c::iput(p.0.as_ptr()) }
    }
    Ok(())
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
                buf.path(name).is_ok_and(|path| table.ignored(path, is_dir(dentry)))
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
            if self.in_ram(below.dir) || !table.ignored(PathBuf::new()?.path(dentry)?, is_dir) {
                return Ok(below);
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
        let p = unsafe { c::dentry_path_raw(dentry, self.0.as_mut_ptr().cast(), self.0.len() as c_int) };
        let p = errptr_to_result(NonNull::new(p).expect("a path, or an error"))?;
        let p = unsafe { core::ffi::CStr::from_ptr(p.as_ptr().cast()) }.to_bytes();
        Ok(p.strip_prefix(b"/").unwrap_or(p))
    }
}

/// A short name being written.
struct Name([u8; 16], usize);

impl Name {
    fn as_os_str(&self) -> &crate::util::os_str::OsStr {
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
