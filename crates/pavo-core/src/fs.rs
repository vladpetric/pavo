//! The PAVO filesystem: an in-memory overlay on the lower clone.
//!
//! The overlay is authoritative. Directories are loaded from the lower
//! filesystem the first time they are used, files are copied into the RAM
//! tier on their first change, and every change is appended to the log
//! before the reply. Writeback brings the lower filesystem up to date later.
//!
//! Locking, always in this order:
//!   1. `ns` (RwLock): directory entries, names, hard-link bookkeeping.
//!   2. `nodes` (RwLock): the ino -> node map. Held only briefly.
//!   3. `Node::st` (Mutex): one node's attributes and content; several only
//!      in ascending ino order.
//! A node's `st` is never held while taking `ns` or `nodes`.

use crate::acl::{self, Acl};
use crate::limits::Limits;
use crate::log::Log;
use crate::lower::{self, Lower};
use crate::memfile::{self, MemFile};
use crate::record::{Kind, Obj, Record, Time};
use crate::sys::{self, Handle, cstr};
use pavo_fuse::{Ctx, DirBuf, Entry, Errno, FileAttr, Filesystem, Opened, Result, SetAttr, Statfs, TimeSet, Timespec, Xattr};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub const ROOT: u64 = 1;
const TTL: Duration = Duration::from_secs(86400);
const XATTR_CREATE: u32 = 1;
const XATTR_REPLACE: u32 = 2;

fn err(e: i32) -> Errno {
    Errno(e)
}

fn ts(t: Timespec) -> Time {
    Time { sec: t.sec, nsec: t.nsec }
}

enum Content {
    /// Not a regular file.
    None,
    /// Unchanged since load: read from the lower object.
    Lower,
    /// In the RAM tier.
    Mem(MemFile),
}

struct NodeState {
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    size: u64,
    /// st_blocks of the lower object, for content still there.
    lower_blocks: u64,
    rdev: u32,
    atime: Timespec,
    mtime: Timespec,
    ctime: Timespec,
    content: Content,
    /// Symlink target, once known.
    target: Option<Vec<u8>>,
    /// Extended attributes, once loaded. Never contains reserved names.
    xattrs: Option<BTreeMap<Vec<u8>, Vec<u8>>>,
    nlookup: u64,
    opens: u32,
    /// Lower descriptor for reading `Content::Lower` while open.
    lower_fd: Option<Arc<OwnedFd>>,
}

pub struct Node {
    ino: u64,
    kind: Kind,
    obj: Obj,
    /// The lower object as loaded; None for objects the overlay created.
    handle: Option<Handle>,
    st: Mutex<NodeState>,
}

#[derive(Default)]
struct Dir {
    loaded: bool,
    entries: HashMap<OsString, (u64, u64)>,
    order: BTreeMap<u64, OsString>,
    next_cookie: u64,
}

impl Dir {
    fn insert(&mut self, name: OsString, ino: u64) {
        let cookie = self.next_cookie.max(3);
        self.next_cookie = cookie + 1;
        self.order.insert(cookie, name.clone());
        self.entries.insert(name, (ino, cookie));
    }

    fn remove(&mut self, name: &OsStr) -> Option<u64> {
        let (ino, cookie) = self.entries.remove(name)?;
        self.order.remove(&cookie);
        Some(ino)
    }

    fn get(&self, name: &OsStr) -> Option<u64> {
        self.entries.get(name).map(|e| e.0)
    }
}

#[derive(Default)]
struct Ns {
    dirs: HashMap<u64, Dir>,
    /// Every name of each node. Directories have exactly one; the root none.
    links: HashMap<u64, Vec<(u64, OsString)>>,
    /// Lower (dev, ino) -> node, for files with several lower names, so that
    /// all of them load as one node.
    hardlinks: HashMap<(u64, u64), u64>,
}

impl Ns {
    fn path_of(&self, mut ino: u64) -> Option<Vec<u8>> {
        let mut parts: Vec<&OsStr> = Vec::new();
        while ino != ROOT {
            let (parent, name) = self.links.get(&ino)?.first()?;
            parts.push(name);
            ino = *parent;
            if parts.len() > 4096 {
                return None;
            }
        }
        let mut p = Vec::new();
        for (i, c) in parts.iter().rev().enumerate() {
            if i > 0 {
                p.push(b'/');
            }
            p.extend_from_slice(c.as_bytes());
        }
        Some(p)
    }

    fn child_path(&self, dir: u64, name: &OsStr) -> Option<Vec<u8>> {
        let mut p = self.path_of(dir)?;
        if !p.is_empty() {
            p.push(b'/');
        }
        p.extend_from_slice(name.as_bytes());
        Some(p)
    }

    fn parent_of(&self, ino: u64) -> u64 {
        self.links.get(&ino).and_then(|l| l.first()).map(|l| l.0).unwrap_or(ROOT)
    }

    fn unlink_name(&mut self, ino: u64, parent: u64, name: &OsStr) {
        if let Some(l) = self.links.get_mut(&ino) {
            if let Some(i) = l.iter().position(|(p, n)| *p == parent && n == name) {
                l.remove(i);
            }
            if l.is_empty() {
                self.links.remove(&ino);
            }
        }
    }

    fn is_ancestor(&self, anc: u64, mut ino: u64) -> bool {
        loop {
            if ino == anc {
                return true;
            }
            if ino == ROOT {
                return false;
            }
            ino = self.parent_of(ino);
        }
    }
}

#[derive(Default)]
pub struct Counters {
    pub corrupt_reads: AtomicU64,
}

pub struct Pavo {
    lower: Arc<Lower>,
    log: Option<Arc<Log>>,
    ns: RwLock<Ns>,
    nodes: RwLock<HashMap<u64, Arc<Node>>>,
    next_ino: AtomicU64,
    next_fh: AtomicU64,
    id_hi: u64,
    id_lo: AtomicU64,
    limits: Limits,
    pub counters: Counters,
}

fn now() -> Timespec {
    Timespec::now()
}

fn stat_time(sec: i64, nsec: i64) -> Timespec {
    Timespec { sec, nsec: nsec as u32 }
}

fn dtype(kind: Kind) -> u32 {
    (match kind {
        Kind::File => libc::DT_REG,
        Kind::Dir => libc::DT_DIR,
        Kind::Symlink => libc::DT_LNK,
        Kind::Fifo => libc::DT_FIFO,
        Kind::Socket => libc::DT_SOCK,
        Kind::Char => libc::DT_CHR,
        Kind::Block => libc::DT_BLK,
    }) as u32
}

