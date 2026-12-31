// SPDX-License-Identifier: GPL-2.0

//! Another filesystem, called from ours: what a stacking filesystem does to
//! the one below it. PAVO's; the rest of os/ is for a filesystem that has its
//! own storage.
//!
//! LowerMnt is a private mount of the directory below, and the credentials of
//! whoever mounted us. Through it:
//! - want_write(): write access to the mount, which everything that changes
//!   something below is under - so a frozen or read-only filesystem below is
//!   waited for, or EROFS.
//! - as_mounter(): a scope that runs with the mounter's credentials.
//!
//! Creating, and removing() and rename(), are the VFS's own lookups and locks
//! of a last component: the directory below locked, inside ours.
//!
//! A LowerRef is a reference on a dentry below.

use core::cell::UnsafeCell;
use core::ffi::CStr;
use core::marker::PhantomData;
use core::mem::{ManuallyDrop, MaybeUninit};
use core::ptr::{null_mut, NonNull};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

use kernel::str::CString;

use crate::c;
#[cfg(linux_ge = "7.0")]
use crate::c as vfs;
#[cfg(not(linux_ge = "7.0"))]
use crate::os::lower_old as vfs;
use crate::os::caller::RawIdmap;
use crate::os::posix_acl::PosixAcl;
use crate::posix::mode::umode_t;
use crate::util::errno::{Errno, errptr_to_result, ret_to_result_void};
use crate::util::os_str::{OsStr, OsStrExt};

/// The idmap everything below is reached with: none. LowerMnt::clone()
/// refuses an idmapped mount.
pub fn no_idmap() -> RawIdmap {
    // const from 7.4, as RawIdmap is
    (&raw const c::nop_mnt_idmap).cast_mut()
}

/// A pointer the VFS returned: it, or its ERR_PTR()'s error.
fn or_err<T>(p: *mut T) -> Result<NonNull<T>, Errno> {
    errptr_to_result(NonNull::new(p).expect("a pointer, or an error"))
}

// ── Dentries ─────────────────────────────────────────────────────────────

/// A reference on a dentry of the filesystem below.
pub struct LowerRef(NonNull<c::dentry>);

unsafe impl Send for LowerRef {}
unsafe impl Sync for LowerRef {}

impl LowerRef {
    /// # Safety
    /// @d is a dentry the caller holds.
    pub unsafe fn get(d: *mut c::dentry) -> Self {
        unsafe { c::rust_dget(d) };
        LowerRef(NonNull::new(d).expect("a dentry"))
    }

    /// # Safety
    /// @d is a dentry, a reference on which the caller gives up.
    pub unsafe fn adopt(d: NonNull<c::dentry>) -> Self {
        LowerRef(d)
    }

    pub fn as_ptr(&self) -> *mut c::dentry {
        self.0.as_ptr()
    }

    pub fn into_raw(self) -> *mut c::dentry {
        ManuallyDrop::new(self).0.as_ptr()
    }

    /// Its inode, NULL if it's negative. Read once: a negative one can turn
    /// positive while its directory isn't locked.
    pub fn inode(&self) -> *mut c::inode {
        unsafe { core::ptr::read_volatile(&raw const (*self.as_ptr()).d_inode) }
    }

    /// @name below @dir: negative if there's none. Neither locked.
    ///
    /// # Safety
    /// @dir is a directory's dentry, held.
    pub unsafe fn lookup(dir: *mut c::dentry, name: &c::qstr) -> Result<Self, Errno> {
        let mut name = own_qstr(name);
        or_err(unsafe { vfs::lookup_one_unlocked(no_idmap(), &mut name, dir) }).map(LowerRef)
    }
}

impl Drop for LowerRef {
    fn drop(&mut self) {
        unsafe { c::dput(self.as_ptr()) }
    }
}

impl LowerRef {
    /// @name in @dir, of a filesystem whose names are all in the dentry
    /// cache, as tmpfs's are: None if there's none. It neither blocks nor
    /// allocates.
    ///
    /// # Safety
    /// @dir is a directory's dentry, held, and nothing changes the names in it
    /// meanwhile.
    pub unsafe fn cached(dir: *mut c::dentry, name: &c::qstr) -> Result<Option<Self>, Errno> {
        let mut name = own_qstr(name);
        let d = unsafe { vfs::try_lookup_noperm(&mut name, dir) };
        let Some(d) = NonNull::new(d) else { return Ok(None) };
        let d = LowerRef(errptr_to_result(d)?);
        Ok((!d.inode().is_null()).then_some(d))
    }
}

