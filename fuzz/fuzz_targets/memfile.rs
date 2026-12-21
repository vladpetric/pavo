//! The RAM tier against a byte-vector model: random writes, truncates, zero
//! ranges and reads, at offsets that cross blocks and leave holes.
#![no_main]
use libfuzzer_sys::fuzz_target;
use pavo_core::memfile::MemFile;

fuzz_target!(|data: &[u8]| {
    let mut m = MemFile::new().unwrap();
    let mut model: Vec<u8> = Vec::new();
    let mut ops = data.chunks_exact(8);
    for op in &mut ops {
        let kind = op[0] % 4;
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
