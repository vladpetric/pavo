// SPDX-License-Identifier: GPL-2.0

//! Names that git cares about, made and removed in memory, and below later, in
//! order (../../../ASYNC.md): with -o later. A prototype, for a measurement: what
//! ASYNC.md lists is missing.
//!
//! A file is made in RAM, and settles below. One that's removed below is in a
//! table till it is: lookup and readdir ask it.
//!
//! Its thread takes locks as an op of the VFS's does, a directory's and then that
//! of a file in it, and has none when it waits for one. Nobody waits for it who has
//! any, or the table of rules: who has one may be waited for by who has another
//! that the queue needs. So fsync(2) and the like wait, drain(); and an op in a
//! directory that needs something done does it by itself, under the lock it has:
//! made_way() and the like.

use core::ffi::c_void;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicPtr, AtomicUsize, Ordering::*};

use crate::c;
use crate::locking::{Locked, Mutex};
use crate::new_lock;
use crate::os::lower::{self, LowerRef};
use crate::util::alloc::{kbox_pin_init, KBox, Vec};
use crate::util::errno::Errno;

use pin_init::{pin_data, pin_init};

use super::ram::{self, warn};
use super::inode::{later_of, lower_inode, pending_of, refresh};
use super::ram::ram_dir;
use super::{content, fs_of, lower_dentry, PavoFs};

/// An inode's later: it's in RAM, and is to be below; or below, and is to go.
pub(super) const TO_SETTLE: u8 = 1;
pub(super) const TO_GO: u8 = 2;

/// The Queue's went(), if there's one.
pub(super) fn went(fs: &PavoFs) -> u64 {
    fs.queue.as_ref().map_or(0, |q| q.went())
}

enum Op {
    /// A dentry of ours, held, made in RAM
    Made(LowerRef, InDir),
    /// One that couldn't settle
    Again(LowerRef, InDir),
    /// The Name with this id, in this bucket
    Gone { bucket: usize, id: u64 },
}

/// One of a directory's pending, till it drops.
struct InDir(*mut c::inode);

impl InDir {
    unsafe fn new(dir: *mut c::inode) -> Self {
        unsafe {
            c::ihold(dir);
            pending_of(dir).fetch_add(1, AcqRel);
        }
        InDir(dir)
    }
}

impl Drop for InDir {
    fn drop(&mut self) {
        unsafe {
            pending_of(self.0).fetch_sub(1, AcqRel);
            c::iput(self.0)
        }
    }
}

/// Our inode for a directory that's removed, held.
struct Inode(*mut c::inode);

impl Drop for Inode {
    fn drop(&mut self) {
        unsafe { c::iput(self.0) }
    }
}

/// A name removed and still below, in the directory @dir. Who takes it from the
/// table has that locked, and removes it there before it lets go.
struct Name {
    dir:    InDir,
    name:   Vec<u8>,
    id:     u64,
    parent: LowerRef,
    victim: LowerRef,
    /// If it's a directory
    inode:  Option<Inode>,
}

const BUCKETS: usize = 4096;
/// How far behind the queue is, in ms, unless somebody waits: who makes many
/// files is in another directory by then, mostly, and neither waits for the
/// other's lock.
const LAG: u64 = 500;
/// But not with more than this in it.
const MOST: usize = 50_000;
/// And with this much, what's new goes below at once.
const FULL: usize = 200_000;
/// Room below that's left to others, and how often it's looked at: once in so
/// many files.
const SPARE: u64 = 64 << 20;
const LOOK: usize = 64;

struct State {
    /// With when they were pushed
    ops:   Vec<Option<(Op, u64)>>,
    next:  usize,
    gone:  Vec<Vec<Name>>,
    last:  u64,
}

// SAFETY: inodes and dentries, held
unsafe impl Send for State {}

