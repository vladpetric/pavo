//! The kernel-message parser never panics, whatever the bytes, with either
//! SETXATTR layout.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = pavo_fuse::request::parse_with(data, false);
    let _ = pavo_fuse::request::parse_with(data, true);
});
