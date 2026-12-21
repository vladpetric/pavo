use crate::abi::{self, as_bytes, opcode};
use crate::request::{self, Op};
use crate::{Ctx, DirBuf, Errno, Filesystem, InitInfo, SetAttr, Xattr};
use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct MountOptions {
    /// Shown as the mount source.
    pub fsname: String,
    /// Mount type becomes `fuse.<subtype>`.
    pub subtype: String,
    pub allow_other: bool,
    /// Let the kernel check permissions from the mode bits.
    pub default_permissions: bool,
    /// Honour device nodes and setuid/setgid bits (off: nodev, nosuid).
    pub dev: bool,
    pub suid: bool,
}

impl Default for MountOptions {
    fn default() -> Self {
        MountOptions {
            fsname: "pavo".into(),
            subtype: "pavo".into(),
            allow_other: true,
            default_permissions: true,
            dev: false,
            suid: false,
        }
    }
}

/// The kernel connection, shareable with the filesystem for notifications
/// and passthrough backing files.
pub struct Channel {
    dev: File,
    dead: AtomicBool,
    /// Workers serving requests, and how many of them are invalidating the
    /// page cache before replying to a direct write (see `Op::Write`).
    workers: AtomicUsize,
    invalidating: AtomicUsize,
    /// FUSE_SETXATTR_EXT was granted: SETXATTR has the longer layout.
    setxattr_ext: AtomicBool,
    /// FUSE_OVER_IO_URING was granted, and the largest payload a ring
    /// entry must take.
    uring: AtomicBool,
    max_payload: AtomicUsize,
    /// `InitConfig::negative_ttl`, in nanoseconds.
    negative_ttl: AtomicU64,
    /// Requests served, per opcode (the last slot: any opcode above).
    ops: [AtomicU64; 64],
    /// Per io_uring queue (CPU): its slots invalidating before a reply.
    queue_inval: std::sync::OnceLock<Vec<AtomicUsize>>,
}

impl Channel {
    fn send(&self, parts: &[&[u8]]) -> io::Result<()> {
        let iov: Vec<libc::iovec> =
            parts.iter().map(|p| libc::iovec { iov_base: p.as_ptr() as *mut _, iov_len: p.len() }).collect();
        // SAFETY: iov points at live slices for the duration of the call.
        let n = unsafe { libc::writev(self.dev.as_raw_fd(), iov.as_ptr(), iov.len() as i32) };
        if n < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn notify(&self, code: i32, parts: &[&[u8]]) -> io::Result<()> {
        if self.dead.load(Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(libc::ENOTCONN));
        }
        let len = size_of::<abi::OutHeader>() + parts.iter().map(|p| p.len()).sum::<usize>();
        let hdr = abi::OutHeader { len: len as u32, error: code, unique: 0 };
        let mut all = vec![as_bytes(&hdr)];
        all.extend_from_slice(parts);
        self.send(&all)
    }

    /// Drops cached data for `ino` in [off, off+len) (len 0: to the end, off
    /// negative: attributes only).
    pub fn inval_inode(&self, ino: u64, off: i64, len: i64) -> io::Result<()> {
        let arg = abi::NotifyInvalInodeOut { ino, off, len };
        self.notify(abi::notify::INVAL_INODE, &[as_bytes(&arg)])
    }

    /// Drops the cached dentry `parent/name`.
    pub fn inval_entry(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        let arg = abi::NotifyInvalEntryOut { parent, namelen: name.len() as u32, flags: 0 };
        self.notify(abi::notify::INVAL_ENTRY, &[as_bytes(&arg), name.as_bytes(), b"\0"])
    }

    /// Registers `fd` as a passthrough backing file. Needs CAP_SYS_ADMIN.
    pub fn backing_open(&self, fd: &impl AsRawFd) -> io::Result<i32> {
        let map = abi::BackingMap { fd: fd.as_raw_fd(), ..Default::default() };
        // SAFETY: valid ioctl argument.
        let id = unsafe { libc::ioctl(self.dev.as_raw_fd(), abi::DEV_IOC_BACKING_OPEN, &map) };
        if id < 0 { Err(io::Error::last_os_error()) } else { Ok(id) }
    }