#[pin_data]
pub(super) struct Queue {
    raw:   AtomicPtr<c::pavo_queue>,
    #[pin]
    state: Locked<Mutex, State>,
    /// How many names are gone and still below
    gone:  AtomicUsize,
    /// How many of them somebody is at, and how many are done, ever
    going: AtomicUsize,
    went:  AtomicU64,
    /// How many files are to settle
    made:  AtomicUsize,
    /// How many of them couldn't, and are to be tried again; and why
    stuck: AtomicUsize,
    why:   AtomicI32,
    /// Files made since the room was looked at, and what it was
    asked: AtomicUsize,
    room:  AtomicBool,
}

/// The times of a directory of ours, below and in RAM, to be what they are now
/// when this drops, its lock had: what the queue does there was done before.
struct Times([(*mut c::inode, c::timespec64, c::timespec64); 2]);

impl Times {
    unsafe fn of(dir: *mut c::inode) -> Self {
        unsafe {
            let below = lower_inode(dir);
            let with = ram_dir(dir).map_or(core::ptr::null_mut(), |d| (*d.dentry()).d_inode);
            let (mut m, mut ct) = (c::inode_get_mtime(below), c::inode_get_ctime(below));
            if !with.is_null() {
                // the later of them is what's seen, and is to be on disk
                m = lower::later(m, c::inode_get_mtime(with));
                ct = lower::later(ct, c::inode_get_ctime(with));
            }
            Times([(below, m, ct), (with, m, ct)])
        }
    }
}

impl Drop for Times {
    fn drop(&mut self) {
        for (inode, m, ct) in self.0 {
            if !inode.is_null() {
                unsafe { c::rust_pavo_set_times(inode, m, ct) }
            }
        }
    }
}

fn bucket(dir: *mut c::inode, name: &[u8]) -> usize {
    let h = name.iter().fold(dir as usize as u64 >> 6, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3));
    (h >> 32 ^ h) as usize % BUCKETS
}

/// An inode's lock.
struct Lock(*mut c::inode);

impl Lock {
    unsafe fn parent(dir: *mut c::inode) -> Self {
        unsafe { c::rust_inode_lock_parent(dir) };
        Lock(dir)
    }

    unsafe fn removed(dir: *mut c::inode) -> Self {
        unsafe { c::rust_inode_lock_removed(dir) };
        Lock(dir)
    }

    unsafe fn new(inode: *mut c::inode) -> Self {
        unsafe { c::inode_lock(inode) };
        Lock(inode)
    }

    unsafe fn now(inode: *mut c::inode) -> Option<Self> {
        // not then_some(): what isn't had would be let go of
        unsafe { c::rust_inode_trylock(inode) }.then(|| Lock(inode))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { c::inode_unlock(self.0) }
    }
}

impl Queue {
    pub(super) fn new() -> Result<core::pin::Pin<KBox<Queue>>, Errno> {
        let mut gone = Vec::new();
        for _ in 0..BUCKETS {
            gone.push(Vec::new())?;
        }
        let state = State { ops: Vec::new(), next: 0, gone, last: 0 };
        let q = kbox_pin_init(pin_init!(Queue {
            raw: AtomicPtr::new(core::ptr::null_mut()), state <- new_lock!(state, "pavofs queue"), gone: AtomicUsize::new(0), going: AtomicUsize::new(0), went: AtomicU64::new(0),
            made: AtomicUsize::new(0), stuck: AtomicUsize::new(0), why: AtomicI32::new(0), asked: AtomicUsize::new(0), room: AtomicBool::new(false),
        }? Errno))?;
        let arg = core::ptr::from_ref(&*q).cast_mut().cast();
        let raw = NonNull::new(unsafe { c::rust_pavo_queue_start(Some(apply), arg) }).ok_or(Errno::ENOMEM)?;
        q.raw.store(raw.as_ptr(), Release);
        Ok(q)
    }

    fn raw(&self) -> *mut c::pavo_queue {
        self.raw.load(Acquire)
    }