/// @name, for a lookup that writes its hash there: in the directory below, not
/// ours.
fn own_qstr(name: &c::qstr) -> c::qstr {
    crate::os::dentry::qstr(unsafe { crate::os::dentry::qstr_name(name) })
}

// ── The mount ────────────────────────────────────────────────────────────

/// A path looked up: path_put() when it drops.
pub struct LowerPath(c::path);

impl LowerPath {
    /// The directory @name.
    pub fn directory(name: &CStr) -> Result<Self, Errno> {
        let mut p = MaybeUninit::uninit();
        let flags = c::LOOKUP_FOLLOW | c::LOOKUP_DIRECTORY;
        ret_to_result_void(unsafe { c::kern_path(name.as_ptr().cast(), flags, p.as_mut_ptr()) })?;
        // SAFETY: kern_path() filled it in
        Ok(LowerPath(unsafe { p.assume_init() }))
    }
}

impl Drop for LowerPath {
    fn drop(&mut self) {
        unsafe { c::path_put(&self.0) }
    }
}

/// See the file comment.
pub struct LowerMnt {
    mnt:  NonNull<c::vfsmount>,
    cred: NonNull<c::cred>,
    /// It's the store's, which others may use: unmounted by its last user
    shared: AtomicBool,
    /// What its files' last open said of O_DIRECT, once there was one: a
    /// filesystem says the same of all of them
    direct: AtomicU8,
}

/// LowerMnt's direct.
const DIRECT_UNKNOWN: u8 = 0;
const DIRECT_NO:      u8 = 1;
const DIRECT_YES:     u8 = 2;

/// The one tmpfs that every mount of ours keeps files in, so that one limit is
/// for all of them: there while somebody uses it.
struct Store {
    mnt:   Option<NonNull<c::vfsmount>>,
    users: usize,
    size:  Option<CString>,
}

struct StoreCell(UnsafeCell<Store>);

// SAFETY: only reached through with_store()
unsafe impl Sync for StoreCell {}

static STORE: StoreCell = StoreCell(UnsafeCell::new(Store { mnt: None, users: 0, size: None }));

/// @f with the store, locked.
fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    unsafe {
        c::rust_pavo_store_lock();
        let r = f(&mut *STORE.0.get());
        c::rust_pavo_store_unlock();
        r
    }
}

unsafe impl Send for LowerMnt {}
unsafe impl Sync for LowerMnt {}

impl LowerMnt {
    /// A private mount of @path, which nothing mounted or unmounted later
    /// changes, and the caller's credentials. EINVAL if @path's is idmapped.
    pub fn clone(path: &LowerPath) -> Result<Self, Errno> {
        if unsafe { c::rust_is_idmapped_mnt(path.0.mnt) } {
            return Err(Errno::EINVAL);
        }

        let mnt = or_err(unsafe { c::clone_private_mount(&path.0) })?;
        // Whether a read touches the atime is our mount's to say
        let atime = c::mount_flags_MNT_NOATIME | c::mount_flags_MNT_NODIRATIME | c::mount_flags_MNT_RELATIME;
        unsafe { (*mnt.as_ptr()).mnt_flags &= !(atime as i32) };

        Self::owning(mnt)
    }

    /// The store, mounted nowhere, and the caller's credentials. @size is its
    /// limit, as tmpfs's size= has it, if this makes it; EBUSY if it's there
    /// with another.
    pub fn store(size: Option<&CStr>) -> Result<Self, Errno> {
        let cred = NonNull::new(unsafe { c::prepare_creds() }).ok_or(Errno::ENOMEM)?;
        let mnt = with_store(|store| {
            if let Some(mnt) = store.mnt {
                if size.is_some_and(|size| store.size.as_deref() != Some(size)) {
                    return Err(Errno::EBUSY);
                }
                store.users += 1;
                return Ok(mnt);
            }
            let size = size.unwrap_or(c"50%");
            let kept = CString::try_from_fmt(format_args!("{}", size.to_str().map_err(|_| Errno::EINVAL)?))?;
            let mnt = Self::tmpfs(size)?;
            *store = Store { mnt: Some(mnt), users: 1, size: Some(kept) };
            Ok(mnt)
        });
        match mnt {
            Ok(mnt) => Ok(LowerMnt { mnt, cred, shared: AtomicBool::new(true), direct: AtomicU8::new(DIRECT_UNKNOWN) }),
            Err(e) => {
                unsafe { c::put_cred(cred.as_ptr()) };
                Err(e)
            }
        }
    }

