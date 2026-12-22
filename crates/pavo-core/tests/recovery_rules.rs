//! Writeback and recovery against a real lower filesystem. These need
//! `trusted.*` xattrs, so they run as root (in the test VM) and pass
//! trivially otherwise. PAVO_TEST_DIR picks the directory (default /var/tmp);
//! it must be on a filesystem with xattrs, so not tmpfs without them.

use std::path::PathBuf;

use pavo_core::apply::{apply, Dirty};
use pavo_core::log::{self, Log};
use pavo_core::lower::Lower;
use pavo_core::record::{Obj, Record, Time};
use pavo_core::recovery;

fn root() -> bool {
    // SAFETY: plain syscall.
    unsafe { libc::geteuid() == 0 }
}

fn scratch(name: &str) -> PathBuf {
    let base = std::env::var_os("PAVO_TEST_DIR").map(PathBuf::from).unwrap_or_else(|| "/var/tmp".into());
    let d = base.join(format!("pavo-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("lower")).unwrap();
    d
}

/// Logs `recs`, writes them back as the daemon would, then replays the whole
/// log again as recovery after a crash would (nothing was checkpointed).
fn writeback_then_replay(dir: &PathBuf, recs: Vec<Record>) -> Lower {
    let log_path = dir.join("log");
    log::format(&log_path, Some(16 << 20)).unwrap();
    let lower = Lower::open(&dir.join("lower")).unwrap();
    let r = recovery::recover(&lower, &log_path).unwrap();
    let lg = Log::start(&log_path, &r.sb, r.end).unwrap();
    let mut last = 0;
    for rec in recs {
        last = lg.append_group(vec![rec]).unwrap();
    }
    lg.wait_durable(last).unwrap();
    lg.shutdown();
    let mut dirty = Dirty::new();
    for (lsn, rec) in log::recover(&log_path).unwrap().records {
        apply(&lower, lsn, &rec, &mut dirty).unwrap();
    }
    recovery::recover(&lower, &log_path).unwrap();
    lower
}

fn write(path: &str, obj: Obj, data: &[u8]) -> Record {
    Record::Write { path: path.into(), obj, offset: 0, mtime: Time::default(), data: data.to_vec(), size: Some(data.len() as u64) }
}

/// Rule 4 (apply.rs), the model checker's counterexample: a file written
/// through one hard link, then the other, then that other unlinked. Replaying
/// the first write by the name the file kept must not bring old data back.
#[test]
fn replay_skips_records_below_the_object_mark() {
    if !root() {
        return;
    }
    let dir = scratch("rule4");
    std::fs::write(dir.join("lower/a"), b"base").unwrap();
    std::fs::hard_link(dir.join("lower/a"), dir.join("lower/b")).unwrap();
    let obj = Obj { id: 7, base: true };
    writeback_then_replay(
        &dir,
        vec![
            write("a", obj, b"one!"),
            write("b", obj, b"two!"),
            Record::Remove { path: "b".into(), obj, dir: false, parent_mtime: Time::default() },
        ],
    );
    assert_eq!(std::fs::read(dir.join("lower/a")).unwrap(), b"two!");
    assert!(!dir.join("lower/b").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The same through a rename: the file leaves the name a write used, and a
/// newer write by its new name must survive the replay of the older one.
#[test]
fn replay_after_rename_keeps_newer_data() {
    if !root() {
        return;
    }
    let dir = scratch("rule4-rename");
    std::fs::write(dir.join("lower/a"), b"base").unwrap();
    std::fs::hard_link(dir.join("lower/a"), dir.join("lower/b")).unwrap();
    let obj = Obj { id: 9, base: true };
    writeback_then_replay(
        &dir,
        vec![
            write("a", obj, b"one!"),
            write("b", obj, b"two!"),
            Record::Rename {
                from: "b".into(),
                to: "c".into(),
                obj,
                replaced: None,
                exchange: false,
                moves_dir: false,
                from_parent_mtime: Time::default(),
                to_parent_mtime: Time::default(),
            },
        ],
    );
    assert_eq!(std::fs::read(dir.join("lower/a")).unwrap(), b"two!");
    assert_eq!(std::fs::read(dir.join("lower/c")).unwrap(), b"two!");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Writes back `recs`, lets `meddle` change the lower filesystem as a crash
/// could (ZFS's intent-log replay growing a file), then replays the log.
fn writeback_meddle_replay(dir: &PathBuf, recs: Vec<Record>, meddle: impl FnOnce(&std::path::Path)) {
    let log_path = dir.join("log");
    log::format(&log_path, Some(16 << 20)).unwrap();
    let lower = Lower::open(&dir.join("lower")).unwrap();
    let r = recovery::recover(&lower, &log_path).unwrap();
    let lg = Log::start(&log_path, &r.sb, r.end).unwrap();
    let mut last = 0;
    for rec in recs {
        last = lg.append_group(vec![rec]).unwrap();
    }
    lg.wait_durable(last).unwrap();
    lg.shutdown();
    let mut dirty = Dirty::new();
    for (lsn, rec) in log::recover(&log_path).unwrap().records {
        apply(&lower, lsn, &rec, &mut dirty).unwrap();
    }
    meddle(&dir.join("lower"));
    recovery::recover(&lower, &log_path).unwrap();
}

fn grow_to(p: &std::path::Path, size: u64) {
    std::fs::OpenOptions::new().write(true).open(p).unwrap().set_len(size).unwrap();
}

/// After a power cut, ZFS (before OpenZFS PR #19274) can replay a whole
/// block into a file's last partial block and leave the file grown to the
/// block boundary, zero-filled. Replaying the write puts it back at the size
/// the record carries (the power-cut test found it over a ZFS lower).
#[test]
fn replay_restores_the_size_a_write_left() {
    if !root() {
        return;
    }
    let dir = scratch("size");
    std::fs::write(dir.join("lower/f"), vec![b'x'; 234006]).unwrap();
    let obj = Obj { id: 11, base: true };
    let rec = Record::Write { path: "f".into(), obj, offset: 129376, mtime: Time::default(), data: vec![b'y'; 52306], size: Some(234006) };
    writeback_meddle_replay(&dir, vec![rec], |l| grow_to(&l.join("f"), 262144));
    let got = std::fs::read(dir.join("lower/f")).unwrap();
    assert_eq!(got.len(), 234006);
    assert!(got[129376..181682].iter().all(|&b| b == b'y'));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The same for a write skipped below the object's lsn mark (rule 4): the
/// data is there already, but the size is put back too.
#[test]
fn replay_restores_the_size_below_the_mark() {
    if !root() {
        return;
    }
    let dir = scratch("size-mark");
    std::fs::write(dir.join("lower/a"), vec![b'x'; 5000]).unwrap();
    std::fs::hard_link(dir.join("lower/a"), dir.join("lower/b")).unwrap();
    let obj = Obj { id: 13, base: true };
    let recs = vec![
        Record::Write { path: "a".into(), obj, offset: 10, mtime: Time::default(), data: b"one".to_vec(), size: Some(5000) },
        Record::Remove { path: "b".into(), obj, dir: false, parent_mtime: Time::default() },
    ];
    writeback_meddle_replay(&dir, recs, |l| grow_to(&l.join("a"), 8192));
    let got = std::fs::read(dir.join("lower/a")).unwrap();
    assert_eq!(got.len(), 5000);
    assert_eq!(&got[10..13], b"one");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A write that crosses into a new block is logged as two records, the
/// first carrying the size between them. Skipped below the object's mark,
/// neither may set its own size: the first would cut off what the second
/// wrote, and the second would grow the file back zero-filled (the crash
/// test found it: a hard link renamed after the write). The mark's size is
/// the one that holds.
#[test]
fn replay_below_the_mark_keeps_a_write_logged_in_pieces() {
    if !root() {
        return;
    }
    let dir = scratch("size-pieces");
    std::fs::write(dir.join("lower/a"), vec![b'x'; 3000]).unwrap();
    std::fs::hard_link(dir.join("lower/a"), dir.join("lower/b")).unwrap();
    let obj = Obj { id: 17, base: true };
    let piece = |offset: u64, n: usize, byte: u8, size: u64| Record::Write {
        path: "a".into(),
        obj,
        offset,
        mtime: Time::default(),
        data: vec![byte; n],
        size: Some(size),
    };
    let recs = vec![
        piece(2000, 2096, b'y', 4096),
        piece(4096, 3000, b'z', 7096),
        Record::Rename {
            from: "b".into(),
            to: "c".into(),
            obj,
            replaced: None,
            exchange: false,
            moves_dir: false,
            from_parent_mtime: Time::default(),
            to_parent_mtime: Time::default(),
        },
    ];
    writeback_then_replay(&dir, recs);
    let got = std::fs::read(dir.join("lower/a")).unwrap();
    assert_eq!(got.len(), 7096);
    assert!(got[..2000].iter().all(|&b| b == b'x'));
    assert!(got[2000..4096].iter().all(|&b| b == b'y'));
    assert!(got[4096..].iter().all(|&b| b == b'z'), "the second piece survives the first one's skip");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Rule 1's marker is a file renamed per namespace record, read together
/// with the xattr older lowers kept; the larger wins and the file replaces
/// the xattr. (Why a file: DESIGN.md §8, rule 1.)
#[test]
fn applied_marker_is_a_file_that_supersedes_the_xattr() {
    if !root() {
        return;
    }
    let dir = scratch("marker");
    let lower = Lower::open(&dir.join("lower")).unwrap();
    lower.ensure_meta().unwrap();
    let meta = dir.join("lower/.pavo");
    let markers = || {
        let mut v: Vec<String> = std::fs::read_dir(&meta)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("applied."))
            .collect();
        v.sort();
        v
    };
    assert_eq!(lower.applied().unwrap(), 0);
    // A lower from before: only the xattr.
    xattr_set(&meta, "trusted.pavo.applied", &700u64.to_le_bytes());
    assert_eq!(lower.applied().unwrap(), 700);
    lower.set_applied(900).unwrap();
    assert_eq!(markers(), ["applied.0000000000000384"]);
    assert!(xattr_get(&meta, "trusted.pavo.applied").is_none(), "the file replaces the xattr");
    lower.set_applied(4096).unwrap();
    assert_eq!(markers(), ["applied.0000000000001000"]);
    assert_eq!(lower.applied().unwrap(), 4096);
    // A fresh handle (after a crash) finds the file again and renames it.
    let again = Lower::open(&dir.join("lower")).unwrap();
    assert_eq!(again.applied().unwrap(), 4096);
    again.set_applied(5000).unwrap();
    assert_eq!(markers(), ["applied.0000000000001388"]);
    // A stale xattr below the file does not win.
    xattr_set(&meta, "trusted.pavo.applied", &10u64.to_le_bytes());
    assert_eq!(again.applied().unwrap(), 5000);
    let _ = std::fs::remove_dir_all(&dir);
}

fn xattr_set(p: &std::path::Path, name: &str, v: &[u8]) {
    let (p, n) = (cpath(p), std::ffi::CString::new(name).unwrap());
    // SAFETY: valid C strings and buffer.
    assert_eq!(unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), v.as_ptr().cast(), v.len(), 0) }, 0);
}

fn xattr_get(p: &std::path::Path, name: &str) -> Option<Vec<u8>> {
    let (p, n) = (cpath(p), std::ffi::CString::new(name).unwrap());
    let mut b = [0u8; 64];
    // SAFETY: valid C strings and buffer.
    let r = unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), b.as_mut_ptr().cast(), b.len()) };
    (r >= 0).then(|| b[..r as usize].to_vec())
}

fn cpath(p: &std::path::Path) -> std::ffi::CString {
    std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap()
}

/// Before a changed file moves, writeback on ZFS sets its size anew
/// (`Lower::log_size`), which must cost it neither its mtime nor its file
/// capabilities: an installer writes a file, sets them, and renames it.
/// Only says something with PAVO_TEST_DIR on ZFS.
#[test]
fn moved_file_keeps_mtime_and_capabilities() {
    use std::os::unix::fs::MetadataExt;
    if !root() {
        return;
    }
    let dir = scratch("logsize");
    std::fs::write(dir.join("lower/a"), b"base").unwrap();
    let obj = Obj { id: 9, base: true };
    // VFS_CAP_REVISION_2, cap_net_raw+ep.
    let caps = [1, 0, 0, 2, 0, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mtime = Time { sec: 1_000_000_000, nsec: 5 };
    writeback_then_replay(
        &dir,
        vec![
            Record::Write { path: "a".into(), obj, offset: 0, mtime, data: b"new data".to_vec(), size: Some(8) },
            Record::SetXattr { path: "a".into(), obj, name: b"security.capability".to_vec(), value: caps.to_vec() },
            Record::Rename {
                from: "a".into(),
                to: "b".into(),
                obj,
                replaced: None,
                exchange: false,
                moves_dir: false,
                from_parent_mtime: Time::default(),
                to_parent_mtime: Time::default(),
            },
        ],
    );
    let b = dir.join("lower/b");
    assert_eq!(std::fs::read(&b).unwrap(), b"new data");
    let m = std::fs::metadata(&b).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec()), (1_000_000_000, 5));
    let mut buf = [0u8; 64];
    let p = std::ffi::CString::new(b.to_str().unwrap()).unwrap();
    // SAFETY: valid C strings; the size bounds the write.
    let n = unsafe { libc::getxattr(p.as_ptr(), c"security.capability".as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(n, 20, "{}", std::io::Error::last_os_error());
    assert_eq!(buf[..20], caps);
    std::fs::remove_dir_all(&dir).unwrap();
}