    /// All applied, and no more is: for the unmount.
    pub(super) fn stop(&self) {
        let raw = self.raw();
        if !raw.is_null() {
            // its thread asks it till it's done
            unsafe { c::rust_pavo_queue_stop(raw) }
            self.raw.store(core::ptr::null_mut(), Release);
        }
    }

    fn push(&self, state: &mut State, op: Op) -> Result<(), Errno> {
        // what's applied goes once that's most of it
        if state.next > 4096 && state.next > state.ops.len() / 2 {
            let left = state.ops.len() - state.next;
            for i in 0..left {
                let from = state.next + i;
                state.ops.swap(i, from);
            }
            state.ops.truncate(left);
            state.next = 0;
        }
        state.ops.push(Some((op, unsafe { c::rust_ms() })))?;
        unsafe { c::rust_pavo_queue_pushed(self.raw()) };
        Ok(())
    }

    /// @dentry, made in RAM, to be below.
    ///
    /// # Safety
    /// It's ours, held.
    pub(super) unsafe fn made(&self, dentry: *mut c::dentry) {
        self.made.fetch_add(1, Relaxed);
        for _ in 0..1000 {
            let (held, dir) = unsafe { (LowerRef::get(dentry), InDir::new((*(*dentry).d_parent).d_inode)) };
            if self.push(&mut self.state.lock(), Op::Made(held, dir)).is_ok() {
                return;
            }
            unsafe { c::rust_pavo_nap() };
        }
        // It's there, and nothing will move it but a remount: which is said till then
        self.why.store(Errno::ENOMEM.to_errno(), Relaxed);
        self.stuck.fetch_add(1, Release);
        warn(format_args!("a new file is only in RAM: no memory"));
    }

    /// Whether one more file can wait in RAM: there's room below for all that do,
    /// were each as large as it can be, and none has failed to get there.
    pub(super) fn has_room(&self, fs: &PavoFs) -> bool {
        if self.stuck.load(Acquire) != 0 || self.made.load(Relaxed) + self.gone.load(Relaxed) > FULL {
            return false;
        }
        if self.asked.fetch_add(1, Relaxed) % LOOK == 0 {
            let mut st: c::kstatfs = unsafe { core::mem::zeroed() };
            let ret = unsafe { c::vfs_statfs(&fs.lower.path(fs.lower.root()), (&raw mut st).cast()) };
            let files = (self.made.load(Relaxed) + LOOK) as u64;
            let room = ret == 0 && st.f_bavail as u64 * st.f_bsize as u64 >= files * content::TO_SETTLE_MAX as u64 + SPARE &&
                // some count none
                (st.f_files == 0 || st.f_ffree as u64 >= files + 1024) &&
                fs.ram.as_ref().is_some_and(|ram| !content::little_room(&ram.mnt));
            self.room.store(room, Relaxed);
        }
        self.room.load(Relaxed)
    }

    /// For make_room(), before what may find no room.
    pub(super) fn went(&self) -> u64 {
        self.went.load(SeqCst)
    }

    /// There's none below: some of what's gone removed there, as it takes none
    /// then. True if any was since @seen. It waits for no directory for long; @dir
    /// is one that the caller has locked, if it isn't NULL.
    pub(super) fn make_room(&self, dir: *mut c::inode, seen: &mut u64) -> bool {
        for _ in 0..200 {
            let went = self.went();
            if went != *seen || self.remove_some(dir) {
                *seen = self.went();
                return true;
            }
            if self.gone.load(SeqCst) == 0 && self.going.load(SeqCst) == 0 && went == self.went() {
                break;
            }
            // somebody has the directory: the queue's thread, mostly
            unsafe { c::rust_pavo_nap() };
        }
        false
    }

