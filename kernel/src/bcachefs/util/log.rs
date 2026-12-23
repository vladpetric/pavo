// SPDX-License-Identifier: GPL-2.0

//! The log, without a filesystem's name: what is left of bcachefs's log.rs.

use crate::os::printk::printk;
use crate::util::{Printbuf, ToText};

pub struct Log;

impl Log {
    pub const NO_FS: Log = Log;

    fn at(&self, level: u8, msg: &dyn ToText) {
        let mut buf = Printbuf::new();
        buf.write_bytes(&[1, level]); // KERN_SOH
        buf.write_bytes(b"pavofs: ");
        msg.to_text(&mut buf);
        buf.write_bytes(b"\n");
        printk(buf.as_c_str());
    }

    pub fn err(&self, msg: &dyn ToText) {
        self.at(b'3', msg)
    }

    pub fn warn(&self, msg: &dyn ToText) {
        self.at(b'4', msg)
    }

    pub fn info(&self, msg: &dyn ToText) {
        self.at(b'6', msg)
    }
}

/// As C's WARN_ON(): the port's warning, at the call site. Evaluates to
/// @cond.
#[macro_export]
macro_rules! warn_on {
    ($cond:expr) => {{
        let cond: bool = $cond;
        if cond {
            $crate::os::printk::warn_at(const { $crate::util::ffi::c_str(concat!(file!(), "\0")) }, line!());
        }
        cond
    }};
}

/// As C's WARN_ON_ONCE(): warn_on!(), the first time @cond holds at this
/// call site. Evaluates to @cond.
#[macro_export]
macro_rules! warn_on_once {
    ($cond:expr) => {{
        static WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        let cond: bool = $cond;
        if cond && !WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            $crate::warn_on!(true);
        }
        cond
    }};
}

/// As C's WARN_ONCE(): warn_on_once!(), with @msg logged before the warning -
/// of @fs, or of none: no_fs. Evaluates to @cond.
#[macro_export]
macro_rules! warn_once {
    (@once $cond:expr, $log:expr) => {{
        static WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        let cond: bool = $cond;
        if cond && !WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            $log;
            $crate::warn_on!(true);
        }
        cond
    }};
    ($cond:expr, no_fs, $($msg:tt)*) => {
        $crate::warn_once!(@once $cond,
            $crate::util::log::Log::NO_FS.err($crate::message!($($msg)*)))
    };
}

/// This call site, "file:line", as a C string that lives forever: what a
/// message says it came from, where C passes __func__.
#[macro_export]
macro_rules! here {
    () => {
        const {
            match ::core::ffi::CStr::from_bytes_with_nul(
                ::core::concat!(::core::file!(), ":", ::core::line!(), "\0").as_bytes()
            ) {
                Ok(s) => s,
                Err(_) => panic!("a NUL in file!()"),
            }
        }
    };
}

/// here!(), as a str: for a message that prints it.
#[macro_export]
macro_rules! here_str {
    () => {
        ::core::concat!(::core::file!(), ":", ::core::line!())
    };
}