impl Pavo {
    pub fn new(lower: Arc<Lower>, log: Option<Arc<Log>>, limits: Limits) -> io::Result<Pavo> {
        let root_handle = sys::name_to_handle(lower.root(), c"", libc::AT_EMPTY_PATH)?;
        let st = sys::fstatat(lower.root(), c"", libc::AT_EMPTY_PATH)?;
        let fs = Pavo {
            lower,
            log,
            ns: RwLock::new(Ns::default()),
            nodes: RwLock::new(HashMap::new()),
            next_ino: AtomicU64::new(ROOT + 1),
            next_fh: AtomicU64::new(1),
            id_hi: sys::random_u64(),
            id_lo: AtomicU64::new(1),
            limits,
            counters: Counters::default(),
        };
        let root = Node {
            ino: ROOT,
            kind: Kind::Dir,
            obj: Obj { id: 0, base: true },
            handle: Some(root_handle),
            st: Mutex::new(Self::state_from_stat(&st, Kind::Dir)),
        };
        fs.nodes.write().unwrap().insert(ROOT, Arc::new(root));
        fs.ns.write().unwrap().dirs.insert(ROOT, Dir::default());
        Ok(fs)
    }

    fn state_from_stat(st: &libc::stat, kind: Kind) -> NodeState {
        NodeState {
            mode: st.st_mode,
            uid: st.st_uid,
            gid: st.st_gid,
            nlink: st.st_nlink as u32,
            size: st.st_size as u64,
            lower_blocks: st.st_blocks as u64,
            rdev: st.st_rdev as u32,
            atime: stat_time(st.st_atime, st.st_atime_nsec),
            mtime: stat_time(st.st_mtime, st.st_mtime_nsec),
            ctime: stat_time(st.st_ctime, st.st_ctime_nsec),
            content: if kind == Kind::File { Content::Lower } else { Content::None },
            target: None,
            xattrs: None,
            nlookup: 0,
            opens: 0,
            lower_fd: None,
        }
    }

    fn new_obj(&self) -> Obj {
        Obj { id: ((self.id_hi as u128) << 64) | self.id_lo.fetch_add(1, Ordering::Relaxed) as u128, base: false }
    }

    fn node(&self, ino: u64) -> Result<Arc<Node>> {
        self.nodes.read().unwrap().get(&ino).cloned().ok_or(Errno::ENOENT)
    }

    fn log(&self, rec: Record) -> Result<()> {
        self.log_group(vec![rec])
    }

    /// Logs records that recovery must keep all or none of.
    fn log_group(&self, recs: Vec<Record>) -> Result<()> {
        if let Some(log) = &self.log {
            log.append_group(recs).map_err(|e| {
                log::error!("log append: {e}");
                Errno::EIO
            })?;
        }
        Ok(())
    }

    fn wait_durable(&self) -> Result<()> {
        if let Some(log) = &self.log {
            log.wait_durable(log.head()).map_err(|_| Errno::EIO)?;
        }
        Ok(())
    }

    fn attr_of(&self, node: &Node, st: &NodeState) -> FileAttr {
        let blocks = match &st.content {
            Content::Mem(m) => m.allocated().div_ceil(512),
            Content::Lower => st.lower_blocks,
            Content::None => st.lower_blocks,
        };
        FileAttr {
            ino: node.ino,
            size: st.size,
            blocks,
            atime: st.atime,
            mtime: st.mtime,
            ctime: st.ctime,
            mode: st.mode,
            nlink: st.nlink,
            uid: st.uid,
            gid: st.gid,
            rdev: st.rdev,
            blksize: 4096,
        }
    }

    /// An Entry reply for `node`; counts the kernel's new reference.
    fn entry(&self, node: &Node, st: &mut NodeState) -> Entry {
        st.nlookup += 1;
        Entry { attr: self.attr_of(node, st), generation: 0, entry_ttl: TTL, attr_ttl: TTL }
    }

    /// Makes sure `dir`'s entries are in memory.
    fn load_dir(&self, ns: &mut Ns, dir: u64) -> Result<()> {
        if ns.dirs.get(&dir).is_some_and(|d| d.loaded) {
            return Ok(());
        }
        let node = self.node(dir)?;
        if node.kind != Kind::Dir {
            return Err(err(libc::ENOTDIR));
        }
        let Some(handle) = &node.handle else {
            ns.dirs.entry(dir).or_default().loaded = true;
            return Ok(());
        };
        let fd = self.lower.open_handle(handle, libc::O_RDONLY | libc::O_DIRECTORY)?;
        let entries = sys::read_dir(fd.as_fd())?;
        let mut subdirs = 0u32;
        let mut loaded: Vec<(OsString, u64)> = Vec::new();
        for e in entries {
            if dir == ROOT && e.name == lower::META_DIR {
                continue;
            }
            let name = cstr(&e.name)?;
            let st = match sys::fstatat(fd.as_fd(), &name, libc::AT_SYMLINK_NOFOLLOW) {
                Ok(st) => st,
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => continue,
                Err(e) => return Err(e.into()),
            };
            let Some(kind) = Kind::from_mode(st.st_mode) else { continue };
            if kind == Kind::Dir {
                subdirs += 1;
            }
            let handle = sys::name_to_handle(fd.as_fd(), &name, 0)?;
            let osname = OsString::from_vec(e.name);
            if kind != Kind::Dir && st.st_nlink > 1 {
                let key = (st.st_dev, st.st_ino);
                if let Some(&ino) = ns.hardlinks.get(&key) {
                    if let Some(existing) = self.nodes.read().unwrap().get(&ino) {
                        if existing.handle.as_ref() == Some(&handle) {
                            ns.links.entry(ino).or_default().push((dir, osname.clone()));
                            loaded.push((osname, ino));
                            continue;
                        }
                    }
                }
            }
            let obj = match Lower::get_id(fd.as_fd(), &name) {
                Ok(Some(id)) => Obj { id, base: false },
                Ok(None) => Obj { base: true, ..self.new_obj() },
                Err(e) => return Err(e.into()),
            };
            let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
            let mut nst = Self::state_from_stat(&st, kind);
            if !matches!(kind, Kind::File | Kind::Dir) {
                // These cannot be opened later, so read their xattrs now.
                nst.xattrs = Some(read_xattrs(fd.as_fd(), &name)?);
            }
            if kind == Kind::Dir {
                // Recomputed from entries when it loads; trust the lower fs
                // until then, but never report less than 2.
                nst.nlink = nst.nlink.max(2);
            }
            let node = Node { ino, kind, obj, handle: Some(handle), st: Mutex::new(nst) };
            self.nodes.write().unwrap().insert(ino, Arc::new(node));
            if kind != Kind::Dir && st.st_nlink > 1 {
                ns.hardlinks.insert((st.st_dev, st.st_ino), ino);
            }
            if kind == Kind::Dir {
                ns.dirs.insert(ino, Dir::default());
            }
            ns.links.entry(ino).or_default().push((dir, osname.clone()));
            loaded.push((osname, ino));
        }
        let d = ns.dirs.entry(dir).or_default();
        for (name, ino) in loaded {
            d.insert(name, ino);
        }
        d.loaded = true;
        node.st.lock().unwrap().nlink = 2 + subdirs;
        Ok(())
    }

