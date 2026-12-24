// SPDX-License-Identifier: GPL-2.0

//! Files in RAM with the same contents, which are there once: in an object, a
//! file of the tmpfs's with no name, that nobody writes to. Two builds of one
//! tree make mostly the same files.
//!
//! Only data is shared. All else that a file has stays in the inode below ours,
//! which has its size, and a hole in place of its data; Shared says which object
//! has that. An object is found by its contents' name, git's SHA-256 of a blob.
//! It's made for the second file with its contents: of the first, only the name
//! is kept.
//!
//! A file is looked at once nobody has had it open for writing for a while, by
//! one worker for all mounts. It's given its own data back when it's opened for
//! writing, or cut by its path: so what writes never sees an object. An open
//! counts itself in i_writecount and then looks for one; the worker gives one,
//! then looks at i_writecount, and takes it back if it isn't 0.
//!
//! Readers find the data under Reading (content.rs), which is waited for before
//! it goes from where they may have found it.
//!
//! Locks: the worker's own, which an unmount takes to be rid of it; then our
//! inode's; then the table's, which nothing is taken in, and in which memory is
//! allocated without going to filesystems for it: they'd evict our inodes.

use core::cell::UnsafeCell;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{fence, AtomicPtr, AtomicU32, AtomicUsize, Ordering::*};

use crate::c;
use crate::os::lower::{self, LowerFile};
use crate::util::alloc::{kbox_new, KBox, Vec};
use crate::util::errno::{ret_to_result_void, Errno};

use super::content;
use super::fs_of;
use super::inode::{content_slot, lower_inode, refresh, share_of};
use super::ram::{self, Ram};

type Id = [u8; 32];

pub(super) struct Object {
    file:  LowerFile,
    id:    Id,
    /// The files that have it: under the table's lock
    users: AtomicUsize,
}

impl Object {
    pub(super) fn file(&self) -> *mut c::file {
        self.file.as_ptr()
    }

    pub(super) fn dentry(&self) -> *mut c::dentry {
        unsafe { crate::os::file::File::from_raw(self.file()) }.dentry()
    }

    pub(super) fn inode(&self) -> *mut c::inode {
        unsafe { (*self.dentry()).d_inode }
    }
}

/// What an inode of ours knows of sharing.
pub(super) struct Share {
    /// The object that has its data, if one does
    object: AtomicPtr<Object>,
    /// How often it was about to change
    changes: AtomicU32,
    /// Odd while the inode below has times that aren't the file's, for its data
    /// comes or goes: with ours locked
    moving: AtomicU32,
    /// Whether it's in the worker's list, and the table: under its lock
    state:  AtomicU32,
    /// Where it is in the list
    at:     AtomicUsize,
}

const LISTED: u32 = 1;
const NAMED:  u32 = 2;
/// Above those: the bucket its name is in.
const BUCKET: u32 = 8;

impl Share {
    pub(super) fn new() -> Self {
        Share { object: AtomicPtr::new(null_mut()), changes: AtomicU32::new(0), moving: AtomicU32::new(0),
                state: AtomicU32::new(0), at: AtomicUsize::new(0) }
    }

    /// @f, which reads the inode below's attributes, when they're the file's.
    pub(super) fn steady<R>(&self, mut f: impl FnMut() -> R) -> R {
        loop {
            let was = self.moving.load(Acquire);
            if was & 1 != 0 {
                // Not by the inode's lock: a reader comes here for the atime,
                // and who has the lock may be about to wait for readers
                unsafe { c::rust_pavo_nap() };
                continue;
            }
            let r = f();
            fence(Acquire);
            if self.moving.load(Relaxed) == was {
                return r;
            }
        }
    }
}

/// The object with @inode's data, if it's shared: till Reading ends, or the
/// inode's lock.
///
/// # Safety
/// @inode is ours, held; the caller is Reading or has it locked.
pub(super) unsafe fn object<'a>(inode: *mut c::inode) -> Option<&'a Object> {
    unsafe { share_of(inode).object.load(Acquire).as_ref() }
}

/// Whether @inode's data was shared a moment ago.
///
/// # Safety
/// @inode is ours, held.
pub(super) unsafe fn object_now(inode: *mut c::inode) -> *mut Object {
    unsafe { share_of(inode).object.load(Acquire) }
}

// ── The table ────────────────────────────────────────────────────────────

/// Who has some contents.
enum Has {
    /// One file, an inode of ours, not held: it goes from here before it's freed
    One(NonNull<c::inode>, u32),
    Many(NonNull<Object>),
}

