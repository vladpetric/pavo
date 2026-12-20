//! pavo-probe: mounts a one-file FUSE filesystem straight on /dev/fuse (no
//! libfuse), and checks the kernel features PAVO's design depends on:
//!
//! * FUSE_PASSTHROUGH negotiation and FUSE_DEV_IOC_BACKING_OPEN (needs
//!   CAP_SYS_ADMIN), proven by reads and writes that never reach the daemon;
//! * whether passthrough survives FUSE_WRITEBACK_CACHE being negotiated too;
//! * which INIT flags the kernel offers (FUSE_OVER_IO_URING in particular).
//!
//! It also times warm sequential reads through the mount against the same
//! reads straight from the backing file, which is the FUSE tax PAVO's P0
//! phase has to measure.
//!
//! Usage: pavo-probe MOUNTPOINT BACKING_FILE MODE
//! MODE is `passthrough`, `passthrough+wbc` or `daemon`. Must run as root.

mod proto;

use proto::*;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const FILE_ID: u64 = 2;
const FILE_NAME: &str = "f";
const MAX_WRITE: u32 = 1 << 20;
const CHUNK: usize = 1 << 20;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Passthrough,
    PassthroughWbc,
    Daemon,
}

impl Mode {
    fn wants_passthrough(self) -> bool {
        self != Mode::Daemon
    }
}

#[derive(Default)]
struct Report {
    kernel_minor: u32,
    offered: u64,
    granted: u64,
    backing_opens: u64,
    backing_open_errno: Option<i32>,
}

struct Server {
    dev: File,
    backing: File,
    mode: Mode,
    reads: AtomicU64,
    writes: AtomicU64,
    report: Mutex<Report>,
    // fh -> backing_id for passthrough opens.
    open_backing: Mutex<HashMap<u64, i32>>,
    next_fh: AtomicU64,
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

impl Server {
    fn reply(&self, unique: u64, error: i32, payload: &[u8]) {
        let hdr = OutHeader {
            len: (size_of::<OutHeader>() + payload.len()) as u32,
            error: -error,
            unique,
        };
        let iov = [
            libc::iovec {
                iov_base: as_bytes(&hdr).as_ptr() as *mut _,
                iov_len: size_of::<OutHeader>(),
            },
            libc::iovec {
                iov_base: payload.as_ptr() as *mut _,
                iov_len: payload.len(),
            },
        ];
        let n = unsafe { libc::writev(self.dev.as_raw_fd(), iov.as_ptr(), 2) };
        // ENOENT: the request was interrupted and the kernel dropped it.
        if n < 0 && errno() != libc::ENOENT {
            eprintln!("reply to {unique} failed: {}", io::Error::last_os_error());
        }
    }

    fn reply_ok<T: Pod>(&self, unique: u64, v: &T) {
        self.reply(unique, 0, as_bytes(v));
    }

    fn file_attr(&self) -> Attr {
        let m = self.backing.metadata().expect("fstat backing");
        Attr {
            ino: FILE_ID,
            size: m.size(),
            blocks: m.blocks(),
            atime: m.atime() as u64,
            mtime: m.mtime() as u64,
            ctime: m.ctime() as u64,
            atimensec: m.atime_nsec() as u32,
            mtimensec: m.mtime_nsec() as u32,
            ctimensec: m.ctime_nsec() as u32,
            mode: libc::S_IFREG | 0o644,
            nlink: 1,
            blksize: 4096,
            ..Default::default()
        }
    }

    fn root_attr() -> Attr {
        Attr {
            ino: ROOT_ID,
            mode: libc::S_IFDIR | 0o755,
            nlink: 2,
            blksize: 4096,
            ..Default::default()
        }
    }

    fn attr_of(&self, nodeid: u64) -> Option<Attr> {
        match nodeid {
            ROOT_ID => Some(Self::root_attr()),
            FILE_ID => Some(self.file_attr()),
            _ => None,
        }
    }