    /// Whether the store is this one's alone from here on: nobody else uses
    /// it, and who comes gets a new one. So what's in it goes with it.
    pub fn take_store(&self) -> bool {
        with_store(|store| {
            if !self.shared.load(Relaxed) || store.users != 1 {
                return false;
            }
            *store = Store { mnt: None, users: 0, size: None };
            self.shared.store(false, Relaxed);
            true
        })
    }

    /// By with_store()'s caller, as the C has its options in a static.
    #[cfg(PAVO_NO_MOUNT_LONGTERM)]
    fn tmpfs(size: &CStr) -> Result<NonNull<c::vfsmount>, Errno> {
        or_err(unsafe { c::rust_pavo_tmpfs(size.as_ptr().cast()) })
    }

    #[cfg(not(PAVO_NO_MOUNT_LONGTERM))]
    fn tmpfs(size: &CStr) -> Result<NonNull<c::vfsmount>, Errno> {
        let ty = NonNull::new(unsafe { c::get_fs_type(c"tmpfs".as_ptr().cast()) }).ok_or(Errno::ENODEV)?;
        // which takes a reference of its own
        let fc = or_err(unsafe { c::fs_context_for_mount(ty.as_ptr(), 0) });
        unsafe { c::rust_put_fs_type(ty.as_ptr()) };
        let fc = fc?.as_ptr();

        let set = |key: &CStr, value: &CStr| {
            let value = crate::os::dentry::qstr(OsStr::from_bytes(value.to_bytes()));
            ret_to_result_void(unsafe { vfs::vfs_parse_fs_qstr(fc, key.as_ptr().cast(), &value) })
        };
        let mnt = set(c"source", c"pavofs")
            .and_then(|()| set(c"size", size))
            // names aren't limited: what doesn't fit is contents, which can go
            // elsewhere
            .and_then(|()| set(c"nr_inodes", c"0"))
            // in folios as large as a file has room for, as disk filesystems do: with
            // 4 KiB ones, tmpfs's default, reading, writing and faulting in take
            // two to seven times as long. A kernel without them has no option
            .map(|()| { let _ = set(c"huge", c"within_size"); })
            .and_then(|()| or_err(unsafe { vfs::fc_mount_longterm(fc) }));
        unsafe { c::put_fs_context(fc) };
        mnt
    }

    /// @mnt, which is given to it, and the caller's credentials.
    fn owning(mnt: NonNull<c::vfsmount>) -> Result<Self, Errno> {
        let Some(cred) = NonNull::new(unsafe { c::prepare_creds() }) else {
            unsafe { c::kern_unmount(mnt.as_ptr()) };
            return Err(Errno::ENOMEM);
        };
        Ok(LowerMnt { mnt, cred, shared: AtomicBool::new(false), direct: AtomicU8::new(DIRECT_UNKNOWN) })
    }

    /// Whether files here can have O_DIRECT, if one has been opened: its
    /// f_mode's bit for it, or 0.
    pub fn direct(&self) -> Option<c::fmode_t> {
        match self.direct.load(Relaxed) {
            DIRECT_UNKNOWN => None,
            DIRECT_NO      => Some(0),
            _              => Some(c::FMODE_CAN_ODIRECT),
        }
    }

    /// @mode is the f_mode of a regular file just opened here.
    pub fn opened(&self, mode: c::fmode_t) {
        let direct = if mode & c::FMODE_CAN_ODIRECT != 0 { DIRECT_YES } else { DIRECT_NO };
        if self.direct.load(Relaxed) != direct {
            self.direct.store(direct, Relaxed)
        }
    }

    /// Whether files here have a Handle.
    pub fn has_handles(&self) -> bool {
        unsafe { !(*self.sb()).s_export_op.is_null() }
    }

