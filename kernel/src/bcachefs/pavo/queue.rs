// SPDX-License-Identifier: GPL-2.0

//! Names that git cares about, made and removed in memory, and below later, in
//! order (../../../ASYNC.md): with -o later. A prototype, for a measurement: what
//! ASYNC.md lists is missing.
//!
//! A file is made in RAM, and settles below. One that's removed below is in a
//! table till it is: lookup and readdir ask it. Who needs it to be done waits for
//! the queue to be empty; and as it may have directories or files locked that the
//! queue needs, it says which, and lends them.

use core::ffi::c_void;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering::*};

use crate::c;
use crate::locking::{Locked, Mutex};
use crate::new_lock;
use crate::os::lower::{self, LowerRef};
use crate::util::alloc::{kbox_pin_init, KBox, Vec};
use crate::util::errno::Errno;

use pin_init::{pin_data, pin_init};

use super::ram::{self, warn};
use super::inode::{lower_inode, pending_of, refresh};
use super::ram::ram_dir;
use super::{content, fs_of, lower_dentry, PavoFs};

/// An inode's later: it's in RAM, and is to be below; or below, and is to go.
pub(super) const TO_SETTLE: u8 = 1;
pub(super) const TO_GO: u8 = 2;

enum Op {
    /// A dentry of ours, held, made in RAM
    Made(LowerRef, InDir),
    /// One that couldn't settle
    Again(LowerRef, InDir),
    /// What's below, in its directory there
    Gone { dir: InDir, parent: LowerRef, victim: LowerRef, is_dir: bool, bucket: usize, id: u64 },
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

/// A name removed and still below, in the directory that's an inode of ours: which
/// the op's dentries keep.
struct Name {
    dir:  *mut c::inode,
    name: Vec<u8>,
    id:   u64,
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
    /// Inodes whose locks somebody has, who waits for the queue
    lent:  Vec<*mut c::inode>,
    /// The ones in use so
    taken: [*mut c::inode; 2],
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

/// A lock the queue has: its own, or one lent.
struct Has<'a> {
    q:     &'a Queue,
    inode: *mut c::inode,
    slot:  Option<usize>,
}

impl Drop for Has<'_> {
    fn drop(&mut self) {
        match self.slot {
            Some(i) => self.q.state.lock().taken[i] = core::ptr::null_mut(),
            None    => unsafe { c::inode_unlock(self.inode) },
        }
    }
}