    /// What can be locked at once of what's gone removed below: whether there was any.
    fn remove_some(&self, dir: *mut c::inode) -> bool {
        let mut all: Vec<(usize, u64)> = Vec::new();
        {
            let state = self.state.lock();
            for op in state.ops[state.next..].iter() {
                if let Some((Op::Gone { bucket, id }, _)) = op && all.push((*bucket, *id)).is_err() {
                    break;
                }
            }
        }
        let mut some = false;
        for (bucket, id) in all.iter() {
            let held = {
                let state = self.state.lock();
                // a directory takes little, and what was in it goes first
                let Some(n) = state.gone[*bucket].iter().find(|n| n.id == *id && n.inode.is_none()) else { continue };
                unsafe { c::ihold(n.dir.0) };
                Inode(n.dir.0)
            };
            let _lock = if held.0 == dir { None } else {
                match unsafe { Lock::now(held.0) } {
                    Some(l) => Some(l),
                    None    => continue,
                }
            };
            if let Some(n) = self.take(*bucket, |n| n.id == *id) {
                unsafe { self.go(n) };
                some = true;
            }
        }
        some
    }

    /// Why a file isn't below that was to be, if there's one: after drain().
    pub(super) fn failed(&self) -> Result<(), Errno> {
        if self.stuck.load(Acquire) == 0 { Ok(()) } else { Err(Errno::from_ret(self.why.load(Relaxed) as i64).unwrap_or(Errno::EIO)) }
    }

    /// The name @dentry gone, though it's below for a while.
    ///
    /// # Safety
    /// It's ours, over a file below, its directory locked.
    pub(super) unsafe fn remove(&self, dentry: *mut c::dentry, is_dir: bool) -> Result<(), Errno> {
        if self.gone.load(Relaxed) > FULL {
            return Err(Errno::EAGAIN);
        }
        unsafe {
            let parent = (*dentry).d_parent;
            let dir = (*parent).d_inode;
            let mut name = Vec::new();
            for b in ram::name_bytes(dentry) {
                name.push(*b)?;
            }
            let bucket = bucket(dir, &name);
            let inode = is_dir.then(|| {
                c::ihold((*dentry).d_inode);
                Inode((*dentry).d_inode)
            });
            let mut state = self.state.lock();
            state.last += 1;
            let id = state.last;
            state.gone[bucket].push(Name {
                dir: InDir::new(dir), name, id, inode,
                parent: LowerRef::get(lower_dentry(parent)), victim: LowerRef::get(lower_dentry(dentry)),
            })?;
            if let Err(e) = self.push(&mut state, Op::Gone { bucket, id }) {
                let at = state.gone[bucket].iter().position(|n| n.id == id).expect("just put there");
                let n = state.gone[bucket].swap_remove(at);
                drop(state);
                drop(n);
                return Err(e);
            }
            self.gone.fetch_add(1, Release);
            Ok(())
        }
    }

    /// The Name that's @which, out of the table: its directory is locked.
    fn take(&self, bucket: usize, which: impl Fn(&Name) -> bool) -> Option<Name> {
        let mut state = self.state.lock();
        let at = state.gone[bucket].iter().position(which)?;
        let n = state.gone[bucket].swap_remove(at);
        self.going.fetch_add(1, SeqCst);
        self.gone.fetch_sub(1, SeqCst);
        Some(n)
    }

    /// @n removed below.
    ///
    /// # Safety
    /// Its directory is locked since it was taken, and nothing is left in it below
    /// if it's one.
    unsafe fn go(&self, n: Name) {
        let removed = unsafe {
            let lower = &fs_of(n.dir.0).lower;
            let _times = Times::of(n.dir.0);
            let _mounter = lower.as_mounter();
            lower::remove(lower, n.parent.as_ptr(), n.victim.as_ptr(), n.inode.is_some())
        };
        if let Err(e) = removed {
            warn(format_args!("a removed file is still below: {}", e.to_errno()));
        }
        drop(n);
        self.went.fetch_add(1, SeqCst);
        self.going.fetch_sub(1, SeqCst);
    }