    /// Whether @dentry is on this one's filesystem.
    ///
    /// # Safety
    /// @dentry is held.
    pub unsafe fn has(&self, dentry: *mut c::dentry) -> bool {
        unsafe { (*dentry).d_sb.cast() == self.sb() }
    }

    pub fn sb(&self) -> *mut c::super_block {
        unsafe { (*self.mnt.as_ptr()).mnt_sb }
    }

    /// The directory it's a mount of: held while this is.
    pub fn root(&self) -> *mut c::dentry {
        unsafe { (*self.mnt.as_ptr()).mnt_root }
    }

    pub fn cred(&self) -> *const c::cred {
        self.cred.as_ptr()
    }

    pub fn rdonly(&self) -> bool {
        unsafe {
            (*self.mnt.as_ptr()).mnt_flags & c::mount_flags_MNT_READONLY as i32 != 0 ||
                (*self.sb()).s_flags & c::SB_RDONLY as crate::util::ffi::c_ulong != 0
        }
    }

    /// @dentry's path, borrowed: neither its mount nor its dentry is held by
    /// it.
    pub fn path(&self, dentry: *mut c::dentry) -> c::path {
        c::path { mnt: self.mnt.as_ptr(), dentry }
    }

    pub fn want_write(&self) -> Result<WantWrite<'_>, Errno> {
        ret_to_result_void(unsafe { c::mnt_want_write(self.mnt.as_ptr()) })?;
        Ok(WantWrite(self))
    }

    pub fn as_mounter(&self) -> AsMounter<'_> {
        AsMounter(unsafe { c::rust_override_creds(self.cred()) }, PhantomData)
    }

    /// sync_filesystem() of the whole filesystem it's on.
    pub fn sync(&self) -> Result<(), Errno> {
        let sb = self.sb();
        ret_to_result_void(unsafe {
            c::down_read(&raw mut (*sb).s_umount);
            let ret = c::sync_filesystem(sb);
            c::up_read(&raw mut (*sb).s_umount);
            ret
        })
    }
}

impl Drop for LowerMnt {
    fn drop(&mut self) {
        unsafe {
            let last = !self.shared.load(Relaxed) || with_store(|store| {
                store.users -= 1;
                if store.users == 0 {
                    *store = Store { mnt: None, users: 0, size: None };
                    return true;
                }
                false
            });
            if last {
                c::kern_unmount(self.mnt.as_ptr());
            }
            c::put_cred(self.cred());
        }
    }
}

/// A file opened below by the module, for itself.
pub struct LowerFile(NonNull<c::file>);

impl LowerFile {
    pub fn as_ptr(&self) -> *mut c::file {
        self.0.as_ptr()
    }
}

impl LowerFile {
    pub fn inode(&self) -> *mut c::inode {
        unsafe { (*self.as_ptr()).f_inode }
    }

    /// The reference on it, the caller's to give back.
    pub fn into_raw(self) -> *mut c::file {
        core::mem::ManuallyDrop::new(self).0.as_ptr()
    }
}

impl LowerFile {
    /// Closed now. Dropped, it's when the system call returns: one that's been
    /// deleted has its blocks till then.
    ///
    /// # Safety
    /// The caller has no lock that closing it takes.
    pub unsafe fn close(self) {
        unsafe { c::__fput_sync(self.into_raw()) }
    }
}

impl Drop for LowerFile {
    fn drop(&mut self) {
        unsafe { c::fput(self.as_ptr()) }
    }
}

/// A new file with no name on @mnt, in its root, open to be read and written:
/// it can be given a name.
pub fn tmpfile(mnt: &LowerMnt) -> Result<LowerFile, Errno> {
    // SAFETY: the mount's
    unsafe { tmpfile_in(mnt, mnt.root()) }
}

/// The same, in the directory @dir: which it's near to, and has from what a file
/// made there does.
///
/// # Safety
/// @dir is on @mnt, held.
pub unsafe fn tmpfile_in(mnt: &LowerMnt, dir: *mut c::dentry) -> Result<LowerFile, Errno> {
    let _write = mnt.want_write()?;
    let flags = c::O_RDWR | c::O_LARGEFILE | c::O_NOATIME;
    or_err(unsafe {
        c::kernel_tmpfile_open(no_idmap(), &mnt.path(dir), (c::S_IFREG | 0o600) as u16, flags as i32, mnt.cred())
    }).map(LowerFile)
}

