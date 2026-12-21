//! pavod as git's fsmonitor daemon (DESIGN.md §11): git's simple-ipc
//! protocol on a Unix socket where git 2.55 and later look for it.
//!
//! git takes a FUSE work tree for a remote one, so it looks for the socket
//! at `<fsmonitor.socketDir or ~>/.git-fsmonitor-<SHA-1 of the work tree's
//! path>` instead of in `.git`, and asks only with
//! `fsmonitor.allowRemote=true` (compat/fsmonitor/fsm-ipc-unix.c,
//! fsmonitor-settings.c).
//!
//! Framing is pkt-line: a request is the client's token, ending at a flush
//! packet; the answer is the new token, NUL, then either "/" NUL (assume
//! everything changed) or each changed path followed by NUL, ending at a
//! flush packet.

use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::fs::Pavo;

/// Where the sockets go unless `-o fsmonitor_dir=` says otherwise.
pub const DEFAULT_DIR: &str = "/run/pavo";

/// The largest pkt-line payload (git's LARGE_PACKET_DATA_MAX).
const PKT_DATA_MAX: usize = 65516;

/// Requests are tokens: anything longer is not a client of ours.
const MAX_REQUEST: usize = 4096;

/// git's socket name for the work tree at `worktree` (its real path, as git
/// resolves it) under `dir`.
pub fn socket_path(dir: &Path, worktree: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let mut h = gix_hash::hasher(gix_hash::Kind::Sha1);
    h.update(worktree.as_os_str().as_bytes());
    let id = h.try_finalize().expect("SHA-1 of a path");
    dir.join(format!(".git-fsmonitor-{}", id.to_hex()))
}

/// The listening socket; removed when dropped.
pub struct Server {
    path: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Binds `path` for `fs`, owned by `owner` (uid, gid) with mode 0600 so
/// only the clone's owner (and root) can ask, and serves it from a thread.
pub fn serve(fs: Arc<Pavo>, path: PathBuf, owner: (u32, u32)) -> io::Result<Server> {
    if let Some(dir) = path.parent() {
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    match std::fs::remove_file(&path) {
        Ok(()) => log::warn!("fsmonitor: replaced a stale socket at {}", path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(&path)?;
    std::os::unix::fs::chown(&path, Some(owner.0), Some(owner.1))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    std::thread::Builder::new().name("fsmonitor".into()).spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(s) => {
                    let fs = fs.clone();
                    let _ = std::thread::Builder::new().name("fsmonitor-client".into()).spawn(move || {
                        if let Err(e) = client(&fs, s) {
                            log::debug!("fsmonitor client: {e}");
                        }
                    });
                }
                Err(e) => {
                    log::warn!("fsmonitor accept: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    })?;
    Ok(Server { path })
}

fn client(fs: &Pavo, mut s: UnixStream) -> io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    let req = read_request(&mut s)?;
    match req.as_slice() {
        // git's own daemon stops on "quit"; pavod's lifetime is the mount's.
        b"quit" => Ok(()),
        _ => {
            let answer = fs.fsmonitor_answer(&req);
            write_answer(&mut s, &answer)
        }
    }
}

fn read_request(s: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut req = Vec::new();
    loop {
        let mut len = [0u8; 4];
        s.read_exact(&mut len)?;
        let len = std::str::from_utf8(&len)
            .ok()
            .and_then(|l| usize::from_str_radix(l, 16).ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad pkt-line length"))?;
        match len {
            0 => return Ok(req),
            1..=4 => return Err(io::Error::new(io::ErrorKind::InvalidData, "bad pkt-line length")),
            _ => {}
        }
        if req.len() + len - 4 > MAX_REQUEST {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request too long"));
        }
        let at = req.len();
        req.resize(at + len - 4, 0);
        s.read_exact(&mut req[at..])?;
    }
}

fn write_answer(s: &mut impl Write, answer: &[u8]) -> io::Result<()> {
    let mut out = Vec::with_capacity(answer.len() + answer.len() / PKT_DATA_MAX * 4 + 8);
    for chunk in answer.chunks(PKT_DATA_MAX) {
        out.extend_from_slice(format!("{:04x}", chunk.len() + 4).as_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(b"0000");
    s.write_all(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_name_matches_git() {
        // printf %s /home/u/src/proj | sha1sum
        let p = socket_path(Path::new("/run/pavo"), Path::new("/home/u/src/proj"));
        assert_eq!(p, Path::new("/run/pavo/.git-fsmonitor-74fd5fc42032c27ea3a6ee7d8f4f9c962cdb38af"));
    }

    #[test]
    fn pkt_lines_round_trip() {
        let mut buf = Vec::new();
        write_answer(&mut buf, b"builtin:x:1\0/\0").unwrap();
        assert_eq!(&buf, b"0012builtin:x:1\0/\x000000");
        let big = vec![b'a'; PKT_DATA_MAX + 10];
        let mut buf = Vec::new();
        write_answer(&mut buf, &big).unwrap();
        assert_eq!(&buf[..4], b"fff0");
        assert_eq!(&buf[4 + PKT_DATA_MAX..8 + PKT_DATA_MAX], b"000e");
        assert!(buf.ends_with(b"0000"));
        let req = read_request(&mut &b"000ahello 0007you0000"[..]).unwrap();
        assert_eq!(req, b"hello you");
        assert_eq!(read_request(&mut &b"0000"[..]).unwrap(), b"");
        assert!(read_request(&mut &b"0003"[..]).is_err());
    }
}
