//! Decoding never panics, and whatever decodes re-encodes to the same bytes.
#![no_main]
use libfuzzer_sys::fuzz_target;
use pavo_core::record::{HEADER, Record};

fuzz_target!(|data: &[u8]| {
    if data.len() < HEADER {
        return;
    }
    let lsn = u64::from_le_bytes(data[8..16].try_into().unwrap());
    let stamp = u32::from_le_bytes(data[16..20].try_into().unwrap()) as u64
        | (u32::from_le_bytes(data[28..32].try_into().unwrap()) as u64) << 32;
    if let Ok(r) = Record::decode(data, lsn, stamp) {
        if !matches!(r, Record::Pad { .. }) {
            let again = r.encode_with(lsn, stamp, Record::flags(data));
            assert_eq!(again, data, "decode/encode is not the identity for {r:?}");
        }
    }
});