    fn loaded_dir<'a>(&self, ns: &'a mut Ns, dir: u64) -> Result<&'a mut Dir> {
        self.load_dir(ns, dir)?;
        ns.dirs.get_mut(&dir).ok_or(err(libc::ENOTDIR))
    }

    /// Rejects names the overlay reserves.
    fn check_name(dir: u64, name: &OsStr) -> Result<()> {
        if dir == ROOT && name.as_bytes() == lower::META_DIR {
            return Err(err(libc::EPERM));
        }
        Ok(())
    }

    fn touch_dir(&self, dir: u64, t: Timespec) -> Result<Time> {
        let node = self.node(dir)?;
        let mut st = node.st.lock().unwrap();
        st.mtime = t;
        st.ctime = t;
        Ok(ts(t))
    }

    /// Removes the node from the table once nothing refers to it.
    fn maybe_drop(&self, ino: u64) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get(&ino) {
            let st = n.st.lock().unwrap();
            if st.nlink == 0 && st.nlookup == 0 && st.opens == 0 {
                drop(st);
                nodes.remove(&ino);
            }
        }
    }

    /// Creates a new node under `parent`. Caller holds `ns` for writing.
    #[allow(clippy::too_many_arguments)]
    fn make_node(
        &self,
        ns: &mut Ns,
        ctx: &Ctx,
        parent: u64,
        name: &OsStr,
        kind: Kind,
        mode: u32,
        rdev: u32,
        umask: u32,
        target: Option<&[u8]>,
    ) -> Result<(Arc<Node>, Entry)> {
        Self::check_name(parent, name)?;
        let d = self.loaded_dir(ns, parent)?;
        if d.get(name).is_some() {
            return Err(err(libc::EEXIST));
        }
        let path = ns.child_path(parent, name).ok_or(Errno::ENOENT)?;
        let pnode = self.node(parent)?;
        let (pmode, pgid, pdefault) = {
            let mut p = pnode.st.lock().unwrap();
            if p.nlink == 0 {
                return Err(Errno::ENOENT);
            }
            let d = self.load_xattrs(&pnode, &mut p)?.get(acl::DEFAULT).and_then(|v| Acl::parse(v));
            (p.mode, p.gid, d)
        };
        let mut gid = ctx.gid;
        let mut perm = mode & 0o7777;
        // New xattrs: an access ACL from the parent's default ACL, and for a
        // directory the default ACL itself (posix_acl_create). Without a
        // default ACL the umask applies (we negotiate FUSE_DONT_MASK).
        let mut xattrs = BTreeMap::new();
        match (&pdefault, kind) {
            (_, Kind::Symlink) => {}
            (Some(d), _) => {
                let mut a = d.clone();
                let (bits, store) = a.create_masq(perm);
                perm = (perm & !0o777) | bits;
                if store {
                    xattrs.insert(acl::ACCESS.to_vec(), a.to_bytes());
                }
                if kind == Kind::Dir {
                    xattrs.insert(acl::DEFAULT.to_vec(), d.to_bytes());
                }
            }
            (None, _) => perm &= !(umask & 0o777),
        }
        if pmode & libc::S_ISGID != 0 {
            gid = pgid;
            if kind == Kind::Dir {
                perm |= libc::S_ISGID;
            }
        }
        if kind != Kind::Dir && perm & libc::S_ISGID != 0 && gid != ctx.gid && ctx.uid != 0 {
            perm &= !libc::S_ISGID;
        }
        let t = now();
        let obj = self.new_obj();
        let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
        let fmt = mode & libc::S_IFMT;
        let size = target.map(|t| t.len() as u64).unwrap_or(if kind == Kind::Dir { 4096 } else { 0 });
        let st = NodeState {
            mode: fmt | perm,
            uid: ctx.uid,
            gid,
            nlink: if kind == Kind::Dir { 2 } else { 1 },
            size,
            lower_blocks: 0,
            rdev,
            atime: t,
            mtime: t,
            ctime: t,
            content: if kind == Kind::File { Content::Mem(MemFile::new()?) } else { Content::None },
            target: target.map(|t| t.to_vec()),
            xattrs: Some(xattrs.clone()),
            nlookup: 0,
            opens: 0,
            lower_fd: None,
        };
        let mut recs = vec![Record::Create {
            path: path.clone(),
            obj,
            kind,
            mode: perm,
            uid: ctx.uid,
            gid,
            rdev: rdev as u64,
            target: target.unwrap_or_default().to_vec(),
            mtime: ts(t),
            parent_mtime: ts(t),
        }];
        for (name, value) in &xattrs {
            recs.push(Record::SetXattr { path: path.clone(), obj, name: name.clone(), value: value.clone() });
        }
        self.log_group(recs)?;
        let node = Arc::new(Node { ino, kind, obj, handle: None, st: Mutex::new(st) });
        self.nodes.write().unwrap().insert(ino, node.clone());
        ns.dirs.get_mut(&parent).unwrap().insert(name.to_os_string(), ino);
        ns.links.entry(ino).or_default().push((parent, name.to_os_string()));
        if kind == Kind::Dir {
            ns.dirs.insert(ino, Dir { loaded: true, ..Default::default() });
        }
        {
            let mut p = pnode.st.lock().unwrap();
            p.mtime = t;
            p.ctime = t;
            if kind == Kind::Dir {
                p.nlink += 1;
            }
        }
        let entry = {
            let mut s = node.st.lock().unwrap();
            self.entry(&node, &mut s)
        };
        Ok((node, entry))
    }

    /// Moves a file's content into the RAM tier (keeping the first `keep`
    /// bytes) if it is still in the lower filesystem.
    fn copy_up(&self, node: &Node, st: &mut NodeState, keep: u64) -> Result<()> {
        if let Content::Lower = st.content {
            let keep = keep.min(st.size);
            let mem = if keep == 0 {
                MemFile::new()?
            } else {
                let fd = self.lower_fd(node, st)?;
                MemFile::copy_from(fd.as_fd(), keep)?
            };
            st.content = Content::Mem(mem);
            st.lower_fd = None;
        }
        Ok(())
    }

    fn lower_fd(&self, node: &Node, st: &mut NodeState) -> Result<Arc<OwnedFd>> {
        if let Some(fd) = &st.lower_fd {
            return Ok(fd.clone());
        }
        let h = node.handle.as_ref().ok_or(Errno::EIO)?;
        let fd = Arc::new(self.lower.open_handle(h, libc::O_RDONLY)?);
        if st.opens > 0 {
            st.lower_fd = Some(fd.clone());
        }
        Ok(fd)
    }

    fn mem_err(&self, ino: u64, e: memfile::Error) -> Errno {
        match e {
            memfile::Error::Io(e) => e.into(),
            memfile::Error::Corrupt(c) => {
                self.counters.corrupt_reads.fetch_add(1, Ordering::Relaxed);
                log::error!("inode {ino}: block {} failed its CRC check", c.block);
                Errno::EIO
            }
        }
    }

    fn load_xattrs<'a>(&self, node: &Node, st: &'a mut NodeState) -> Result<&'a mut BTreeMap<Vec<u8>, Vec<u8>>> {
        if st.xattrs.is_none() {
            let mut map = BTreeMap::new();
            if let Some(h) = &node.handle {
                // The *xattrat calls reject O_PATH descriptors for an empty
                // path, so open the object for real (files and dirs only;
                // other kinds got their xattrs when their directory loaded).
                let flags = libc::O_RDONLY | libc::O_NOATIME | if node.kind == Kind::Dir { libc::O_DIRECTORY } else { 0 };
                let fd = self.lower.open_handle(h, flags)?;
                map = read_xattrs(fd.as_fd(), c"")?;
            }
            st.xattrs = Some(map);
        }
        Ok(st.xattrs.as_mut().unwrap())
    }

    fn open_common(&self, st: &mut NodeState) -> Opened {
        st.opens += 1;
        Opened { fh: self.next_fh.fetch_add(1, Ordering::Relaxed), flags: pavo_fuse::abi::fopen::KEEP_CACHE, backing_id: 0 }
    }

    fn release_common(&self, ino: u64) -> Result<()> {
        let node = self.node(ino)?;
        let dead = {
            let mut st = node.st.lock().unwrap();
            st.opens = st.opens.saturating_sub(1);
            if st.opens == 0 {
                st.lower_fd = None;
            }
            st.nlink == 0 && st.opens == 0 && st.nlookup == 0
        };
        if dead {
            self.maybe_drop(ino);
        }
        Ok(())
    }

    /// Truncates (or extends) a file to `size`. Caller holds `st`.
    fn set_size(&self, node: &Node, st: &mut NodeState, size: u64) -> Result<()> {
        self.copy_up(node, st, size)?;
        if let Content::Mem(m) = &mut st.content {
            m.truncate(size).map_err(|e| self.mem_err(node.ino, e))?;
        }
        st.size = size;
        Ok(())
    }
}