    /// Nothing by the name @name is left below in @dir that's removed: for one that's
    /// to be made or moved there now.
    ///
    /// # Safety
    /// @dir is ours, locked.
    pub(super) unsafe fn made_way(&self, dir: *mut c::inode, name: &[u8]) -> Result<(), Errno> {
        if self.gone.load(Acquire) == 0 {
            return Ok(());
        }
        let Some(n) = self.take(bucket(dir, name), |n| n.dir.0 == dir && &n.name[..] == name) else { return Ok(()) };
        if let Some(inode) = &n.inode {
            unsafe { self.emptied(inode.0, false)? }
        }
        unsafe { self.go(n) };
        Ok(())
    }

    /// made_way(), if what's removed is a directory: those in it have locks to take,
    /// which nobody may with the table of rules.
    ///
    /// # Safety
    /// made_way()'s, and the caller doesn't have the table.
    pub(super) unsafe fn made_way_of_dir(&self, dir: *mut c::inode, name: &[u8]) -> Result<(), Errno> {
        let is = self.gone.load(Acquire) != 0 &&
            self.state.lock().gone[bucket(dir, name)].iter().any(|n| n.dir.0 == dir && &n.name[..] == name && n.inode.is_some());
        if is { unsafe { self.made_way(dir, name) } } else { Ok(()) }
    }

    /// Nothing is left below in the directory @top that's removed, nor in one that
    /// was in it. If it's not the caller who has it @locked, it's removed itself.
    ///
    /// # Safety
    /// @top is ours, held, and what's locked is above it.
    pub(super) unsafe fn emptied(&self, top: *mut c::inode, locked: bool) -> Result<(), Errno> {
        // Directories, each after the one it was in. Nobody makes anything in
        // them any more, so no lock is kept; what the thread is at in one is done
        // when it can be locked
        let mut dirs: Vec<Name> = Vec::new();
        let mut at = 0;
        loop {
            let dir = if at == 0 { top } else { dirs[at - 1].inode.as_ref().expect("a directory").0 };
            {
                let _lock = if at == 0 && locked { None } else { Some(unsafe { Lock::removed(dir) }) };
                let mut from = 0;
                while unsafe { pending_of(dir) }.load(Acquire) != 0 && let Some(n) = self.take_in(dir, &mut from) {
                    if n.inode.is_some() { dirs.push(n)? } else { unsafe { self.go(n) } }
                }
            }
            if at == dirs.len() {
                break;
            }
            at += 1;
        }
        while let Some(n) = dirs.pop() {
            unsafe { self.go(n) }
        }
        Ok(())
    }

    /// Nothing waits in the directory @dir any more, which is locked.
    ///
    /// # Safety
    /// It's ours, held.
    pub(super) unsafe fn finish_in(&self, dir: *mut c::inode) -> Result<(), Errno> {
        unsafe {
            if pending_of(dir).load(Acquire) == 0 {
                return Ok(());
            }
            self.emptied(dir, true)?;
            let mut files: Vec<LowerRef> = Vec::new();
            {
                let state = self.state.lock();
                for op in state.ops[state.next..].iter() {
                    if let Some((Op::Made(d, at) | Op::Again(d, at), _)) = op && at.0 == dir {
                        files.push(LowerRef::get(d.as_ptr()))?;
                    }
                }
            }
            while let Some(d) = files.pop() {
                let (inode, parent) = (d.inode(), LowerRef::get((*d.as_ptr()).d_parent));
                if !inode.is_null() && parent.inode() == dir {
                    let _lock = Lock::new(inode);
                    self.settle_in(d.as_ptr(), parent.as_ptr())?;
                }
            }
            Ok(())
        }
    }

    /// Any Name in @dir, which is locked: in a bucket @from there on.
    fn take_in(&self, dir: *mut c::inode, from: &mut usize) -> Option<Name> {
        let mut state = self.state.lock();
        for bucket in *from..BUCKETS {
            *from = bucket;
            if let Some(at) = state.gone[bucket].iter().position(|n| n.dir.0 == dir) {
                let n = state.gone[bucket].swap_remove(at);
                self.going.fetch_add(1, SeqCst);
                self.gone.fetch_sub(1, SeqCst);
                return Some(n);
            }
        }
        None
    }