impl Queue {
    pub(super) fn new() -> Result<core::pin::Pin<KBox<Queue>>, Errno> {
        let mut gone = Vec::new();
        for _ in 0..BUCKETS {
            gone.push(Vec::new())?;
        }
        let state = State { ops: Vec::new(), next: 0, gone, last: 0, lent: Vec::new(), taken: [core::ptr::null_mut(); 2] };
        let q = kbox_pin_init(pin_init!(Queue {
            raw: AtomicPtr::new(core::ptr::null_mut()), state <- new_lock!(state, "pavofs queue"), gone: AtomicUsize::new(0),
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
    pub(super) unsafe fn made(&self, dentry: *mut c::dentry) -> Result<(), Errno> {
        let (held, dir) = unsafe { (LowerRef::get(dentry), InDir::new((*(*dentry).d_parent).d_inode)) };
        self.push(&mut self.state.lock(), Op::Made(held, dir))?;
        self.made.fetch_add(1, Relaxed);
        Ok(())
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

    /// There's none below: true if there may be some now, as what's gone takes
    /// none any more. drain()'s @locked.
    pub(super) fn make_room(&self, locked: &[*mut c::inode]) -> bool {
        let some = self.gone.load(Acquire) != 0;
        if some {
            self.drain(locked);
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
            let mut state = self.state.lock();
            state.last += 1;
            let id = state.last;
            state.gone[bucket].push(Name { dir, name, id })?;
            let op = Op::Gone { dir: InDir::new(dir), parent: LowerRef::get(lower_dentry(parent)), victim: LowerRef::get(lower_dentry(dentry)), is_dir, bucket, id };
            // which has our inode for the directory, that's in the table
            if let Err(e) = self.push(&mut state, op) {
                state.gone[bucket].retain(|n| n.id != id);
                return Err(e);
            }
            self.gone.fetch_add(1, Release);
            Ok(())
        }
    }

    /// Whether @name in @dir is removed, whatever is below.
    pub(super) fn is_gone(&self, dir: *mut c::inode, name: &[u8]) -> bool {
        self.gone.load(Acquire) != 0 &&
            self.state.lock().gone[bucket(dir, name)].iter().any(|n| n.dir == dir && &n.name[..] == name)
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
            unsafe { &*q.cast::<Queue>() }.drain(&[])
        }
        unsafe {
            pending_of(dir).load(Acquire) == 0 || c::rust_pavo_unlisted(dir, Some(drain), core::ptr::from_ref(self).cast_mut().cast())
        }
    }

    pub(super) fn empty(&self) -> bool {
        let raw = self.raw();
        raw.is_null() || unsafe { c::rust_pavo_queue_empty(raw) }
    }

    /// All that's in it applied. The caller has @locked locked, and nothing else
    /// of ours.
    pub(super) fn drain(&self, locked: &[*mut c::inode]) {
        if self.empty() {
            return;
        }
        for i in locked {
            // if it can't be said, the queue waits for the lock, and so do we: no
            while self.state.lock().lent.push(*i).is_err() {
                unsafe { c::rust_pavo_nap() };
            }
        }
        unsafe { c::rust_pavo_queue_drain(self.raw()) };
        for i in locked {
            loop {
                let mut state = self.state.lock();
                // it may be at one that came after
                if !state.taken.contains(i) {
                    if let Some(at) = state.lent.iter().position(|l| l == i) {
                        state.lent.swap_remove(at);
                    }
                    break;
                }
                drop(state);
                unsafe { c::rust_pavo_nap() };
            }
        }
    }

    /// @inode locked, or lent, as the @slot-th.
    fn lock(&self, inode: *mut c::inode, slot: usize) -> Has<'_> {
        loop {
            if unsafe { c::rust_inode_trylock(inode) } {
                return Has { q: self, inode, slot: None };
            }
            let mut state = self.state.lock();
            if state.lent.contains(&inode) {
                state.taken[slot] = inode;
                return Has { q: self, inode, slot: Some(slot) };
            }
            drop(state);
            unsafe { c::rust_pavo_nap() };
        }
    }

    /// @dentry, that's to settle, before its turn.
    ///
    /// # Safety
    /// It's ours, held, and the caller has nothing of ours locked.
    pub(super) unsafe fn settle_now(&self, dentry: *mut c::dentry) -> Result<(), Errno> {
        unsafe {
            let held = LowerRef::get(dentry);
            loop {
                // what had its name goes first
                let parent = LowerRef::get((*dentry).d_parent);
                if self.is_gone(parent.inode(), ram::name_bytes(dentry)) {
                    self.drain(&[]);
                }
                match self.settle(&held, false) {
                    Err(e) if ram::is_full(e) && self.make_room(&[]) => {}
                    r => return r,
                }
            }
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
                let _dir = self.lock(parent.inode(), 0);
                if (*d).d_parent != parent.as_ptr() {
                    continue;
                }
                let fs = fs_of(inode);
                if (*d).d_hash.pprev.is_null() || (*d).d_inode != inode || !fs.in_ram(lower_dentry(d)) || fs.in_ram(lower_dentry(parent.as_ptr())) {
                    return Ok(());
                }
                let _times = Times::of(parent.inode());
                let _file = self.lock(inode, 1);
                content::settle(fs, d, d, fs.below(parent.as_ptr()), false)?;
                refresh(inode);
                refresh(parent.inode());
                return Ok(());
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
        Some((Op::Gone { dir, parent, victim, is_dir, bucket, id }, _)) => {
            let removed = unsafe {
                let lower = &fs_of(dir.0).lower;
                let _dir = q.lock(dir.0, 0);
                let _times = Times::of(dir.0);
                let _mounter = lower.as_mounter();
                lower::remove(lower, parent.as_ptr(), victim.as_ptr(), is_dir)
            };
            if let Err(e) = removed {
                warn(format_args!("a removed file is still below: {}", e.to_errno()));
            }
            let mut state = q.state.lock();
            let at = state.gone[bucket].iter().position(|n| n.id == id).expect("it's there till this");
            state.gone[bucket].swap_remove(at);
            drop(state);
            q.gone.fetch_sub(1, Release);
            drop(dir);
        }
        None => {}
    }
}