impl Filesystem for Pavo {
    fn init_config(&self) -> pavo_fuse::InitConfig {
        use pavo_fuse::abi::init_flags::{DONT_MASK, POSIX_ACL};
        let mut c = pavo_fuse::InitConfig::default();
        c.want |= POSIX_ACL | DONT_MASK;
        c
    }

    fn lookup(&self, _ctx: &Ctx, parent: u64, name: &OsStr) -> Result<Entry> {
        let ino = {
            let ns = self.ns.read().unwrap();
            match ns.dirs.get(&parent) {
                Some(d) if d.loaded => Some(d.get(name)),
                _ => None,
            }
        };
        let ino = match ino {
            Some(i) => i,
            None => {
                let mut ns = self.ns.write().unwrap();
                self.loaded_dir(&mut ns, parent)?.get(name)
            }
        };
        let node = self.node(ino.ok_or(Errno::ENOENT)?)?;
        let mut st = node.st.lock().unwrap();
        Ok(self.entry(&node, &mut st))
    }

    fn forget(&self, ino: u64, nlookup: u64) {
        let mut nodes = self.nodes.write().unwrap();
        if let Some(n) = nodes.get(&ino) {
            let mut st = n.st.lock().unwrap();
            st.nlookup = st.nlookup.saturating_sub(nlookup);
            if st.nlink == 0 && st.nlookup == 0 && st.opens == 0 {
                drop(st);
                nodes.remove(&ino);
            }
        }
    }

    fn getattr(&self, _ctx: &Ctx, ino: u64, _fh: Option<u64>) -> Result<(FileAttr, Duration)> {
        let node = self.node(ino)?;
        let st = node.st.lock().unwrap();
        Ok((self.attr_of(&node, &st), TTL))
    }

    fn setattr(&self, _ctx: &Ctx, ino: u64, set: &SetAttr) -> Result<(FileAttr, Duration)> {
        let ns = self.ns.read().unwrap();
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        let t = now();
        if let Some(size) = set.size {
            if node.kind != Kind::File {
                return Err(err(libc::EINVAL));
            }
            if size > self.limits.max_file_size {
                return Err(err(libc::EFBIG));
            }
            self.set_size(&node, &mut st, size)?;
            if set.mtime.is_none() {
                st.mtime = t;
            }
        }
        if let Some(uid) = set.uid {
            st.uid = uid;
        }
        if let Some(gid) = set.gid {
            st.gid = gid;
        }
        let mut acl_update = None;
        if let Some(mode) = set.mode {
            st.mode = (st.mode & libc::S_IFMT) | (mode & 0o7777);
            if node.kind != Kind::Symlink {
                let map = self.load_xattrs(&node, &mut st)?;
                if let Some(mut a) = map.get(acl::ACCESS).and_then(|v| Acl::parse(v)) {
                    a.chmod(mode);
                    let b = a.to_bytes();
                    map.insert(acl::ACCESS.to_vec(), b.clone());
                    acl_update = Some(b);
                }
            }
        }
        if set.kill_suidgid && node.kind == Kind::File {
            st.mode &= !libc::S_ISUID;
            if st.mode & libc::S_IXGRP != 0 {
                st.mode &= !libc::S_ISGID;
            }
        }
        let resolve = |s: TimeSet| match s {
            TimeSet::Now => t,
            TimeSet::At(x) => x,
        };
        if let Some(a) = set.atime {
            st.atime = resolve(a);
        }
        if let Some(m) = set.mtime {
            st.mtime = resolve(m);
        }
        st.ctime = set.ctime.unwrap_or(t);
        if let Some(path) = ns.path_of(ino) {
            if !path.is_empty() && st.nlink > 0 {
                let changed_owner = set.uid.is_some() || set.gid.is_some();
                let mut recs = vec![Record::SetAttr {
                    path: path.clone(),
                    obj: node.obj,
                    // After a chown the lower fs may clear set-id bits; send
                    // the mode again so it ends up as ours.
                    mode: (set.mode.is_some() || set.kill_suidgid || changed_owner).then_some(st.mode & 0o7777),
                    uid: set.uid,
                    gid: set.gid,
                    size: set.size,
                    atime: set.atime.map(|_| ts(st.atime)),
                    mtime: (set.mtime.is_some() || set.size.is_some()).then_some(ts(st.mtime)),
                }];
                if let Some(value) = acl_update {
                    recs.push(Record::SetXattr { path, obj: node.obj, name: acl::ACCESS.to_vec(), value });
                }
                self.log_group(recs)?;
            }
        }
        Ok((self.attr_of(&node, &st), TTL))
    }

