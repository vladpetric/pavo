// SPDX-License-Identifier: GPL-2.0

//! The module's encoder of the log (pavo/record.rs) against pavo-core's, which
//! recovery reads: random records and superblocks, byte for byte, and then a
//! whole log written with it, cut anywhere, that recovery has to find a beginning of.
//!     log-check [ROUNDS] [SEED]

#[path = "../../../src/bcachefs/pavo/record.rs"]
#[allow(dead_code)]
mod ours;

use pavo_core::{log, memfile::crc, record as theirs};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize { (self.next() >> 11) as usize % n }
    fn bytes(&mut self, max: usize) -> Vec<u8> { (0..self.below(max + 1)).map(|_| self.next() as u8).collect() }
    /// One that decoding takes: no empty component, no NUL, no "..".
    fn path(&mut self) -> Vec<u8> {
        let part = |r: &mut Rng| -> Vec<u8> { (0..1 + r.below(20)).map(|_| b'a' + r.below(26) as u8).collect() };
        (0..1 + self.below(5)).map(|_| part(self)).collect::<Vec<_>>().join(&b'/')
    }
    fn some<T>(&mut self, v: T) -> Option<T> { (self.below(2) == 0).then_some(v) }
    fn obj(&mut self) -> (ours::Obj, theirs::Obj) {
        let (id, base) = ((self.next() as u128) << 64 | self.next() as u128, self.below(2) == 0);
        (ours::Obj { id, base }, theirs::Obj { id, base })
    }
    fn time(&mut self) -> (ours::Time, theirs::Time) {
        let (sec, nsec) = (self.next() as i64 >> self.below(40), self.below(1_000_000_000) as u32);
        (ours::Time { sec, nsec }, theirs::Time { sec, nsec })
    }
}

/// A record by the module, encoded there, and by pavo-core.
fn record(r: &mut Rng, stamp: u64, flags: u16, data_max: usize) -> (Vec<u8>, theirs::Record) {
    let (path, to, target) = (r.path(), r.path(), r.path());
    let ((o, to_), (o2, t2)) = (r.obj(), r.obj());
    let ((a, ta), (b, tb)) = (r.time(), r.time());
    let data = r.bytes(data_max);
    let n = |r: &mut Rng| r.next() as u32;
    let (mode, uid, gid, rdev, offset, size) = (n(r) & 0o7777, n(r), n(r), r.next(), r.next() >> 2, r.next() >> 2);
    let encode = |x: ours::Record| {
        let mut buf = vec![0; x.len()];
        x.encode(&mut buf, stamp, flags);
        buf
    };
    match r.below(6) {
        0 => {
            use ours::Kind as K;
            use theirs::Kind as T;
            let (k, t) = [(K::File, T::File), (K::Dir, T::Dir), (K::Symlink, T::Symlink), (K::Fifo, T::Fifo), (K::Socket, T::Socket),
                          (K::Char, T::Char), (K::Block, T::Block)][r.below(7)];
            let target = if t == T::Symlink { target } else { vec![] };
            (encode(ours::Record::Create { path: &path, obj: o, kind: k, mode, uid, gid, rdev, target: &target, mtime: a, parent_mtime: b }),
             theirs::Record::Create { path, obj: to_, kind: t, mode, uid, gid, rdev, target, mtime: ta, parent_mtime: tb })
        }
        1 => {
            let dir = r.below(2) == 0;
            (encode(ours::Record::Remove { path: &path, obj: o, dir, parent_mtime: a }),
             theirs::Record::Remove { path, obj: to_, dir, parent_mtime: ta })
        }
        2 => {
            let replaced = r.below(2) == 0;
            (encode(ours::Record::Rename { from: &path, to: &to, obj: o, replaced: replaced.then_some(o2), from_parent_mtime: a, to_parent_mtime: b }),
             theirs::Record::Rename { from: path, to, obj: to_, replaced: replaced.then_some(t2), exchange: false, moves_dir: false,
                                      from_parent_mtime: ta, to_parent_mtime: tb })
        }
        3 => {
            let (mode, uid, gid, size, at, mt) = (r.some(mode), r.some(uid), r.some(gid), r.some(size), r.below(2) == 0, r.below(2) == 0);
            (encode(ours::Record::SetAttr { path: &path, obj: o, mode, uid, gid, size, atime: at.then_some(a), mtime: mt.then_some(b) }),
             theirs::Record::SetAttr { path, obj: to_, mode, uid, gid, size, atime: at.then_some(ta), mtime: mt.then_some(tb) })
        }
        _ => (encode(ours::Record::Write { path: &path, obj: o, offset, mtime: a, data: &data, size }),
              theirs::Record::Write { path, obj: to_, offset, mtime: ta, data, size: Some(size) }),
    }
}

