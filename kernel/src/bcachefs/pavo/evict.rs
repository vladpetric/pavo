// SPDX-License-Identifier: GPL-2.0

//! Room made in RAM: contents that nobody has used for longest moved below,
//! before there is none. It's done when the RAM layer is nearly full, for what's
//! being written to stay there rather than what was written long ago; and when
//! the machine is short of memory for others, as nothing else gets a tmpfs's
//! pages back where there's no swap. A process can take all there is before the
//! next look: then it waits for this, and nobody is killed for want of memory
//! while this gets on (pavo_shrink_scan(), pavo_oom() in shim.c).
//!
//! It's the worker's of share.rs. It walks the tmpfs, by our mounts' RamDirs: a
//! file there costs nothing for being a candidate till then.

use core::ptr::NonNull;

use crate::c;
use crate::os::lower::LowerRef;
use crate::os::super_block::SuperBlock;
use crate::util::alloc::Vec;
use crate::util::errno::Errno;

use super::content;
use super::inode::{content_slot, lower_inode, PavoInode};
use super::ram::{names, Ram};
use super::rules::heapsort;
use super::{share, PavoFs};

/// How much of all there is has to be left, one in: of the RAM layer, and of
/// memory; and how much there should be after.
const LAYER:  u64 = 16;
const MEMORY: u64 = 16;
/// The same of the memory that the kernel can have for itself.
const KERNEL: u64 = 64;

struct Cold {
    used: i64,
    size: u64,
    sb:   *mut c::super_block,
    file: LowerRef,
}

/// How many bytes have to go below, for want of room in the RAM layer or of
/// memory.
pub(super) fn wanted(ram: &Ram) -> u64 {
    let (left, all) = content::room_of(&ram.mnt);
    let layer = if left < all / LAYER { all / LAYER * 2 - left } else { 0 };
    let (mut free, mut usable, mut total) = (0, 0, 0);
    unsafe { c::rust_pavo_memory(&mut free, &mut usable, &mut total) };
    let memory = if free < total / MEMORY { total / MEMORY * 2 - free } else { 0 };
    let kernel = if usable < total / KERNEL { total / KERNEL * 2 - usable } else { 0 };
    // the kernel has none, whatever it counts
    let asked = if unsafe { c::rust_pavo_wanted() } { total / KERNEL } else { 0 };
    layer.max(memory).max(kernel).max(asked)
}

/// @bytes of the least recently used contents in RAM moved below, of any of
/// @mounts, if there are that many; and more, while memory is short.
///
/// # Safety
/// The worker's lock is held, so that none of @mounts is unmounted meanwhile.
pub(super) unsafe fn evict(mounts: &[*mut c::super_block], bytes: u64) -> Result<u64, Errno> {
    let mut cold: Vec<Cold> = Vec::new();
    for sb in mounts {
        let fs = unsafe { &*SuperBlock::<PavoFs>::from_raw(*sb).data() };
        let Some(ram) = &fs.ram else { continue };
        for (dir, _) in ram.dirs()?.iter() {
            let mut left: Vec<LowerRef> = Vec::new();
            left.push(unsafe { LowerRef::get(dir.as_ptr()) })?;
            while let Some(dir) = left.pop() {
                for e in unsafe { names(&ram.mnt, dir.as_ptr())? } {
                    // there may be very many, in one directory
                    unsafe { c::rust_pavo_still_looks() };
                    // gone meanwhile, or being made
                    let Ok(Some(d)) = (unsafe { LowerRef::cached(dir.as_ptr(), &super::spill::name(&e.name)) }) else { continue };
                    let Some(inode) = NonNull::new(d.inode()) else { continue };
                    if e.is_dir {
                        left.push(d)?;
                        continue;
                    }
                    let inode = unsafe { inode.as_ref() };
                    if inode.i_mode as u32 & c::S_IFMT == c::S_IFREG && inode.i_blocks != 0 {
                        let used = unsafe { c::inode_get_atime(inode).tv_sec.max(c::inode_get_mtime(inode).tv_sec) };
                        cold.push(Cold { used, size: inode.i_blocks as u64 * 512, sb: *sb, file: d })?;
                    }
                }
                unsafe { c::bch2_cond_resched() };
            }
        }
    }
    // larger ones first, of the same second: fewer to move
    heapsort(&mut cold, |a, b| {
        unsafe { c::rust_pavo_still_looks() };
        (a.used, u64::MAX - a.size) < (b.used, u64::MAX - b.size)
    });

    let mut moved = 0;
    for f in cold.iter() {
        // Others may have taken it all meanwhile: then on with these, as finding
        // them again takes long, and memory
        if moved >= bytes && !unsafe { c::rust_pavo_low() } {
            break;
        }
        // one that can't go stays
        if unsafe { one(f) }.unwrap_or(false) {
            moved += f.size;
            unsafe { c::rust_pavo_room(false) };
        }
        unsafe { c::bch2_cond_resched() };
    }
    Ok(moved)
}

/// @f moved below, if that gives back its room: not if other files share its
/// data, nor if it's in use in a way that keeps it. Whether it has: if somebody
/// reads it, it will once they're through.
unsafe fn one(f: &Cold) -> Result<bool, Errno> {
    unsafe {
        let sb = SuperBlock::<PavoFs>::from_raw(f.sb);
        let fs = sb.data();
        let ours = PavoInode::get(sb, f.file.inode())?;
        let inode: *mut c::inode = core::ptr::from_ref(&*ours).cast_mut().cast();
        // who has it may be waiting for memory
        if !c::rust_inode_trylock(inode) {
            return Ok(false);
        }
        let still = lower_inode(inode) == f.file.inode() && (*inode).__bindgen_anon_1.i_nlink != 0 &&
            content_slot(inode).load(core::sync::atomic::Ordering::Acquire).is_null() &&
            !c::rust_open_for_write(inode) && !content::mapped((*f.file.inode()).i_mapping) && !share::has_others(inode);
        let r = if still { content::overflow(fs, inode, f.file.as_ptr(), false) } else { Ok(false) };
        if r.is_ok() && still {
            // for its memory to be free soon, too
            c::filemap_flush((*super::content::content_inode(inode)).i_mapping);
        }
        c::inode_unlock(inode);
        r
    }
}