    /// Whether @name in @dir is removed, whatever is below.
    pub(super) fn is_gone(&self, dir: *mut c::inode, name: &[u8]) -> bool {
        self.gone.load(Acquire) != 0 &&
            self.state.lock().gone[bucket(dir, name)].iter().any(|n| n.dir.0 == dir && &n.name[..] == name)
    }

    /// Whether nothing is in the directory @dentry but what's removed: below.
    ///
    /// # Safety
    /// It's ours, below, locked.
    pub(super) unsafe fn is_empty_dir(&self, dentry: *mut c::dentry) -> bool {
        unsafe {
            let inode = (*dentry).d_inode;
            ram::names(&fs_of(inode).lower, lower_dentry(dentry)).is_ok_and(|names| names.iter().all(|e| self.is_gone(inode, &e.name)))
        }
    }

    /// Nothing in @dir is waiting, for a listing that begins: what moves below
    /// while it goes on could be missed, or what's gone from there still said.
    /// False if @dir is gone meanwhile.
    ///
    /// # Safety
    /// It's ours, held, locked shared, and nothing else of ours.
    pub(super) unsafe fn before_listing(&self, dir: *mut c::inode) -> bool {
        unsafe extern "C" fn drain(q: *mut c_void) {
            unsafe { &*q.cast::<Queue>() }.drain()
        }
        unsafe {
            pending_of(dir).load(Acquire) == 0 || c::rust_pavo_unlisted(dir, Some(drain), core::ptr::from_ref(self).cast_mut().cast())
        }
    }

    pub(super) fn empty(&self) -> bool {
        let raw = self.raw();
        raw.is_null() || unsafe { c::rust_pavo_queue_empty(raw) }
    }

    /// All that's in it applied. The caller has nothing of ours locked, and no other
    /// has a lock and waits for one that the caller has.
    pub(super) fn drain(&self) {
        if !self.empty() {
            unsafe { c::rust_pavo_queue_drain(self.raw()) }
        }
    }

    /// @dentry, that's to settle, before its turn.
    ///
    /// # Safety
    /// It's ours, held, and the caller has nothing of ours locked.
    pub(super) unsafe fn settle_now(&self, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe {
            let held = LowerRef::get(dentry);
            let mut seen = self.went();
            loop {
                match self.settle(&held, false) {
                    Err(e) if ram::is_full(e) && self.make_room(core::ptr::null_mut(), &mut seen) => {}
                    r => return r,
                }
            }
        }
    }

    /// The same, for who has its inode and @dir locked, a directory that may be the
    /// one it's in. ESTALE if it's in another that can't be had: the VFS lets go of
    /// all then, and comes back.
    ///
    /// # Safety
    /// It's ours, held.
    pub(super) unsafe fn settle_locked(&self, dentry: *mut c::dentry, dir: *mut c::inode) -> Result<(), Errno> {
        unsafe {
            if later_of((*dentry).d_inode).load(Acquire) != TO_SETTLE {
                return Ok(());
            }
            let parent = LowerRef::get((*dentry).d_parent);
            for _ in 0..200 {
                let _lock = if parent.inode() == dir { None } else {
                    match Lock::now(parent.inode()) {
                        Some(l) => Some(l),
                        None    => {
                            c::rust_pavo_nap();
                            continue;
                        }
                    }
                };
                return self.settle_in(dentry, parent.as_ptr());
            }
            Err(Errno::ESTALE)
        }
    }

    /// @dentry moved below, if it's to be and in RAM still.
    ///
    /// # Safety
    /// It's ours, held, its inode and the directory @parent locked, where it is.
    unsafe fn settle_in(&self, dentry: *mut c::dentry, parent: *mut c::dentry) -> Result<(), Errno> {
        unsafe {
            let inode = (*dentry).d_inode;
            let fs = fs_of(inode);
            if (*dentry).d_hash.pprev.is_null() || later_of(inode).load(Acquire) != TO_SETTLE || !fs.in_ram(lower_dentry(dentry)) || fs.in_ram(lower_dentry(parent)) {
                return Ok(());
            }
            let dir = (*parent).d_inode;
            self.made_way(dir, ram::name_bytes(dentry))?;
            let times = Times::of(dir);
            content::settle(fs, dentry, dentry, fs.below(parent), false)?;
            drop(times);
            refresh(inode);
            refresh(dir);
            Ok(())
        }
    }

