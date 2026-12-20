//! Recovery (DESIGN.md §9) and the binding between a log and its lower
//! filesystem.

use crate::apply::{Dirty, Outcome, apply};
use crate::log::{self, Superblock};
use crate::lower::{self, Lower};
use crate::sys;
use std::io;
use std::os::fd::AsFd;
use std::path::Path;

const UUID_FILE: &[u8] = b".pavo/log-uuid";

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn read_bound_uuid(lower: &Lower) -> io::Result<Option<String>> {
    match lower.open_path(UUID_FILE, libc::O_RDONLY) {
        Ok(fd) => {
            let mut buf = vec![0u8; 64];
            let n = sys::pread(fd.as_fd(), &mut buf, 0)?;
            Ok(Some(String::from_utf8_lossy(&buf[..n]).trim().to_string()))
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_bound_uuid(lower: &Lower, uuid: &[u8; 16]) -> io::Result<()> {
    let fd = sys::openat_beneath(lower.root(), UUID_FILE, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o600)?;
    sys::pwrite_all(fd.as_fd(), format!("{}\n", hex(uuid)).as_bytes(), 0)?;
    sys::fdatasync(fd.as_fd())
}

/// What `recover` did.
pub struct Report {
    pub sb: Superblock,
    /// Where the new epoch starts.
    pub end: u64,
    pub applied: usize,
    pub skipped: usize,
}

/// Replays the log onto the lower filesystem and makes the result durable.
/// Afterwards the lower filesystem is a plain, complete clone.
pub fn recover(lower: &Lower, log_path: &Path) -> io::Result<Report> {
    lower.ensure_meta()?;
    let r = log::recover(log_path)?;
    let uuid = hex(&r.sb.uuid);
    match read_bound_uuid(lower)? {
        Some(bound) if bound != uuid => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("lower filesystem belongs to log {bound}, not {uuid}"),
            ));
        }
        Some(_) => {}
        None => {
            if !r.records.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "log has records to replay but the lower filesystem was never bound to it",
                ));
            }
            write_bound_uuid(lower, &r.sb.uuid)?;
        }
    }
    let (mut applied, mut skipped) = (0, 0);
    let mut sb = r.sb;
    // Namespace records up to the marker are in the lower filesystem for sure
    // (apply.rs, rule 1).
    let marker = lower.applied()?;
    let mut dirty = Dirty::All;
    for (lsn, rec) in &r.records {
        if rec.is_namespace() && *lsn <= marker {
            skipped += 1;
            continue;
        }
        if rec.moves_dir() {
            // Rule 3: a later recovery must not replay anything before this.
            lower.syncfs()?;
            sb = log::write_checkpoint(log_path, &sb, *lsn)?;
        }
        match apply(lower, *lsn, rec, &mut dirty) {
            Ok(Outcome::Applied) => applied += 1,
            Ok(Outcome::Skipped(why)) => {
                ::log::debug!("recovery lsn {lsn}: skipped ({why})");
                skipped += 1;
            }
            Err(e) if crate::apply::is_permanent(rec, &e) => {
                crate::apply::report_divergence(lower, *lsn, rec, &e);
                skipped += 1;
            }
            Err(e) => {
                return Err(io::Error::new(e.kind(), format!("replaying lsn {lsn}: {e} ({rec:?})")));
            }
        }
    }
    clean_staging(lower)?;
    lower.syncfs()?;
    Ok(Report { sb, end: r.end, applied, skipped })
}

/// Removes anything left in `.pavo/staging` by an interrupted create.
fn clean_staging(lower: &Lower) -> io::Result<()> {
    let dir = lower.open_path(lower::STAGING, libc::O_RDONLY | libc::O_DIRECTORY)?;
    for e in sys::read_dir(dir.as_fd())? {
        remove_tree(dir.as_fd(), &e.name)?;
    }
    Ok(())
}

fn remove_tree(dir: std::os::fd::BorrowedFd, name: &[u8]) -> io::Result<()> {
    let c = sys::cstr(name)?;
    let raw = std::os::fd::AsRawFd::as_raw_fd(&dir);
    // SAFETY: valid C string.
    if unsafe { libc::unlinkat(raw, c.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::EISDIR) {
        return Err(e);
    }
    let sub = sys::openat_beneath(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    for e in sys::read_dir(sub.as_fd())? {
        remove_tree(sub.as_fd(), &e.name)?;
    }
    // SAFETY: valid C string.
    sys::cvt(unsafe { libc::unlinkat(raw, c.as_ptr(), libc::AT_REMOVEDIR) })?;
    Ok(())
}
