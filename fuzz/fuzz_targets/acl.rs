//! ACL parsing never panics; parsed ACLs round-trip; the mode arithmetic
//! never panics and keeps permission bits within rwx.
#![no_main]
use libfuzzer_sys::fuzz_target;
use pavo_core::acl::Acl;

fuzz_target!(|data: &[u8]| {
    let mode = data.first().map(|&b| (b as u32) << 1 | 1).unwrap_or(0o644) & 0o777;
    if let Some(a) = Acl::parse(data) {
        assert_eq!(Acl::parse(&a.to_bytes()), Some(a.clone()));
        let (bits, _) = a.equiv_mode();
        assert_eq!(bits & !0o777, 0);
        let mut b = a.clone();
        let (m, _) = b.create_masq(mode);
        assert_eq!(m & !0o777, 0);
        assert!(m & !mode == 0, "create_masq granted bits the mode did not ask for");
        let mut c = a.clone();
        c.chmod(mode);
        assert_eq!(c.equiv_mode().0, mode);
    }
});
