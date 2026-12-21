//! A log written by `Log`, then corrupted anywhere (bytes overwritten), always
//! recovers to a prefix of what was written: never a record that was not
//! written, never one out of order, never a gap.
#![no_main]
use libfuzzer_sys::fuzz_target;
use pavo_core::log::{self, BLOCK, DATA, Log};
use pavo_core::record::{Obj, Record, Time};
use std::os::unix::fs::FileExt;

const CAP: u64 = 64 * BLOCK;

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        return;
    }
    let path = std::env::temp_dir().join(format!("pavo-fuzz-log-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // Room for the most this writes (a block per record when each is waited
    // for), since nothing checkpoints: a full log makes appends wait forever.
    let sb = log::format(&path, Some(CAP)).unwrap();
    let lg = Log::start(&path, &sb, 0).unwrap();
    let n = data[0] as usize % 40 + 1;
    let mut written = Vec::new();
    for i in 0..n {
        let rec = Record::Write {
            path: format!("f{}", i % 7).into_bytes(),
            obj: Obj { id: i as u128, base: i % 2 == 0 },
            offset: i as u64 * 13,
            mtime: Time { sec: i as i64, nsec: 0 },
            data: vec![i as u8; (data[1] as usize * (i + 1)) % 900],
            // Both encodings: with the size after, and as older logs have it.
            size: (i % 2 == 0).then_some(i as u64 * 17),
        };
        let group = data[2] as usize % 3 + 1;
        let end = if i % group == 0 {
            lg.append(rec.clone()).unwrap()
        } else {
            lg.append_group(vec![rec.clone()]).unwrap()
        };
        if i as u8 % (data[3] % 5 + 1) == 0 {
            lg.wait_durable(end).unwrap();
        }
        written.push(rec);
    }
    lg.wait_durable(lg.head()).unwrap();
    lg.shutdown();
    drop(lg);
    // Corrupt: pairs of (offset, byte) from the rest of the input.
    let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    for c in data[4..].chunks_exact(3) {
        let off = u16::from_le_bytes([c[0], c[1]]) as u64 * 4 % CAP;
        f.write_all_at(&[c[2]], DATA + off).unwrap();
    }
    let r = log::recover(&path).unwrap();
    let got: Vec<Record> = r.records.into_iter().map(|(_, r)| r).collect();
    assert!(got.len() <= written.len());
    assert_eq!(got, written[..got.len()], "recovery returned something other than a prefix");
    let _ = std::fs::remove_file(&path);
});