/// The target of the symlink @dentry, given to @f.
///
/// # Safety
/// @dentry is a symlink's, held.
pub unsafe fn with_link<R>(dentry: *mut c::dentry, f: impl FnOnce(&CStr) -> Result<R, Errno>) -> Result<R, Errno> {
    unsafe {
        let mut done: c::delayed_call = core::mem::zeroed();
        let target = c::vfs_get_link(dentry, &mut done);
        let r = errptr_to_result(NonNull::new(target.cast_mut()).expect("a target, or an error"))
            .and_then(|t| f(CStr::from_ptr(t.as_ptr().cast())));
        c::rust_do_delayed_call(&mut done);
        r
    }
}

/// @dentry, on @mnt, opened with the mounter's credentials.
///
/// # Safety
/// @dentry is held.
pub unsafe fn open(mnt: &LowerMnt, dentry: *mut c::dentry, flags: u32) -> Result<LowerFile, Errno> {
    or_err(unsafe { c::dentry_open(&mnt.path(dentry), flags as i32, mnt.cred()) }).map(LowerFile)
}

/// open(), by @inode, which has a name.
///
/// # Safety
/// @inode is on @mnt, held.
pub unsafe fn open_inode(mnt: &LowerMnt, inode: *mut c::inode, flags: u32) -> Result<LowerFile, Errno> {
    unsafe {
        let d = LowerRef::adopt(NonNull::new(c::d_find_any_alias(inode)).ok_or(Errno::ESTALE)?);
        open(mnt, d.as_ptr(), flags)
    }
}

/// What finds a file again on its filesystem, whatever its name is then.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Handle {
    fid: [u32; 8],
    len: i32,
    ty:  i32,
}

impl Handle {
    /// # Safety
    /// @inode is held.
    pub unsafe fn of(inode: *mut c::inode) -> Result<Handle, Errno> {
        let mut h = Handle { fid: [0; 8], len: 8, ty: 0 };
        h.ty = unsafe { c::exportfs_encode_inode_fh(inode, h.fid.as_mut_ptr().cast(), &mut h.len, null_mut(), 0) };
        // FILEID_INVALID, for one: it's too long
        if h.ty <= 0 || h.ty == 0xff || h.len > 8 { Err(Errno::EOVERFLOW) } else { Ok(h) }
    }
}

/// The regular file on @mnt that @handle is of, opened: ESTALE if it's gone.
pub fn open_handle(mnt: &LowerMnt, handle: &Handle, flags: u32) -> Result<LowerFile, Errno> {
    unsafe extern "C" fn any(_: *mut core::ffi::c_void, _: *mut c::dentry) -> core::ffi::c_int {
        1
    }
    unsafe {
        let mut h = *handle;
        let d = or_err(c::exportfs_decode_fh(mnt.mnt.as_ptr(), h.fid.as_mut_ptr().cast(), h.len, h.ty, Some(any), null_mut()))?;
        let d = LowerRef::adopt(d);
        if (*d.inode()).i_mode as u32 & c::S_IFMT != c::S_IFREG {
            return Err(Errno::ESTALE);
        }
        open(mnt, d.as_ptr(), flags)
    }
}

/// Whether @file's filesystem has files that share blocks, in some way.
pub fn can_remap(file: &LowerFile) -> bool {
    unsafe { (*(*file.as_ptr()).f_op).remap_file_range.is_some() }
}

/// @file, on @mnt, made @size long.
///
/// # Safety
/// Nobody else uses it.
pub unsafe fn set_size(mnt: &LowerMnt, file: &LowerFile, size: i64) -> Result<(), Errno> {
    unsafe {
        let mut attr: c::iattr = core::mem::zeroed();
        attr.ia_valid = c::ATTR_FORCE | c::ATTR_SIZE;
        attr.ia_size = size;
        change(mnt, crate::os::file::File::from_raw(file.as_ptr()).dentry(), &mut attr)
    }
}

pub struct WantWrite<'a>(&'a LowerMnt);

impl Drop for WantWrite<'_> {
    fn drop(&mut self) {
        unsafe { c::mnt_drop_write(self.0.mnt.as_ptr()) }
    }
}

/// The current task, with the mounter's credentials till it's dropped. Not
/// Send: they're the task's.
pub struct AsMounter<'a>(*const c::cred, PhantomData<&'a LowerMnt>);