    /// @dentry moved below, if it's still there, and in RAM.
    unsafe fn settle(&self, dentry: &LowerRef, wait: bool) -> Result<(), Errno> {
        unsafe {
            let d = dentry.as_ptr();
            let inode = dentry.inode();
            if inode.is_null() {
                return Ok(());
            }
            // its writer is done soon, mostly: what it writes after goes below at once
            for _ in 0..200 {
                if !wait || !c::rust_open_for_write(inode) || c::rust_pavo_queue_hurried(self.raw()) {
                    break;
                }
                c::rust_pavo_nap();
            }
            loop {
                let parent = LowerRef::get((*d).d_parent);
                let _dir = Lock::parent(parent.inode());
                if (*d).d_parent != parent.as_ptr() {
                    continue;
                }
                if (*d).d_inode != inode {
                    return Ok(());
                }
                let _file = Lock::new(inode);
                return self.settle_in(d, parent.as_ptr());
            }
        }
    }
}

/// The next op done.
unsafe extern "C" fn apply(arg: *mut c_void) {
    let q = unsafe { &*arg.cast::<Queue>() };
    loop {
        let state = q.state.lock();
        let since = state.ops[state.next].as_ref().map_or(0, |(_, at)| *at);
        let many = state.ops.len() - state.next > MOST;
        drop(state);
        let age = unsafe { c::rust_ms() }.saturating_sub(since);
        if age >= LAG || many || unsafe { c::rust_pavo_queue_hurried(q.raw()) } {
            break;
        }
        unsafe { c::rust_pavo_queue_lag(q.raw(), (LAG - age) as u32 + 1) };
    }
    let op = {
        let mut state = q.state.lock();
        let at = state.next;
        state.next += 1;
        state.ops[at].take()
    };
    match op {
        Some((op @ (Op::Made(..) | Op::Again(..)), _)) => {
            let (dentry, dir, first) = match op {
                Op::Made(d, dir)  => (d, dir, true),
                Op::Again(d, dir) => (d, dir, false),
                _            => return,
            };
            let done = match unsafe { q.settle(&dentry, true) } {
                Ok(()) => true,
                Err(e) => {
                    if first {
                        if q.stuck.fetch_add(1, Release) == 0 {
                            warn(format_args!("new files are only in RAM, for now: {}", e.to_errno()));
                        }
                    }
                    q.why.store(e.to_errno(), Relaxed);
                    // the unmount doesn't wait for it, and says what's lost
                    let stops = unsafe { c::rust_pavo_queue_stops(q.raw()) };
                    if stops || q.push(&mut q.state.lock(), Op::Again(dentry, dir)).is_err() {
                        warn(format_args!("a new file isn't below: {}", e.to_errno()));
                    }
                    return;
                }
            };
            if done {
                q.made.fetch_sub(1, Relaxed);
                if !first && q.stuck.fetch_sub(1, Release) == 1 {
                    warn(format_args!("new files are below again"));
                }
            }
        }
        Some((Op::Gone { bucket, id }, _)) => {
            let held = {
                let state = q.state.lock();
                // or somebody else has seen to it
                let Some(n) = state.gone[bucket].iter().find(|n| n.id == id) else { return };
                unsafe { c::ihold(n.dir.0) };
                Inode(n.dir.0)
            };
            let _lock = unsafe { Lock::parent(held.0) };
            if let Some(n) = q.take(bucket, |n| n.id == id) {
                unsafe { q.go(n) };
            }
        }
        None => {}
    }
}