struct Late {
    inode: NonNull<c::inode>,
    due:   u64,
}

struct Table {
    names: [Vec<(Id, Has)>; BUCKETS],
    /// Files to look at, held, the oldest first: from @next on, and None for
    /// one that's been deleted since
    late:  Vec<Option<Late>>,
    next:  usize,
}

const BUCKETS: usize = 4096;
/// How long a file is left alone after its last writer is gone.
const WAIT_MS: u64 = 2000;

struct Global(UnsafeCell<Table>);
// SAFETY: used by with_table() alone, under its lock
unsafe impl Sync for Global {}
static TABLE: Global = Global(UnsafeCell::new(Table { names: [const { Vec::new() }; BUCKETS], late: Vec::new(), next: 0 }));

fn with_table<R>(f: impl FnOnce(&mut Table) -> R) -> R {
    unsafe {
        let flags = c::rust_pavo_objects_lock();
        let r = f(&mut *TABLE.0.get());
        c::rust_pavo_objects_unlock(flags);
        r
    }
}

fn bucket(id: &Id) -> usize {
    (id[0] as usize | (id[1] as usize) << 8) % BUCKETS
}

impl Table {
    fn find(&mut self, id: &Id) -> Option<&mut Has> {
        self.names[bucket(id)].iter_mut().find(|(i, _)| i == id).map(|(_, has)| has)
    }

    /// Every One of @which forgotten, in @buckets.
    fn forget(&mut self, buckets: core::ops::Range<usize>, which: impl Fn(*mut c::inode) -> bool) {
        for b in self.names[buckets].iter_mut() {
            let mut i = 0;
            while i < b.len() {
                match b[i].1 {
                    Has::One(inode, _) if which(inode.as_ptr()) => {
                        unsafe { share_of(inode.as_ptr()) }.state.fetch_and(!NAMED, Relaxed);
                        b.swap_remove(i);
                    }
                    _ => i += 1,
                }
            }
        }
    }
}

/// @object has one user less: freed with the last.
fn put(object: NonNull<Object>) {
    let last = with_table(|t| {
        let o = unsafe { object.as_ref() };
        if o.users.fetch_sub(1, Relaxed) != 1 {
            return false;
        }
        t.names[bucket(&o.id)].retain(|(_, has)| !matches!(has, Has::Many(p) if *p == object));
        true
    });
    if last {
        drop(unsafe { KBox::from_raw(object.as_ptr()) });
    }
}

/// The inode of ours that has @share is being evicted: nobody has it.
///
/// # Safety
/// @inode is that, or one that was never in use.
pub(super) unsafe fn evicted(inode: *mut c::inode, share: &Share) {
    if share.state.load(Relaxed) & NAMED != 0 {
        with_table(|t| unsafe { t.forget_one(inode, share) });
    }
    if let Some(o) = NonNull::new(share.object.swap(null_mut(), AcqRel)) {
        put(o);
    }
}

impl Table {
    /// @inode forgotten, which is NAMED.
    unsafe fn forget_one(&mut self, inode: *mut c::inode, share: &Share) {
        let b = (share.state.load(Relaxed) >> BUCKET) as usize;
        self.forget(b..b + 1, |i| i == inode)
    }

    /// The next file that's due, or how long till one is.
    fn next(&mut self) -> Result<NonNull<c::inode>, u64> {
        // what's done with goes once it's most of it
        if self.next > 1024 && self.next > self.late.len() / 2 {
            let left = self.late.len() - self.next;
            for i in 0..left {
                self.late.swap(i, self.next + i);
                if let Some(l) = &self.late[i] {
                    unsafe { share_of(l.inode.as_ptr()) }.at.store(i, Relaxed);
                }
            }
            self.late.truncate(left);
            self.next = 0;
        }
        while let Some(l) = self.late.get(self.next) {
            if let Some(l) = l {
                let (inode, now) = (l.inode, unsafe { c::rust_ms() });
                if l.due > now {
                    return Err(l.due - now);
                }
                self.unlist(inode);
                return Ok(inode);
            }
            self.next += 1;
        }
        self.late = Vec::new();
        self.next = 0;
        Err(0)
    }

    /// @inode, which is LISTED, taken from the list, with its reference.
    fn unlist(&mut self, inode: NonNull<c::inode>) {
        let share = unsafe { share_of(inode.as_ptr()) };
        self.late[share.at.load(Relaxed)] = None;
        share.state.fetch_and(!LISTED, Relaxed);
    }
}