    fn init(&self, unique: u64, arg: &[u8]) {
        let init: InitIn = read_pod(arg);
        let offered = init.flags as u64 | ((init.flags2 as u64) << 32);
        let mut want = ASYNC_READ | BIG_WRITES | MAX_PAGES | INIT_EXT;
        if self.mode.wants_passthrough() {
            want |= PASSTHROUGH;
        }
        if self.mode == Mode::PassthroughWbc {
            want |= WRITEBACK_CACHE;
        }
        let granted = want & offered;
        {
            let mut r = self.report.lock().unwrap();
            r.kernel_minor = init.minor;
            r.offered = offered;
            r.granted = granted;
        }
        let out = InitOut {
            major: KERNEL_VERSION,
            minor: init.minor.min(KERNEL_MINOR_VERSION),
            max_readahead: init.max_readahead,
            flags: granted as u32,
            flags2: (granted >> 32) as u32,
            max_background: 64,
            congestion_threshold: 48,
            max_write: MAX_WRITE,
            time_gran: 1,
            max_pages: (MAX_WRITE / 4096) as u16,
            max_stack_depth: if granted & PASSTHROUGH != 0 { 1 } else { 0 },
            ..Default::default()
        };
        self.reply_ok(unique, &out);
    }

    fn open(&self, unique: u64, nodeid: u64) {
        if nodeid != FILE_ID {
            return self.reply(unique, libc::EISDIR, &[]);
        }
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        let mut out = OpenOut { fh, ..Default::default() };
        if self.mode.wants_passthrough() {
            let map = BackingMap { fd: self.backing.as_raw_fd(), ..Default::default() };
            let id = unsafe { libc::ioctl(self.dev.as_raw_fd(), DEV_IOC_BACKING_OPEN, &map) };
            let mut r = self.report.lock().unwrap();
            if id >= 0 {
                r.backing_opens += 1;
                out.open_flags = FOPEN_PASSTHROUGH;
                out.backing_id = id;
                self.open_backing.lock().unwrap().insert(fh, id);
            } else {
                // Fall back to serving I/O from the daemon; the report says why.
                r.backing_open_errno = Some(errno());
            }
        }
        self.reply_ok(unique, &out);
    }

    fn release(&self, unique: u64, arg: &[u8]) {
        let rel: ReleaseIn = read_pod(arg);
        if let Some(id) = self.open_backing.lock().unwrap().remove(&rel.fh) {
            let id = id as u32;
            unsafe { libc::ioctl(self.dev.as_raw_fd(), DEV_IOC_BACKING_CLOSE, &id) };
        }
        self.reply(unique, 0, &[]);
    }

    fn read(&self, unique: u64, arg: &[u8], buf: &mut Vec<u8>) {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let rd: ReadIn = read_pod(arg);
        buf.resize(rd.size as usize, 0);
        match self.backing.read_at(buf, rd.offset) {
            Ok(n) => self.reply(unique, 0, &buf[..n]),
            Err(e) => self.reply(unique, e.raw_os_error().unwrap_or(libc::EIO), &[]),
        }
    }

    fn write(&self, unique: u64, arg: &[u8]) {
        self.writes.fetch_add(1, Ordering::Relaxed);
        let wr: WriteIn = read_pod(arg);
        let data = &arg[size_of::<WriteIn>()..][..wr.size as usize];
        match self.backing.write_all_at(data, wr.offset) {
            Ok(()) => self.reply_ok(unique, &WriteOut { size: wr.size, padding: 0 }),
            Err(e) => self.reply(unique, e.raw_os_error().unwrap_or(libc::EIO), &[]),
        }
    }

    fn readdir(&self, unique: u64, arg: &[u8]) {
        let rd: ReadIn = read_pod(arg);
        let entries: [(&str, u64, u32); 3] = [
            (".", ROOT_ID, libc::DT_DIR as u32),
            ("..", ROOT_ID, libc::DT_DIR as u32),
            (FILE_NAME, FILE_ID, libc::DT_REG as u32),
        ];
        let mut out = Vec::new();
        for (i, (name, ino, typ)) in entries.iter().enumerate().skip(rd.offset as usize) {
            let ent = Dirent { ino: *ino, off: i as u64 + 1, namelen: name.len() as u32, typ: *typ };
            let len = (size_of::<Dirent>() + name.len() + 7) & !7;
            if out.len() + len > rd.size as usize {
                break;
            }
            out.extend_from_slice(as_bytes(&ent));
            out.extend_from_slice(name.as_bytes());
            out.resize(out.len().next_multiple_of(8), 0);
        }
        self.reply(unique, 0, &out);
    }

    fn lookup(&self, unique: u64, nodeid: u64, arg: &[u8]) {
        let name = arg.split(|&b| b == 0).next().unwrap_or(&[]);
        if nodeid != ROOT_ID || name != FILE_NAME.as_bytes() {
            return self.reply(unique, libc::ENOENT, &[]);
        }
        let out = EntryOut {
            nodeid: FILE_ID,
            generation: 1,
            entry_valid: 3600,
            attr_valid: 1,
            attr: self.file_attr(),
            ..Default::default()
        };
        self.reply_ok(unique, &out);
    }

