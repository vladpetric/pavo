//! Writeback and recovery against a real lower filesystem. These need
//! `trusted.*` xattrs, so they run as root (in the test VM) and pass
//! trivially otherwise. PAVO_TEST_DIR picks the directory (default /var/tmp);
//! it must be on a filesystem with xattrs, so not tmpfs without them.

use std::collections::HashSet;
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
    let mut dirty = Dirty::Set(HashSet::new());
    for (lsn, rec) in log::recover(&log_path).unwrap().records {
        apply(&lower, lsn, &rec, &mut dirty).unwrap();
    }
    recovery::recover(&lower, &log_path).unwrap();
    lower
}

fn write(path: &str, obj: Obj, data: &[u8]) -> Record {
    Record::Write { path: path.into(), obj, offset: 0, mtime: Time::default(), data: data.to_vec() }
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
