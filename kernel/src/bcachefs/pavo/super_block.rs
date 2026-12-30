// SPDX-License-Identifier: GPL-2.0

//! The superblock's operations.

use cstruct_macros::vtable;

use crate::c;
use crate::os::dentry::Dentry;
use crate::os::seq_file::SeqFile;
use crate::os::super_block::{SuperBlock, SuperOps, SuperVTable};
use crate::types::CStatic;
use crate::util::errno::{Errno, ret_to_result_void};

use super::inode::PavoInode;
use super::{fs_type::MAGIC, lower_dentry, PavoFs};

#[vtable]
impl SuperOps for PavoFs {
    type Error = Errno;
    type Inode = PavoInode;

    /// Never kept without a user: it's cheap to make again, and would hold the
    /// one below, whose filesystem decides that better.
    fn drop_inode(&self, _inode: &PavoInode) -> i32 {
        1
    }

    fn evict_inode(&self, inode: &PavoInode) {
        inode.evict()
    }

    /// syncfs(2)'s; and sync(2)'s if there's a queue: else that goes to the filesystem
    /// below by itself.
    fn sync_fs(&self, _sb: &SuperBlock<Self>, wait: i32) -> Result<(), Errno> {
        if wait == 0 {
            return Ok(());
        }
        if let Some(q) = &self.queue {
            q.drain();
            q.failed()?;
        }
        self.lower.sync()
    }

    fn statfs(&self, dentry: Dentry<'_, PavoInode>, buf: &mut c::kstatfs) -> Result<(), Errno> {
        // what's gone takes no room
        if let Some(q) = &self.queue {
            q.drain();
        }
        let path = {
            let below = unsafe { lower_dentry(dentry.as_ptr()) };
            // one size for all of it, the disk's
            self.lower.path(if unsafe { self.in_ram(below) } { self.lower.root() } else { below })
        };
        ret_to_result_void(unsafe { c::vfs_statfs(&path, core::ptr::from_mut(buf).cast()) })?;
        buf.f_type = MAGIC as _;
        Ok(())
    }

    fn show_options(&self, m: &SeqFile, _root: Dentry<'_, PavoInode>) -> Result<(), Errno> {
        if let Some(dir) = &self.lowerdir {
            m.write(b",lowerdir=");
            m.write_escaped(dir.to_bytes(), b", \t\n\\");
        }
        if self.queue.is_some() {
            m.write(b",later");
        }
        // not "rules": mount(8) gives a remount what it reads here, and any
        // remount would then read the file again
        Ok(())
    }
}

pub(super) static SUPER_OPS: CStatic<c::super_operations, PavoFs> = SuperVTable::<PavoFs>::STATIC;