    fn readlink(&self, _ctx: &Ctx, ino: u64) -> Result<Vec<u8>> {
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        if node.kind != Kind::Symlink {
            return Err(err(libc::EINVAL));
        }
        if st.target.is_none() {
            let h = node.handle.as_ref().ok_or(Errno::EIO)?;
            let fd = self.lower.open_handle(h, libc::O_PATH | libc::O_NOFOLLOW)?;
            st.target = Some(sys::readlinkat(fd.as_fd(), c"")?);
        }
        Ok(st.target.clone().unwrap())
    }

    fn mknod(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, rdev: u32, umask: u32) -> Result<Entry> {
        let kind = Kind::from_mode(mode).ok_or(err(libc::EINVAL))?;
        if kind == Kind::Dir || kind == Kind::Symlink {
            return Err(err(libc::EINVAL));
        }
        let mut ns = self.ns.write().unwrap();
        let rdev = if matches!(kind, Kind::Char | Kind::Block) { rdev } else { 0 };
        Ok(self.make_node(&mut ns, ctx, parent, name, kind, mode, rdev, umask, None)?.1)
    }

    fn mkdir(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, umask: u32) -> Result<Entry> {
        let mut ns = self.ns.write().unwrap();
        Ok(self.make_node(&mut ns, ctx, parent, name, Kind::Dir, libc::S_IFDIR | (mode & 0o7777), 0, umask, None)?.1)
    }

    fn symlink(&self, ctx: &Ctx, parent: u64, name: &OsStr, target: &[u8]) -> Result<Entry> {
        let mut ns = self.ns.write().unwrap();
        Ok(self.make_node(&mut ns, ctx, parent, name, Kind::Symlink, libc::S_IFLNK | 0o777, 0, 0, Some(target))?.1)
    }

    fn create(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, umask: u32, _flags: u32) -> Result<(Entry, Opened)> {
        let mut ns = self.ns.write().unwrap();
        let (node, entry) = self.make_node(&mut ns, ctx, parent, name, Kind::File, libc::S_IFREG | (mode & 0o7777), 0, umask, None)?;
        let mut st = node.st.lock().unwrap();
        Ok((entry, self.open_common(&mut st)))
    }

    fn unlink(&self, _ctx: &Ctx, parent: u64, name: &OsStr) -> Result<()> {
        self.remove(parent, name, false)
    }

    fn rmdir(&self, _ctx: &Ctx, parent: u64, name: &OsStr) -> Result<()> {
        self.remove(parent, name, true)
    }

    fn rename(&self, _ctx: &Ctx, parent: u64, name: &OsStr, newparent: u64, newname: &OsStr, flags: u32) -> Result<()> {
        const NOREPLACE: u32 = libc::RENAME_NOREPLACE;
        const EXCHANGE: u32 = libc::RENAME_EXCHANGE;
        if flags & !(NOREPLACE | EXCHANGE) != 0 || flags == NOREPLACE | EXCHANGE {
            return Err(err(libc::EINVAL));
        }
        Self::check_name(newparent, newname)?;
        let mut ns = self.ns.write().unwrap();
        self.load_dir(&mut ns, parent)?;
        self.load_dir(&mut ns, newparent)?;
        let src = ns.dirs[&parent].get(name).ok_or(Errno::ENOENT)?;
        let dst = ns.dirs[&newparent].get(newname);
        if flags & NOREPLACE != 0 && dst.is_some() {
            return Err(err(libc::EEXIST));
        }
        if flags & EXCHANGE != 0 && dst.is_none() {
            return Err(Errno::ENOENT);
        }
        let snode = self.node(src)?;
        let dnode = match dst {
            Some(d) => Some(self.node(d)?),
            None => None,
        };
        if dst == Some(src) {
            return Ok(());
        }
        let exchange = flags & EXCHANGE != 0;
        if !exchange {
            if let Some(dn) = &dnode {
                match (snode.kind == Kind::Dir, dn.kind == Kind::Dir) {
                    (true, false) => return Err(err(libc::ENOTDIR)),
                    (false, true) => return Err(err(libc::EISDIR)),
                    (true, true) => {
                        if !self.loaded_dir(&mut ns, dn.ino)?.entries.is_empty() {
                            return Err(err(libc::ENOTEMPTY));
                        }
                    }
                    _ => {}
                }
            }
        }
        // A directory may not move below itself.
        if snode.kind == Kind::Dir && ns.is_ancestor(src, newparent) {
            return Err(err(libc::EINVAL));
        }
        if exchange && dnode.as_ref().is_some_and(|d| d.kind == Kind::Dir) && ns.is_ancestor(dst.unwrap(), parent) {
            return Err(err(libc::EINVAL));
        }
        let from = ns.child_path(parent, name).ok_or(Errno::ENOENT)?;
        let to = ns.child_path(newparent, newname).ok_or(Errno::ENOENT)?;
        let t = now();
        self.log(Record::Rename {
            from,
            to,
            obj: snode.obj,
            replaced: dnode.as_ref().map(|d| d.obj),
            exchange,
            moves_dir: snode.kind == Kind::Dir || (exchange && dnode.as_ref().is_some_and(|d| d.kind == Kind::Dir)),
            from_parent_mtime: ts(t),
            to_parent_mtime: ts(t),
        })?;
        // Directory entries.
        ns.dirs.get_mut(&parent).unwrap().remove(name);
        if exchange {
            let d = dst.unwrap();
            ns.dirs.get_mut(&newparent).unwrap().remove(newname);
            ns.dirs.get_mut(&newparent).unwrap().insert(newname.to_os_string(), src);
            ns.dirs.get_mut(&parent).unwrap().insert(name.to_os_string(), d);
            ns.unlink_name(d, newparent, newname);
            ns.links.entry(d).or_default().push((parent, name.to_os_string()));
        } else {
            if let Some(d) = dst {
                ns.dirs.get_mut(&newparent).unwrap().remove(newname);
                ns.unlink_name(d, newparent, newname);
            }
            ns.dirs.get_mut(&newparent).unwrap().insert(newname.to_os_string(), src);
        }
        ns.unlink_name(src, parent, name);
        ns.links.entry(src).or_default().push((newparent, newname.to_os_string()));
        // Link counts and times.
        let mut dirs_moved: i32 = 0; // net subdirectories moved from parent to newparent
        if snode.kind == Kind::Dir {
            dirs_moved += 1;
        }
        if exchange && dnode.as_ref().is_some_and(|d| d.kind == Kind::Dir) {
            dirs_moved -= 1;
        }
        let mut replaced_dead = None;
        if !exchange {
            if let Some(dn) = &dnode {
                let mut st = dn.st.lock().unwrap();
                if dn.kind == Kind::Dir {
                    st.nlink = 0;
                    ns.dirs.remove(&dn.ino);
                } else {
                    st.nlink = st.nlink.saturating_sub(1);
                }
                st.ctime = t;
                if st.nlink == 0 && st.nlookup == 0 && st.opens == 0 {
                    replaced_dead = Some(dn.ino);
                }
            }
        }
        let replaced_dir = !exchange && dnode.as_ref().is_some_and(|d| d.kind == Kind::Dir);
        drop(ns);
        {
            let pn = self.node(parent)?;
            let mut p = pn.st.lock().unwrap();
            p.mtime = t;
            p.ctime = t;
            if parent != newparent {
                p.nlink = (p.nlink as i64 - dirs_moved as i64).max(2) as u32;
            }
        }
        {
            let nn = self.node(newparent)?;
            let mut p = nn.st.lock().unwrap();
            p.mtime = t;
            p.ctime = t;
            if parent != newparent {
                p.nlink = (p.nlink as i64 + dirs_moved as i64).max(2) as u32;
            }
            if replaced_dir {
                p.nlink = p.nlink.saturating_sub(1).max(2);
            }
        }
        snode.st.lock().unwrap().ctime = t;
        if exchange {
            if let Some(dn) = &dnode {
                dn.st.lock().unwrap().ctime = t;
            }
        }
        if let Some(ino) = replaced_dead {
            self.maybe_drop(ino);
        }
        Ok(())
    }