impl Drop for AsMounter<'_> {
    fn drop(&mut self) {
        unsafe { c::rust_revert_creds(self.0) }
    }
}

/// @f, run by a kernel thread, and waited for. A filesystem may be unmounted by
/// whatever used it last, and that may be a task that's exiting: which has no
/// umask any more, as making a name needs, and may have been killed, when what
/// can be interrupted is.
pub fn on_worker<F: Fn() + Sync>(f: F) {
    unsafe extern "C" fn call<F: Fn()>(f: *mut core::ffi::c_void) {
        unsafe { (*f.cast::<F>())() }
    }
    unsafe { c::rust_call_on_worker(Some(call::<F>), core::ptr::from_ref(&f).cast_mut().cast()) }
}

/// Has what's written on a filesystem given to its disk, by a thread of its own: it
/// waits for that when it's dropped, and not before.
pub struct Writer<'a>(*mut c::pavo_writer, PhantomData<&'a LowerMnt>);

impl<'a> Writer<'a> {
    pub fn new(mnt: &'a LowerMnt) -> Self {
        Writer(unsafe { c::rust_pavo_writer_new(mnt.sb()) }, PhantomData)
    }

    /// What there is now, unless it's at it.
    pub fn go(&self) {
        unsafe { c::rust_pavo_writer_go(self.0) }
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        unsafe { c::rust_pavo_writer_free(self.0) }
    }
}

/// @f, run by this thread and by up to @most others at once, till all of them
/// have returned. Each takes its share of what there is to do.
pub fn many_hands<F: Fn() + Sync>(most: usize, f: F) {
    unsafe extern "C" fn call<F: Fn()>(f: *mut core::ffi::c_void) {
        unsafe { (*f.cast::<F>())() }
    }
    unsafe { c::rust_pavo_hands(Some(call::<F>), core::ptr::from_ref(&f).cast_mut().cast(), most as u32) }
}

// ── Names ────────────────────────────────────────────────────────────────

/// A name about to be made in a directory below, which is locked: negative,
/// till one of the calls here makes it. EEXIST if it's there.
pub struct Creating<'a> {
    /// None once vfs_mkdir() failed, which unlocks and puts it
    dentry: Option<NonNull<c::dentry>>,
    _write: WantWrite<'a>,
}

impl<'a> Creating<'a> {
    /// # Safety
    /// @dir is a directory of @mnt's, held.
    pub unsafe fn start(mnt: &'a LowerMnt, dir: *mut c::dentry, name: &c::qstr) -> Result<Self, Errno> {
        let write = mnt.want_write()?;
        let mut name = own_qstr(name);
        let dentry = or_err(unsafe { vfs::start_creating(no_idmap(), dir, &mut name) })?;
        let new = Creating { dentry: Some(dentry), _write: write };
        // start_creating() finds what's there, too
        if !unsafe { (*dentry.as_ptr()).d_inode }.is_null() {
            return Err(Errno::EEXIST);
        }
        Ok(new)
    }

    fn dentry(&self) -> *mut c::dentry {
        self.dentry.expect("a name being created").as_ptr()
    }

    /// The directory's inode: its dentry stays the parent while it's locked.
    fn dir(&self) -> *mut c::inode {
        unsafe { (*(*self.dentry()).d_parent).d_inode }
    }

    /// The dentry made, if it now has an inode - ESTALE if not: a filesystem
    /// may drop what it was given for one to be looked up.
    fn made(&self) -> Result<LowerRef, Errno> {
        let d = unsafe { LowerRef::get(self.dentry()) };
        if d.inode().is_null() { Err(Errno::ESTALE) } else { Ok(d) }
    }

    pub fn create(&mut self, mode: umode_t) -> Result<LowerRef, Errno> {
        ret_to_result_void(unsafe { vfs::vfs_create(no_idmap(), self.dentry(), mode.0, null_mut()) })?;
        self.made()
    }

    pub fn mkdir(&mut self, mode: umode_t) -> Result<LowerRef, Errno> {
        let r = or_err(unsafe { vfs::vfs_mkdir(no_idmap(), self.dir(), self.dentry(), mode.0, null_mut()) });
        // another dentry, maybe; none, if it failed
        self.dentry = r.ok();
        r?;
        self.made()
    }

