//! Eviction from the RAM tier (DESIGN.md §6.4) on a real lower filesystem,
//! with writeback running. Root only (trusted xattrs), as recovery_rules.rs;
//! PAVO_TEST_DIR picks the directory.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use pavo_core::fs::{Pavo, ROOT};
use pavo_core::limits::Limits;
use pavo_core::log::{self, Log};
use pavo_core::lower::Lower;
use pavo_core::recovery;
use pavo_core::writeback::Writeback;
use pavo_fuse::{Ctx, Errno, Filesystem, SetAttr};

const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn root() -> bool {
    // SAFETY: plain syscall.
    unsafe { libc::geteuid() == 0 }
}

struct Mounted {
    dir: PathBuf,
    fs: Arc<Pavo>,
    log: Arc<Log>,
    wb: Option<Writeback>,
}

/// A git work tree ignoring `/ign*`, with `pre` (two blocks) from before PAVO.
fn mount(name: &str, writeback: bool) -> Mounted {
    let base = std::env::var_os("PAVO_TEST_DIR").map(PathBuf::from).unwrap_or_else(|| "/var/tmp".into());
    let dir = base.join(format!("pavo-evict-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lower/.git")).unwrap();
    std::fs::write(dir.join("lower/.gitignore"), "/ign*\n").unwrap();
    std::fs::write(dir.join("lower/pre"), vec![b'p'; 8192]).unwrap();
    let lower = Arc::new(Lower::open(&dir.join("lower")).unwrap());
    lower.ensure_meta().unwrap();
    let log_path = dir.join("log");
    log::format(&log_path, Some(64 << 20)).unwrap();
    let r = recovery::recover(&lower, &log_path).unwrap();
    let lg = Log::start(&log_path, &r.sb, r.end).unwrap();
    let wb = writeback.then(|| Writeback::start(lower.clone(), lg.clone()));
    let fs = Arc::new(Pavo::new(lower, Some(lg.clone()), Limits::unlimited()).unwrap());
    Mounted { dir, fs, log: lg, wb }
}

fn ctx() -> Ctx {
    Ctx { uid: 0, gid: 0, pid: std::process::id() }
}

fn ino(fs: &Pavo, name: &str) -> u64 {
    fs.lookup(&ctx(), ROOT, OsStr::new(name)).unwrap().attr.ino
}

/// Creates `name` holding `data`.
fn put(fs: &Pavo, name: &str, data: &[u8]) -> u64 {
    let c = ctx();
    let (e, o) = fs.create(&c, ROOT, OsStr::new(name), 0o644, 0, (libc::O_RDWR | libc::O_CREAT) as u32).unwrap();
    fs.write(&c, e.attr.ino, o.fh, 0, data, 0, libc::O_RDWR as u32).unwrap();
    fs.release(&c, e.attr.ino, o.fh, 0).unwrap();
    e.attr.ino
}