    fn link(&self, _ctx: &Ctx, ino: u64, newparent: u64, newname: &OsStr) -> Result<Entry> {
        Self::check_name(newparent, newname)?;
        let mut ns = self.ns.write().unwrap();
        let node = self.node(ino)?;
        if node.kind == Kind::Dir {
            return Err(err(libc::EPERM));
        }
        let d = self.loaded_dir(&mut ns, newparent)?;
        if d.get(newname).is_some() {
            return Err(err(libc::EEXIST));
        }
        let path = ns.path_of(ino).ok_or(Errno::ENOENT)?;
        let newpath = ns.child_path(newparent, newname).ok_or(Errno::ENOENT)?;
        {
            let st = node.st.lock().unwrap();
            if st.nlink == 0 {
                return Err(Errno::ENOENT);
            }
            if st.nlink >= self.limits.max_links {
                return Err(err(libc::EMLINK));
            }
        }
        let t = now();
        self.log(Record::Link { path, obj: node.obj, newpath, parent_mtime: ts(t) })?;
        ns.dirs.get_mut(&newparent).unwrap().insert(newname.to_os_string(), ino);
        ns.links.entry(ino).or_default().push((newparent, newname.to_os_string()));
        drop(ns);
        self.touch_dir(newparent, t)?;
        let mut st = node.st.lock().unwrap();
        st.nlink += 1;
        st.ctime = t;
        Ok(self.entry(&node, &mut st))
    }

    fn open(&self, _ctx: &Ctx, ino: u64, flags: u32) -> Result<Opened> {
        let trunc = flags as i32 & libc::O_TRUNC != 0;
        let ns = if trunc { Some(self.ns.read().unwrap()) } else { None };
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        if node.kind == Kind::Dir {
            return Err(err(libc::EISDIR));
        }
        if trunc && node.kind == Kind::File && (st.size != 0 || matches!(st.content, Content::Lower)) {
            self.set_size(&node, &mut st, 0)?;
            let t = now();
            st.mtime = t;
            st.ctime = t;
            if let Some(path) = ns.as_ref().and_then(|ns| ns.path_of(ino)) {
                if st.nlink > 0 {
                    self.log(Record::SetAttr {
                        path,
                        obj: node.obj,
                        mode: None,
                        uid: None,
                        gid: None,
                        size: Some(0),
                        atime: None,
                        mtime: Some(ts(t)),
                    })?;
                }
            }
        }
        Ok(self.open_common(&mut st))
    }

    fn read(&self, _ctx: &Ctx, ino: u64, _fh: u64, offset: u64, size: u32, out: &mut Vec<u8>) -> Result<()> {
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        match &st.content {
            Content::Mem(m) => m.read(offset, size, out).map_err(|e| self.mem_err(ino, e)),
            Content::Lower => {
                let fd = self.lower_fd(&node, &mut st)?;
                if offset >= st.size {
                    return Ok(());
                }
                let n = (size as u64).min(st.size - offset) as usize;
                out.resize(n, 0);
                let got = sys::pread(fd.as_fd(), out, offset)?;
                out.truncate(got);
                Ok(())
            }
            Content::None => Err(err(libc::EINVAL)),
        }
    }

    fn write(&self, _ctx: &Ctx, ino: u64, _fh: u64, offset: u64, data: &[u8], _wflags: u32, flags: u32) -> Result<u32> {
        let ns = self.ns.read().unwrap();
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        if node.kind != Kind::File {
            return Err(err(libc::EINVAL));
        }
        let offset = if flags as i32 & libc::O_APPEND != 0 { st.size } else { offset };
        // As generic_write_checks: refuse at the size limit, cut short before it.
        let max = self.limits.max_file_size;
        if offset >= max {
            return Err(err(libc::EFBIG));
        }
        let data = &data[..data.len().min((max - offset) as usize)];
        self.copy_up(&node, &mut st, u64::MAX)?;
        let Content::Mem(m) = &mut st.content else { unreachable!() };
        m.write(offset, data).map_err(|e| self.mem_err(ino, e))?;
        let size = m.size();
        let t = now();
        st.size = size;
        st.mtime = t;
        st.ctime = t;
        if st.nlink > 0 {
            if let Some(path) = ns.path_of(ino) {
                self.log(Record::Write { path, obj: node.obj, offset, mtime: ts(t), data: data.to_vec() })?;
            }
        }
        Ok(data.len() as u32)
    }

