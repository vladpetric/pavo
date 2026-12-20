//! Limits of the lower filesystem, measured at mount. The overlay must never
//! accept a change the lower filesystem will refuse, or writeback could not
//! apply it (DESIGN.md §8).

use crate::lower::Lower;
use crate::sys::{self, cstr};
use std::io;
use std::os::fd::AsFd;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Largest file size the lower filesystem accepts (its s_maxbytes).
    pub max_file_size: u64,
    /// Largest single xattr value it accepts (user namespace, fresh file).
    pub max_xattr_value: usize,
    /// Most hard links to one file.
    pub max_links: u32,
}

const PROBE: &[u8] = b".pavo/probe";

impl Limits {
    pub fn probe(lower: &Lower) -> io::Result<Limits> {
        let fd = sys::openat_beneath(lower.root(), PROBE, libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC, 0o600)?;
        // Largest size ftruncate accepts: binary search on a sparse file.
        let (mut lo, mut hi) = (0u64, i64::MAX as u64);
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            match sys::ftruncate(fd.as_fd(), mid) {
                Ok(()) => lo = mid,
                Err(e) if matches!(e.raw_os_error(), Some(libc::EFBIG | libc::EINVAL)) => hi = mid - 1,
                Err(e) => return Err(e),
            }
        }
        sys::ftruncate(fd.as_fd(), 0)?;
        let max_file_size = lo;
        // Largest xattr value, up to the VFS limit of 64 KiB.
        let name = cstr(b"user.pavo-probe")?;
        let (mut lo, mut hi) = (0usize, 65536usize);
        let buf = vec![0x5au8; 65536];
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            match sys::setxattrat(fd.as_fd(), c"", &name, &buf[..mid], 0) {
                Ok(()) => lo = mid,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::E2BIG | libc::ERANGE)) => hi = mid - 1,
                Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP)) => {
                    lo = 0;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        drop(fd);
        let p = cstr(PROBE)?;
        // SAFETY: valid C string.
        let _ = unsafe { libc::unlinkat(std::os::fd::AsRawFd::as_raw_fd(&lower.root()), p.as_ptr(), 0) };
        Ok(Limits { max_file_size, max_xattr_value: lo, max_links: 65000 })
    }

    /// For tests without a lower filesystem to probe.
    pub fn unlimited() -> Limits {
        Limits { max_file_size: i64::MAX as u64, max_xattr_value: 65536, max_links: u32::MAX }
    }
}
