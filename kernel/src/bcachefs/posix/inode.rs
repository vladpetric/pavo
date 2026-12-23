// SPDX-License-Identifier: GPL-2.0

use crate::c;

/// A new inode's uid and gid as stored: already mapped through any idmap.
#[derive(Clone, Copy)]
pub struct Owner {
    uid: c::uid_t,
    gid: c::gid_t,
}

impl Owner {
    /// For what the filesystem makes itself: the root directory, lost+found.
    pub const ROOT: Owner = Owner { uid: 0, gid: 0 };

    /// Nothing checks these ids are mapped, so VFS code doesn't call this: a
    /// caller's owner comes from the op adapters or Caller::new_owner(). It's
    /// public for the tools. The fix is a constructor that takes a token only
    /// os/ can make.
    pub const fn stored(uid: c::uid_t, gid: c::gid_t) -> Self {
        Owner { uid, gid }
    }
}