    fn release(&self, _ctx: &Ctx, ino: u64, _fh: u64, _flags: u32) -> Result<()> {
        self.release_common(ino)
    }

    fn fsync(&self, _ctx: &Ctx, _ino: u64, _fh: u64, _datasync: bool) -> Result<()> {
        self.wait_durable()
    }

    fn opendir(&self, _ctx: &Ctx, ino: u64, _flags: u32) -> Result<Opened> {
        let node = self.node(ino)?;
        if node.kind != Kind::Dir {
            return Err(err(libc::ENOTDIR));
        }
        Ok(Opened { fh: 0, flags: 0, backing_id: 0 })
    }

    fn readdir(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, out: &mut DirBuf) -> Result<()> {
        self.readdir_common(ctx, ino, fh, offset, out)
    }

    fn readdirplus(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, out: &mut DirBuf) -> Result<()> {
        self.readdir_common(ctx, ino, fh, offset, out)
    }

    fn fsyncdir(&self, _ctx: &Ctx, _ino: u64, _fh: u64, _datasync: bool) -> Result<()> {
        self.wait_durable()
    }

    fn syncfs(&self, _ctx: &Ctx, _ino: u64) -> Result<()> {
        self.wait_durable()
    }

    fn statfs(&self, _ctx: &Ctx, _ino: u64) -> Result<Statfs> {
        let s = self.lower.statfs()?;
        Ok(Statfs {
            blocks: s.f_blocks,
            bfree: s.f_bfree,
            bavail: s.f_bavail,
            files: s.f_files,
            ffree: s.f_ffree,
            bsize: s.f_bsize as u32,
            namelen: 255,
            frsize: s.f_frsize as u32,
        })
    }

    fn setxattr(&self, _ctx: &Ctx, ino: u64, name: &OsStr, value: &[u8], flags: u32) -> Result<()> {
        let n = name.as_bytes();
        if n.starts_with(lower::RESERVED_PREFIX) {
            return Err(err(libc::EPERM));
        }
        if value.len() > self.limits.max_xattr_value {
            return Err(err(libc::ENOSPC));
        }
        let ns = self.ns.read().unwrap();
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        let cur_mode = st.mode;
        let map = self.load_xattrs(&node, &mut st)?;
        let exists = map.contains_key(n);
        if flags & XATTR_CREATE != 0 && exists {
            return Err(err(libc::EEXIST));
        }
        if flags & XATTR_REPLACE != 0 && !exists {
            return Err(err(libc::ENODATA));
        }
        let mut new_mode = None;
        let mut store = true;
        if n == acl::ACCESS || n == acl::DEFAULT {
            let a = Acl::parse(value).ok_or(err(libc::EINVAL))?;
            if n == acl::DEFAULT && node.kind != Kind::Dir {
                return Err(err(libc::EACCES));
            }
            if n == acl::ACCESS {
                // posix_acl_update_mode: the ACL decides the permission bits,
                // and an ACL that says no more than the mode is not kept.
                let (bits, equiv) = a.equiv_mode();
                new_mode = Some((cur_mode & !0o777) | bits);
                store = !equiv;
            }
        }
        let existed = if store {
            map.insert(n.to_vec(), value.to_vec());
            true
        } else {
            map.remove(n).is_some()
        };
        if let Some(m) = new_mode {
            st.mode = m;
        }
        st.ctime = now();
        if st.nlink > 0 || ino == ROOT {
            if let Some(path) = ns.path_of(ino).filter(|p| !p.is_empty()) {
                let mut recs = Vec::new();
                if store {
                    recs.push(Record::SetXattr { path: path.clone(), obj: node.obj, name: n.to_vec(), value: value.to_vec() });
                } else if existed {
                    recs.push(Record::RemoveXattr { path: path.clone(), obj: node.obj, name: n.to_vec() });
                }
                if let Some(m) = new_mode {
                    recs.push(Record::SetAttr {
                        path,
                        obj: node.obj,
                        mode: Some(m & 0o7777),
                        uid: None,
                        gid: None,
                        size: None,
                        atime: None,
                        mtime: None,
                    });
                }
                if !recs.is_empty() {
                    self.log_group(recs)?;
                }
            }
        }
        Ok(())
    }

    fn getxattr(&self, _ctx: &Ctx, ino: u64, name: &OsStr, size: u32) -> Result<Xattr> {
        let n = name.as_bytes();
        if n.starts_with(lower::RESERVED_PREFIX) {
            return Err(err(libc::ENODATA));
        }
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        let map = self.load_xattrs(&node, &mut st)?;
        let v = map.get(n).ok_or(err(libc::ENODATA))?;
        if size == 0 { Ok(Xattr::Size(v.len() as u32)) } else { Ok(Xattr::Data(v.clone())) }
    }

    fn listxattr(&self, _ctx: &Ctx, ino: u64, size: u32) -> Result<Xattr> {
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        let map = self.load_xattrs(&node, &mut st)?;
        let mut out = Vec::new();
        for k in map.keys() {
            out.extend_from_slice(k);
            out.push(0);
        }
        if size == 0 { Ok(Xattr::Size(out.len() as u32)) } else { Ok(Xattr::Data(out)) }
    }

    fn removexattr(&self, _ctx: &Ctx, ino: u64, name: &OsStr) -> Result<()> {
        let n = name.as_bytes();
        if n.starts_with(lower::RESERVED_PREFIX) {
            return Err(err(libc::EPERM));
        }
        let ns = self.ns.read().unwrap();
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        let map = self.load_xattrs(&node, &mut st)?;
        map.remove(n).ok_or(err(libc::ENODATA))?;
        st.ctime = now();
        if st.nlink > 0 {
            if let Some(path) = ns.path_of(ino).filter(|p| !p.is_empty()) {
                self.log(Record::RemoveXattr { path, obj: node.obj, name: n.to_vec() })?;
            }
        }
        Ok(())
    }

