//! The spill at unmount (DESIGN.md §7) against a real lower filesystem.
//! Root only (trusted xattrs), as recovery_rules.rs; PAVO_TEST_DIR picks the
//! directory.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;

use pavo_core::fs::{Pavo, ROOT};
use pavo_core::limits::Limits;
use pavo_core::log::{self, Log};
use pavo_core::lower::Lower;
use pavo_core::recovery;
use pavo_fuse::{Ctx, Filesystem};

fn root() -> bool {
    // SAFETY: plain syscall.
    unsafe { libc::geteuid() == 0 }
}

/// An ignored directory stays in place (it is not rewritten), so the spill
/// sets its attributes on the lower copy; an xattr removed in RAM must go
/// from there too (the crash test found it kept).
#[test]
fn spill_removes_an_xattr_from_an_ignored_directory() {
    if !root() {
        return;
    }
    let base = std::env::var_os("PAVO_TEST_DIR").map(PathBuf::from).unwrap_or_else(|| "/var/tmp".into());
    let dir = base.join(format!("pavo-spill-xattr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let lower_dir = dir.join("lower");
    std::fs::create_dir_all(lower_dir.join(".git")).unwrap();
    std::fs::write(lower_dir.join(".gitignore"), "/build/\n").unwrap();
    std::fs::create_dir(lower_dir.join("build")).unwrap();
    let set = |name: &str, value: &[u8]| {
        let p = std::ffi::CString::new(lower_dir.join("build").as_os_str().as_encoded_bytes()).unwrap();
        let n = std::ffi::CString::new(name).unwrap();
        // SAFETY: valid C strings and buffer.
        assert_eq!(unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), value.as_ptr().cast(), value.len(), 0) }, 0);
    };
    set("user.gone", b"");
    set("user.kept", b"v");
    let lower = Arc::new(Lower::open(&lower_dir).unwrap());
    lower.ensure_meta().unwrap();
    let log_path = dir.join("log");
    log::format(&log_path, Some(64 << 20)).unwrap();
    let r = recovery::recover(&lower, &log_path).unwrap();
    let lg = Log::start(&log_path, &r.sb, r.end).unwrap();
    let fs = Pavo::new(lower.clone(), Some(lg.clone()), Limits::unlimited()).unwrap();
    let c = Ctx { uid: 0, gid: 0, pid: std::process::id() };

    let b = fs.lookup(&c, ROOT, OsStr::new("build")).unwrap().attr.ino;
    fs.removexattr(&c, b, OsStr::new("user.gone")).unwrap();
    fs.spill().unwrap();
    lg.shutdown();

    let names: Vec<String> = xattr_names(&lower_dir.join("build")).into_iter().filter(|n| n.starts_with("user.")).collect();
    assert_eq!(names, vec!["user.kept".to_string()]);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn xattr_names(p: &std::path::Path) -> Vec<String> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
    let mut buf = vec![0u8; 4096];
    // SAFETY: valid C string and buffer.
    let n = unsafe { libc::listxattr(c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    assert!(n >= 0);
    buf[..n as usize].split(|&b| b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}