    pub fn mknod(&mut self, mode: umode_t, dev: c::dev_t) -> Result<LowerRef, Errno> {
        ret_to_result_void(unsafe {
            vfs::vfs_mknod(no_idmap(), self.dir(), self.dentry(), mode.0, dev, null_mut())
        })?;
        self.made()
    }

    pub fn symlink(&mut self, target: &CStr) -> Result<LowerRef, Errno> {
        ret_to_result_void(unsafe {
            vfs::vfs_symlink(no_idmap(), self.dir(), self.dentry(), target.as_ptr().cast(), null_mut())
        })?;
        self.made()
    }

    /// # Safety
    /// @old is a dentry of the same filesystem, held.
    pub unsafe fn link(&mut self, old: *mut c::dentry) -> Result<LowerRef, Errno> {
        ret_to_result_void(unsafe {
            vfs::vfs_link(old, no_idmap(), self.dir(), self.dentry(), null_mut())
        })?;
        self.made()
    }
}

impl Drop for Creating<'_> {
    fn drop(&mut self) {
        // before _write's: the lock nests in the write access
        if let Some(d) = self.dentry {
            unsafe { vfs::end_creating(d.as_ptr()) }
        }
    }
}

/// @victim removed from @dir: vfs_rmdir() if it's a directory, else
/// vfs_unlink(). EINVAL if it isn't there any more.
///
/// # Safety
/// Both are dentries of @mnt's, held.
pub unsafe fn remove(mnt: &LowerMnt, dir: *mut c::dentry, victim: *mut c::dentry, is_dir: bool)
    -> Result<(), Errno>
{
    let _write = mnt.want_write()?;
    unsafe {
        let d = or_err(vfs::start_removing_dentry(dir, victim))?.as_ptr();
        let inode = (*(*d).d_parent).d_inode;
        let ret = if is_dir {
            vfs::vfs_rmdir(no_idmap(), inode, d, null_mut())
        } else {
            vfs::vfs_unlink(no_idmap(), inode, d, null_mut())
        };
        // Its dentry would have stayed, as that of a name that isn't there,
        // but for ours holding it: so another does. A name is often made again
        // at once, and the directory needn't be searched for it then
        if ret == 0 && !mnt.shared.load(Relaxed) && !is_dir {
            c::rust_d_add_negative((*d).d_parent, crate::os::dentry::d_name(d));
        }
        vfs::end_removing(d);
        ret_to_result_void(ret)
    }
}

/// @old, in @old_dir, renamed to @name in @new_dir, as @flags - RENAME_* -
/// say.
///
/// # Safety
/// The dentries are @mnt's, held.
pub unsafe fn rename(mnt: &LowerMnt, old_dir: *mut c::dentry, old: *mut c::dentry,
                     new_dir: *mut c::dentry, name: &c::qstr, flags: u32) -> Result<(), Errno>
{
    let _write = mnt.want_write()?;
    let mut name = own_qstr(name);
    let mut rd: vfs::renamedata = unsafe { core::mem::zeroed() };
    rd.mnt_idmap  = no_idmap();
    rd.old_parent = old_dir;
    rd.new_parent = new_dir;
    rd.flags      = flags;
    unsafe {
        ret_to_result_void(vfs::start_renaming_dentry(&mut rd, 0, old, &mut name))?;
        let ret = vfs::vfs_rename(&mut rd);
        vfs::end_renaming(&mut rd);
        ret_to_result_void(ret)
    }
}

// ── Attributes ───────────────────────────────────────────────────────────

/// What of i_flags an inode of ours has from the one below it.
const FLAGS: u32 = c::S_SYNC | c::S_NOATIME | c::S_APPEND | c::S_IMMUTABLE | c::S_DIRSYNC;