    fn fallocate(&self, _ctx: &Ctx, ino: u64, _fh: u64, offset: u64, length: u64, mode: u32) -> Result<()> {
        let mode = mode as i32;
        let keep = mode & libc::FALLOC_FL_KEEP_SIZE != 0;
        let op = mode & !libc::FALLOC_FL_KEEP_SIZE;
        let punch = op == libc::FALLOC_FL_PUNCH_HOLE;
        let zero = op == libc::FALLOC_FL_ZERO_RANGE;
        if !(op == 0 || zero || (punch && keep)) {
            return Err(err(libc::EOPNOTSUPP));
        }
        let end = offset.checked_add(length).filter(|&e| e <= self.limits.max_file_size).ok_or(err(libc::EFBIG))?;
        let ns = self.ns.read().unwrap();
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        if node.kind != Kind::File {
            return Err(err(libc::ENODEV));
        }
        self.copy_up(&node, &mut st, u64::MAX)?;
        let Content::Mem(m) = &mut st.content else { unreachable!() };
        if punch || zero {
            m.zero_range(offset, length).map_err(|e| self.mem_err(ino, e))?;
        }
        if !keep && end > m.size() {
            m.truncate(end).map_err(|e| self.mem_err(ino, e))?;
        }
        let size = m.size();
        let t = now();
        st.size = size;
        if punch || zero || !keep {
            st.mtime = t;
            st.ctime = t;
        }
        if st.nlink > 0 {
            if let Some(path) = ns.path_of(ino) {
                self.log(Record::Fallocate { path, obj: node.obj, mode, offset, len: length, mtime: ts(st.mtime) })?;
            }
        }
        Ok(())
    }

    fn lseek(&self, _ctx: &Ctx, ino: u64, _fh: u64, offset: u64, whence: u32) -> Result<u64> {
        let data = match whence as i32 {
            libc::SEEK_DATA => true,
            libc::SEEK_HOLE => false,
            _ => return Err(err(libc::EINVAL)),
        };
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        match &st.content {
            Content::Mem(m) => m.seek(offset, data).ok_or(err(libc::ENXIO)),
            Content::Lower => {
                if offset >= st.size {
                    return Err(err(libc::ENXIO));
                }
                let fd = self.lower_fd(&node, &mut st)?;
                // SAFETY: plain syscall on our descriptor.
                let r = unsafe { libc::lseek(std::os::fd::AsRawFd::as_raw_fd(&*fd), offset as i64, whence as i32) };
                if r < 0 { Err(io::Error::last_os_error().into()) } else { Ok(r as u64) }
            }
            Content::None => Err(err(libc::EINVAL)),
        }
    }
}

impl Pavo {
    fn remove(&self, parent: u64, name: &OsStr, is_dir: bool) -> Result<()> {
        let mut ns = self.ns.write().unwrap();
        let ino = self.loaded_dir(&mut ns, parent)?.get(name).ok_or(Errno::ENOENT)?;
        let node = self.node(ino)?;
        if is_dir {
            if node.kind != Kind::Dir {
                return Err(err(libc::ENOTDIR));
            }
            if !self.loaded_dir(&mut ns, ino)?.entries.is_empty() {
                return Err(err(libc::ENOTEMPTY));
            }
        } else if node.kind == Kind::Dir {
            return Err(err(libc::EISDIR));
        }
        let path = ns.child_path(parent, name).ok_or(Errno::ENOENT)?;
        let t = now();
        self.log(Record::Remove { path, obj: node.obj, dir: is_dir, parent_mtime: ts(t) })?;
        ns.dirs.get_mut(&parent).unwrap().remove(name);
        ns.unlink_name(ino, parent, name);
        if is_dir {
            ns.dirs.remove(&ino);
        }
        drop(ns);
        {
            let pn = self.node(parent)?;
            let mut p = pn.st.lock().unwrap();
            p.mtime = t;
            p.ctime = t;
            if is_dir {
                p.nlink = p.nlink.saturating_sub(1).max(2);
            }
        }
        let dead = {
            let mut st = node.st.lock().unwrap();
            st.nlink = if is_dir { 0 } else { st.nlink.saturating_sub(1) };
            st.ctime = t;
            st.nlink == 0 && st.nlookup == 0 && st.opens == 0
        };
        if dead {
            self.maybe_drop(ino);
        }
        Ok(())
    }

    fn readdir_common(&self, _ctx: &Ctx, ino: u64, _fh: u64, offset: u64, out: &mut DirBuf) -> Result<()> {
        // Collect what to send under the namespace lock, then build entries.
        let (parent, items) = {
            let mut ns = self.ns.write().unwrap();
            self.load_dir(&mut ns, ino)?;
            let parent = ns.parent_of(ino);
            let d = &ns.dirs[&ino];
            let items: Vec<(u64, OsString, u64)> = d
                .order
                .range(offset.max(2) + 1..)
                .map(|(cookie, name)| (*cookie, name.clone(), d.entries[name].0))
                .collect();
            (parent, items)
        };
        let plus = out.is_plus();
        if offset < 1 && !add_dot(out, plus, ino, 1, ".") {
            return Ok(());
        }
        if offset < 2 && !add_dot(out, plus, parent, 2, "..") {
            return Ok(());
        }
        for (cookie, name, child) in items {
            let Ok(node) = self.node(child) else { continue };
            if plus {
                let mut st = node.st.lock().unwrap();
                let entry = Entry { attr: self.attr_of(&node, &st), generation: 0, entry_ttl: TTL, attr_ttl: TTL };
                if !out.add_plus(Some(&entry), child, cookie, dtype(node.kind), &name) {
                    break;
                }
                st.nlookup += 1;
            } else if !out.add(child, cookie, dtype(node.kind), &name) {
                break;
            }
        }
        Ok(())
    }
}

/// The xattrs of `dir/name` (or of `dir` itself when `name` is empty),
/// without PAVO's reserved ones.
fn read_xattrs(dir: std::os::fd::BorrowedFd, name: &std::ffi::CStr) -> io::Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut map = BTreeMap::new();
    for x in sys::listxattrat(dir, name)? {
        if x.starts_with(lower::RESERVED_PREFIX) {
            continue;
        }
        if let Some(v) = sys::getxattrat(dir, name, &cstr(&x)?)? {
            map.insert(x, v);
        }
    }
    Ok(map)
}

fn add_dot(out: &mut DirBuf, plus: bool, ino: u64, cookie: u64, name: &str) -> bool {
    let dt = libc::DT_DIR as u32;
    if plus { out.add_plus(None, ino, cookie, dt, OsStr::new(name)) } else { out.add(ino, cookie, dt, OsStr::new(name)) }
}
