// SPDX-License-Identifier: GPL-2.0

//! Files in RAM with the same contents, which are there once: in an object, a
//! file of the tmpfs's with no name, that nobody writes to. Two builds of one
//! tree make mostly the same files.
//!
//! Only data is shared. All else that a file has stays in the inode below that's
//! its own, which has its size, and a hole in place of its data; Share says which
//! object has that. An object is found by its contents' name, git's SHA-256 of a
//! blob. It's made for the second file with its contents: of the first, only the
//! name is kept.
//!
//! Making one takes no room: it's a file in RAM that has the data already, one of
//! the two, its host. When a host changes, its data has to be copied, if others
//! have the object still; with no room for that in RAM the host goes on below,
//! and leaves the object what it had. A file whose contents went below for want
//! of room can have an object, but not be its host: that would keep a disk busy
//! that's another mount's.
//!
//! A file is looked at once nobody has had it open for writing for a while, by
//! one worker for all mounts. It's given its own data back when it's opened for
//! writing, or cut by its path: so what writes never sees an object. An open
//! counts itself in i_writecount and then looks for one; the worker gives one,
//! then looks at i_writecount, and takes it back if it isn't 0.
//!
//! Readers find the data under Reading (content.rs). A file's use of an object is
//! dropped, and the data it had itself freed, when nobody reads that file: Left,
//! which the worker sees to. Only what goes from under others that have the object,
//! as a host changes, is for all readers to be through with: who writes waits for
//! that. The worker never does: one of them may wait for memory, which is its to free.
//!
//! Locks: the worker's own, which an unmount takes to be rid of it; then our
//! inode's; then the table's, which nothing is taken in, and in which memory is
//! allocated without going to filesystems for it: they'd evict our inodes.

use core::cell::UnsafeCell;
use core::mem::take;
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{fence, AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering::*};

use crate::c;
use crate::os::lower::{self, Handle, LowerFile, LowerMnt};
use crate::util::alloc::{kbox_new, KBox, Vec};
use crate::util::errno::{ret_to_result_void, Errno};

use super::content::{self, content_inode, Reading};
use super::fs_of;
use super::inode::{content_slot, lower_inode, refresh, share_of};
use super::ram::{self, Ram};
use super::{evict, lower_dentry, reflink, PavoFs};

pub(super) type Id = [u8; 32];

pub(super) struct Object {
    /// Held open. It's one of the files that have it, that one's own below, till
    /// it changes: then another is made, but for the last user
    file:  AtomicPtr<c::file>,
    id:    Id,
    /// The files that have it: under the table's lock
    users: AtomicUsize,
}

impl Drop for Object {
    fn drop(&mut self) {
        unsafe { c::fput(*self.file.get_mut()) }
    }
}

/// These are true as long as the caller is Reading.
impl Object {
    pub(super) fn file(&self) -> *mut c::file {
        self.file.load(Acquire)
    }

    pub(super) fn dentry(&self) -> *mut c::dentry {
        unsafe { crate::os::file::File::from_raw(self.file()) }.dentry()
    }

    pub(super) fn inode(&self) -> *mut c::inode {
        unsafe { (*self.dentry()).d_inode }
    }

    /// Whether its data is @inode's own, below: @inode is its host.
    unsafe fn is_in(&self, inode: *mut c::inode) -> bool {
        let _reading = Reading::start();
        self.inode() == unsafe { content_inode(inode) }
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
    /// Some may be reading an object in its own data still: own_unwaited()'s
    unwaited: AtomicBool,
}

const LISTED: u32 = 1;
const NAMED:  u32 = 2;
/// It's below, and was looked at since it changed.
const SEEN:   u32 = 4;
/// Above those: the bucket its name is in.
const BUCKET: u32 = 8;

impl Share {
    pub(super) fn new() -> Self {
        Share { object: AtomicPtr::new(null_mut()), changes: AtomicU32::new(0), moving: AtomicU32::new(0),
                state: AtomicU32::new(0), at: AtomicUsize::new(0), unwaited: AtomicBool::new(false) }
    }