    fn serve(&self) {
        let mut req = vec![0u8; MAX_WRITE as usize + 64 * 1024];
        let mut data = Vec::with_capacity(MAX_WRITE as usize);
        loop {
            let n = unsafe { libc::read(self.dev.as_raw_fd(), req.as_mut_ptr().cast(), req.len()) };
            if n < 0 {
                match errno() {
                    libc::EINTR | libc::EAGAIN | libc::ENOENT => continue,
                    libc::ENODEV => return, // unmounted
                    e => panic!("read /dev/fuse: {}", io::Error::from_raw_os_error(e)),
                }
            }
            let msg = &req[..n as usize];
            let hdr: InHeader = read_pod(msg);
            let arg = &msg[size_of::<InHeader>()..];
            let u = hdr.unique;
            match hdr.opcode {
                INIT => self.init(u, arg),
                LOOKUP => self.lookup(u, hdr.nodeid, arg),
                GETATTR | SETATTR => match self.attr_of(hdr.nodeid) {
                    Some(attr) => self.reply_ok(u, &AttrOut { attr_valid: 1, attr, ..Default::default() }),
                    None => self.reply(u, libc::ENOENT, &[]),
                },
                OPEN => self.open(u, hdr.nodeid),
                READ => self.read(u, arg, &mut data),
                WRITE => self.write(u, arg),
                RELEASE => self.release(u, arg),
                FSYNC => {
                    let r = unsafe { libc::fdatasync(self.backing.as_raw_fd()) };
                    self.reply(u, if r < 0 { errno() } else { 0 }, &[]);
                }
                FLUSH | RELEASEDIR => self.reply(u, 0, &[]),
                OPENDIR => self.reply_ok(u, &OpenOut::default()),
                READDIR => self.readdir(u, arg),
                DESTROY => {
                    self.reply(u, 0, &[]);
                    return;
                }
                FORGET | BATCH_FORGET | INTERRUPT => {}
                _ => self.reply(u, libc::ENOSYS, &[]),
            }
        }
    }
}

fn mount(dev: &File, mountpoint: &Path) -> io::Result<()> {
    let src = CString::new("pavo-probe").unwrap();
    let target = CString::new(mountpoint.as_os_str().as_encoded_bytes()).unwrap();
    let fstype = CString::new("fuse.pavo").unwrap();
    let data = CString::new(format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,allow_other,default_permissions",
        dev.as_raw_fd()
    ))
    .unwrap();
    let r = unsafe {
        libc::mount(
            src.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            data.as_ptr().cast(),
        )
    };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn umount(mountpoint: &Path) {
    let target = CString::new(mountpoint.as_os_str().as_encoded_bytes()).unwrap();
    if unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) } < 0 {
        eprintln!("umount {}: {}", mountpoint.display(), io::Error::last_os_error());
    }
}

/// Sequential read of the whole file in CHUNK-sized reads; returns GiB/s.
fn time_read(path: &Path) -> io::Result<f64> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    let t = Instant::now();
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
    }
    Ok(total as f64 / (1u64 << 30) as f64 / t.elapsed().as_secs_f64())
}