fn get(fs: &Pavo, ino: u64) -> Result<Vec<u8>, Errno> {
    let c = ctx();
    let o = fs.open(&c, ino, libc::O_RDONLY as u32)?;
    let mut all = Vec::new();
    let mut off = 0u64;
    let r = loop {
        let mut out = Vec::new();
        // An odd size, so reads straddle blocks.
        if let Err(e) = fs.read(&c, ino, o.fh, off, 5000, &mut out) {
            break Err(e);
        }
        if out.is_empty() {
            break Ok(all);
        }
        off += out.len() as u64;
        all.extend_from_slice(&out);
    };
    fs.release(&c, ino, o.fh, 0).unwrap();
    r
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

fn staged(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir.join("lower/.pavo/staging"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("evict."))
        .collect()
}

#[test]
fn evicted_files_read_back_and_change() {
    if !root() {
        return;
    }
    let m = mount("rw", true);
    let fs = &m.fs;
    let a = data(3 * 4096 + 100, 1);
    let ign = data(5 * 4096 + 7, 2);
    let ia = put(fs, "a", &a);
    let ii = put(fs, "ign", &ign);
    let freed = fs.evict(u64::MAX, 0, WAIT);
    assert_eq!(fs.counters.evicted.load(Ordering::Relaxed), 2, "both evicted");
    assert!(freed >= (a.len() + ign.len()) as u64 / 4096 * 4096);
    assert_eq!(staged(&m.dir).len(), 1, "the ignored file went to staging");
    assert_eq!(get(fs, ia).unwrap(), a);
    assert_eq!(get(fs, ii).unwrap(), ign);
    // Nothing more to evict.
    assert_eq!(fs.evict(u64::MAX, 0, WAIT), 0);

    // Writing brings them back into RAM, and the staged copy goes.
    let c = ctx();
    for (i, expect) in [(ia, &a), (ii, &ign)] {
        let o = fs.open(&c, i, libc::O_RDWR as u32).unwrap();
        fs.write(&c, i, o.fh, 4000, b"XYZ", 0, libc::O_RDWR as u32).unwrap();
        fs.release(&c, i, o.fh, 0).unwrap();
        let mut want = expect.clone();
        want[4000..4003].copy_from_slice(b"XYZ");
        assert_eq!(get(fs, i).unwrap(), want);
    }
    assert!(staged(&m.dir).is_empty());

    // Truncating an evicted file to the middle of a block.
    fs.evict(u64::MAX, 0, WAIT);
    fs.setattr(&c, ia, &SetAttr { size: Some(5000), ..Default::default() }).unwrap();
    let mut want = a.clone();
    want[4000..4003].copy_from_slice(b"XYZ");
    want.truncate(5000);
    assert_eq!(get(fs, ia).unwrap(), want);
    // ... and extending one.
    fs.evict(u64::MAX, 0, WAIT);
    fs.setattr(&c, ia, &SetAttr { size: Some(9000), ..Default::default() }).unwrap();
    want.resize(9000, 0);
    assert_eq!(get(fs, ia).unwrap(), want);
}

#[test]
fn a_changed_lower_copy_is_caught() {
    if !root() {
        return;
    }
    let m = mount("corrupt", true);
    let fs = &m.fs;
    let a = data(4 * 4096, 3);
    let ia = put(fs, "a", &a);
    let ii = put(fs, "ign", &data(4096, 4));
    fs.evict(u64::MAX, 0, WAIT);
    assert_eq!(fs.counters.evicted.load(Ordering::Relaxed), 2);
    // Flip a byte under PAVO's feet, in the tree and in staging.
    let flip = |p: &Path, at: u64| {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new().read(true).write(true).open(p).unwrap();
        let mut b = [0u8; 1];
        f.read_exact_at(&mut b, at).unwrap();
        f.write_all_at(&[b[0] ^ 0x10], at).unwrap();
    };
    flip(&m.dir.join("lower/a"), 9000);
    flip(&m.dir.join("lower/.pavo/staging").join(&staged(&m.dir)[0]), 10);
    // Reads of other blocks work; the bad one fails, never returns bad data.
    let c = ctx();
    let o = fs.open(&c, ia, libc::O_RDONLY as u32).unwrap();
    let mut out = Vec::new();
    fs.read(&c, ia, o.fh, 0, 4096, &mut out).unwrap();
    assert_eq!(out, a[..4096]);
    assert_eq!(fs.read(&c, ia, o.fh, 8192, 10, &mut out).unwrap_err(), Errno(libc::EIO));
    fs.release(&c, ia, o.fh, 0).unwrap();
    assert_eq!(get(fs, ii).unwrap_err(), Errno(libc::EIO));
    // Copying up checks too.
    assert_eq!(fs.setattr(&c, ia, &SetAttr { size: Some(100), ..Default::default() }).unwrap_err(), Errno(libc::EIO));
    assert!(fs.counters.corrupt.load(Ordering::Relaxed) >= 3);
}

#[test]
fn a_lower_copy_behind_writeback_is_not_used() {
    if !root() {
        return;
    }
    // No writeback: the lower filesystem never catches up, so the persistent
    // file cannot be evicted (after the bounded wait).
    let m = mount("behind", false);
    let fs = &m.fs;
    let ia = put(fs, "a", &data(8192, 5));
    let t = std::time::Instant::now();
    fs.evict(u64::MAX, 0, WAIT);
    assert!(t.elapsed() < std::time::Duration::from_secs(30));
    assert_eq!(fs.counters.evicted.load(Ordering::Relaxed), 0);
    assert_eq!(get(fs, ia).unwrap(), data(8192, 5));
}

#[test]
fn open_file_survives_losing_its_last_name() {
    if !root() {
        return;
    }
    let m = mount("unlink", true);
    let fs = &m.fs;
    let c = ctx();
    // `pre` was never read: its content is still the lower file's.
    let ip = ino(fs, "pre");
    let o = fs.open(&c, ip, libc::O_RDONLY as u32).unwrap();
    fs.unlink(&c, ROOT, OsStr::new("pre")).unwrap();
    m.log.wait_applied(m.log.head()).unwrap();
    assert!(!m.dir.join("lower/pre").exists(), "writeback removed it");
    let mut out = Vec::new();
    fs.read(&c, ip, o.fh, 0, 8192, &mut out).unwrap();
    assert_eq!(out, vec![b'p'; 8192]);
    fs.release(&c, ip, o.fh, 0).unwrap();

    // Likewise an evicted file replaced by a rename while open.
    let ia = put(fs, "a", &data(8192, 6));
    put(fs, "b", b"b");
    fs.evict(u64::MAX, 0, WAIT);
    let o = fs.open(&c, ia, libc::O_RDONLY as u32).unwrap();
    fs.rename(&c, ROOT, OsStr::new("b"), ROOT, OsStr::new("a"), 0).unwrap();
    m.log.wait_applied(m.log.head()).unwrap();
    let mut out = Vec::new();
    fs.read(&c, ia, o.fh, 0, 8192, &mut out).unwrap();
    assert_eq!(out, data(8192, 6));
    fs.release(&c, ia, o.fh, 0).unwrap();
}

#[test]
fn spill_moves_staged_files_into_place() {
    if !root() {
        return;
    }
    let mut m = mount("spill", true);
    let fs = &m.fs;
    let one = data(3 * 4096 + 1, 7);
    let two = data(100, 8);
    let i1 = put(fs, "ign1", &one);
    put(fs, "ign2", &two);
    fs.evict(u64::MAX, 0, WAIT);
    assert_eq!(staged(&m.dir).len(), 2);
    // A hard link to a staged file, and a rename of one: both still land.
    let c = ctx();
    fs.link(&c, i1, ROOT, OsStr::new("ign1b")).unwrap();
    fs.rename(&c, ROOT, OsStr::new("ign2"), ROOT, OsStr::new("ign3"), 0).unwrap();
    m.wb.take().unwrap().finish();
    fs.spill().unwrap();
    let lower = m.dir.join("lower");
    assert_eq!(std::fs::read(lower.join("ign1")).unwrap(), one);
    assert_eq!(std::fs::read(lower.join("ign1b")).unwrap(), one);
    assert_eq!(std::fs::read(lower.join("ign3")).unwrap(), two);
    assert!(!lower.join("ign2").exists());
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(lower.join("ign1")).unwrap().ino(), std::fs::metadata(lower.join("ign1b")).unwrap().ino());
    assert!(staged(&m.dir).is_empty(), "moved, not copied");
}

/// One entry that cannot be spilled is reported and left out; the rest of
/// the spill still lands, and no torn-spill marker stays behind for
/// recovery to discard it all with.
#[test]
fn spill_goes_on_past_a_failing_entry() {
    if !root() {
        return;
    }
    let mut m = mount("spillfail", true);
    let fs = &m.fs;
    let c = ctx();
    let ip = put(fs, "p", b"persistent");
    // An ignored name for the persistent file: the spill links it to `p`.
    fs.link(&c, ip, ROOT, OsStr::new("ign-link")).unwrap();
    put(fs, "ign-other", b"other");
    m.log.wait_applied(m.log.head()).unwrap();
    // Behind PAVO's back (which the contract forbids): the kept copy goes.
    std::fs::remove_file(m.dir.join("lower/p")).unwrap();
    m.wb.take().unwrap().finish();
    let e = fs.spill().unwrap_err();
    assert!(e.to_string().contains("could not be spilled"), "{e}");
    let lower = m.dir.join("lower");
    assert_eq!(std::fs::read(lower.join("ign-other")).unwrap(), b"other");
    assert!(!lower.join(".pavo/spilling").exists(), "no torn spill left");
}