/// @from's attributes, on @to: all that stat and the VFS's permission checks
/// read. Everything that changes the inode below goes through ours, which
/// calls this after: so ours is as good as the one below, but for what
/// changes by itself - blocks allocated late, a mapping's mtime - which
/// getattr asks for.
///
/// # Safety
/// Both are inodes, held; @from is the one below @to, and @named the one whose
/// links are its names, mostly the same. @with is NULL, or a directory's other
/// half, held: its subdirectories and its times count too.
pub unsafe fn copy_attrs(to: *mut c::inode, from: *mut c::inode, named: *mut c::inode, with: *mut c::inode) {
    unsafe {
        c::rust_spin_lock(&raw mut (*to).i_lock);
        (*to).i_mode = (*from).i_mode;
        (*to).i_uid  = (*from).i_uid;
        (*to).i_gid  = (*from).i_gid;
        c::inode_set_atime_to_ts(to, c::inode_get_atime(from));
        let (mut mtime, mut ctime) = (c::inode_get_mtime(from), c::inode_get_ctime(from));
        // NULL: it has no name any more, whatever is below
        let mut nlink = if named.is_null() { 0 } else { (*named).__bindgen_anon_1.i_nlink };
        if !with.is_null() {
            mtime = later(mtime, c::inode_get_mtime(with));
            ctime = later(ctime, c::inode_get_ctime(with));
            nlink = both_nlink(nlink, (*with).__bindgen_anon_1.i_nlink);
        }
        c::inode_set_mtime_to_ts(to, mtime);
        c::inode_set_ctime_to_ts(to, ctime);
        c::i_size_write(to, c::i_size_read(from));
        (*to).i_blocks = (*from).i_blocks;
        if (*to).__bindgen_anon_1.i_nlink != nlink {
            c::set_nlink(to, nlink);
        }
        if ((*to).i_flags ^ (*from).i_flags) & FLAGS != 0 {
            c::inode_set_flags(to, (*from).i_flags & FLAGS, FLAGS);
        }
        c::rust_spin_unlock(&raw mut (*to).i_lock);
    }
}

/// The later of two times.
pub fn later(a: c::timespec64, b: c::timespec64) -> c::timespec64 {
    if (b.tv_sec, b.tv_nsec) > (a.tv_sec, a.tv_nsec) { b } else { a }
}

/// The links of a directory with two halves, of @a and @b: each has two that
/// aren't its subdirectories'. One that doesn't count them (1) still doesn't,
/// nor does one that's gone (0) come back.
pub fn both_nlink(a: u32, b: u32) -> u32 {
    if a < 2 { a } else { a + b.saturating_sub(2) }
}

/// @attr's changes, made to @dentry, on @mnt, which isn't locked.
///
/// # Safety
/// @dentry is held.
pub unsafe fn change(mnt: &LowerMnt, dentry: *mut c::dentry, attr: &mut c::iattr) -> Result<(), Errno> {
    let _write = mnt.want_write()?;
    unsafe {
        let inode = (*dentry).d_inode;
        c::inode_lock(inode);
        let ret = c::notify_change(no_idmap(), dentry, core::ptr::from_mut(attr).cast(), null_mut());
        c::inode_unlock(inode);
        ret_to_result_void(ret)
    }
}

/// The default ACL of the directory @dentry, on @mnt, made @acl, or none.
///
/// # Safety
/// @dentry is held.
pub unsafe fn set_default_acl(mnt: &LowerMnt, dentry: *mut c::dentry, acl: Option<&PosixAcl>) -> Result<(), Errno> {
    let name = c"system.posix_acl_default".as_ptr().cast();
    let _write = mnt.want_write()?;
    ret_to_result_void(unsafe {
        match acl {
            Some(acl) => c::vfs_set_acl(no_idmap(), dentry, name, acl.as_raw().cast()),
            None      => c::vfs_remove_acl(no_idmap(), dentry, name),
        }
    })
}

/// @inode's atime updated: what touch_atime() does once it has decided to,
/// which it did for the inode above.
///
/// # Safety
/// @inode is held.
pub unsafe fn update_atime(inode: *mut c::inode) {
    unsafe {
        let sb = (*inode).i_sb;
        if (*sb).s_flags & c::SB_RDONLY as crate::util::ffi::c_ulong != 0 || !c::sb_start_write_trylock(sb) {
            return;
        }
        let atime = c::fs_update_time_FS_UPD_ATIME;
        // best effort, as the VFS's
        match (*(*inode).i_op).update_time {
            #[cfg(linux_ge = "7.0")]
            Some(f) => f(inode, atime, 0),
            #[cfg(not(linux_ge = "7.0"))]
            Some(f) => f(inode, atime as i32),
            None    => vfs::generic_update_time(inode, atime, 0),
        };
        c::sb_end_write(sb);
    }
}