// ── Files that change ────────────────────────────────────────────────────

/// @inode is open for writing, or about to be cut: it has its data to itself
/// after this.
///
/// # Safety
/// @inode is ours, a regular file, counted in i_writecount; @dentry one of its.
/// It's @locked, or can be.
pub(super) unsafe fn own(inode: *mut c::inode, dentry: *mut c::dentry, locked: bool) -> Result<(), Errno> {
    unsafe {
        let share = share_of(inode);
        share.changes.fetch_add(1, SeqCst);
        fence(SeqCst);
        if share.object.load(Acquire).is_null() {
            return Ok(());
        }
        if !locked {
            c::inode_lock(inode);
        }
        let ret = own_locked(inode, dentry);
        if !locked {
            c::inode_unlock(inode);
        }
        ret
    }
}

unsafe fn own_locked(inode: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
    unsafe {
        let share = share_of(inode);
        let Some(o) = NonNull::new(share.object.load(Acquire)) else { return Ok(()) };
        let fs = fs_of(inode);
        let ram = fs.ram.as_ref().expect("what's shared is in RAM");
        // nobody wants it any more, but who has it open
        let back = in_place(ram, inode, |file| content::copy_data(o.as_ref().file(), file, c::i_size_read(lower_inode(inode))));
        match back {
            Ok(()) => {
                share.object.store(null_mut(), Release);
                refresh(inode);
                ram.unpin(inode);
            }
            // it goes on below, then, from the object
            Err(e) if ram::is_full(e) => {
                punch(ram, inode);
                return content::overflow(fs, dentry, false);
            }
            Err(e) => return Err(e),
        }
        c::rust_pavo_synchronize();
        put(o);
        Ok(())
    }
}

/// @f, which changes the data below @inode, but not what's in the file: so
/// nobody sees its times change.
///
/// # Safety
/// @inode is ours, in RAM, and locked.
unsafe fn in_place(ram: &Ram, inode: *mut c::inode, f: impl FnOnce(*mut c::file) -> Result<(), Errno>) -> Result<(), Errno> {
    unsafe {
        let share = share_of(inode);
        let below = lower_inode(inode);
        let _mounter = ram.mnt.as_mounter();
        let file = lower::open_inode(&ram.mnt, below, c::O_RDWR | c::O_LARGEFILE | c::O_NOATIME)?;
        let (mtime, ctime) = (c::inode_get_mtime(below), c::inode_get_ctime(below));
        share.moving.fetch_add(1, SeqCst);
        fence(SeqCst);
        let ret = f(file.as_ptr());
        c::inode_lock(below);
        c::inode_set_mtime_to_ts(below, mtime);
        c::inode_set_ctime_to_ts(below, ctime);
        c::inode_unlock(below);
        share.moving.fetch_add(1, Release);
        ret
    }
}

/// @inode's data is elsewhere, and its own: content.rs's overflow().
///
/// # Safety
/// @inode is ours, and locked; nobody is Reading here.
pub(super) unsafe fn disown(inode: *mut c::inode) {
    unsafe {
        if let Some(o) = NonNull::new(share_of(inode).object.swap(null_mut(), AcqRel)) {
            c::rust_pavo_synchronize();
            put(o);
        }
    }
}

unsafe fn punch(ram: &Ram, inode: *mut c::inode) {
    let mode = c::FALLOC_FL_PUNCH_HOLE | c::FALLOC_FL_KEEP_SIZE;
    // if it fails, there are two copies
    let _ = unsafe {
        in_place(ram, inode, |file| {
            ret_to_result_void(c::vfs_fallocate(file, mode as i32, 0, i64::MAX & !(c::PAGE_SIZE as i64 - 1)))
        })
    };
}

// ── The worker ───────────────────────────────────────────────────────────

/// A writer of @inode is gone: it's looked at later.
///
/// # Safety
/// @inode is ours, a regular file, held.
pub(super) unsafe fn written(inode: *mut c::inode) {
    unsafe {
        let fs = fs_of(inode);
        let Some(ram) = &fs.ram else { return };
        let share = share_of(inode);
        if !ram.share || (*lower_inode(inode)).i_sb != ram.mnt.sb() || (*inode).__bindgen_anon_1.i_nlink == 0 ||
            !content_slot(inode).load(Acquire).is_null() || share.state.load(Relaxed) & LISTED != 0
        {
            return;
        }
        let listed = with_table(|t| {
            if share.state.fetch_or(LISTED, Relaxed) & LISTED != 0 {
                return false;
            }
            let late = Late { inode: NonNull::new(inode).expect("an inode"), due: c::rust_ms() + WAIT_MS };
            share.at.store(t.late.len(), Relaxed);
            if t.late.push(Some(late)).is_err() {
                share.state.fetch_and(!LISTED, Relaxed);
                return false;
            }
            c::ihold(inode);
            true
        });
        if listed {
            c::rust_pavo_share_later(Some(work), WAIT_MS as u32);
        }
    }
}