    pub fn backing_close(&self, id: i32) -> io::Result<()> {
        let id = id as u32;
        // SAFETY: valid ioctl argument.
        if unsafe { libc::ioctl(self.dev.as_raw_fd(), abi::DEV_IOC_BACKING_CLOSE, &id) } < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// A mounted, not yet served, FUSE filesystem.
pub struct Session {
    channel: Arc<Channel>,
    mountpoint: PathBuf,
}

impl Session {
    pub fn mount(mountpoint: &Path, opts: &MountOptions) -> io::Result<Session> {
        let dev = OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open("/dev/fuse")?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let target = CString::new(mountpoint.as_os_str().as_bytes())?;
        // SAFETY: valid path and out pointer.
        if unsafe { libc::stat(target.as_ptr(), &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut data = format!(
            "fd={},rootmode={:o},user_id=0,group_id=0",
            dev.as_raw_fd(),
            st.st_mode & libc::S_IFMT
        );
        if opts.allow_other {
            data.push_str(",allow_other");
        }
        if opts.default_permissions {
            data.push_str(",default_permissions");
        }
        let src = CString::new(opts.fsname.as_str())?;
        let fstype = CString::new(format!("fuse.{}", opts.subtype))?;
        let data = CString::new(data)?;
        // The server keeps no atime (FUSE leaves it to the server), so the
        // mount says noatime.
        let mut flags = libc::MS_NOATIME;
        if !opts.dev {
            flags |= libc::MS_NODEV;
        }
        if !opts.suid {
            flags |= libc::MS_NOSUID;
        }
        // SAFETY: valid C strings.
        let r = unsafe { libc::mount(src.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, data.as_ptr().cast()) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Session {
            channel: Arc::new(Channel {
                dev,
                dead: AtomicBool::new(false),
                workers: AtomicUsize::new(1),
                invalidating: AtomicUsize::new(0),
                setxattr_ext: AtomicBool::new(false),
                uring: AtomicBool::new(false),
                max_payload: AtomicUsize::new(0),
                negative_ttl: AtomicU64::new(0),
                ops: std::array::from_fn(|_| AtomicU64::new(0)),
                queue_inval: std::sync::OnceLock::new(),
            }),
            mountpoint: mountpoint.to_path_buf(),
        })
    }

    pub fn channel(&self) -> Arc<Channel> {
        self.channel.clone()
    }

    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Serves requests until the filesystem is unmounted. INIT is handled on
    /// the calling thread; then `threads` workers each read their own cloned
    /// /dev/fuse descriptor.
    pub fn run<F: Filesystem>(self, fs: Arc<F>, threads: usize) -> io::Result<()> {
        let max_write = fs.init_config().max_write as usize;
        let bufsize = (max_write + 64 * 1024).max(abi::MIN_READ_BUFFER);
        let main = Worker::new(fs.clone(), self.channel.clone(), None, bufsize);
        let mut main = main;
        // Serve until INIT is done.
        loop {
            match main.serve_one()? {
                Served::Init => break,
                Served::Other => {}
                Served::Unmounted => return Ok(()),
            }
        }
        let mut handles = Vec::new();
        self.channel.workers.store(threads.max(1) + 1, Ordering::Relaxed);
        for i in 0..threads.max(1) {
            let fd = clone_dev(&self.channel.dev)?;
            let mut w = Worker::new(fs.clone(), self.channel.clone(), Some(fd), bufsize);
            handles.push(
                std::thread::Builder::new().name(format!("fuse-{i}")).spawn(move || w.serve_loop())?,
            );
        }
        if self.channel.uring.load(Ordering::Relaxed) {
            // Every queue needs an entry before the kernel switches over;
            // until then (or if registering fails) /dev/fuse serves.
            let queues = crate::uring::queues();
            let slots = fs.init_config().uring_slots.max(1);
            let _ = self.channel.queue_inval.set((0..queues).map(|_| AtomicUsize::new(0)).collect());
            log::info!("FUSE over io_uring: {queues} queues, {slots} entries each");
            for qid in 0..queues {
                for slot in 0..slots {
                    let mut w = Worker::new(fs.clone(), self.channel.clone(), None, 0);
                    w.qid = Some(qid);
                    *w.capture.get_mut() = Some(Vec::new());
                    let max_payload = self.channel.max_payload.load(Ordering::Relaxed);
                    let dev = self.channel.dev.as_raw_fd();
                    handles.push(std::thread::Builder::new().name(format!("fuse-q{qid}.{slot}")).spawn(move || {
                        let r = w.serve_ring(dev, qid as u16, max_payload);
                        if let Err(e) = &r {
                            log::warn!("io_uring queue {qid}: {e}");
                        }
                        r
                    })?);
                }
            }
        }
        // The original descriptor keeps serving too.
        let r = main.serve_loop();
        for h in handles {
            if let Err(e) = h.join().expect("fuse worker panicked") {
                log::error!("fuse worker: {e}");
            }
        }
        self.channel.dead.store(true, Ordering::Relaxed);
        let mut ops: Vec<(u64, usize)> =
            self.channel.ops.iter().enumerate().map(|(i, n)| (n.load(Ordering::Relaxed), i)).filter(|o| o.0 > 0).collect();
        ops.sort_unstable_by(|a, b| b.cmp(a));
        let ops: Vec<String> = ops.iter().map(|(n, i)| format!("{} {n}", abi::opcode::name(*i as u32))).collect();
        log::info!("requests: {}", ops.join(", "));
        fs.destroy();
        r
    }
}

fn clone_dev(master: &File) -> io::Result<OwnedFd> {
    let f = OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open("/dev/fuse")?;
    let src = master.as_raw_fd() as u32;
    // SAFETY: valid ioctl argument.
    if unsafe { libc::ioctl(f.as_raw_fd(), abi::DEV_IOC_CLONE, &src) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: we own f's descriptor and give it up here.
    Ok(unsafe { OwnedFd::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(f)) })
}

enum Served {
    Init,
    Other,
    Unmounted,
}

struct Worker<F> {
    fs: Arc<F>,
    ch: Arc<Channel>,
    /// A cloned descriptor; None means the channel's own.
    fd: Option<OwnedFd>,
    buf: Vec<u8>,
    /// Serving an io_uring entry: replies are kept here for the commit, not
    /// written to /dev/fuse.
    capture: std::cell::RefCell<Option<Vec<u8>>>,
    /// The io_uring queue served, if any.
    qid: Option<usize>,
    /// An invalidation to run once the reply is out (`Op::Write`).
    after_reply: std::cell::Cell<Option<(u64, i64, i64)>>,
}

impl<F: Filesystem> Worker<F> {
    fn new(fs: Arc<F>, ch: Arc<Channel>, fd: Option<OwnedFd>, bufsize: usize) -> Self {
        Worker {
            fs,
            ch,
            fd,
            buf: vec![0u8; bufsize],
            capture: Default::default(),
            qid: None,
            after_reply: Default::default(),
        }
    }

    fn run_after_reply(&self) {
        if let Some((ino, off, len)) = self.after_reply.take() {
            let _ = self.ch.inval_inode(ino, off, len);
        }
    }

    /// Serves one io_uring entry of queue `qid` until the connection goes.
    fn serve_ring(&mut self, dev: i32, qid: u16, max_payload: usize) -> io::Result<()> {
        // On the queue's CPU: the kernel hands this queue the requests made
        // there, so the wakeup stays local and the request's data warm.
        // SAFETY: a zeroed cpu_set_t is valid; plain syscalls.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(qid as usize, &mut set);
            if libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set) != 0 {
                log::debug!("io_uring queue {qid}: no affinity: {}", io::Error::last_os_error());
            }
        }
        let mut entry = crate::uring::Entry::new(dev, qid, max_payload)?;
        let mut msg = Vec::new();
        loop {
            let unique = match entry.next(&mut msg)? {
                crate::uring::Next::Closed => return Ok(()),
                crate::uring::Next::Request(m) => {
                    let h: abi::InHeader = abi::read_pod(m);
                    self.dispatch(m);
                    h.unique
                }
            };
            let reply = self.capture.borrow_mut().as_mut().map(std::mem::take).unwrap_or_default();
            if reply.is_empty() {
                // Every request that comes this way wants a reply.
                let hdr = abi::OutHeader { len: size_of::<abi::OutHeader>() as u32, error: -libc::ENOSYS, unique };
                entry.commit(unique, as_bytes(&hdr))?;
            } else {
                entry.commit(unique, &reply)?;
            }
            self.run_after_reply();
        }
    }

    fn raw_fd(&self) -> i32 {
        self.fd.as_ref().map(|f| f.as_raw_fd()).unwrap_or(self.ch.dev.as_raw_fd())
    }

    fn serve_loop(&mut self) -> io::Result<()> {
        loop {
            if let Served::Unmounted = self.serve_one()? {
                return Ok(());
            }
        }
    }

    fn serve_one(&mut self) -> io::Result<Served> {
        // SAFETY: buf is a valid writable buffer.
        let n = unsafe { libc::read(self.raw_fd(), self.buf.as_mut_ptr().cast(), self.buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::EINTR | libc::EAGAIN | libc::ENOENT) => Ok(Served::Other),
                Some(libc::ENODEV) => Ok(Served::Unmounted),
                _ => Err(e),
            };
        }
        let msg = std::mem::take(&mut self.buf);
        let r = self.dispatch(&msg[..n as usize]);
        self.buf = msg;
        Ok(r)
    }

    fn reply(&self, unique: u64, result: Result<&[&[u8]], Errno>) {
        let (error, parts): (i32, &[&[u8]]) = match result {
            Ok(p) => (0, p),
            Err(e) => (-e.0, &[]),
        };
        let len = size_of::<abi::OutHeader>() + parts.iter().map(|p| p.len()).sum::<usize>();
        let hdr = abi::OutHeader { len: len as u32, error, unique };
        if let Some(buf) = self.capture.borrow_mut().as_mut() {
            buf.clear();
            buf.extend_from_slice(as_bytes(&hdr));
            for p in parts {
                buf.extend_from_slice(p);
            }
            return;
        }
        let mut iov = vec![libc::iovec { iov_base: as_bytes(&hdr).as_ptr() as *mut _, iov_len: size_of::<abi::OutHeader>() }];
        iov.extend(parts.iter().map(|p| libc::iovec { iov_base: p.as_ptr() as *mut _, iov_len: p.len() }));
        // SAFETY: iov points at live slices for the duration of the call.
        let n = unsafe { libc::writev(self.raw_fd(), iov.as_ptr(), iov.len() as i32) };
        if n < 0 {
            let e = io::Error::last_os_error();
            // ENOENT: the request was interrupted and dropped by the kernel.
            if e.raw_os_error() != Some(libc::ENOENT) {
                log::warn!("reply to request {unique}: {e}");
            }
        }
    }

    fn reply_err(&self, unique: u64, e: Errno) {
        self.reply(unique, Err(e));
    }

    fn reply_empty(&self, unique: u64, r: crate::Result<()>) {
        match r {
            Ok(()) => self.reply(unique, Ok(&[])),
            Err(e) => self.reply_err(unique, e),
        }
    }

    fn reply_pod<T: abi::Pod>(&self, unique: u64, r: crate::Result<T>) {
        match r {
            Ok(v) => self.reply(unique, Ok(&[as_bytes(&v)])),
            Err(e) => self.reply_err(unique, e),
        }
    }

    fn dispatch(&self, msg: &[u8]) -> Served {
        let req = match request::parse_with(msg, self.ch.setxattr_ext.load(Ordering::Relaxed)) {
            Ok(r) => r,
            Err(why) => {
                let h: abi::InHeader = abi::read_pod(msg);
                let e = match why {
                    request::Malformed::NameTooLong => Errno(libc::ENAMETOOLONG),
                    request::Malformed::Invalid => {
                        log::warn!("malformed request opcode {} len {}", h.opcode, msg.len());
                        Errno::EIO
                    }
                };
                if h.unique != 0 && h.opcode != opcode::FORGET && h.opcode != opcode::BATCH_FORGET {
                    self.reply_err(h.unique, e);
                }
                return Served::Other;
            }
        };
        let h = req.header;
        self.ch.ops[(h.opcode as usize).min(63)].fetch_add(1, Ordering::Relaxed);
        let u = h.unique;
        let ctx = Ctx { uid: h.uid, gid: h.gid, pid: h.pid };
        let fs = &*self.fs;
        let ino = h.nodeid;
        let attr_out = |r: crate::Result<(crate::FileAttr, std::time::Duration)>| {
            r.map(|(a, ttl)| abi::AttrOut {
                attr_valid: ttl.as_secs(),
                attr_valid_nsec: ttl.subsec_nanos(),
                dummy: 0,
                attr: a.to_abi(),
            })
        };
        match req.op {
            Op::Init(arg) => {
                self.init(u, &arg);
                return Served::Init;
            }
            Op::Destroy => {
                self.reply_empty(u, Ok(()));
                return Served::Unmounted;
            }
            Op::Lookup { name } => {
                let neg = self.ch.negative_ttl.load(Ordering::Relaxed);
                let r = match fs.lookup(&ctx, ino, name) {
                    Err(Errno::ENOENT) if neg > 0 => {
                        // Node id 0: a miss the kernel caches for entry_valid.
                        let ttl = Duration::from_nanos(neg);
                        Ok(abi::EntryOut {
                            entry_valid: ttl.as_secs(),
                            entry_valid_nsec: ttl.subsec_nanos(),
                            ..Default::default()
                        })
                    }
                    r => r.map(|e| e.to_abi()),
                };
                self.reply_pod(u, r)
            }
            Op::Forget { nlookup } => fs.forget(ino, nlookup),
            Op::BatchForget { items } => {
                for it in items {
                    fs.forget(it.nodeid, it.nlookup);
                }
            }
            Op::Getattr { fh } => self.reply_pod(u, attr_out(fs.getattr(&ctx, ino, fh))),
            Op::Setattr(arg) => self.reply_pod(u, attr_out(fs.setattr(&ctx, ino, &SetAttr::from_abi(&arg)))),
            Op::Readlink => match fs.readlink(&ctx, ino) {
                Ok(t) => self.reply(u, Ok(&[&t])),
                Err(e) => self.reply_err(u, e),
            },
            Op::Symlink { name, target } => {
                self.reply_pod(u, fs.symlink(&ctx, ino, name, target).map(|e| e.to_abi()))
            }
            Op::Mknod { name, mode, rdev, umask } => {
                self.reply_pod(u, fs.mknod(&ctx, ino, name, mode, rdev, umask).map(|e| e.to_abi()))
            }
            Op::Mkdir { name, mode, umask } => {
                self.reply_pod(u, fs.mkdir(&ctx, ino, name, mode | libc::S_IFDIR, umask).map(|e| e.to_abi()))
            }
            Op::Unlink { name } => self.reply_empty(u, fs.unlink(&ctx, ino, name)),
            Op::Rmdir { name } => self.reply_empty(u, fs.rmdir(&ctx, ino, name)),
            Op::Rename { name, newdir, newname, flags } => {
                self.reply_empty(u, fs.rename(&ctx, ino, name, newdir, newname, flags))
            }
            Op::Link { oldnodeid, newname } => {
                self.reply_pod(u, fs.link(&ctx, oldnodeid, ino, newname).map(|e| e.to_abi()))
            }
            Op::Open { flags, .. } => self.reply_pod(u, fs.open(&ctx, ino, flags).map(open_out)),
            Op::Read(arg) => {
                let mut out = Vec::with_capacity(arg.size as usize);
                match fs.read(&ctx, ino, arg.fh, arg.offset, arg.size, &mut out) {
                    Ok(()) => {
                        out.truncate(arg.size as usize);
                        self.reply(u, Ok(&[&out]));
                    }
                    Err(e) => self.reply_err(u, e),
                }
            }
            Op::Write { arg, data } => {
                let r = fs.write(&ctx, ino, arg.fh, arg.offset, data, arg.write_flags, arg.flags);
                // A direct write bypasses the page cache, and for AIO the
                // kernel does not invalidate it afterwards: a page a buffered
                // reader filled during the write would stay stale for as long
                // as the cache is kept (xfstests generic/451). So invalidate
                // the range before the reply, while at least one other worker
                // stays free to serve the reads that invalidation waits for;
                // past that, just after it.
                let direct = arg.flags as i32 & libc::O_DIRECT != 0 && arg.write_flags & abi::WRITE_CACHE == 0;
                match r {
                    Ok(n) if direct && n > 0 => {
                        let ch = &self.ch;
                        let inval = || {
                            let _ = ch.inval_inode(ino, arg.offset as i64, n as i64);
                        };
                        // On io_uring the reads may wait in this CPU's queue:
                        // one slot of it invalidates, another stays free.
                        let counter = match (self.qid, ch.queue_inval.get()) {
                            (Some(q), Some(v)) => &v[q],
                            _ => &ch.invalidating,
                        };
                        let busy = counter.fetch_add(1, Ordering::AcqRel);
                        let first = if self.qid.is_some() { busy == 0 } else { busy + 1 < ch.workers.load(Ordering::Relaxed) };
                        if first {
                            inval();
                        }
                        counter.fetch_sub(1, Ordering::AcqRel);
                        self.reply_pod(u, Ok(abi::WriteOut { size: n, padding: 0 }));
                        if !first {
                            if self.qid.is_some() {
                                self.after_reply.set(Some((ino, arg.offset as i64, n as i64)));
                            } else {
                                inval();
                            }
                        }
                    }
                    r => self.reply_pod(u, r.map(|n| abi::WriteOut { size: n, padding: 0 })),
                }
            }
            Op::Statfs => self.reply_pod(
                u,
                fs.statfs(&ctx, ino).map(|s| abi::Kstatfs {
                    blocks: s.blocks,
                    bfree: s.bfree,
                    bavail: s.bavail,
                    files: s.files,
                    ffree: s.ffree,
                    bsize: s.bsize,
                    namelen: s.namelen,
                    frsize: s.frsize,
                    ..Default::default()
                }),
            ),
            Op::Release(arg) => self.reply_empty(u, fs.release(&ctx, ino, arg.fh, arg.flags)),
            Op::Fsync(arg) => {
                self.reply_empty(u, fs.fsync(&ctx, ino, arg.fh, arg.fsync_flags & abi::FSYNC_FDATASYNC != 0))
            }
            Op::Setxattr { name, value, flags, setxattr_flags } => {
                self.reply_empty(u, fs.setxattr(&ctx, ino, name, value, flags, setxattr_flags))
            }
            Op::Getxattr { name, size } => self.reply_xattr(u, size, fs.getxattr(&ctx, ino, name, size)),
            Op::Listxattr { size } => self.reply_xattr(u, size, fs.listxattr(&ctx, ino, size)),
            Op::Removexattr { name } => self.reply_empty(u, fs.removexattr(&ctx, ino, name)),
            Op::Flush(arg) => self.reply_empty(u, fs.flush(&ctx, ino, arg.fh, arg.lock_owner)),
            Op::Opendir { flags } => self.reply_pod(u, fs.opendir(&ctx, ino, flags).map(open_out)),
            Op::Readdir(arg) | Op::Readdirplus(arg) => {
                let plus = h.opcode == opcode::READDIRPLUS;
                let mut buf = DirBuf::new(arg.size, plus);
                let r = if plus {
                    fs.readdirplus(&ctx, ino, arg.fh, arg.offset, &mut buf)
                } else {
                    fs.readdir(&ctx, ino, arg.fh, arg.offset, &mut buf)
                };
                match r {
                    Ok(()) => self.reply(u, Ok(&[buf.bytes()])),
                    Err(e) => self.reply_err(u, e),
                }
            }
            Op::Releasedir(arg) => self.reply_empty(u, fs.releasedir(&ctx, ino, arg.fh)),
            Op::Fsyncdir(arg) => {
                self.reply_empty(u, fs.fsyncdir(&ctx, ino, arg.fh, arg.fsync_flags & abi::FSYNC_FDATASYNC != 0))
            }
            Op::Access { mask } => self.reply_empty(u, fs.access(&ctx, ino, mask)),
            Op::Create { name, arg } => match fs.create(&ctx, ino, name, arg.mode, arg.umask, arg.flags) {
                Ok((entry, opened)) => {
                    let e = entry.to_abi();
                    let o = open_out(opened);
                    self.reply(u, Ok(&[as_bytes(&e), as_bytes(&o)]));
                }
                Err(e) => self.reply_err(u, e),
            },
            Op::Interrupt { .. } => {}
            Op::Fallocate(arg) => {
                self.reply_empty(u, fs.fallocate(&ctx, ino, arg.fh, arg.offset, arg.length, arg.mode))
            }
            Op::Lseek(arg) => self.reply_pod(
                u,
                fs.lseek(&ctx, ino, arg.fh, arg.offset, arg.whence).map(|offset| abi::LseekOut { offset }),
            ),
            Op::CopyFileRange(_) => self.reply_err(u, Errno::ENOSYS),
            Op::Syncfs => self.reply_empty(u, fs.syncfs(&ctx, ino)),
            Op::Unsupported(_) => self.reply_err(u, Errno::ENOSYS),
        }
        Served::Other
    }

    fn reply_xattr(&self, u: u64, size: u32, r: crate::Result<Xattr>) {
        match r {
            Ok(Xattr::Size(n)) => {
                let out = abi::GetxattrOut { size: n, padding: 0 };
                self.reply(u, Ok(&[as_bytes(&out)]));
            }
            Ok(Xattr::Data(d)) => {
                if d.len() > size as usize {
                    self.reply_err(u, Errno(libc::ERANGE));
                } else {
                    self.reply(u, Ok(&[&d]));
                }
            }
            Err(e) => self.reply_err(u, e),
        }
    }

    fn init(&self, u: u64, arg: &abi::InitIn) {
        if arg.major != abi::KERNEL_VERSION || arg.minor < abi::MIN_KERNEL_MINOR_VERSION {
            log::error!("unsupported FUSE protocol {}.{}", arg.major, arg.minor);
            self.reply_err(u, Errno(libc::EPROTO));
            return;
        }
        let cfg = self.fs.init_config();
        let mut offered = arg.flags as u64;
        if offered & abi::init_flags::INIT_EXT != 0 {
            offered |= (arg.flags2 as u64) << 32;
        }
        let granted = cfg.want & offered;
        self.ch.setxattr_ext.store(granted & abi::init_flags::SETXATTR_EXT != 0, Ordering::Relaxed);
        self.ch.uring.store(granted & abi::init_flags::OVER_IO_URING != 0, Ordering::Relaxed);
        if cfg.want & !offered & abi::init_flags::OVER_IO_URING != 0 {
            log::info!("FUSE over io_uring not offered (fuse.enable_uring off?): serving /dev/fuse");
        }
        self.ch.negative_ttl.store(cfg.negative_ttl.as_nanos().min(u64::MAX as u128) as u64, Ordering::Relaxed);
        // As the kernel sizes a ring entry's payload (fuse_uring_create).
        let max_pages = (cfg.max_write / 4096) as usize;
        self.ch.max_payload.store((cfg.max_write as usize).max(max_pages * 4096).max(abi::MIN_READ_BUFFER), Ordering::Relaxed);
        let out = abi::InitOut {
            major: abi::KERNEL_VERSION,
            minor: arg.minor.min(abi::KERNEL_MINOR_VERSION),
            max_readahead: arg.max_readahead,
            flags: granted as u32,
            flags2: (granted >> 32) as u32,
            max_background: cfg.max_background,
            congestion_threshold: cfg.congestion_threshold,
            max_write: cfg.max_write,
            time_gran: cfg.time_gran,
            max_pages: (cfg.max_write / 4096) as u16,
            max_stack_depth: if granted & abi::init_flags::PASSTHROUGH != 0 { cfg.max_stack_depth } else { 0 },
            ..Default::default()
        };
        self.fs.init(&InitInfo { kernel_minor: arg.minor, offered, granted });
        self.reply(u, Ok(&[as_bytes(&out)]));
    }
}

fn open_out(o: crate::Opened) -> abi::OpenOut {
    abi::OpenOut { fh: o.fh, open_flags: o.flags, backing_id: o.backing_id }
}

/// Unmounts lazily, as `umount -l` does.
pub fn unmount(mountpoint: &Path) -> io::Result<()> {
    let target = CString::new(mountpoint.as_os_str().as_bytes())?;
    // SAFETY: valid C string.
    if unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
