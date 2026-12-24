// SPDX-License-Identifier: GPL-2.0 OR Apache-2.0 OR MIT

//! Records of changes that nobody made, for tests of the log: the same in the
//! module, which writes them, and in kernel/tests/log, which reads them.

use super::record::{Kind, Obj, Record, Time};

/// The most that a record's data is.
pub(super) const DATA: usize = 70_000;

fn mix(mut x: u64) -> u64 {
    x = (x ^ x >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ x >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ x >> 31
}

/// The @i-th change by @thread, given to @f: one record or two, which are a
/// group. Its first path is "THREAD/I", in hex. @data is room for what it writes.
pub(super) fn change<R>(seed: u32, thread: u32, i: u32, data: &mut [u8; DATA], f: impl FnOnce(&[Record<'_>]) -> R) -> R {
    let x = mix((seed as u64) << 40 ^ (thread as u64) << 32 ^ i as u64);
    let (y, z) = (mix(x ^ 1), mix(x ^ 2));
    let mut path = [b'/'; 17];
    for n in 0..8 {
        let hex = |v: u32| b"0123456789abcdef"[(v >> (28 - 4 * n)) as usize & 15];
        path[n] = hex(thread);
        path[n + 9] = hex(i);
    }
    let path = &path[..];
    let obj = Obj { id: (y as u128) << 64 | z as u128, base: x & 1 != 0 };
    let time = Time { sec: (y >> 30) as i64, nsec: z as u32 % 1_000_000_000 };
    let (small, uid) = (x >> 8 & 0xfff, y as u32);
    match x >> 32 & 15 {
        0..=2 => f(&[
            Record::Create { path, obj, kind: Kind::File, mode: 0o644, uid, gid: 7, rdev: 0, target: b"", mtime: time, parent_mtime: time },
            Record::SetAttr { path, obj, mode: Some(0o600), uid: None, gid: Some(uid), size: None, atime: None, mtime: Some(time) },
        ]),
        3 | 4 => f(&[Record::Remove { path, obj, dir: x & 2 != 0, parent_mtime: time }]),
        5 | 6 => f(&[Record::Rename { from: path, to: b"a/name", obj, replaced: (x & 2 != 0).then_some(obj), from_parent_mtime: time, to_parent_mtime: time }]),
        _ => {
            let len = match x >> 36 & 15 {
                0 => (y >> 20) as usize % DATA,
                1..=3 => 4096,
                _ => small as usize,
            };
            for (n, b) in data[..len].chunks_mut(8).enumerate() {
                b.copy_from_slice(&mix(z ^ n as u64).to_le_bytes()[..b.len()]);
            }
            f(&[Record::Write { path, obj, offset: small, mtime: time, data: &data[..len], size: small + len as u64 }])
        }
    }
}