/// @inode's last name is gone: it isn't kept for being looked at.
///
/// # Safety
/// @inode is ours, and the caller holds it too.
pub(super) unsafe fn unwanted(inode: *mut c::inode) {
    let share = unsafe { share_of(inode) };
    if share.state.load(Relaxed) & LISTED == 0 {
        return;
    }
    let was = with_table(|t| {
        let listed = share.state.load(Relaxed) & LISTED != 0;
        if listed {
            t.unlist(NonNull::new(inode).expect("an inode"));
        }
        listed
    });
    if was {
        unsafe { c::iput(inode) }
    }
}

/// Its run: what's due looked at.
unsafe extern "C" fn work() {
    unsafe {
        loop {
            c::rust_pavo_sharing_lock();
            let next = with_table(|t| t.next());
            if let Ok(inode) = next {
                // an error leaves a file as it is
                let _ = look(inode.as_ptr());
                c::iput(inode.as_ptr());
            }
            c::rust_pavo_sharing_unlock();
            if let Err(wait) = next {
                if wait > 0 {
                    c::rust_pavo_share_later(Some(work), wait as u32);
                }
                return;
            }
            c::bch2_cond_resched();
        }
    }
}

/// Whether @inode's data can be shared: nobody can change it, or has it mapped.
unsafe fn fit(inode: *mut c::inode, changes: u32) -> bool {
    unsafe {
        let share = share_of(inode);
        let below = lower_inode(inode);
        fs_of(inode).ram.as_ref().is_some_and(|ram| (*below).i_sb == ram.mnt.sb()) &&
            share.changes.load(SeqCst) == changes && !c::rust_open_for_write(inode) && (*inode).__bindgen_anon_1.i_nlink != 0 &&
            share.object.load(Acquire).is_null() && content_slot(inode).load(Acquire).is_null() &&
            !c::rust_mapping_mapped((*below).i_mapping) && (*below).i_blocks != 0 && c::i_size_read(below) > 0
    }
}

/// # Safety
/// The worker's lock is held, and @inode.
unsafe fn look(inode: *mut c::inode) -> Result<(), Errno> {
    unsafe {
        let ram = fs_of(inode).ram.as_ref().expect("it was in RAM");
        let share = share_of(inode);
        let changes = share.changes.load(SeqCst);
        fence(SeqCst);
        if !fit(inode, changes) {
            return Ok(());
        }

        let mut id: Id = [0; 32];
        {
            let _mounter = ram.mnt.as_mounter();
            let file = lower::open_inode(&ram.mnt, lower_inode(inode), c::O_RDONLY | c::O_LARGEFILE | c::O_NOATIME)?;
            ret_to_result_void(c::rust_pavo_blob_id(file.as_ptr(), id.as_mut_ptr()))?;
        }

        enum Found {
            Object(NonNull<Object>),
            Twin(NonNull<c::inode>, u32),
            Nothing,
        }
        // an object has one user more from here on, and a twin is held
        let found = with_table(|t| {
            if share.state.load(Relaxed) & NAMED != 0 {
                t.forget_one(inode, share);
            }
            match t.find(&id) {
                Some(Has::Many(o)) => {
                    o.as_ref().users.fetch_add(1, Relaxed);
                    return Ok(Found::Object(*o));
                }
                Some(Has::One(twin, at)) if !c::igrab(twin.as_ptr()).is_null() => return Ok(Found::Twin(*twin, *at)),
                // one that's going
                Some(Has::One(..)) => {}
                None => {
                    let me = Has::One(NonNull::new(inode).expect("an inode"), changes);
                    t.names[bucket(&id)].push((id, me))?;
                    share.state.store(share.state.load(Relaxed) & LISTED | NAMED | (bucket(&id) as u32) << BUCKET, Relaxed);
                }
            }
            Ok::<_, Errno>(Found::Nothing)
        })?;
        let (object, twin) = match found {
            Found::Nothing => return Ok(()),
            Found::Object(o) => (o, None),
            Found::Twin(twin, at) => match object_of(ram, inode, changes, &id) {
                Ok(o) => (o, Some((twin, at))),
                Err(e) => {
                    c::iput(twin.as_ptr());
                    return Err(e);
                }
            },
        };
        if twin.is_some() {
            object.as_ref().users.fetch_add(1, Relaxed);
        }
        give(inode, changes, object);
        if let Some((twin, at)) = twin {
            give(twin.as_ptr(), at, object);
            c::iput(twin.as_ptr());
        }
        Ok(())
    }
}

