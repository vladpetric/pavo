use crate::Entry;
use crate::abi::{self, as_bytes};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

/// Builds a readdir or readdirplus reply no larger than the kernel asked for.
pub struct DirBuf {
    buf: Vec<u8>,
    limit: usize,
    plus: bool,
}

impl DirBuf {
    pub(crate) fn new(limit: u32, plus: bool) -> DirBuf {
        DirBuf { buf: Vec::with_capacity((limit as usize).min(1 << 20)), limit: limit as usize, plus }
    }

    pub fn is_plus(&self) -> bool {
        self.plus
    }

    /// Adds a readdir entry. `cookie` is the offset at which a later readdir
    /// resumes *after* this entry. Returns false, adding nothing, when the
    /// entry does not fit.
    pub fn add(&mut self, ino: u64, cookie: u64, dtype: u32, name: &OsStr) -> bool {
        debug_assert!(!self.plus);
        let name = name.as_bytes();
        let len = (size_of::<abi::Dirent>() + name.len()).next_multiple_of(8);
        if self.buf.len() + len > self.limit {
            return false;
        }
        self.push_dirent(ino, cookie, dtype, name);
        true
    }

    /// Adds a readdirplus entry. For "." and ".." pass `entry: None`; the
    /// kernel neither looks those up nor counts them. Returns false, adding
    /// nothing, when the entry does not fit.
    pub fn add_plus(&mut self, entry: Option<&Entry>, ino: u64, cookie: u64, dtype: u32, name: &OsStr) -> bool {
        debug_assert!(self.plus);
        let name = name.as_bytes();
        let len = (size_of::<abi::EntryOut>() + size_of::<abi::Dirent>() + name.len()).next_multiple_of(8);
        if self.buf.len() + len > self.limit {
            return false;
        }
        let out = entry.map(Entry::to_abi).unwrap_or_default();
        self.buf.extend_from_slice(as_bytes(&out));
        self.push_dirent(ino, cookie, dtype, name);
        true
    }

    fn push_dirent(&mut self, ino: u64, cookie: u64, dtype: u32, name: &[u8]) {
        let d = abi::Dirent { ino, off: cookie, namelen: name.len() as u32, typ: dtype };
        self.buf.extend_from_slice(as_bytes(&d));
        self.buf.extend_from_slice(name);
        self.buf.resize(self.buf.len().next_multiple_of(8), 0);
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_limit() {
        let mut d = DirBuf::new(64, false);
        assert!(d.add(1, 1, 4, OsStr::new(".")));
        assert!(d.add(1, 2, 4, OsStr::new("..")));
        // 24 + 32 bytes so far would exceed 64 with a third.
        assert!(!d.add(2, 3, 8, OsStr::new("a-long-name")));
        assert_eq!(d.bytes().len(), 64);
    }
}
