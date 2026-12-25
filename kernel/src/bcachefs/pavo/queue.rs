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
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::*};

use crate::c;
use crate::locking::{Locked, Mutex};
use crate::new_lock;
use crate::os::lower::{self, LowerRef};
use crate::util::alloc::{kbox_pin_init, KBox, Vec};
use crate::util::errno::Errno;

use pin_init::{pin_data, pin_init};

use super::inode::refresh;
use super::ram::{self, warn};
use super::{content, fs_of, lower_dentry};

enum Op {
    /// A dentry of ours, held, made in RAM
    Made(LowerRef),
    /// What's below, in its directory there
    Gone { dir: *mut c::inode, parent: LowerRef, victim: LowerRef, is_dir: bool, bucket: usize, id: u64 },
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
        let held = unsafe { LowerRef::get(dentry) };
        self.push(&mut self.state.lock(), Op::Made(held))
    }

    /// The name @dentry gone, though it's below for a while.
    ///
    /// # Safety
    /// It's ours, over a file below, its directory locked.
    pub(super) unsafe fn remove(&self, dentry: *mut c::dentry, is_dir: bool) -> Result<(), Errno> {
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
            let op = Op::Gone { dir, parent: LowerRef::get(lower_dentry(parent)), victim: LowerRef::get(lower_dentry(dentry)), is_dir, bucket, id };
            // our inode for the directory stays while it's in the table
            c::ihold(dir);
            if let Err(e) = self.push(&mut state, op) {
                state.gone[bucket].retain(|n| n.id != id);
                drop(state);
                c::iput(dir);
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

    /// @dentry moved below, if it's still there, and in RAM.
    unsafe fn settle(&self, dentry: &LowerRef) -> Result<(), Errno> {
        unsafe {
            let d = dentry.as_ptr();
            let inode = dentry.inode();
            if inode.is_null() {
                return Ok(());
            }
            // its writer is done soon, mostly: what it writes after goes below at once
            for _ in 0..200 {
                if !c::rust_open_for_write(inode) || c::rust_pavo_queue_hurried(self.raw()) {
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
        Some((Op::Made(dentry), _)) => {
            if let Err(e) = unsafe { q.settle(&dentry) } {
                warn(format_args!("a new file is only in RAM: {}", e.to_errno()));
            }
        }
        Some((Op::Gone { dir, parent, victim, is_dir, bucket, id }, _)) => {
            let removed = unsafe {
                let lower = &fs_of(dir).lower;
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
            unsafe { c::iput(dir) };
        }
        None => {}
    }
}