fn verify_content(via_mount: &Path, backing: &Path) -> io::Result<bool> {
    let (a, b) = (File::open(via_mount)?, File::open(backing)?);
    let len = b.metadata()?.len();
    if a.metadata()?.len() != len {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
    let mut off = 0;
    while off < len {
        let n = CHUNK.min((len - off) as usize);
        a.read_exact_at(&mut x[..n], off)?;
        b.read_exact_at(&mut y[..n], off)?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        off += n as u64;
    }
    Ok(true)
}

/// Writes a pattern through the mount, fsyncs, checks it landed in the backing
/// file, then restores the original bytes the same way.
fn verify_write(via_mount: &Path, backing: &Path) -> io::Result<bool> {
    const OFF: u64 = 7 * 4096;
    let f = OpenOptions::new().read(true).write(true).open(via_mount)?;
    let b = File::open(backing)?;
    let mut orig = vec![0u8; 4096];
    f.read_exact_at(&mut orig, OFF)?;
    let pattern: Vec<u8> = (0..4096u32).map(|i| (i as u8) ^ 0xa5).collect();
    f.write_all_at(&pattern, OFF)?;
    f.sync_data()?;
    let mut seen = vec![0u8; 4096];
    b.read_exact_at(&mut seen, OFF)?;
    f.write_all_at(&orig, OFF)?;
    f.sync_data()?;
    Ok(seen == pattern)
}

fn flag_names(bits: u64) -> String {
    let names = [
        (PASSTHROUGH, "PASSTHROUGH"),
        (WRITEBACK_CACHE, "WRITEBACK_CACHE"),
        (OVER_IO_URING, "OVER_IO_URING"),
        (MAX_PAGES, "MAX_PAGES"),
        (INIT_EXT, "INIT_EXT"),
    ];
    let v: Vec<_> = names.iter().filter(|(b, _)| bits & b != 0).map(|(_, n)| *n).collect();
    v.join(",")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: {} MOUNTPOINT BACKING_FILE passthrough|passthrough+wbc|daemon", args[0]);
        std::process::exit(2);
    }
    let mountpoint = PathBuf::from(&args[1]);
    let backing_path = PathBuf::from(&args[2]);
    let mode = match args[3].as_str() {
        "passthrough" => Mode::Passthrough,
        "passthrough+wbc" => Mode::PassthroughWbc,
        "daemon" => Mode::Daemon,
        m => {
            eprintln!("unknown mode {m}");
            std::process::exit(2);
        }
    };

    let dev = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open("/dev/fuse")
        .expect("open /dev/fuse");
    let backing = OpenOptions::new().read(true).write(true).open(&backing_path).expect("open backing file");
    if let Err(e) = mount(&dev, &mountpoint) {
        eprintln!("mount {}: {e} (pavo-probe must run as root)", mountpoint.display());
        std::process::exit(1);
    }
    let server = Arc::new(Server {
        dev: unsafe { File::from_raw_fd(libc::dup(dev.as_raw_fd())) },
        backing,
        mode,
        reads: AtomicU64::new(0),
        writes: AtomicU64::new(0),
        report: Mutex::new(Report::default()),
        open_backing: Mutex::new(HashMap::new()),
        next_fh: AtomicU64::new(1),
    });
    let worker = {
        let s = server.clone();
        std::thread::spawn(move || s.serve())
    };

    let file = mountpoint.join(FILE_NAME);
    let content_ok = verify_content(&file, &backing_path);
    // Warm passes only: the content check above pulled the backing file into
    // the page cache. The direct read is the control arm.
    let direct = time_read(&backing_path);
    let reads_before = server.reads.load(Ordering::Relaxed);
    let via_fuse: Vec<_> = (0..3).map(|_| time_read(&file)).collect();
    let timed_reads = server.reads.load(Ordering::Relaxed) - reads_before;
    let write_ok = verify_write(&file, &backing_path);

    umount(&mountpoint);
    drop(dev);
    worker.join().expect("server thread");

    let r = server.report.lock().unwrap();
    let mut failed = false;
    println!("mode                 {}", args[3]);
    println!("kernel protocol      7.{}", r.kernel_minor);
    println!("kernel offered       {}", flag_names(r.offered));
    println!("granted              {}", flag_names(r.granted));
    println!("backing opens        {}", r.backing_opens);
    if let Some(e) = r.backing_open_errno {
        println!("backing open error   {}", io::Error::from_raw_os_error(e));
    }
    println!("READs to daemon      {} total, {} during timed passes", server.reads.load(Ordering::Relaxed), timed_reads);
    println!("WRITEs to daemon     {}", server.writes.load(Ordering::Relaxed));
    match &content_ok {
        Ok(true) => println!("content via mount    identical"),
        other => {
            failed = true;
            println!("content via mount    MISMATCH {other:?}");
        }
    }
    match &write_ok {
        Ok(true) => println!("write via mount      reached backing file after fsync"),
        other => {
            failed = true;
            println!("write via mount      FAILED {other:?}");
        }
    }
    match direct {
        Ok(g) => println!("warm read, direct    {g:.2} GiB/s"),
        Err(e) => println!("warm read, direct    error {e}"),
    }
    for (i, t) in via_fuse.iter().enumerate() {
        match t {
            Ok(g) => println!("warm read, mount #{}  {g:.2} GiB/s", i + 1),
            Err(e) => {
                failed = true;
                println!("warm read, mount #{}  error {e}", i + 1);
            }
        }
    }
    if mode.wants_passthrough() {
        let pt_ok = r.backing_opens > 0 && timed_reads == 0 && server.writes.load(Ordering::Relaxed) == 0;
        println!("passthrough          {}", if pt_ok { "WORKING" } else { "NOT WORKING" });
        failed |= mode == Mode::Passthrough && !pt_ok;
    }
    std::process::exit(if failed { 1 } else { 0 });
}