/// A new object, with what's in @inode, in the table in place of its twin: with
/// one user, the caller.
unsafe fn object_of(ram: &Ram, inode: *mut c::inode, changes: u32, id: &Id) -> Result<NonNull<Object>, Errno> {
    unsafe {
        let _mounter = ram.mnt.as_mounter();
        let from = lower::open_inode(&ram.mnt, lower_inode(inode), c::O_RDONLY | c::O_LARGEFILE | c::O_NOATIME)?;
        let file = lower::tmpfile(&ram.mnt)?;
        c::inode_lock(inode);
        let copied = if fit(inode, changes) {
            let size = c::i_size_read(lower_inode(inode));
            content::copy_data(from.as_ptr(), file.as_ptr(), size).and_then(|()| lower::set_size(&ram.mnt, &file, size))
        } else {
            Err(Errno::EBUSY)
        };
        c::inode_unlock(inode);
        copied?;
        let o = NonNull::new(KBox::into_raw(kbox_new(Object { file, id: *id, users: AtomicUsize::new(1) })?)).expect("a box");
        with_table(|t| {
            // the twin may have gone, and its name with it
            match t.find(id) {
                Some(has) => {
                    if let Has::One(twin, _) = has {
                        share_of(twin.as_ptr()).state.fetch_and(!NAMED, Relaxed);
                    }
                    *has = Has::Many(o);
                    Ok(())
                }
                None => t.names[bucket(id)].push((*id, Has::Many(o))),
            }
        }).inspect_err(|_| drop(KBox::from_raw(o.as_ptr())))?;
        Ok(o)
    }
}

/// @object given to @inode, if it's still what it was at @changes; a use of it
/// is the caller's, and @inode's or gone after.
unsafe fn give(inode: *mut c::inode, changes: u32, object: NonNull<Object>) {
    unsafe {
        let ram = fs_of(inode).ram.as_ref().expect("it's in RAM");
        let share = share_of(inode);
        c::inode_lock(inode);
        // our inode alone knows of it
        let mut given = fit(inode, changes) && ram.pin(inode).is_ok();
        if given {
            share.object.store(object.as_ptr(), SeqCst);
            // who reads, or maps, its own data is through with that; and an open
            // for writing that didn't see the object is seen here
            c::rust_pavo_synchronize();
            if c::rust_open_for_write(inode) || c::rust_mapping_mapped((*lower_inode(inode)).i_mapping) {
                share.object.store(null_mut(), SeqCst);
                c::rust_pavo_synchronize();
                ram.unpin(inode);
                given = false;
            } else {
                punch(ram, inode);
                refresh(inode);
            }
        }
        c::inode_unlock(inode);
        if !given {
            put(object);
        }
    }
}

/// The worker kept from anything till it's dropped.
pub(super) struct Paused(());

pub(super) fn pause() -> Paused {
    unsafe { c::rust_pavo_sharing_lock() };
    Paused(())
}

impl Drop for Paused {
    fn drop(&mut self) {
        unsafe { c::rust_pavo_sharing_unlock() }
    }
}

/// @sb is being unmounted: nothing here holds an inode of it any more, or finds
/// one.
pub(super) fn unmounting(sb: *mut c::super_block) {
    let _paused = pause();
    let mut at = 0;
    loop {
        // iput() evicts, which takes the lock
        let next = with_table(|t| {
            // on from where the last one was
            while let Some(l) = t.late.get(at) {
                at += 1;
                match l {
                    Some(l) if unsafe { (*l.inode.as_ptr()).i_sb } == sb => {
                        let inode = l.inode;
                        t.unlist(inode);
                        return Some(inode);
                    }
                    _ => {}
                }
            }
            None
        });
        let Some(inode) = next else { break };
        unsafe { c::iput(inode.as_ptr()) }
    }
    with_table(|t| t.forget(0..BUCKETS, |i| unsafe { (*i).i_sb } == sb));
}

/// No more runs of the worker: for the module to go.
pub(super) fn stop() {
    unsafe { c::rust_pavo_share_stop() }
}
