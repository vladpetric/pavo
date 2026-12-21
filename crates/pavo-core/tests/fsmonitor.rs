//! pavod's fsmonitor answers (DESIGN.md §11) for operations made through
//! the filesystem, without FUSE or git. Root only, as recovery_rules.rs;
//! PAVO_TEST_DIR picks the directory.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;

use pavo_core::fs::{Pavo, ROOT};
use pavo_core::limits::Limits;
use pavo_core::lower::Lower;
use pavo_fuse::{Ctx, Filesystem, SetAttr};

fn root() -> bool {
    // SAFETY: plain syscall.
    unsafe { libc::geteuid() == 0 }
}

fn ctx() -> Ctx {
    Ctx { uid: 0, gid: 0, pid: std::process::id() }
}

/// The token and changed paths of an answer; None for the trivial one.
fn parse(answer: &[u8]) -> (Vec<u8>, Option<BTreeSet<String>>) {
    let mut parts = answer.split(|&b| b == 0);
    let token = parts.next().unwrap().to_vec();
    assert_eq!(answer.last(), Some(&0), "every string ends in NUL");
    let rest: Vec<&[u8]> = parts.filter(|p| !p.is_empty()).collect();
    if rest == [b"/"] {
        return (token, None);
    }
    (token, Some(rest.iter().map(|p| String::from_utf8_lossy(p).into_owned()).collect()))
}

fn set(paths: &[&str]) -> Option<BTreeSet<String>> {
    Some(paths.iter().map(|p| p.to_string()).collect())
}

struct Asker<'a> {
    fs: &'a Pavo,
    token: Vec<u8>,
}

impl Asker<'_> {
    fn ask(&mut self) -> Option<BTreeSet<String>> {
        let (token, paths) = parse(&self.fs.fsmonitor_answer(&self.token));
        self.token = token;
        paths
    }
}

fn write(fs: &Pavo, ino: u64, data: &[u8]) {
    let c = ctx();
    let o = fs.open(&c, ino, libc::O_RDWR as u32).unwrap();
    fs.write(&c, ino, o.fh, 0, data, 0, libc::O_RDWR as u32).unwrap();
    fs.release(&c, ino, o.fh, 0).unwrap();
}

