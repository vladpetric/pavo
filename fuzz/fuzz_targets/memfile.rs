//! The RAM tier against a byte-vector model: random writes, truncates, zero
//! ranges and reads, at offsets that cross blocks and leave holes; and
//! evictions: written out, checked against the kept CRCs (a flipped byte
//! in the copy must be caught), copied back in.
#![no_main]
use libfuzzer_sys::fuzz_target;
use pavo_core::memfile::{self, MemFile};
use std::os::fd::AsFd;

fuzz_target!(|data: &[u8]| {
    let mut m = MemFile::new().unwrap();
    let mut model: Vec<u8> = Vec::new();
    let mut ops = data.chunks_exact(8);
    for op in &mut ops {
        let kind = op[0] % 5;
        let off = u32::from_le_bytes([op[1], op[2], op[3], 0]) as u64 % 300_000;
        let len = u16::from_le_bytes([op[4], op[5]]) as u64 % 20_000;
        let byte = op[6];
        match kind {
            0 => {
                let buf = vec![byte; len as usize];
                m.write(off, &buf).unwrap();
                // A zero-length write changes nothing, even past the end.
                if len > 0 {
                    let end = (off + len) as usize;
                    if model.len() < end {
                        model.resize(end, 0);
                    }
                    model[off as usize..end].copy_from_slice(&buf);
                }
            }
            1 => {
                m.truncate(off).unwrap();
                model.resize(off as usize, 0);
            }
            2 => {
                m.zero_range(off, len).unwrap();
                let s = (off as usize).min(model.len());
                let e = ((off + len) as usize).min(model.len());
                model[s..e].fill(0);
            }
            3 => {
                // Evict to a copy, maybe damage it, then read it back.
                let copy = pavo_core::sys::memfd("copy").unwrap();
                m.write_to(copy.as_fd()).unwrap();
                assert!(m.same_as(copy.as_fd(), model.len() as u64).unwrap());
                let sums = std::mem::replace(&mut m, MemFile::new().unwrap()).into_sums();
                let flip = byte & 1 == 1 && !model.is_empty();
                if flip {
                    let at = off % model.len() as u64;
                    let mut b = [0u8; 1];
                    pavo_core::sys::pread(copy.as_fd(), &mut b, at).unwrap();
                    pavo_core::sys::pwrite_all(copy.as_fd(), &[b[0] ^ (1 << (len % 8))], at).unwrap();
                    assert!(sums.verify(copy.as_fd(), model.len() as u64).unwrap().is_err());
                    let r = MemFile::copy_checked(copy.as_fd(), model.len() as u64, Some(&sums));
                    assert!(matches!(r, Err(memfile::Error::Corrupt(c)) if c.block == at / memfile::BLOCK));
                    pavo_core::sys::pwrite_all(copy.as_fd(), &b, at).unwrap();
                }
                assert_eq!(sums.verify(copy.as_fd(), model.len() as u64).unwrap(), Ok(()));
                m = MemFile::copy_checked(copy.as_fd(), model.len() as u64, Some(&sums)).unwrap();
            }
            _ => {
                let mut out = Vec::new();
                m.read(off, len as u32, &mut out).unwrap();
                let s = (off as usize).min(model.len());
                let e = ((off + len) as usize).min(model.len());
                assert_eq!(out, &model[s..e]);
            }
        }
        assert_eq!(m.size(), model.len() as u64);
    }
    let mut all = Vec::new();
    m.read(0, model.len() as u32, &mut all).unwrap();
    assert_eq!(all, model);
    assert!(m.scrub().unwrap().is_empty());
});
