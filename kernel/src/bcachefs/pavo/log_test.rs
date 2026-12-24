// SPDX-License-Identifier: GPL-2.0

//! The log's writer, tested by itself: threads that append changes that nobody
//! made and wait for some to be durable, while what is gets checkpointed. shim.c's logtest
//! starts them, and scripts/testvm/kmod-log.py looks at what's on disk, whenever.

use core::ffi::c_void;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering::*};

use crate::c;
use crate::util::alloc::KBox;

use super::log::Log;
use super::log_made_up::{change, DATA};
use super::ram::warn;

#[unsafe(no_mangle)]
unsafe extern "C" fn pavo_logtest_open(file: *mut c::file) -> *mut c_void {
    match unsafe { Log::start(NonNull::new(file).expect("a file")) } {
        Ok(log) => KBox::into_raw(unsafe { Pin::into_inner_unchecked(log) }).cast(),
        Err(e)  => e.to_errno() as isize as *mut c_void,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pavo_logtest_append(log: *mut c_void, seed: u32, thread: u32, count: u32, acked: *mut u64) {
    let (log, acked) = unsafe { (&*log.cast::<Log>(), AtomicU64::from_ptr(acked)) };
    let data = unsafe { c::rust_vzalloc(DATA as _) }.cast::<[u8; DATA]>();
    if data.is_null() {
        return;
    }
    for i in 0..count {
        let done = change(seed, thread, i, unsafe { &mut *data }, |r| log.append(r)).and_then(|end| {
            // some wait, as an fsync does
            if i % 16 == thread % 16 {
                log.wait(end)?;
                acked.fetch_max(end, SeqCst);
            }
            Ok(())
        });
        if let Err(e) = done {
            warn(format_args!("logtest: thread {thread}, change {i}: {}", e.to_errno()));
            break;
        }
    }
    unsafe { c::vfree(data.cast()) }
}

/// What's durable isn't needed any more.
#[unsafe(no_mangle)]
unsafe extern "C" fn pavo_logtest_checkpoint(log: *mut c_void) {
    let log = unsafe { &*log.cast::<Log>() };
    if let Err(e) = log.checkpoint(log.durable(), false) {
        warn(format_args!("logtest: no checkpoint: {}", e.to_errno()));
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn pavo_logtest_close(log: *mut c_void) -> i32 {
    // SAFETY: open()'s, and no thread has it any more
    drop(unsafe { Pin::new_unchecked(KBox::from_raw(log.cast::<Log>())) });
    0
}