    /// How often its file was about to change.
    pub(super) fn changes(&self) -> u32 {
        self.changes.load(SeqCst)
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
    /// Of files below, by the filesystem too, one that had the contents
    below: [Vec<(Id, *mut c::super_block, Handle)>; BUCKETS],
    /// The filesystems below, and how many mounts are over each
    disks: Vec<(*mut c::super_block, usize)>,
    /// Our mounts with a RAM layer
    rams:  Vec<*mut c::super_block>,
    /// Files to look at, held, the oldest first: from @next on, and None for
    /// one that's been deleted since
    late:  Vec<Option<Late>>,
    next:  usize,
}

const BUCKETS: usize = 4096;
/// How long a file is left alone after its last writer is gone: but not if
/// there's LITTLE room.
const WAIT_MS: u64 = 2000;
/// And if there is: a file that's open for writing still is looked at again.
const LITTLE_MS: u64 = 10;
/// How often there's a look at how much room and memory is left, at least.
const TICK_MS: u32 = 1000;
/// And at whether a file is still read whose data has moved.
const READ_MS: u32 = 50;
/// Less than an eighth of RAM's limit is left, or was a moment ago.
static LITTLE: AtomicBool = AtomicBool::new(false);

struct Global(UnsafeCell<Table>);
// SAFETY: used by with_table() alone, under its lock
unsafe impl Sync for Global {}
static TABLE: Global = Global(UnsafeCell::new(Table { names: [const { Vec::new() }; BUCKETS], below: [const { Vec::new() }; BUCKETS], disks: Vec::new(), rams: Vec::new(), late: Vec::new(), next: 0 }));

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
                let due = if LITTLE.load(Relaxed) { l.due - WAIT_MS + LITTLE_MS } else { l.due };
                if due > now {
                    return Err(due - now);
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

/// The file on @sb that had what @id names, if that isn't @me; if none is known,
/// it's @me from here on.
pub(super) fn known_below(id: &Id, sb: *mut c::super_block, me: Handle) -> Result<Option<Handle>, Errno> {
    with_table(|t| {
        let b = &mut t.below[bucket(id)];
        if let Some((_, _, h)) = b.iter().find(|(i, s, _)| i == id && *s == sb) {
            return Ok((*h != me).then_some(*h));
        }
        b.push((*id, sb, me))?;
        Ok(None)
    })
}

/// known_below()'s of @id is @me.
pub(super) fn now_below(id: &Id, sb: *mut c::super_block, me: Handle) {
    with_table(|t| {
        if let Some(e) = t.below[bucket(id)].iter_mut().find(|(i, s, _)| i == id && *s == sb) {
            e.2 = me;
        }
    })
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
            if share.unwaited.load(Acquire) {
                c::rust_pavo_synchronize();
                share.unwaited.store(false, Release);
            }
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

/// own(), of an inode that's locked, or that nobody else uses.
///
/// # Safety
/// As own()'s; the caller isn't Reading.
pub(super) unsafe fn own_locked(inode: *mut c::inode, dentry: *mut c::dentry) -> Result<(), Errno> {
    unsafe {
        let share = share_of(inode);
        let Some(o) = NonNull::new(share.object.load(Acquire)) else { return Ok(()) };
        let fs = fs_of(inode);
        let ram = fs.ram.as_ref().expect("what's shared is in RAM");

        if o.as_ref().is_in(inode) {
            if !last(o) {
                // who has it mapped would see what's written
                let mapping = (*content_inode(inode)).i_mapping;
                if content::mapped(mapping) || rehouse(ram, o).is_err() {
                    return content::overflow(fs, inode, lower_dentry(dentry), false).map(|_| ());
                }
                share.object.store(null_mut(), Release);
                c::rust_pavo_synchronize();
                put(o);
                // or has got it from the object since
                if content::mapped(mapping) {
                    return content::overflow(fs, inode, lower_dentry(dentry), false).map(|_| ());
                }
            } else {
                share.object.store(null_mut(), Release);
                c::rust_pavo_synchronize();
                drop(KBox::from_raw(o.as_ptr()));
            }
            unpin(ram, inode);
            return Ok(());
        }

        let back = in_place(fs, inode, |file| {
            let _reading = Reading::start();
            content::copy_data(o.as_ref().file(), file, c::i_size_read(content_inode(inode)))
        });
        match back {
            Ok(()) => {
                share.object.store(null_mut(), Release);
                refresh(inode);
                unpin(ram, inode);
            }
            // it goes on below, then, from the object
            Err(e) if ram::is_full(e) && content_slot(inode).load(Acquire).is_null() => {
                punch(fs, inode);
                return content::overflow(fs, inode, lower_dentry(dentry), false).map(|_| ());
            }
            Err(e) => return Err(e),
        }
        c::rust_pavo_synchronize();
        put(o);
        Ok(())
    }
}

/// What's to be done once nobody reads what they found before: by the worker.
struct Later {
    next:   *mut Later,
    /// A use of an object, or, if it was the last, the object, if it's of one
    object: Option<NonNull<Object>>,
    last:   bool,
    /// The file it was in
    file:   *mut c::file,
}

static LATER: AtomicPtr<Later> = AtomicPtr::new(null_mut());

/// Those of them that wait already, and what for: under the worker's lock.
struct Waiting(UnsafeCell<(*mut Later, crate::util::ffi::c_ulong)>);
unsafe impl Sync for Waiting {}
static WAITING: Waiting = Waiting(UnsafeCell::new((null_mut(), 0)));

/// What a file had till its data was elsewhere, for when nobody reads it.
pub(super) struct Left {
    next:   *mut Left,
    /// The file's, held
    inode:  *mut c::inode,
    /// Its use of an object, or, if it was the last, the object
    object: Option<NonNull<Object>>,
    last:   bool,
    /// What it had itself, in RAM
    file:   Option<LowerFile>,
}

static LEFT: AtomicPtr<Left> = AtomicPtr::new(null_mut());

/// One to fill in: first, as nothing can fail once it's needed.
pub(super) fn new_left() -> Result<KBox<Left>, Errno> {
    Ok(kbox_new(Left { next: null_mut(), inode: null_mut(), object: None, last: false, file: None })?)
}

impl Left {
    /// Nobody reads it any more: true if there's nothing left of it in RAM.
    unsafe fn done(&self, inode: *mut c::inode) -> bool {
        unsafe {
            let ram = fs_of(inode).ram.as_ref().expect("it was in RAM");
            let freed = self.file.as_ref().is_some_and(|f| content::free_pages(ram, f.as_ptr()));
            match self.object {
                Some(o) if self.last => drop(KBox::from_raw(o.as_ptr())),
                Some(o) => put(o),
                None => {}
            }
            freed
        }
    }
}

/// @left done with now, if nobody reads @inode, which had that, or soon after. True if
/// its RAM is free.
///
/// # Safety
/// @inode is ours, held, and has its data elsewhere already.
unsafe fn leave(inode: *mut c::inode, mut left: KBox<Left>, cant_wait: bool) -> bool {
    unsafe {
        if !cant_wait && !content::being_read(inode) {
            return left.done(inode);
        }
        c::ihold(inode);
        left.inode = inode;
        push_left(left);
        c::rust_pavo_share_now(Some(work));
        false
    }
}

fn push_left(left: KBox<Left>) {
    let left = KBox::into_raw(left);
    let mut head = LEFT.load(Relaxed);
    loop {
        unsafe { (*left).next = head };
        match LEFT.compare_exchange_weak(head, left, AcqRel, Relaxed) {
            Ok(_)    => return,
            Err(now) => head = now,
        }
    }
}

/// All that's Later or Left done, but for what somebody reads still.
///
/// # Safety
/// The worker's lock is held.
unsafe fn done_waiting() {
    unsafe {
        let waiting = &mut *WAITING.0.get();
        loop {
            if waiting.0.is_null() {
                waiting.0 = LATER.swap(null_mut(), AcqRel);
                if waiting.0.is_null() {
                    break;
                }
                waiting.1 = c::rust_pavo_readers_now();
            }
            if !c::rust_pavo_readers_gone(waiting.1) {
                break;
            }
            let mut at = core::mem::replace(&mut waiting.0, null_mut());
            while let Some(l) = NonNull::new(at) {
                let l = KBox::from_raw(l.as_ptr());
                at = l.next;
                if !l.file.is_null() {
                    c::fput(l.file);
                }
                match l.object {
                    Some(o) if l.last => drop(KBox::from_raw(o.as_ptr())),
                    Some(o) => put(o),
                    None => {}
                }
            }
        }
        let mut at = LEFT.swap(null_mut(), AcqRel);
        while let Some(l) = NonNull::new(at) {
            let l = KBox::from_raw(l.as_ptr());
            let inode = l.inode;
            at = l.next;
            if content::being_read(inode) {
                push_left(l);
                continue;
            }
            if l.done(inode) {
                c::rust_pavo_got_on();
            }
            c::iput(inode);
        }
    }
}

/// Whether done_waiting() has left anything, that's of @sb, unless it's NULL.
///
/// # Safety
/// The worker's lock is held.
unsafe fn waits(sb: *mut c::super_block) -> bool {
    unsafe {
        let mut at = LEFT.load(Acquire);
        while let Some(l) = at.as_ref() {
            if sb.is_null() || (*l.inode).i_sb == sb {
                return true;
            }
            at = l.next;
        }
        !(*WAITING.0.get()).0.is_null()
    }
}

/// own_locked() for who can't wait for readers, as mmap's lock is held, which one
/// of them may want for the page it reads to. If it's not to be had so, @inode
/// is left as it is.
///
/// # Safety
/// @inode is ours, a regular file, locked.
pub(super) unsafe fn own_unwaited(inode: *mut c::inode) -> Result<(), Errno> {
    unsafe {
        let share = share_of(inode);
        share.changes.fetch_add(1, SeqCst);
        fence(SeqCst);
        let Some(o) = NonNull::new(share.object.load(Acquire)) else { return Ok(()) };
        let fs = fs_of(inode);
        let ram = fs.ram.as_ref().expect("what's shared is in RAM");
        // first, as nothing can fail once it's needed
        let mut later = kbox_new(Later { next: null_mut(), object: Some(o), last: false, file: null_mut() })?;

        if o.as_ref().is_in(inode) {
            later.last = last(o);
            if !later.last {
                let mapping = (*content_inode(inode)).i_mapping;
                if content::mapped(mapping) {
                    return Ok(());
                }
                match moved_out(ram, o) {
                    Ok(was) => later.file = was,
                    Err(_)  => return Ok(()),
                }
                // Another file's mapping got it from the object since: back, then. One
                // that hasn't been seen here sees that it's moved
                if content::mapped(mapping) {
                    later.file = o.as_ref().file.swap(later.file, SeqCst);
                    later.object = None;
                    done_later(later);
                    return Ok(());
                }
            }
            // who writes to it waits, in own()
            share.unwaited.store(true, SeqCst);
        } else {
            let back = in_place(fs, inode, |file| {
                let _reading = Reading::start();
                content::copy_data(o.as_ref().file(), file, c::i_size_read(content_inode(inode)))
            });
            if let Err(e) = back {
                // as much as was copied isn't seen, and goes
                punch(fs, inode);
                return if ram::is_full(e) { Ok(()) } else { Err(e) };
            }
        }
        share.object.store(null_mut(), Release);
        refresh(inode);
        unpin(ram, inode);

        done_later(later);
        Ok(())
    }
}

/// @later done by the worker, soon.
fn done_later(later: KBox<Later>) {
    let later = KBox::into_raw(later);
    let mut head = LATER.load(Relaxed);
    loop {
        unsafe { (*later).next = head };
        match LATER.compare_exchange_weak(head, later, AcqRel, Relaxed) {
            Ok(_)    => break,
            Err(now) => head = now,
        }
    }
    unsafe { c::rust_pavo_share_now(Some(work)) }
}

/// @inode needn't be kept in memory for its data, unless that's below.
unsafe fn unpin(ram: &Ram, inode: *mut c::inode) {
    unsafe {
        if content_slot(inode).load(Acquire).is_null() {
            ram.unpin(inode)
        }
    }
}

/// Whether the caller's use of @object was the only one: then nobody finds it
/// any more, and it's the caller's to free.
fn last(object: NonNull<Object>) -> bool {
    with_table(|t| {
        let o = unsafe { object.as_ref() };
        if o.users.load(Relaxed) != 1 {
            return false;
        }
        o.users.store(0, Relaxed);
        t.names[bucket(&o.id)].retain(|(_, has)| !matches!(has, Has::Many(p) if *p == object));
        true
    })
}

/// @object's data copied out of its host, which nobody but the caller, who has
/// that locked, can do.
unsafe fn rehouse(ram: &Ram, object: NonNull<Object>) -> Result<(), Errno> {
    unsafe {
        let was = moved_out(ram, object)?;
        c::rust_pavo_synchronize();
        c::fput(was);
        Ok(())
    }
}

/// rehouse(), but for the wait: returns the file it was in, for after that.
unsafe fn moved_out(ram: &Ram, object: NonNull<Object>) -> Result<*mut c::file, Errno> {
    unsafe {
        let o = object.as_ref();
        let _mounter = ram.mnt.as_mounter();
        let file = lower::tmpfile(&ram.mnt)?;
        let size = c::i_size_read(o.inode());
        content::copy_data(o.file(), file.as_ptr(), size)?;
        lower::set_size(&ram.mnt, &file, size)?;
        Ok(o.file.swap(file.into_raw(), SeqCst))
    }
}

/// Whether files other than @inode have the object that it has.
///
/// # Safety
/// @inode is ours, and locked.
pub(super) unsafe fn has_others(inode: *mut c::inode) -> bool {
    unsafe { share_of(inode).object.load(Acquire).as_ref() }.is_some_and(|o| o.users.load(Relaxed) > 1)
}

/// Whether what the file below @inode has in RAM is nobody else's, nor will be:
/// @inode is as good as gone, and has no object from here on if so.
///
/// # Safety
/// @inode is ours, held, of a mount that nobody uses any more, and that
/// unmounting() is done with; it's a regular file.
pub(super) unsafe fn let_go(inode: *mut c::inode) -> bool {
    unsafe {
        // it went below, and may have left what it had in RAM to an object
        if !content_slot(inode).load(Acquire).is_null() {
            return false;
        }
        let share = share_of(inode);
        if let Some(o) = NonNull::new(share.object.load(Acquire)) {
            // the worker may be about to give it to a file of another mount's
            if !o.as_ref().is_in(inode) || !last(o) {
                return false;
            }
            share.object.store(null_mut(), Release);
            drop(KBox::from_raw(o.as_ptr()));
        }
        true
    }
}

/// @f, which changes the data of the file below that's @inode's own, but not
/// what's in @inode: so nobody sees its times change.
///
/// # Safety
/// @inode is ours, and locked.
pub(super) unsafe fn in_place(fs: &PavoFs, inode: *mut c::inode, f: impl FnOnce(*mut c::file) -> Result<(), Errno>) -> Result<(), Errno> {
    unsafe {
        let share = share_of(inode);
        let (mnt, below) = home(fs, inode);
        let _mounter = mnt.as_mounter();
        let file = lower::open_inode(mnt, below, c::O_RDWR | c::O_LARGEFILE | c::O_NOATIME)?;
        let (mtime, ctime) = (c::inode_get_mtime(below), c::inode_get_ctime(below));
        share.moving.fetch_add(1, SeqCst);
        fence(SeqCst);
        let ret = f(file.as_ptr());
        c::inode_lock(below);
        c::inode_set_mtime_to_ts(below, mtime);
        c::inode_set_ctime_to_ts(below, ctime);
        c::inode_unlock(below);
        c::rust_mark_inode_dirty(below);
        share.moving.fetch_add(1, Release);
        ret
    }
}

/// The inode below that's @inode's own, for all but its name, and where it is.
unsafe fn home(fs: &PavoFs, inode: *mut c::inode) -> (&LowerMnt, *mut c::inode) {
    unsafe {
        let below = content_inode(inode);
        match &fs.ram {
            Some(ram) if (*below).i_sb == ram.mnt.sb() => (&ram.mnt, below),
            _ => (&fs.lower, below),
        }
    }
}

/// @inode's data is elsewhere now, and its own: content.rs's overflow(). What it
/// had in RAM, in @from, goes, unless others have that. True if it's gone already.
///
/// # Safety
/// @inode is ours, and locked, and had @from below it.
pub(super) unsafe fn disown(inode: *mut c::inode, from: LowerFile, mut left: KBox<Left>, cant_wait: bool) -> bool {
    unsafe {
        let own = match NonNull::new(share_of(inode).object.swap(null_mut(), AcqRel)) {
            None => true,
            Some(o) => {
                let hosted = {
                    let _reading = Reading::start();
                    o.as_ref().inode() == (*from.as_ptr()).f_inode
                };
                // its other users were rid of their readers before they were of it
                left.last = last(o);
                left.object = Some(o);
                // else it had none
                hosted && left.last
            }
        };
        if own {
            left.file = Some(from);
        }
        leave(inode, left, cant_wait)
    }
}

unsafe fn punch(fs: &PavoFs, inode: *mut c::inode) {
    let mode = c::FALLOC_FL_PUNCH_HOLE | c::FALLOC_FL_KEEP_SIZE;
    // if it fails, there are two copies
    let _ = unsafe {
        in_place(fs, inode, |file| {
            // all of the last page, or it's zeroed and kept
            let page = c::PAGE_SIZE as i64;
            let size = (c::i_size_read(content_inode(inode)) + page - 1) & !(page - 1);
            ret_to_result_void(c::vfs_fallocate(file, mode as i32, 0, size))
        })
    };
}

/// RAM is full: what's waiting to be looked at is, at once.
pub(super) fn full() {
    if !LITTLE.swap(true, Relaxed) {
        unsafe { c::rust_pavo_share_now(Some(work)) }
    }
}

// ── The worker ───────────────────────────────────────────────────────────

/// Somebody who had @inode open is gone, a @writer or not: it's looked at later.
///
/// # Safety
/// @inode is ours, a regular file, held.
pub(super) unsafe fn closed(inode: *mut c::inode, writer: bool) {
    unsafe {
        let share = share_of(inode);
        if share.state.load(Relaxed) & (LISTED | if writer { 0 } else { SEEN }) != 0 ||
            (*inode).__bindgen_anon_1.i_nlink == 0
        {
            return;
        }
        let ram = fs_of(inode).ram.as_ref().filter(|ram| (*lower_inode(inode)).i_sb == ram.mnt.sb());
        let worth = match ram {
            Some(ram) => writer && ram.share,
            None      => reflink::worth(inode, writer),
        };
        if !worth {
            return;
        }
        if list(inode) {
            // looked at now and then: it costs more than the rest of this
            static WRITTEN: AtomicU32 = AtomicU32::new(0);
            if let Some(ram) = ram && WRITTEN.fetch_add(1, Relaxed) % 32 == 0 && content::little_room(&ram.mnt) {
                full();
            }
            if LITTLE.load(Relaxed) {
                c::rust_pavo_share_now(Some(work));
            } else {
                c::rust_pavo_share_later(Some(work), WAIT_MS as u32);
            }
        }
    }
}

/// @inode put in the worker's list, unless it's there: whether it was.
///
/// # Safety
/// @inode is ours, a regular file, held.
unsafe fn list(inode: *mut c::inode) -> bool {
    let share = unsafe { share_of(inode) };
    with_table(|t| {
        if share.state.fetch_or(LISTED, Relaxed) & LISTED != 0 {
            return false;
        }
        let late = Late { inode: NonNull::new(inode).expect("an inode"), due: unsafe { c::rust_ms() } + WAIT_MS };
        share.at.store(t.late.len(), Relaxed);
        if t.late.push(Some(late)).is_err() {
            share.state.fetch_and(!LISTED, Relaxed);
            return false;
        }
        unsafe { c::ihold(inode) };
        true
    })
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
        let mut looked = 0u32;
        loop {
            c::rust_pavo_sharing_lock();
            done_waiting();
            let waits = waits(null_mut());
            // looking at files takes memory: not what others wait for
            let low = c::rust_pavo_low();
            if low && make_room() {
                c::rust_pavo_sharing_unlock();
                c::bch2_cond_resched();
                continue;
            }
            let mut next = with_table(|t| t.next());
            if low {
                // Nor what it'd wait for itself, with nobody else to make room: so
                // these aren't shared
                for _ in 0..1024 {
                    let Ok(inode) = next else { break };
                    c::iput(inode.as_ptr());
                    next = with_table(|t| t.next());
                }
            }
            if let Ok(inode) = next {
                // an error leaves a file as it is
                if !low {
                    let _ = look(inode.as_ptr());
                }
                if let Some(ram) = &fs_of(inode.as_ptr()).ram && LITTLE.load(Relaxed) {
                    LITTLE.store(content::little_room(&ram.mnt), Relaxed);
                }
                c::iput(inode.as_ptr());
            }
            // now and then, too, if files come faster than they're looked at
            looked += 1;
            let more = (next.is_err() || looked % 64 == 0) && make_room() || next.is_ok();
            c::rust_pavo_sharing_unlock();
            if let (Err(wait), false) = (next, more) {
                let mounted = with_table(|t| !t.rams.is_empty());
                if wait > 0 || mounted || waits {
                    let most = if waits { READ_MS } else { TICK_MS };
                    c::rust_pavo_share_later(Some(work), if wait == 0 { most } else { most.min(wait as u32) });
                }
                return;
            }
            c::bch2_cond_resched();
        }
    }
}

/// What sharing hasn't made room for goes below, if there's too little. Whether
/// something did.
///
/// # Safety
/// The worker's lock is held.
unsafe fn make_room() -> bool {
    unsafe {
        c::rust_pavo_looks();
        // nobody is unmounted while they are used
        let mut mounts: Vec<*mut c::super_block> = Vec::new();
        with_table(|t| for sb in t.rams.iter() {
            // one left out is looked at next time
            let _ = mounts.push(*sb);
        });
        let Some(ram) = mounts.first().and_then(|sb| {
            crate::os::super_block::SuperBlock::<PavoFs>::from_raw(*sb).data().ram.as_ref()
        }) else {
            c::rust_pavo_room(true);
            return false;
        };
        let bytes = evict::wanted(ram);
        if bytes == 0 {
            c::rust_pavo_room(false);
            c::rust_pavo_spare();
            return false;
        }
        // if all of it is in use, not again till the next tick
        let low = c::rust_pavo_low();
        if low {
            c::rust_pavo_first(true);
        }
        let moved = evict::evict(&mounts, bytes).unwrap_or(0);
        if low {
            c::rust_pavo_first(false);
        }
        LITTLE.store(content::little_room(&ram.mnt), Relaxed);
        let some = moved >= bytes / 2;
        // if it's too little, there may be more by now: others write meanwhile
        // or who reads what has moved is through with it soon
        c::rust_pavo_room(moved == 0 && !waits(null_mut()));
        some
    }
}

/// Whether @inode's data can be shared: nobody can change it, or has it mapped.
unsafe fn fit(inode: *mut c::inode, changes: u32) -> bool {
    unsafe {
        let share = share_of(inode);
        let below = content_inode(inode);
        // only what's in RAM by its name: the rest is durable
        named_in_ram(inode) && !saved(inode) && share.changes.load(SeqCst) == changes && !c::rust_open_for_write(inode) &&
            (*inode).__bindgen_anon_1.i_nlink != 0 && share.object.load(Acquire).is_null() &&
            !content::mapped((*below).i_mapping) && c::i_size_read(below) > 0 &&
            (below != lower_inode(inode) || (*below).i_blocks != 0)
    }
}

/// Whether @inode's mount has all that's in RAM below already, to be given its
/// names: contents that went below are what has been saved, not a copy.
unsafe fn saved(inode: *mut c::inode) -> bool {
    unsafe { fs_of(inode).ram.as_ref().is_some_and(|ram| ram.staged.lock().is_some()) }
}

unsafe fn named_in_ram(inode: *mut c::inode) -> bool {
    unsafe { fs_of(inode).ram.as_ref().is_some_and(|ram| (*lower_inode(inode)).i_sb == ram.mnt.sb()) }
}

/// # Safety
/// The worker's lock is held, and @inode.
unsafe fn look(inode: *mut c::inode) -> Result<(), Errno> {
    unsafe {
        let share = share_of(inode);
        let changes = share.changes.load(SeqCst);
        fence(SeqCst);
        // Who closes it lists it first, and is a writer till a moment after: there
        // may be no other close
        if c::rust_open_for_write(inode) && (*inode).__bindgen_anon_1.i_nlink != 0 {
            list(inode);
            return Ok(());
        }
        if !named_in_ram(inode) {
            share.state.fetch_or(SEEN, Relaxed);
            return reflink::look(inode, changes);
        }
        if !fit(inode, changes) {
            return Ok(());
        }

        let mut id: Id = [0; 32];
        {
            let (mnt, below) = home(fs_of(inode), inode);
            let _mounter = mnt.as_mounter();
            let file = lower::open_inode(mnt, below, c::O_RDONLY | c::O_LARGEFILE | c::O_NOATIME)?;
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
            Found::Twin(twin, at) => {
                // one that's in RAM is the host: this, or the twin
                let made = host(inode, changes, &id).or_else(|e| {
                    if e == Errno::EXDEV { host(twin.as_ptr(), at, &id) } else { Err(e) }
                });
                match made {
                    Ok(o) => (o, Some((twin, at))),
                    Err(e) => {
                        c::iput(twin.as_ptr());
                        return Err(e);
                    }
                }
            }
        };
        give(inode, changes, object);
        if let Some((twin, at)) = twin {
            give(twin.as_ptr(), at, object);
            c::iput(twin.as_ptr());
        }
        Ok(())
    }
}

/// A new object in @inode, its host from here on, in the table in place of the
/// twin: with two users more, for the caller to give() to each. EXDEV if @inode's data isn't in RAM.
unsafe fn host(inode: *mut c::inode, changes: u32, id: &Id) -> Result<NonNull<Object>, Errno> {
    unsafe {
        // its own mount's, which keeps it in memory: the twin's may be another
        let ram = fs_of(inode).ram.as_ref().expect("it's in RAM");
        let below = content_inode(inode);
        if (*below).i_sb != ram.mnt.sb() {
            return Err(Errno::EXDEV);
        }
        let _mounter = ram.mnt.as_mounter();
        let file = lower::open_inode(&ram.mnt, below, c::O_RDONLY | c::O_LARGEFILE | c::O_NOATIME)?;
        let mut left = new_left()?;
        let o = NonNull::new(KBox::into_raw(kbox_new(Object {
            file: AtomicPtr::new(file.into_raw()), id: *id, users: AtomicUsize::new(3),
        })?)).expect("a box");
        let share = share_of(inode);
        c::inode_lock(inode);
        let mut made = if fit(inode, changes) { ram.pin(inode) } else { Err(Errno::EBUSY) };
        if made.is_ok() {
            share.object.store(o.as_ptr(), SeqCst);
            // as give()'s: but nothing of it goes, so readers aren't waited for
            fence(SeqCst);
            if c::rust_open_for_write(inode) {
                made = Err(Errno::EBUSY);
            }
        }
        let made = made.and_then(|()| with_table(|t| {
            // the twin may have gone, and its name with it
            match t.find(id) {
                Some(has) => {
                    if let Has::One(twin, _) = has {
                        share_of(twin.as_ptr()).state.fetch_and(!NAMED, Relaxed);
                    }
                    *has = Has::Many(o);
                    Ok(())
                }
                None => Ok(t.names[bucket(id)].push((*id, Has::Many(o)))?),
            }
        }));
        if made.is_err() {
            share.object.store(null_mut(), SeqCst);
            // nobody else knows of it
            left.object = Some(o);
            left.last = true;
            leave(inode, left, false);
            unpin(ram, inode);
        }
        c::inode_unlock(inode);
        made.map(|()| o)
    }
}

/// @object given to @inode, if it's still what it was at @changes; a use of it
/// is the caller's, and @inode's or gone after. A host has one of its own.
unsafe fn give(inode: *mut c::inode, changes: u32, object: NonNull<Object>) {
    unsafe {
        let fs = fs_of(inode);
        let ram = fs.ram.as_ref().expect("it's in RAM");
        let share = share_of(inode);
        let Ok(mut left) = new_left() else { return put(object) };
        c::inode_lock(inode);
        // our inode alone knows of it
        if fit(inode, changes) && ram.pin(inode).is_ok() {
            share.object.store(object.as_ptr(), SeqCst);
            // who reads, or maps, its own data is through with that; and an open
            // for writing that didn't see the object is seen here
            if !unread(inode) || c::rust_open_for_write(inode) || content::mapped((*content_inode(inode)).i_mapping) {
                share.object.store(null_mut(), SeqCst);
                left.object = Some(object);
                leave(inode, left, false);
                unpin(ram, inode);
            } else {
                punch(fs, inode);
                refresh(inode);
            }
        } else {
            put(object);
        }
        c::inode_unlock(inode);
    }
}

/// Whether nobody reads @inode, or is through with it in no time: not one that waits
/// for a disk, or for memory, which may be the worker's to free.
unsafe fn unread(inode: *mut c::inode) -> bool {
    for _ in 0..20 {
        if !unsafe { content::being_read(inode) } {
            return true;
        }
        if unsafe { c::rust_pavo_low() } {
            return false;
        }
        unsafe { c::rust_pavo_nap() };
    }
    false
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

/// Room made in memory, or not, if there's none to be made: the worker isn't
/// Paused. EINTR if the caller is killed.
pub(super) fn make_way() -> Result<(), Errno> {
    ret_to_result_void(unsafe { c::rust_pavo_make_way() })
}

/// make_way() for who has a file locked, which the worker may be waiting for: not
/// for ever, then. Whether there may be room now.
pub(super) fn others_make_way() -> bool {
    unsafe { c::rust_pavo_others_make_way() }
}

/// @sb is mounted over @below.
pub(super) fn mounting(sb: *mut c::super_block, below: *mut c::super_block, in_ram: bool) -> Result<(), Errno> {
    let counted: Result<(), Errno> = with_table(|t| match t.disks.iter_mut().find(|(s, _)| *s == below) {
        Some((_, n)) => {
            *n += 1;
            Ok(())
        }
        None => Ok(t.disks.push((below, 1))?),
    });
    counted?;
    if in_ram {
        with_table(|t| {
            t.rams.push(sb)?;
            unsafe { c::rust_pavo_mounted(true) };
            Ok::<(), Errno>(())
        })?;
        unsafe { c::rust_pavo_share_later(Some(work), TICK_MS) };
    }
    Ok(())
}

/// @sb is being unmounted: nothing here holds an inode of it any more, or finds
/// one, nor a file on @below, which it was over, if no other mount is.
pub(super) fn unmounting(sb: *mut c::super_block, below: *mut c::super_block) {
    // what's left of it is read by nobody. An object that others have may be, and
    // for that the worker isn't kept from its work
    let _paused = loop {
        let paused = pause();
        unsafe { done_waiting() };
        if !unsafe { waits(sb) } {
            break paused;
        }
        drop(paused);
        unsafe { c::rust_pavo_nap() };
    };
    with_table(|t| {
        t.rams.retain(|s| *s != sb);
        unsafe { c::rust_pavo_mounted(!t.rams.is_empty()) };
    });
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
    with_table(|t| {
        t.forget(0..BUCKETS, |i| unsafe { (*i).i_sb } == sb);
        if let Some(i) = t.disks.iter().position(|(s, _)| *s == below) {
            t.disks[i].1 -= 1;
            if t.disks[i].1 != 0 {
                return;
            }
            t.disks.swap_remove(i);
        }
        t.below.iter_mut().for_each(|b| b.retain(|(_, s, _)| *s != below));
    });
    // The last one: what the table took goes too, as nothing drops a static when the
    // module goes. Freed when the lock isn't held, and no more once there's a mount.
    for i in 0..BUCKETS {
        let took = with_table(|t| t.disks.is_empty().then(|| (take(&mut t.names[i]), take(&mut t.below[i]))));
        if took.is_none() {
            return;
        }
    }
    drop(with_table(|t| {
        t.disks.is_empty().then(|| {
            t.next = 0;
            (take(&mut t.disks), take(&mut t.rams), take(&mut t.late))
        })
    }));
}

/// What the worker needs to run.
pub(super) fn start() -> Result<(), Errno> {
    ret_to_result_void(unsafe { c::rust_pavo_share_start() })
}

/// No more runs of the worker: for the module to go.
pub(super) fn stop() {
    unsafe {
        c::rust_pavo_share_stop();
        done_waiting();
        while waits(null_mut()) {
            c::rust_pavo_nap();
            done_waiting();
        }
    }
}