/// A log of a file, filled as the module will: flushes of whole blocks, each of
/// some records, twice around it.
fn whole(r: &mut Rng, at: &std::path::Path) -> usize {
    let cap = 64 * ours::BLOCK;
    let first = log::format(at, Some(cap)).unwrap();
    let mut file = std::fs::read(at).unwrap();
    let mut b = file[..4096].to_vec();
    let mut sb = ours::Superblock::decode(&b, crc).expect("pavo-core's superblock");
    assert_eq!((sb.uuid, sb.capacity, sb.seq, sb.epoch, sb.checkpoint), (first.uuid, first.capacity, first.seq, first.epoch, first.checkpoint));
    let start = r.below(100) as u64 * ours::BLOCK;
    (sb.seq, sb.epoch, sb.clean, sb.checkpoint) = (sb.seq + 1, sb.epoch + 1, false, start);
    b.fill(0);
    sb.encode(&mut b, crc);
    file[(sb.slot() * 4096) as usize..][..4096].copy_from_slice(&b);

    let mut lsn = start;
    let put = |file: &mut Vec<u8>, lsn: u64, bytes: &[u8]| for (i, x) in bytes.iter().enumerate() {
        file[(8192 + (lsn + i as u64) % cap) as usize] = *x;
    };
    // what's there, by where each flush ends, and what each record is
    let (mut all, mut ends) = (vec![], vec![(start, 0)]);
    while lsn - start < cap * 3 / 4 {
        let from = lsn;
        let mut flush = vec![];
        for _ in 0..1 + r.below(4) {
            let more = r.below(4) == 0;
            let group = 1 + if more { r.below(3) } else { 0 };
            for g in 0..group {
                let (mut x, t) = record(r, sb.stamp(), if g + 1 < group { ours::CONTINUES } else { 0 }, 3000);
                ours::place(&mut x, lsn, crc);
                all.push((lsn, g + 1 == group, t));
                lsn += x.len() as u64;
                flush.extend(x);
            }
        }
        let pad = ours::padding(lsn);
        if pad != 0 {
            let mut x = vec![0; pad as usize];
            ours::Record::Pad { len: pad as u32 }.encode(&mut x, sb.stamp(), 0);
            ours::place(&mut x, lsn, crc);
            flush.extend(x);
            lsn += pad;
        }
        assert_eq!(lsn % ours::BLOCK, 0);
        put(&mut file, from, &flush);
        ends.push((lsn, all.len()));
    }
    let mut cuts = 0;
    for _ in 0..12 {
        // the last flush is torn: some of its blocks are there, not others
        let k = 1 + r.below(ends.len() - 1);
        let mut torn = file.clone();
        for block in ends[k - 1].0 / 4096..lsn / 4096 {
            if block * 4096 >= ends[k].0 || r.below(2) == 0 {
                put(&mut torn, block * 4096, &[0xa5; 4096]);
            }
        }
        std::fs::write(at, &torn).unwrap();
        let got = log::recover(at).unwrap();
        let n = got.records.len();
        assert!(n >= ends[k - 1].1, "{n} records of {} that were flushed", ends[k - 1].1);
        assert!(n <= ends[k].1);
        for ((l, x), (m, _, y)) in got.records.iter().zip(&all) {
            assert!(l == m && x == y, "record at {l} isn't the one that was written");
        }
        assert!(n == 0 || all[n - 1].1, "half a group");
        cuts += 1;
    }
    cuts
}

fn main() {
    let arg = |n: usize, or: u64| std::env::args().nth(n).map_or(or, |a| a.parse().unwrap());
    let (rounds, seed) = (arg(1, 20000), arg(2, 1));
    let mut r = Rng(seed * 0x9e37_79b9_7f4a_7c15 | 1);
    for i in 0..rounds {
        let (stamp, lsn, flags) = (r.next(), r.next() >> 8, r.below(2) as u16);
        let (mut a, t) = record(&mut r, stamp, flags, 9000);
        ours::place(&mut a, lsn, crc);
        let b = t.encode_with(lsn, stamp, flags);
        assert!(a == b, "round {i}: {t:?}\n{a:x?}\n{b:x?}");
        assert!(theirs::Record::decode(&a, lsn, stamp).unwrap() == t, "round {i}: decoded, it's another");
        for end in [r.next() >> 8, lsn + a.len() as u64] {
            let pad = ours::padding(end);
            assert!((end + pad) % 4096 == 0 && (pad == 0 || pad >= 32));
        }
    }
    let dir = std::env::temp_dir().join(format!("log-check.{}", std::process::id()));
    let cuts: usize = (0..rounds / 200).map(|_| whole(&mut r, &dir)).sum();
    std::fs::remove_file(&dir).unwrap();
    println!("{rounds} records the same, {cuts} torn logs: each begins as it was written");
}
