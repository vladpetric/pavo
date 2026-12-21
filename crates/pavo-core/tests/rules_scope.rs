//! A nested `.gitignore` governs only its directory's subtree, so a change
//! to one reclassifies that subtree alone (fs.rs, `rules_changed`). Moving
//! one between directories changes both. Root only (trusted xattrs), as
//! recovery_rules.rs; PAVO_TEST_DIR picks the directory.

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

fn ctx() -> Ctx {
    Ctx { uid: 0, gid: 0, pid: std::process::id() }
}

fn ino(fs: &Pavo, parent: u64, name: &str) -> u64 {
    fs.lookup(&ctx(), parent, OsStr::new(name)).unwrap().attr.ino
}

fn overwrite(fs: &Pavo, ino: u64, data: &[u8]) {
    let c = ctx();
    let o = fs.open(&c, ino, libc::O_RDWR as u32).unwrap();
    fs.write(&c, ino, o.fh, 0, data, 0, libc::O_RDWR as u32).unwrap();
    fs.release(&c, ino, o.fh, 0).unwrap();
}

/// `a/.gitignore` ignores `a/x.o`, then moves to `b`: `a/x.o` becomes
/// persistent with what it holds in RAM, `b/x.o` ignored. A crash (no
/// writeback; recovery replays the log) must keep both files' last
/// persistent content: `a/x.o` from its adoption, `b/x.o` from its write
/// while it was kept.
#[test]
fn moving_a_nested_gitignore_reclassifies_both_directories() {
    if !root() {
        return;
    }
    let base = std::env::var_os("PAVO_TEST_DIR").map(PathBuf::from).unwrap_or_else(|| "/var/tmp".into());
    let dir = base.join(format!("pavo-rules-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let lower_dir = dir.join("lower");
    std::fs::create_dir_all(lower_dir.join(".git")).unwrap();
    for d in ["a", "b"] {
        std::fs::create_dir_all(lower_dir.join(d)).unwrap();
        std::fs::write(lower_dir.join(d).join("x.o"), format!("old-{d}")).unwrap();
    }
    let lower = Arc::new(Lower::open(&lower_dir).unwrap());
    lower.ensure_meta().unwrap();
    let log_path = dir.join("log");
    log::format(&log_path, Some(64 << 20)).unwrap();
    let r = recovery::recover(&lower, &log_path).unwrap();
    let lg = Log::start(&log_path, &r.sb, r.end).unwrap();
    let fs = Pavo::new(lower.clone(), Some(lg.clone()), Limits::unlimited()).unwrap();
    let c = ctx();

    let (a, b) = (ino(&fs, ROOT, "a"), ino(&fs, ROOT, "b"));
    let (ax, bx) = (ino(&fs, a, "x.o"), ino(&fs, b, "x.o"));
    let (e, o) = fs.create(&c, a, OsStr::new(".gitignore"), 0o644, 0, (libc::O_RDWR | libc::O_CREAT) as u32).unwrap();
    fs.write(&c, e.attr.ino, o.fh, 0, b"*.o\n", 0, libc::O_RDWR as u32).unwrap();
    fs.release(&c, e.attr.ino, o.fh, 0).unwrap();
    // Ignored now: in RAM only.
    overwrite(&fs, ax, b"new-a");
    // Kept: logged.
    overwrite(&fs, bx, b"new-b");
    fs.rename(&c, a, OsStr::new(".gitignore"), b, OsStr::new(".gitignore"), 0).unwrap();
    // Ignored now.
    overwrite(&fs, bx, b"NEW-b");

    lg.shutdown();
    drop(fs);
    recovery::recover(&lower, &log_path).unwrap();
    assert_eq!(std::fs::read(lower_dir.join("a/x.o")).unwrap(), b"new-a", "a/x.o was adopted when the rules left a");
    assert_eq!(std::fs::read(lower_dir.join("b/x.o")).unwrap(), b"new-b", "b/x.o keeps its last kept write");
    assert_eq!(std::fs::read(lower_dir.join("b/.gitignore")).unwrap(), b"*.o\n");
    assert!(!lower_dir.join("a/.gitignore").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