#[test]
fn answers_name_what_changed() {
    if !root() {
        return;
    }
    let base = std::env::var_os("PAVO_TEST_DIR").map(PathBuf::from).unwrap_or_else(|| "/var/tmp".into());
    let dir = base.join(format!("pavo-fsmonitor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("kept"), b"old").unwrap();
    std::fs::write(dir.join("other"), b"x").unwrap();
    let lower = Arc::new(Lower::open(&dir).unwrap());
    lower.ensure_meta().unwrap();
    let fs = Pavo::new(lower, None, Limits::unlimited()).unwrap();
    let c = ctx();
    let flags = (libc::O_RDWR | libc::O_CREAT) as u32;

    let mut q = Asker { fs: &fs, token: b"builtin:fake".to_vec() };
    assert_eq!(q.ask(), None, "the first answer is trivial");
    assert_eq!(q.ask(), set(&[]), "nothing changed since");

    let kept = fs.lookup(&c, ROOT, OsStr::new("kept")).unwrap().attr.ino;
    write(&fs, kept, b"new");
    let (a, o) = fs.create(&c, ROOT, OsStr::new("a"), 0o644, 0, flags).unwrap();
    fs.release(&c, a.attr.ino, o.fh, 0).unwrap();
    let d = fs.mkdir(&c, ROOT, OsStr::new("d"), 0o755, 0).unwrap().attr.ino;
    let (x, o) = fs.create(&c, d, OsStr::new("x"), 0o644, 0, flags).unwrap();
    fs.release(&c, x.attr.ino, o.fh, 0).unwrap();
    fs.rename(&c, ROOT, OsStr::new("d"), ROOT, OsStr::new("e"), 0).unwrap();
    fs.link(&c, a.attr.ino, ROOT, OsStr::new("b")).unwrap();
    let g = fs.lookup(&c, ROOT, OsStr::new(".git")).unwrap().attr.ino;
    let (gi, o) = fs.create(&c, g, OsStr::new("index.lock"), 0o644, 0, flags).unwrap();
    fs.release(&c, gi.attr.ino, o.fh, 0).unwrap();
    assert_eq!(q.ask(), set(&["a", "b", "d", "d/x", "e", "kept"]));

    // A file written is reported under every name it has when asked.
    write(&fs, a.attr.ino, b"data");
    write(&fs, a.attr.ino, b"more");
    assert_eq!(q.ask(), set(&["a", "b"]));

    fs.unlink(&c, ROOT, OsStr::new("a")).unwrap();
    assert_eq!(q.ask(), set(&["a"]));

    let size = SetAttr { size: Some(1), ..SetAttr::default() };
    fs.setattr(&c, a.attr.ino, &size).unwrap();
    assert_eq!(q.ask(), set(&["b"]));

    // Directories' own attributes are not reported; their entries are.
    let mode = SetAttr { mode: Some(0o700), ..SetAttr::default() };
    let e = fs.lookup(&c, ROOT, OsStr::new("e")).unwrap().attr.ino;
    fs.setattr(&c, e, &mode).unwrap();
    assert_eq!(q.ask(), set(&[]));
    fs.rmdir(&c, ROOT, OsStr::new("e")).unwrap_err();
    fs.unlink(&c, e, OsStr::new("x")).unwrap();
    fs.rmdir(&c, ROOT, OsStr::new("e")).unwrap();
    assert_eq!(q.ask(), set(&["e", "e/x"]));

    // Exchanging two names reports both.
    fs.rename(&c, ROOT, OsStr::new("b"), ROOT, OsStr::new("other"), libc::RENAME_EXCHANGE).unwrap();
    assert_eq!(q.ask(), set(&["b", "other"]));

    // A token from another mount gets the trivial answer.
    let mut old = Asker { fs: &fs, token: b"builtin:pavo-elsewhere:1".to_vec() };
    assert_eq!(old.ask(), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A file's other names in directories not loaded yet cannot be reported,
/// so a change to it gets the trivial answer.
#[test]
fn unseen_hard_links_make_the_answer_trivial() {
    if !root() {
        return;
    }
    let base = std::env::var_os("PAVO_TEST_DIR").map(PathBuf::from).unwrap_or_else(|| "/var/tmp".into());
    let dir = base.join(format!("pavo-fsmonitor-links-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("h1")).unwrap();
    std::fs::create_dir_all(dir.join("h2")).unwrap();
    std::fs::write(dir.join("h1/f"), b"shared").unwrap();
    std::fs::hard_link(dir.join("h1/f"), dir.join("h2/g")).unwrap();
    let lower = Arc::new(Lower::open(&dir).unwrap());
    lower.ensure_meta().unwrap();
    let fs = Pavo::new(lower, None, Limits::unlimited()).unwrap();
    let c = ctx();
    let mut q = Asker { fs: &fs, token: b"builtin:fake".to_vec() };
    q.ask();
    let h1 = fs.lookup(&c, ROOT, OsStr::new("h1")).unwrap().attr.ino;
    let f = fs.lookup(&c, h1, OsStr::new("f")).unwrap().attr.ino;
    write(&fs, f, b"SHARED");
    assert_eq!(q.ask(), None, "h2/g changed too, and h2 is not loaded");
    let h2 = fs.lookup(&c, ROOT, OsStr::new("h2")).unwrap().attr.ino;
    fs.lookup(&c, h2, OsStr::new("g")).unwrap();
    write(&fs, f, b"shared");
    assert_eq!(q.ask(), set(&["h1/f", "h2/g"]));
    std::fs::remove_dir_all(&dir).unwrap();
}
