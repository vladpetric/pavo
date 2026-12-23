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
use crate::changes::{Changes, Item};
use crate::classify::{Class, Classifier};
use crate::limits::Limits;
use crate::log::Log;
use crate::lower::{self, Lower};
use crate::memfile::{self, MemFile};
use crate::record::{Kind, Obj, Record, Time};
use crate::sys::{self, Handle, cstr};
use pavo_fuse::{Ctx, DirBuf, Entry, Errno, FileAttr, Filesystem, Opened, Result, SetAttr, Statfs, TimeSet, Timespec, Xattr};
use std::collections::{BTreeMap, HashMap, HashSet};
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

/// Where `Content::Lower` reads once the RAM copy was evicted (`evict`).
struct Backing {
    /// The lower object, or the staged copy of an ignored file.
    handle: Handle,
    /// The evicted bytes' CRCs: what is read back is checked against them.
    sums: memfile::Sums,
    /// An ignored file's copy in `.pavo/staging`; removed with the backing.
    staged: Option<Staged>,
}

/// A node open by passthrough to its memfd (DESIGN.md §12).
struct Passthrough {
    /// The kernel's backing id, released at the last close.
    id: i32,
    /// Some open could write: the memfd is in raw mode (no CRCs), and is
    /// rescanned at the last close.
    writable: bool,
    /// Adopted while open: the content is logged again at fsync and close.
    relog: bool,
}

/// A file in `.pavo/staging` that only one node uses. Recovery removes
/// any left behind, so ignored files still revert to the last spill.
struct Staged {
    lower: Arc<Lower>,
    /// None once the spill has moved it into the tree.
    name: Option<std::ffi::CString>,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            if let Ok(dir) = self.lower.open_path(lower::STAGING, libc::O_PATH | libc::O_DIRECTORY) {
                // SAFETY: valid C string and descriptor.
                unsafe { libc::unlinkat(std::os::fd::AsRawFd::as_raw_fd(&dir), name.as_ptr(), 0) };
            }
        }
    }
}

struct NodeState {
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    size: u64,
    /// st_blocks of the lower object, for content still there.
    lower_blocks: u64,
    /// The lower object's inode number when loaded (0 for objects made in
    /// this mount): what stat(2) shows, so it stays the same across mounts
    /// (git's index records it, and rehashes every file whose number moved).
    lower_ino: u64,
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
    /// The object's identity in log records.
    obj: Obj,
    /// Persistent or ephemeral, once computed (`Pavo::class_of`).
    class: Option<Class>,
    /// Ephemeral only: changed since it was loaded, so the lower copy (if
    /// any) is stale and the next spill must write it.
    eph_dirty: bool,
    /// Ephemeral only: moved since it was loaded, so its lower copy, if any,
    /// sits at the old path.
    moved: bool,
    /// The lower filesystem has (or, once writeback drains, will have) a copy
    /// of this object at its path: it was loaded from there, or created or
    /// adopted while persistent. Moving an ephemeral node ends it (`moved`).
    lower_copy: bool,
    /// Lower names of this file not loaded yet (their directories are not):
    /// while any remain, its names are not all known, so it may have a kept
    /// one and counts as persistent.
    lower_unseen: u32,
    /// The last unseen name has loaded: a persistent class may have been
    /// only for it, so `class_of` recomputes it (not the load itself, which
    /// may run inside the classifier).
    recheck_class: bool,
    /// Set when the RAM copy was evicted: where the content is now.
    backing: Option<Backing>,
    /// `Pavo::clock` at the last read or write, for choosing what to evict.
    used: u32,
    /// Open by passthrough; every open is, until the last closes. (Such an
    /// open has no FOPEN_KEEP_CACHE, so the kernel drops the inode's cached
    /// pages, and nothing caches them while it lasts.)
    pt: Option<Passthrough>,
}

pub struct Node {
    ino: u64,
    kind: Kind,
    /// The lower object as loaded; None for objects the overlay created.
    handle: Option<Handle>,
    st: Mutex<NodeState>,
    /// `Changes::epoch` when this node was last noted (`Pavo::note_ino`).
    fsm: AtomicU64,
}

#[derive(Default)]
struct Dir {
    loaded: bool,
    entries: HashMap<OsString, (u64, u64)>,
    order: BTreeMap<u64, OsString>,
    next_cookie: u64,
    /// Where a listing stops: the next cookie when the last stream started
    /// (`readdir_common`). Per directory, not per stream: the kernel opens
    /// directories without asking pavod (`opendir`).
    stream_end: Option<u64>,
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

/// One lower directory entry, read before `ns` is taken (`scan_dir`).
struct Scanned {
    name: Vec<u8>,
    st: libc::stat,
    kind: Kind,
    handle: Handle,
    obj: Obj,
    xattrs: Option<BTreeMap<Vec<u8>, Vec<u8>>>,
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

    /// The node at `path`, when every directory on the way is loaded.
    fn lookup(&self, path: &[u8]) -> Option<u64> {
        let mut ino = ROOT;
        for c in path.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
            ino = self.dirs.get(&ino)?.get(OsStr::from_bytes(c))?;
        }
        Some(ino)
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
    /// RAM-tier blocks found not to match their CRC (DESIGN.md §10).
    pub corrupt: AtomicU64,
    /// ... of which repaired from the lower copy (data or CRC).
    pub repaired: AtomicU64,
    /// ... of which could not be repaired (ignored files have no second copy).
    pub unrepairable: AtomicU64,
    pub scrubbed_blocks: AtomicU64,
    /// Files whose RAM copy was evicted, and their bytes.
    pub evicted: AtomicU64,
    pub evicted_bytes: AtomicU64,
    /// Candidates whose lower copy did not match: left in RAM.
    pub evict_mismatch: AtomicU64,
    /// Opens served by passthrough, and passthrough sessions started.
    pub pt_opens: AtomicU64,
    pub pt_sessions: AtomicU64,
}

pub struct Pavo {
    lower: Arc<Lower>,
    log: Option<Arc<Log>>,
    ns: RwLock<Ns>,
    nodes: RwLock<HashMap<u64, Arc<Node>>>,
    next_ino: AtomicU64,
    next_fh: AtomicU64,
    /// Open directory streams: where each stops (see `readdir_common`).
    id_hi: u64,
    id_lo: AtomicU64,
    limits: Limits,
    classifier: Mutex<Classifier>,
    /// Serializes changes to ignore files and the index: their own records
    /// are logged after the transitions they cause (`rules_changed`).
    rule_lock: Mutex<()>,
    /// Accept `trusted.pavo.debug.*` xattrs (tests only): flip bits, corrupt
    /// CRCs, run the scrubber, read the counters.
    debug_hooks: std::sync::atomic::AtomicBool,
    /// DESIGN.md §10.2; set before the session starts.
    integrity: Mutex<crate::integrity::Integrity>,
    /// For telling the kernel what pavod changed on its own (set once the
    /// session is mounted; absent in tests without FUSE).
    channel: std::sync::OnceLock<Arc<pavo_fuse::Channel>>,
    /// Per hash of an object id, the records logged for it (`logged_for`).
    logged: Box<[AtomicU64]>,
    /// Coarse seconds since mount, for `NodeState::used` (`tick`).
    clock: std::sync::atomic::AtomicU32,
    /// The kernel granted FUSE_PASSTHROUGH, and `-o passthrough=off` was
    /// not given.
    passthrough: std::sync::atomic::AtomicBool,
    passthrough_wanted: std::sync::atomic::AtomicBool,
    /// FUSE over io_uring unless `-o uring=off`.
    uring_wanted: std::sync::atomic::AtomicBool,
    /// What changed, for git's fsmonitor (`fsmonitor.rs`).
    changes: Changes,
    /// Nodes open by passthrough for writing: the kernel may change them at
    /// any moment without pavod seeing it, so every fsmonitor answer names
    /// them.
    pt_writers: Mutex<HashSet<u64>>,
    pub counters: Counters,
}

/// Notes changes for fsmonitor when an operation ends: after it has taken
/// effect, before its reply (DESIGN.md §11). Declared before any lock, so it
/// is dropped after them. A failed operation notes too: a path reported for
/// nothing only makes git look at it again.
struct Noting<'a> {
    fs: &'a Pavo,
    before: Vec<Vec<u8>>,
    after: Vec<(u64, OsString)>,
    ino: Option<u64>,
}

impl Drop for Noting<'_> {
    fn drop(&mut self) {
        for p in self.before.drain(..) {
            self.fs.changes.note(Item::Path(p));
        }
        if !self.after.is_empty() {
            let paths: Vec<Vec<u8>> = {
                let ns = self.fs.ns.read().unwrap();
                self.after.iter().filter_map(|(d, name)| ns.child_path(*d, name)).collect()
            };
            for p in paths {
                self.fs.changes.note(Item::Path(p));
            }
        }
        if let Some(ino) = self.ino {
            self.fs.note_ino(ino);
        }
    }
}

fn now() -> Timespec {
    Timespec::now()
}

fn later(a: Timespec, b: Timespec) -> Timespec {
    if (b.sec, b.nsec) > (a.sec, a.nsec) { b } else { a }
}

/// Size and times of a node open by passthrough (`Pavo::pt_view`).
struct PtView {
    size: u64,
    mtime: Timespec,
    ctime: Timespec,
}

/// How long the kernel may cache a node's attributes: not at all while it
/// is open by passthrough, whose writes (mmap ones above all) change size
/// and times without telling the kernel's FUSE inode.
fn attr_ttl(st: &NodeState) -> Duration {
    if st.pt.is_some() { Duration::ZERO } else { TTL }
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
        // Ignore rules apply when the lower root is a git work tree.
        let git_repo = sys::fstatat(lower.root(), c".git", libc::AT_SYMLINK_NOFOLLOW).is_ok();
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
            classifier: Mutex::new(Classifier::new(git_repo)),
            rule_lock: Mutex::new(()),
            debug_hooks: std::sync::atomic::AtomicBool::new(false),
            integrity: Mutex::new(crate::integrity::Integrity::Serve),
            channel: std::sync::OnceLock::new(),
            logged: (0..4096).map(|_| AtomicU64::new(0)).collect(),
            clock: std::sync::atomic::AtomicU32::new(0),
            passthrough: std::sync::atomic::AtomicBool::new(false),
            passthrough_wanted: std::sync::atomic::AtomicBool::new(true),
            uring_wanted: std::sync::atomic::AtomicBool::new(true),
            changes: Changes::new(),
            pt_writers: Mutex::new(HashSet::new()),
            counters: Counters::default(),
        };
        let mut rst = Self::state_from_stat(&st, Kind::Dir, Obj { id: 0, base: true });
        rst.class = Some(Class::Persistent);
        let root = Node { ino: ROOT, kind: Kind::Dir, handle: Some(root_handle), st: Mutex::new(rst), fsm: AtomicU64::new(u64::MAX) };
        fs.nodes.write().unwrap().insert(ROOT, Arc::new(root));
        fs.ns.write().unwrap().dirs.insert(ROOT, Dir::default());
        Ok(fs)
    }

    fn state_from_stat(st: &libc::stat, kind: Kind, obj: Obj) -> NodeState {
        NodeState {
            mode: st.st_mode,
            uid: st.st_uid,
            gid: st.st_gid,
            nlink: st.st_nlink as u32,
            size: st.st_size as u64,
            lower_blocks: st.st_blocks as u64,
            lower_ino: st.st_ino,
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
            obj,
            class: None,
            eph_dirty: false,
            moved: false,
            lower_copy: true,
            lower_unseen: 0,
            recheck_class: false,
            backing: None,
            used: 0,
            pt: None,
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

    /// Logs records in order, as one atomic group unless they carry a lot of
    /// data (adopting a large file), in which case as several.
    fn log_records(&self, recs: Vec<Record>) -> Result<()> {
        let mut group = Vec::new();
        let mut bytes = 0u64;
        for r in recs {
            bytes += r.space_cost();
            group.push(r);
            if bytes >= 32 << 20 {
                self.log_group(std::mem::take(&mut group))?;
                bytes = 0;
            }
        }
        if !group.is_empty() {
            self.log_group(group)?;
        }
        Ok(())
    }

    /// Logs now, or defers when the operation changes an ignore file or the
    /// index (see `rules_changed`).
    fn emit(&self, deferred: &mut Option<Vec<Record>>, recs: Vec<Record>) -> Result<()> {
        match deferred {
            Some(d) => {
                d.extend(recs);
                Ok(())
            }
            None => self.log_group(recs),
        }
    }

    /// The path of `ino` when it is an ignore file or the index.
    fn rule_path(&self, ino: u64) -> Option<Vec<u8>> {
        let ns = self.ns.read().unwrap();
        ns.path_of(ino).filter(|p| Classifier::is_rule_file(p) || Classifier::is_index(p))
    }

    /// Ignore files or the index changed (at `paths`, as `trigger` records).
    /// Classes are recomputed and the transitions logged *before* the
    /// trigger: a crash that keeps the new rules then keeps the files they
    /// newly protect, and one that loses the trigger leaves those files
    /// ignored, so stale lower copies of them never count. Only the subtree
    /// a `.gitignore` governs is walked; `.git/info/exclude` governs
    /// everything. (A checkout that rewrote 77 of the kernel's `.gitignore`
    /// files walked all 80k loaded nodes for each: 31 s instead of 4.) For
    /// the index, only the paths that entered or left it, or became or
    /// stopped being directories above tracked files, are walked: git
    /// rewrites the index on most commands, mostly with the same paths, and
    /// walking everything cost 65 ms of each 9 MB index write on the Linux
    /// tree.
    fn rules_changed(&self, ns: &mut Ns, paths: &[&[u8]], trigger: Vec<Record>) -> Result<()> {
        // Subtrees whose rules changed: their tops keep their own class.
        let mut tops = Vec::new();
        // Nodes whose tracked state changed: their own class may change too.
        let mut moved = Vec::new();
        {
            let mut cl = self.classifier.lock().unwrap();
            for &path in paths {
                if Classifier::is_rule_file(path) {
                    let scope = Classifier::rule_scope(path);
                    cl.invalidate_rules_under(scope);
                    tops.push(ns.lookup(scope).unwrap_or(ROOT));
                }
                if Classifier::is_index(path) && cl.enabled() {
                    match cl.reload_index(&mut |p| self.read_overlay(ns, p)) {
                        // Paths not loaded have no node to change.
                        Some(changed) => moved.extend(changed.iter().filter_map(|(p, _)| ns.lookup(p))),
                        None => tops.push(ROOT),
                    }
                }
            }
        }
        if tops.contains(&ROOT) {
            tops = vec![ROOT];
            moved.clear();
        }
        tops.sort_unstable();
        tops.dedup();
        // A changed node inside another's subtree is walked with it.
        moved.sort_unstable();
        moved.dedup();
        let covers: HashSet<u64> = tops.iter().chain(moved.iter()).copied().collect();
        let walk: Vec<u64> = moved
            .iter()
            .copied()
            .filter(|&i| {
                let mut a = i;
                while a != ROOT {
                    a = ns.parent_of(a);
                    if covers.contains(&a) {
                        return false;
                    }
                }
                true
            })
            .collect();
        let mut post = Vec::new();
        for top in tops {
            // The directory's own class does not depend on the rules below
            // it, so its current class is the old one its unclassified
            // children inherit.
            let inherited = if top == ROOT { None } else { Some(self.class_of(ns, top)?) };
            post.extend(self.reclassify_from(ns, top, inherited)?);
        }
        for ino in walk {
            // Its parent's class did not change (else the parent would be
            // walked instead), so that is the old class an unclassified
            // node had.
            let parent = ns.parent_of(ino);
            let inherited = Some(self.class_of(ns, parent)?);
            post.extend(self.reclassify_from(ns, ino, inherited)?);
        }
        self.log_records(post)?;
        if !trigger.is_empty() {
            self.log_group(trigger)?;
        }
        Ok(())
    }

    /// Logs records that recovery must keep all or none of.
    fn log_group(&self, recs: Vec<Record>) -> Result<()> {
        if let Some(log) = &self.log {
            let objs: Vec<Obj> = recs.iter().flat_map(|r| r.objs()).flatten().collect();
            log.append_group(recs).map_err(|e| {
                log::error!("log append: {e}");
                Errno::EIO
            })?;
            // After the append: a count eviction sees is in the log already.
            for o in objs {
                self.logged_for(o).fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Records logged for objects hashing like `o` (`evict`).
    fn logged_for(&self, o: Obj) -> &AtomicU64 {
        let h = (o.id as u64 ^ (o.id >> 64) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        &self.logged[(h >> 52) as usize % self.logged.len()]
    }

    /// Fails with ENOSPC unless the lower filesystem can take `bytes` more,
    /// on top of what queued records will consume and a safety margin. Only
    /// persistent data counts: ignored files reach the lower filesystem at a
    /// spill, not through writeback.
    /// Lower space held back from writers: queued records will take it, and
    /// a margin keeps writeback from ever meeting a full disk.
    fn held_back(&self, s: &libc::statvfs) -> u64 {
        let Some(log) = &self.log else { return 0 };
        let unit = s.f_frsize.max(1) as u64;
        log.pending_space() + (s.f_blocks as u64 * unit / 100).max(64 << 20)
    }

    fn reserve(&self, bytes: u64) -> Result<()> {
        if self.log.is_none() {
            return Ok(());
        }
        let s = self.lower.statfs()?;
        let free = s.f_bavail as u64 * s.f_frsize.max(1) as u64;
        if self.held_back(&s) + bytes > free {
            return Err(err(libc::ENOSPC));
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
        let (mut size, mut mtime, mut ctime) = (st.size, st.mtime, st.ctime);
        if let Some(v) = Self::pt_view(st) {
            (size, mtime, ctime) = (v.size, v.mtime, v.ctime);
        }
        FileAttr {
            ino: node.ino,
            stat_ino: Self::stat_ino(node.ino, st),
            size,
            blocks,
            atime: st.atime,
            mtime,
            ctime,
            mode: st.mode,
            nlink: st.nlink,
            uid: st.uid,
            gid: st.gid,
            rdev: st.rdev,
            blksize: 4096,
        }
    }

    /// The inode number stat(2) and readdir show. Made in this mount: one no
    /// lower inode has (ext4's are 32-bit), until a later mount loads the
    /// written-back object.
    fn stat_ino(ino: u64, st: &NodeState) -> u64 {
        if st.lower_ino != 0 { st.lower_ino } else { (1 << 62) | ino }
    }

    fn shown_ino(&self, ino: u64) -> u64 {
        self.node(ino).map_or(ino, |n| Self::stat_ino(ino, &n.st.lock().unwrap()))
    }

    /// While open by passthrough: size and times as the memfd has them.
    /// Its mtime was set to the node's at the first open, so any write moves
    /// it; ctime then counts too.
    fn pt_view(st: &NodeState) -> Option<PtView> {
        st.pt.as_ref()?;
        let Content::Mem(m) = &st.content else { return None };
        let f = sys::fstat(m.fd()?).ok()?;
        let mtime = stat_time(f.st_mtime, f.st_mtime_nsec);
        let written = mtime != st.mtime;
        let ctime = if written { later(st.ctime, stat_time(f.st_ctime, f.st_ctime_nsec)) } else { st.ctime };
        Some(PtView { size: f.st_size as u64, mtime, ctime })
    }

    /// Takes over size and times from the memfd. Cheap: before anything
    /// that uses a passthrough node's size or changes its content.
    fn pt_sync(st: &mut NodeState) {
        if let Some(v) = Self::pt_view(st) {
            st.size = v.size;
            st.mtime = v.mtime;
            st.ctime = v.ctime;
        }
    }

    /// As `pt_sync`, and the content verified again: the memfd rescanned
    /// for new CRCs (then raw again while writers remain). Before anything
    /// that hands the content on: adoption, relogging, the spill.
    /// A change the mtime does not show (an mmap write to a page a read
    /// fault had mapped writable) still stamps the times.
    /// `last`: the last close, after which no writer remains.
    fn pt_verify(&self, node: &Node, st: &mut NodeState, last: bool) -> Result<()> {
        let moved = Self::pt_view(st).is_some_and(|v| v.mtime != st.mtime);
        Self::pt_sync(st);
        let still_writable = !last && st.pt.as_ref().is_some_and(|p| p.writable);
        let Content::Mem(m) = &mut st.content else { return Ok(()) };
        if !m.is_raw() {
            return Ok(());
        }
        let fail = |e: io::Error| {
            log::error!("inode {}: rescanning its memfd: {e}", node.ino);
            Errno::from(e)
        };
        let changed = m.rescan().map_err(fail)?;
        if still_writable {
            m.set_raw().map_err(fail)?;
        }
        if changed && !moved {
            let t = now();
            st.mtime = t;
            st.ctime = t;
            if let Content::Mem(m) = &st.content {
                if let Some(fd) = m.fd() {
                    sys::utimensat(fd, c"", None, Some((t.sec, t.nsec))).map_err(fail)?;
                }
            }
        }
        st.eph_dirty |= changed && st.class == Some(Class::Ephemeral);
        Ok(())
    }

    /// An Entry reply for `node`; counts the kernel's new reference.
    fn entry(&self, node: &Node, st: &mut NodeState) -> Entry {
        st.nlookup += 1;
        Entry { attr: self.attr_of(node, st), generation: 0, entry_ttl: TTL, attr_ttl: attr_ttl(st) }
    }

    /// Makes sure `dir`'s entries are in memory.
    fn load_dir(&self, ns: &mut Ns, dir: u64) -> Result<()> {
        if ns.dirs.get(&dir).is_some_and(|d| d.loaded) {
            return Ok(());
        }
        let scanned = self.scan_dir(dir)?;
        self.install_dir(ns, dir, scanned)
    }

    /// Loads `dir` if it is not yet, doing the lower filesystem's I/O
    /// before taking `ns`, so that loads of different directories run in
    /// parallel (git status looks up every file from many threads). Nothing
    /// changes an unloaded directory in the lower filesystem meanwhile:
    /// writeback only touches what the overlay has loaded. Caller holds no
    /// locks.
    fn prefetch_dir(&self, dir: u64) -> Result<()> {
        if self.ns.read().unwrap().dirs.get(&dir).is_none_or(|d| d.loaded) {
            return Ok(());
        }
        let scanned = self.scan_dir(dir)?;
        let mut ns = self.ns.write().unwrap();
        self.install_dir(&mut ns, dir, scanned)
    }

    /// Reads a directory's entries from the lower filesystem; None when it
    /// has no lower copy. Takes no locks but the node's.
    fn scan_dir(&self, dir: u64) -> Result<Option<Vec<Scanned>>> {
        let node = self.node(dir)?;
        if node.kind != Kind::Dir {
            return Err(err(libc::ENOTDIR));
        }
        let Some(handle) = &node.handle else { return Ok(None) };
        let fd = self.lower.open_handle(handle, libc::O_RDONLY | libc::O_DIRECTORY)?;
        let mut out = Vec::new();
        for e in sys::read_dir(fd.as_fd())? {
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
            let handle = sys::name_to_handle(fd.as_fd(), &name, 0)?;
            let obj = match Lower::get_id(fd.as_fd(), &name) {
                Ok(Some(id)) => Obj { id, base: false },
                Ok(None) => Obj { base: true, ..self.new_obj() },
                Err(e) => return Err(e.into()),
            };
            // These cannot be opened later, so read their xattrs now.
            let xattrs = if matches!(kind, Kind::File | Kind::Dir) { None } else { Some(read_xattrs(fd.as_fd(), &name)?) };
            out.push(Scanned { name: e.name, st, kind, handle, obj, xattrs });
        }
        Ok(Some(out))
    }

    /// Makes `dir`'s scanned entries nodes, unless another load came first.
    fn install_dir(&self, ns: &mut Ns, dir: u64, scanned: Option<Vec<Scanned>>) -> Result<()> {
        if ns.dirs.get(&dir).is_some_and(|d| d.loaded) {
            return Ok(());
        }
        let node = self.node(dir)?;
        let Some(scanned) = scanned else {
            ns.dirs.entry(dir).or_default().loaded = true;
            return Ok(());
        };
        let mut subdirs = 0u32;
        let mut loaded: Vec<(OsString, u64)> = Vec::new();
        for Scanned { name, st, kind, handle, obj, xattrs } in scanned {
            if kind == Kind::Dir {
                subdirs += 1;
            }
            let osname = OsString::from_vec(name);
            if kind != Kind::Dir && st.st_nlink > 1 {
                let key = (st.st_dev, st.st_ino);
                if let Some(&ino) = ns.hardlinks.get(&key) {
                    // Not under the nodes lock: classifying below may load nodes.
                    let existing = self.nodes.read().unwrap().get(&ino).cloned();
                    if let Some(existing) = existing {
                        if existing.handle.as_ref() == Some(&handle) {
                            let mut est = existing.st.lock().unwrap();
                            est.lower_unseen = est.lower_unseen.saturating_sub(1);
                            if est.lower_unseen == 0 && est.class == Some(Class::Persistent) {
                                est.recheck_class = true;
                            }
                            drop(est);
                            ns.links.entry(ino).or_default().push((dir, osname.clone()));
                            loaded.push((osname, ino));
                            continue;
                        }
                    }
                }
            }
            let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
            let mut nst = Self::state_from_stat(&st, kind, obj);
            nst.xattrs = xattrs;
            if kind == Kind::Dir {
                // Recomputed from entries when it loads; trust the lower fs
                // until then, but never report less than 2.
                nst.nlink = nst.nlink.max(2);
            } else {
                nst.lower_unseen = (st.st_nlink as u32).saturating_sub(1);
            }
            let node = Node { ino, kind, handle: Some(handle), st: Mutex::new(nst), fsm: AtomicU64::new(u64::MAX) };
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
        let class = self.classify_path(ns, &path, kind == Kind::Dir);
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
            lower_ino: 0,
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
            obj,
            class: Some(class),
            eph_dirty: class == Class::Ephemeral,
            moved: false,
            lower_copy: class == Class::Persistent,
            lower_unseen: 0,
            recheck_class: false,
            backing: None,
            used: 0,
            pt: None,
        };
        if class == Class::Persistent {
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
        }
        let node = Arc::new(Node { ino, kind, handle: None, st: Mutex::new(st), fsm: AtomicU64::new(u64::MAX) });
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

    /// Reads a regular file of the overlay by path, for the classifier
    /// (.gitignore files, .git/info/exclude, .git/index).
    fn read_overlay(&self, ns: &mut Ns, path: &[u8]) -> Option<Vec<u8>> {
        const MAX: u64 = 512 << 20;
        let mut ino = ROOT;
        for comp in path.split(|&b| b == b'/') {
            ino = self.loaded_dir(ns, ino).ok()?.get(OsStr::from_bytes(comp))?;
        }
        let node = self.node(ino).ok()?;
        if node.kind != Kind::File {
            return None;
        }
        let mut st = node.st.lock().unwrap();
        self.pt_verify(&node, &mut st, false).ok()?;
        let size = st.size.min(MAX);
        let mut out = Vec::with_capacity(size as usize);
        match &st.content {
            Content::Mem(m) => m.read(0, size as u32, &mut out).ok()?,
            Content::Lower => {
                let fd = self.lower_fd(&node, &mut st).ok()?;
                out.resize(size as usize, 0);
                let n = sys::pread(fd.as_fd(), &mut out, 0).ok()?;
                out.truncate(n);
            }
            Content::None => return None,
        }
        Some(out)
    }

    /// The class of a path (DESIGN.md §7). Caller holds `ns` for writing and
    /// no node's `st`.
    fn classify_path(&self, ns: &mut Ns, path: &[u8], is_dir: bool) -> Class {
        if path.is_empty() {
            return Class::Persistent;
        }
        let mut cl = self.classifier.lock().unwrap();
        if !cl.enabled() {
            return Class::Persistent;
        }
        cl.classify(path, is_dir, &mut |p| self.read_overlay(ns, p))
    }

    /// The class of a node, computed and cached on first use. A node without
    /// a name (unlinked) is never logged again, so its class does not matter.
    fn class_of(&self, ns: &mut Ns, ino: u64) -> Result<Class> {
        let node = self.node(ino)?;
        let recheck = {
            let mut st = node.st.lock().unwrap();
            match st.class {
                Some(_) if st.recheck_class => {
                    st.recheck_class = false;
                    true
                }
                Some(c) => return Ok(c),
                None => false,
            }
        };
        if recheck {
            if self.classify_node(ns, ino, false, None) == Class::Ephemeral {
                // Persistent only for names unseen until now, all ignored:
                // as a rule change would leave it (see reclassify).
                let multi = ns.links.get(&ino).is_some_and(|l| l.len() > 1);
                let mut st = node.st.lock().unwrap();
                st.class = Some(Class::Ephemeral);
                st.eph_dirty = multi;
                st.moved = multi;
                return Ok(Class::Ephemeral);
            }
            return Ok(Class::Persistent);
        }
        let c = self.classify_node(ns, ino, node.kind == Kind::Dir, None);
        node.st.lock().unwrap().class = Some(c);
        Ok(c)
    }

    /// The first name of a node that git does not ignore.
    fn persistent_name(&self, ns: &mut Ns, ino: u64) -> Option<Vec<u8>> {
        let paths: Vec<Vec<u8>> = ns
            .links
            .get(&ino)
            .map(|l| l.iter().filter_map(|(p, n)| ns.child_path(*p, n)).collect())
            .unwrap_or_default();
        let is_dir = self.node(ino).ok()?.kind == Kind::Dir;
        paths.into_iter().find(|p| self.classify_path(ns, p, is_dir) == Class::Persistent)
    }

    /// A node's class from all its names (as they are, or with `extra` added):
    /// a file with any name git does not ignore is persistent.
    ///
    /// Also puts the node's kept names first: log records name a file by its
    /// first name (`Ns::path_of`), which must be one the lower filesystem has.
    fn classify_node(&self, ns: &mut Ns, ino: u64, is_dir: bool, extra: Option<&[u8]>) -> Class {
        if ino == ROOT {
            return Class::Persistent;
        }
        let links: Vec<(u64, OsString)> = ns.links.get(&ino).cloned().unwrap_or_default();
        let mut kept = Vec::new();
        let mut ignored = Vec::new();
        for (p, n) in links {
            let Some(path) = ns.child_path(p, &n) else { continue };
            if self.classify_path(ns, &path, is_dir) == Class::Persistent {
                kept.push((p, n));
            } else {
                ignored.push((p, n));
            }
        }
        // Names in directories not loaded yet may be kept ones.
        let unseen = !is_dir && self.node(ino).is_ok_and(|n| n.st.lock().unwrap().lower_unseen > 0);
        let any_kept = !kept.is_empty() || unseen;
        if extra.is_none() && !kept.is_empty() && !ignored.is_empty() {
            kept.extend(ignored);
            ns.links.insert(ino, kept);
        }
        if any_kept {
            return Class::Persistent;
        }
        match extra {
            Some(e) => self.classify_path(ns, e, is_dir),
            None if ns.links.get(&ino).is_none_or(|l| l.is_empty()) => Class::Persistent,
            None => Class::Ephemeral,
        }
    }

    /// `class_of` for operations that hold only a read lock on `ns`: the
    /// class is cached first, under a write lock if need be.
    fn ensure_class(&self, ino: u64) -> Result<()> {
        {
            let node = self.node(ino)?;
            let st = node.st.lock().unwrap();
            if st.class.is_some() && !st.recheck_class {
                return Ok(());
            }
        }
        let mut ns = self.ns.write().unwrap();
        self.class_of(&mut ns, ino).map(|_| ())
    }

    /// Moves a file's content into the RAM tier (keeping the first `keep`
    /// bytes) if it is still in the lower filesystem.
    fn copy_up(&self, node: &Node, st: &mut NodeState, keep: u64) -> Result<()> {
        if let Content::Lower = st.content {
            let keep = keep.min(st.size);
            let mem = if keep == 0 {
                MemFile::new()?
            } else if st.backing.is_some() {
                // Whole blocks, to check them; then cut to `keep`.
                let fd = self.lower_fd(node, st)?;
                let sums = &st.backing.as_ref().unwrap().sums;
                let mut m =
                    MemFile::copy_checked(fd.as_fd(), sums.size(), Some(sums)).map_err(|e| self.mem_err(node.ino, e))?;
                m.truncate(keep).map_err(|e| self.mem_err(node.ino, e))?;
                m
            } else {
                let fd = self.lower_fd(node, st)?;
                MemFile::copy_from(fd.as_fd(), keep)?
            };
            st.content = Content::Mem(mem);
            st.lower_fd = None;
            st.backing = None;
        }
        Ok(())
    }

    /// Keeps a descriptor to the lower content of an open file that is
    /// losing a name: the lower object may go once writeback applies that.
    fn pin_lower(&self, node: &Node, st: &mut NodeState) -> Result<()> {
        if node.kind == Kind::File && st.opens > 0 && matches!(st.content, Content::Lower) {
            self.lower_fd(node, st)?;
        }
        Ok(())
    }

    fn lower_fd(&self, node: &Node, st: &mut NodeState) -> Result<Arc<OwnedFd>> {
        if let Some(fd) = &st.lower_fd {
            return Ok(fd.clone());
        }
        let h = st.backing.as_ref().map(|b| &b.handle).or(node.handle.as_ref()).ok_or(Errno::EIO)?;
        let fd = Arc::new(self.lower.open_handle(h, libc::O_RDONLY)?);
        if st.opens > 0 {
            st.lower_fd = Some(fd.clone());
        }
        Ok(fd)
    }

    /// For RAM-tier errors on paths that do not repair: a corrupt block is
    /// counted and reported as EIO.
    fn mem_err(&self, ino: u64, e: memfile::Error) -> Errno {
        match e {
            memfile::Error::Io(e) => e.into(),
            memfile::Error::Corrupt(c) => {
                self.counters.corrupt.fetch_add(1, Ordering::Relaxed);
                self.counters.unrepairable.fetch_add(1, Ordering::Relaxed);
                log::error!("inode {ino}: block {} failed its CRC check", c.block);
                Errno::EIO
            }
        }
    }

    pub fn enable_debug_hooks(&self) {
        self.debug_hooks.store(true, Ordering::Relaxed);
    }

    /// Tests only, before anything is classified: every file is ignored.
    pub fn set_test_ignore_all(&self) {
        self.classifier.lock().unwrap().ignore_everything();
    }

    /// Before the session starts: `-o uring=off` (DESIGN.md §12).
    pub fn set_uring(&self, on: bool) {
        self.uring_wanted.store(on, Ordering::Relaxed);
    }

    /// Before the session starts: `-o passthrough=off` (DESIGN.md §12).
    pub fn changes(&self) -> &Changes {
        &self.changes
    }

    /// A guard that notes, when the operation ends, the names given as
    /// they were before it (`before`) and as they are after it (`after`).
    fn noting(&self, before: &[(u64, &OsStr)], after: &[(u64, &OsStr)]) -> Noting<'_> {
        let mut n = Noting { fs: self, before: Vec::new(), after: Vec::new(), ino: None };
        if self.changes.enabled() {
            let ns = self.ns.read().unwrap();
            n.before = before.iter().filter_map(|&(d, name)| ns.child_path(d, name)).collect();
            n.after = after.iter().map(|&(d, name)| (d, name.to_os_string())).collect();
        }
        n
    }

    /// A guard that notes, when the operation ends, that `ino`'s data or
    /// attributes changed.
    fn noting_ino(&self, ino: u64) -> Noting<'_> {
        Noting { fs: self, before: Vec::new(), after: Vec::new(), ino: Some(ino) }
    }

    /// Notes a file's change once per query epoch: later writes before the
    /// next query are already covered.
    fn note_ino(&self, ino: u64) {
        if !self.changes.enabled() {
            return;
        }
        let Ok(node) = self.node(ino) else { return };
        if node.kind != Kind::Dir {
            self.changes.note_once(&node.fsm, Item::Ino(ino));
        }
    }

    /// The answer to a fsmonitor query after `token` (`fsmonitor.rs`): the
    /// new token and NUL, then "/" and NUL (assume everything changed) or
    /// each changed path and NUL.
    pub fn fsmonitor_answer(&self, token: &[u8]) -> Vec<u8> {
        let a = self.changes.since(token);
        let mut out = a.token.into_bytes();
        out.push(0);
        let Some(mut items) = a.items else {
            out.extend_from_slice(b"/\0");
            return out;
        };
        let writers: Vec<u64> = self.pt_writers.lock().unwrap().iter().copied().collect();
        items.extend(writers.into_iter().map(Item::Ino));
        let ns = self.ns.read().unwrap();
        // A changed file with names in directories not loaded yet cannot be
        // named in full, and git, trusting the answer, would never look
        // there to load them.
        let unseen = |ino: u64| self.nodes.read().unwrap().get(&ino).is_some_and(|n| n.st.lock().unwrap().lower_unseen > 0);
        if items.iter().any(|it| matches!(it, Item::Ino(ino) if unseen(*ino))) {
            out.extend_from_slice(b"/\0");
            return out;
        }
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut add = |p: Vec<u8>, out: &mut Vec<u8>| {
            if !p.is_empty() && !crate::changes::in_git_dir(&p) && seen.insert(p.clone()) {
                out.extend_from_slice(&p);
                out.push(0);
            }
        };
        for it in items {
            match it {
                Item::Path(p) => add(p, &mut out),
                Item::Ino(ino) => {
                    for (d, name) in ns.links.get(&ino).map(|l| l.as_slice()).unwrap_or(&[]) {
                        if let Some(p) = ns.child_path(*d, name) {
                            add(p, &mut out);
                        }
                    }
                }
            }
        }
        out
    }

    pub fn set_passthrough(&self, on: bool) {
        self.passthrough_wanted.store(on, Ordering::Relaxed);
    }

    /// Before the session starts: INIT negotiates by it.
    pub fn set_integrity(&self, level: crate::integrity::Integrity) {
        *self.integrity.lock().unwrap() = level;
    }

    pub fn integrity(&self) -> crate::integrity::Integrity {
        *self.integrity.lock().unwrap()
    }

    pub fn set_channel(&self, ch: Arc<pavo_fuse::Channel>) {
        let _ = self.channel.set(ch);
    }

    /// Repairs a RAM-tier block that failed its CRC (DESIGN.md §10.4), from
    /// the lower copy of a persistent file once writeback has applied every
    /// record for it. True when the block is good again. Takes no locks on
    /// entry; the caller retries its operation.
    fn repair_block(&self, ino: u64, block: u64) -> Result<bool> {
        self.counters.corrupt.fetch_add(1, Ordering::Relaxed);
        log::error!("inode {ino}: block {block} failed its CRC check; repairing");
        let node = self.node(ino)?;
        for _ in 0..3 {
            let (path, class) = {
                let ns = self.ns.read().unwrap();
                let class = node.st.lock().unwrap().class;
                (ns.path_of(ino), class)
            };
            if class == Some(Class::Ephemeral) {
                break; // an ignored file has no second copy
            }
            let Some(path) = path.filter(|p| !p.is_empty()) else { break };
            if let Some(log) = &self.log {
                log.wait_applied(log.head()).map_err(|_| Errno::EIO)?;
            }
            let mut lower = [0u8; memfile::BLOCK as usize];
            match self.lower.open_path(&path, libc::O_RDONLY | libc::O_NOFOLLOW) {
                Ok(fd) => {
                    let n = sys::pread(fd.as_fd(), &mut lower, block * memfile::BLOCK)?;
                    lower[n..].fill(0);
                }
                Err(_) => break,
            }
            let mut st = node.st.lock().unwrap();
            let Content::Mem(m) = &mut st.content else { return Ok(true) };
            let Some(expect) = m.block_crc(block) else { return Ok(true) };
            let ram = m.raw_block(block)?;
            if memfile::crc(&ram) == expect {
                return Ok(true); // rewritten meanwhile
            }
            if memfile::crc(&lower) == expect {
                m.put_block(block, &lower)?;
                self.counters.repaired.fetch_add(1, Ordering::Relaxed);
                log::warn!("inode {ino}: block {block} repaired from the lower copy");
                return Ok(true);
            }
            if ram == lower {
                m.set_block_crc(block, &ram);
                self.counters.repaired.fetch_add(1, Ordering::Relaxed);
                log::warn!("inode {ino}: block {block}: its CRC was the corrupt part; fixed");
                return Ok(true);
            }
            // The file changed after we waited; try again.
        }
        self.counters.unrepairable.fetch_add(1, Ordering::Relaxed);
        log::error!("inode {ino}: block {block} cannot be repaired");
        Ok(false)
    }

    /// Verifies every RAM-tier block, repairing what it can, at no more than
    /// `rate` bytes per second. Returns the number of blocks checked.
    pub fn scrub(&self, rate: u64) -> u64 {
        let nodes: Vec<Arc<Node>> = self.nodes.read().unwrap().values().cloned().collect();
        let start = std::time::Instant::now();
        let mut checked = 0u64;
        for node in nodes {
            let bad = {
                let st = node.st.lock().unwrap();
                let Content::Mem(m) = &st.content else { continue };
                if st.pt.is_some() {
                    continue; // the kernel may be changing the bytes
                }
                checked += m.allocated() / memfile::BLOCK;
                m.scrub().unwrap_or_default()
            };
            for c in bad {
                let _ = self.repair_block(node.ino, c.block);
            }
            if rate > 0 {
                let due = std::time::Duration::from_secs_f64((checked * memfile::BLOCK) as f64 / rate as f64);
                if let Some(wait) = due.checked_sub(start.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
        }
        self.counters.scrubbed_blocks.fetch_add(checked, Ordering::Relaxed);
        checked
    }

    /// Advances the coarse clock `NodeState::used` reads (about every second).
    pub fn tick(&self) {
        self.clock.fetch_add(1, Ordering::Relaxed);
    }

    /// Frees RAM-tier bytes, coldest files first, until about `want` bytes
    /// are gone (DESIGN.md §6.4). Files open, or used in the last `min_idle`
    /// ticks, stay, and so do ignore files and the index. Waits up to `wait`
    /// for writeback to catch up. Returns the bytes freed.
    ///
    /// - An ignored file is copied to `.pavo/staging`, which nothing else
    ///   touches and recovery empties: after a crash ignored files still
    ///   revert to the last spill.
    /// - A persistent file is dropped once writeback has applied every
    ///   record logged for it before a snapshot, nothing was logged for it
    ///   since, and its lower copy matches its CRCs. Reads then go to that
    ///   copy, checked against the CRCs kept in RAM.
    pub fn evict(&self, want: u64, min_idle: u32, wait: Duration) -> u64 {
        let now = self.clock.load(Ordering::Relaxed);
        let nodes: Vec<Arc<Node>> = self.nodes.read().unwrap().values().filter(|n| n.kind == Kind::File).cloned().collect();
        let mut cands: Vec<(u32, Arc<Node>)> = Vec::new();
        for node in nodes {
            let st = node.st.lock().unwrap();
            if st.opens == 0 && now.saturating_sub(st.used) >= min_idle {
                if let Content::Mem(m) = &st.content {
                    if m.resident() > 0 {
                        cands.push((st.used, node.clone()));
                    }
                }
            }
        }
        cands.sort_by_key(|c| c.0);
        struct Snap {
            node: Arc<Node>,
            path: Vec<u8>,
            version: u64,
            logged: u64,
            head: u64,
            bytes: u64,
        }
        let mut freed = 0u64;
        let mut snaps: Vec<Snap> = Vec::new();
        for (_, node) in cands {
            if freed >= want {
                break;
            }
            let ns = self.ns.read().unwrap();
            let Some(path) = ns.path_of(node.ino) else { continue };
            if Classifier::is_rule_file(&path) || Classifier::is_index(&path) {
                continue;
            }
            let one_name = ns.links.get(&node.ino).is_some_and(|l| l.len() == 1);
            let mut st = node.st.lock().unwrap();
            drop(ns);
            let Content::Mem(m) = &st.content else { continue };
            let bytes = m.resident();
            if st.opens > 0 || st.nlink == 0 || bytes == 0 {
                continue;
            }
            match (st.class, &self.log) {
                (Some(Class::Ephemeral), _) => match self.stage(&node, &mut st) {
                    Ok(()) => freed += bytes,
                    Err(e) => log::warn!("evict: staging {}: {e}", String::from_utf8_lossy(&path)),
                },
                // One name, and all of the lower ones known: the lower copy
                // is at `path` once writeback catches up.
                (Some(Class::Persistent), Some(log)) if one_name && st.lower_unseen == 0 && st.nlink == 1 => {
                    let (version, logged) = (m.version(), self.logged_for(st.obj).load(Ordering::Relaxed));
                    // Under `st`: everything logged for the state seen is
                    // before the head (changes log before releasing it).
                    snaps.push(Snap { node: node.clone(), path, version, logged, head: log.head(), bytes });
                    freed += bytes;
                }
                _ => {}
            }
        }
        let Some(log) = &self.log else { return freed };
        if snaps.is_empty() {
            return freed;
        }
        let head = snaps.iter().map(|s| s.head).max().unwrap();
        let deadline = std::time::Instant::now() + wait;
        while log.applied_lsn() < head && std::time::Instant::now() < deadline && !log.failed() {
            log.kick();
            std::thread::sleep(Duration::from_millis(5));
        }
        // Check each lower copy against the RAM one.
        let mut ready: Vec<(Snap, Handle, u64)> = Vec::new();
        for snap in snaps {
            let checked = if log.applied_lsn() < snap.head {
                None
            } else {
                let mut st = snap.node.st.lock().unwrap();
                match self.lower_matches(&snap.node, &snap.path, snap.version, &mut st) {
                    Ok(r) => r,
                    Err(e) => {
                        log::warn!("evict: {}: {e}", String::from_utf8_lossy(&snap.path));
                        None
                    }
                }
            };
            match checked {
                Some((h, blocks)) => ready.push((snap, h, blocks)),
                None => freed -= snap.bytes,
            }
        }
        // Drop the RAM copies with no operation in flight (all of them log
        // under `ns` or the rule lock): nothing logged since the snapshot.
        let _rules = self.rule_lock.lock().unwrap();
        let _ns = self.ns.write().unwrap();
        for (snap, handle, blocks) in ready {
            let mut st = snap.node.st.lock().unwrap();
            let same = matches!(&st.content, Content::Mem(m) if m.version() == snap.version);
            if !same
                || st.opens > 0
                || st.nlink != 1
                || st.class != Some(Class::Persistent)
                || self.logged_for(st.obj).load(Ordering::Relaxed) != snap.logged
            {
                freed -= snap.bytes;
                continue;
            }
            let Content::Mem(m) = std::mem::replace(&mut st.content, Content::Lower) else { unreachable!() };
            st.backing = Some(Backing { handle, sums: m.into_sums(), staged: None });
            st.lower_blocks = blocks;
            self.counters.evicted.fetch_add(1, Ordering::Relaxed);
            self.counters.evicted_bytes.fetch_add(snap.bytes, Ordering::Relaxed);
        }
        freed
    }

    /// Whether the lower object at `path` is `node` with the content of
    /// RAM `version`: its handle and st_blocks if so. Loads the xattrs from
    /// it if they never were (the node's own handle may be gone). Caller
    /// holds `st`.
    fn lower_matches(&self, node: &Node, path: &[u8], version: u64, st: &mut NodeState) -> io::Result<Option<(Handle, u64)>> {
        let Content::Mem(m) = &st.content else { return Ok(None) };
        if m.version() != version {
            return Ok(None);
        }
        let fd = self.lower.open_path(path, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NOATIME)?;
        let fst = sys::fstat(fd.as_fd())?;
        let handle = sys::name_to_handle(fd.as_fd(), c"", libc::AT_EMPTY_PATH)?;
        let ours = match Lower::get_id(fd.as_fd(), c"")? {
            Some(id) => id == st.obj.id,
            // Not stamped yet: the very object the node was loaded from.
            None => st.obj.base && node.handle.as_ref() == Some(&handle),
        };
        if !ours || fst.st_mode & libc::S_IFMT != libc::S_IFREG || !m.same_as(fd.as_fd(), fst.st_size as u64)? {
            self.counters.evict_mismatch.fetch_add(1, Ordering::Relaxed);
            log::debug!("evict: lower copy of {} does not match; kept", String::from_utf8_lossy(path));
            return Ok(None);
        }
        if st.xattrs.is_none() {
            st.xattrs = Some(read_xattrs(fd.as_fd(), c"")?);
        }
        Ok(Some((handle, fst.st_blocks as u64)))
    }

    /// Moves an ignored file's RAM copy to `.pavo/staging`. Caller holds `st`.
    fn stage(&self, node: &Node, st: &mut NodeState) -> io::Result<()> {
        self.load_xattrs(node, st).map_err(errno_io)?;
        let Content::Mem(m) = &st.content else { return Ok(()) };
        let name = format!("evict.{:032x}.{}", st.obj.id, self.next_fh.fetch_add(1, Ordering::Relaxed));
        let mut path = lower::STAGING.to_vec();
        path.push(b'/');
        path.extend_from_slice(name.as_bytes());
        let staged = Staged { lower: self.lower.clone(), name: Some(cstr(name.as_bytes())?) };
        let fd = sys::openat_beneath(self.lower.root(), &path, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        match m.write_to(fd.as_fd()) {
            Ok(()) => {}
            Err(memfile::Error::Io(e)) => return Err(e),
            Err(memfile::Error::Corrupt(c)) => {
                self.counters.corrupt.fetch_add(1, Ordering::Relaxed);
                return Err(io::Error::other(format!("block {} failed its CRC check; kept in RAM", c.block)));
            }
        }
        let blocks = sys::fstat(fd.as_fd())?.st_blocks as u64;
        let handle = sys::name_to_handle(fd.as_fd(), c"", libc::AT_EMPTY_PATH)?;
        let bytes = m.resident();
        let Content::Mem(m) = std::mem::replace(&mut st.content, Content::Lower) else { unreachable!() };
        st.backing = Some(Backing { handle, sums: m.into_sums(), staged: Some(staged) });
        st.lower_blocks = blocks;
        st.lower_fd = None;
        self.counters.evicted.fetch_add(1, Ordering::Relaxed);
        self.counters.evicted_bytes.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }

    /// `trusted.pavo.debug.*` (with debug hooks on).
    fn debug_xattr(&self, ino: u64, name: &[u8], value: &[u8]) -> Result<()> {
        let arg = String::from_utf8_lossy(value);
        let nums: Vec<u64> = arg.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        let node = self.node(ino)?;
        match name {
            b"trusted.pavo.debug.flip" => {
                let st = node.st.lock().unwrap();
                let Content::Mem(m) = &st.content else { return Err(err(libc::EINVAL)) };
                m.flip_bit(*nums.first().ok_or(err(libc::EINVAL))?, *nums.get(1).unwrap_or(&0) as u8)?;
            }
            b"trusted.pavo.debug.crc" => {
                let mut st = node.st.lock().unwrap();
                let Content::Mem(m) = &mut st.content else { return Err(err(libc::EINVAL)) };
                m.corrupt_crc(*nums.first().ok_or(err(libc::EINVAL))?);
            }
            b"trusted.pavo.debug.scrub" => {
                self.scrub(0);
            }
            b"trusted.pavo.debug.evict" => {
                self.evict(u64::MAX, 0, Duration::from_secs(10));
            }
            _ => return Err(err(libc::EINVAL)),
        }
        Ok(())
    }

    fn debug_stats(&self) -> Vec<u8> {
        let c = &self.counters;
        format!(
            "integrity={} corrupt={} repaired={} unrepairable={} scrubbed_blocks={} resident={} evicted={} evicted_bytes={} evict_mismatch={} pt_opens={} pt_sessions={}",
            self.integrity(),
            c.corrupt.load(Ordering::Relaxed),
            c.repaired.load(Ordering::Relaxed),
            c.unrepairable.load(Ordering::Relaxed),
            c.scrubbed_blocks.load(Ordering::Relaxed),
            memfile::resident_bytes(),
            c.evicted.load(Ordering::Relaxed),
            c.evicted_bytes.load(Ordering::Relaxed),
            c.evict_mismatch.load(Ordering::Relaxed),
            c.pt_opens.load(Ordering::Relaxed),
            c.pt_sessions.load(Ordering::Relaxed)
        )
        .into_bytes()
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

    fn open_common(&self, node: &Node, st: &mut NodeState, open_flags: u32) -> Opened {
        use pavo_fuse::abi::fopen::{KEEP_CACHE, NOFLUSH, PASSTHROUGH};
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        let writable = open_flags as i32 & libc::O_ACCMODE != libc::O_RDONLY;
        // The mode is chosen at the first open and kept until the last
        // close: the kernel fails an open that does not match (§12).
        if st.opens == 0 && st.pt.is_none() && self.may_pass_through(node, st, writable) {
            if let Err(e) = self.pt_start(node, st) {
                // Once: when the kernel refuses one it refuses them all, and
                // a build opens files by the hundred thousand.
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| log::warn!("inode {}: passthrough: {e}; this and any later one served by pavod", node.ino));
                log::debug!("inode {}: passthrough: {e}; served by pavod", node.ino);
            }
        }
        if writable && st.pt.as_ref().is_some_and(|p| !p.writable) {
            // From now on the kernel may change the bytes: no CRCs until the
            // last close.
            if let Content::Mem(m) = &mut st.content {
                if let Err(e) = m.set_raw() {
                    log::error!("inode {}: passthrough writer: {e}", node.ino);
                }
            }
            st.pt.as_mut().unwrap().writable = true;
            self.pt_writers.lock().unwrap().insert(node.ino);
            st.eph_dirty |= st.class == Some(Class::Ephemeral);
        }
        // A close has nothing for pavod to do (`flush`) unless a passthrough
        // writer may have changed the bytes behind its back; the mode holds
        // until the last close. Spare the round trip: a compiler opens
        // hundreds of headers per file, a checkout closes every file it
        // writes.
        let noflush = if writable && st.pt.is_some() { 0 } else { NOFLUSH };
        st.opens += 1;
        if let Some(pt) = &st.pt {
            self.counters.pt_opens.fetch_add(1, Ordering::Relaxed);
            return Opened { fh, flags: PASSTHROUGH | noflush, backing_id: pt.id };
        }
        // pavod is the only writer, so the page cache may outlive an open. At
        // `full` it does not: every open drops it, so reads go through pavod's
        // checks again (§10.2). Not FOPEN_DIRECT_IO: direct writes and shared
        // writable mmap of the same pages lose writes (xfstests generic/346).
        let flags = if self.integrity() == crate::integrity::Integrity::Full { 0 } else { KEEP_CACHE };
        Opened { fh, flags: flags | noflush, backing_id: 0 }
    }

    /// Ignored files, written or already in RAM, when passthrough is on and
    /// the level is not `full` (DESIGN.md §12).
    fn may_pass_through(&self, node: &Node, st: &NodeState, writable: bool) -> bool {
        node.kind == Kind::File
            && st.class == Some(Class::Ephemeral)
            && st.nlink > 0
            && (writable || matches!(st.content, Content::Mem(_)))
            && self.passthrough.load(Ordering::Relaxed)
            && self.integrity() != crate::integrity::Integrity::Full
            && self.channel.get().is_some()
    }

    /// Registers the node's memfd (copying the file into RAM first) as its
    /// passthrough backing file.
    fn pt_start(&self, node: &Node, st: &mut NodeState) -> io::Result<()> {
        let ch = self.channel.get().ok_or(io::Error::from_raw_os_error(libc::EINVAL))?;
        self.copy_up(node, st, u64::MAX).map_err(errno_io)?;
        let Content::Mem(m) = &mut st.content else { return Err(io::Error::from_raw_os_error(libc::EINVAL)) };
        let fd = m.backing_fd()?;
        // From here on a write shows as a moved mtime (`pt_view`).
        sys::utimensat(fd, c"", Some((st.atime.sec, st.atime.nsec)), Some((st.mtime.sec, st.mtime.nsec)))?;
        let id = ch.backing_open(&fd)?;
        st.pt = Some(Passthrough { id, writable: false, relog: false });
        // Attributes the kernel cached before would outlive the writes (and
        // attribute-only invalidation touches no pages, so it is safe here).
        if let Err(e) = ch.inval_inode(node.ino, -1, 0) {
            log::debug!("inode {}: invalidating attributes: {e}", node.ino);
        }
        self.counters.pt_sessions.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Logs a passthrough file's whole content again: it was adopted while
    /// open, and the kernel's writes since went around the log.
    fn relog(&self, ino: u64) -> Result<()> {
        let mut ns = self.ns.write().unwrap();
        let Some(path) = self.persistent_name(&mut ns, ino) else { return Ok(()) };
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        if st.class != Some(Class::Persistent) || st.nlink == 0 {
            return Ok(());
        }
        self.pt_verify(&node, &mut st, false)?;
        let Content::Mem(m) = &st.content else { return Ok(()) };
        let (obj, mtime, size) = (st.obj, ts(st.mtime), Some(st.size));
        let mut recs = Vec::new();
        let mut off = 0u64;
        while off < st.size {
            let mut chunk = Vec::new();
            m.read(off, 1 << 20, &mut chunk).map_err(|e| self.mem_err(ino, e))?;
            if chunk.is_empty() {
                break;
            }
            let n = chunk.len() as u64;
            recs.push(if chunk.iter().any(|&b| b != 0) {
                Record::Write { path: path.clone(), obj, offset: off, mtime, data: chunk, size }
            } else {
                let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
                Record::Fallocate { path: path.clone(), obj, mode, offset: off, len: n, mtime, size }
            });
            off += n;
        }
        recs.push(Record::SetAttr {
            path,
            obj,
            mode: None,
            uid: None,
            gid: None,
            size: Some(st.size),
            atime: None,
            mtime: Some(mtime),
        });
        self.log_records(recs)
    }

    fn release_common(&self, ino: u64) -> Result<()> {
        let node = self.node(ino)?;
        let mut relog = false;
        let dead = {
            let mut st = node.st.lock().unwrap();
            st.opens = st.opens.saturating_sub(1);
            if st.opens == 0 {
                st.lower_fd = None;
                if st.pt.is_some() {
                    // The last passthrough open: take over what the kernel
                    // wrote (checksummed now), then let the backing file go.
                    if let Err(e) = self.pt_verify(&node, &mut st, true) {
                        log::error!("inode {ino}: after passthrough: {e:?}");
                    }
                    let pt = st.pt.take().unwrap();
                    self.pt_writers.lock().unwrap().remove(&ino);
                    if let Some(Err(e)) = self.channel.get().map(|ch| ch.backing_close(pt.id)) {
                        log::warn!("inode {ino}: releasing backing file {}: {e}", pt.id);
                    }
                    relog = pt.relog && st.nlink > 0;
                }
            }
            st.nlink == 0 && st.opens == 0 && st.nlookup == 0
        };
        if relog {
            self.relog(ino)?;
        }
        if dead {
            self.maybe_drop(ino);
        }
        Ok(())
    }

    /// Truncates (or extends) a file to `size`. Caller holds `st`.
    fn set_size(&self, node: &Node, st: &mut NodeState, size: u64) -> Result<()> {
        let _ = node;
        Self::pt_sync(st);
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
        use pavo_fuse::abi::init_flags::{DONT_MASK, NO_OPENDIR_SUPPORT, OVER_IO_URING, PASSTHROUGH, POSIX_ACL, SETXATTR_EXT};
        let mut c = pavo_fuse::InitConfig::default();
        c.want |= POSIX_ACL | DONT_MASK | SETXATTR_EXT | NO_OPENDIR_SUPPORT;
        // Every change comes through the mount, so a miss stays one (git
        // probes many names that do not exist).
        c.negative_ttl = TTL;
        // Offered only with fuse.enable_uring (DESIGN.md §12).
        if self.uring_wanted.load(Ordering::Relaxed) {
            c.want |= OVER_IO_URING;
        }
        if self.passthrough_wanted.load(Ordering::Relaxed) {
            c.want |= PASSTHROUGH;
            // Backing files are memfds, on tmpfs: not a stacked filesystem.
            c.max_stack_depth = 1;
        }
        c
    }

    fn init(&self, info: &pavo_fuse::InitInfo) {
        let granted = info.granted & pavo_fuse::abi::init_flags::PASSTHROUGH != 0;
        self.passthrough.store(granted && self.passthrough_wanted.load(Ordering::Relaxed), Ordering::Relaxed);
        if self.passthrough_wanted.load(Ordering::Relaxed) && !granted {
            log::warn!("the kernel did not grant FUSE_PASSTHROUGH: ignored files are served by pavod");
        }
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
                self.prefetch_dir(parent)?;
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
        Ok((self.attr_of(&node, &st), attr_ttl(&st)))
    }

    fn setattr(&self, _ctx: &Ctx, ino: u64, set: &SetAttr) -> Result<(FileAttr, Duration)> {
        let _noting = self.noting_ino(ino);
        self.ensure_class(ino)?;
        let rule = self.rule_path(ino).filter(|_| set.size.is_some());
        let _rule_guard = rule.as_ref().map(|_| self.rule_lock.lock().unwrap());
        let mut deferred = rule.as_ref().map(|_| Vec::new());
        let path;
        let out;
        {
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
                TimeSet::At(x) => {
                    let (sec, nsec) = self.limits.clamp_time(x.sec, x.nsec);
                    Timespec { sec, nsec }
                }
            };
            if let Some(a) = set.atime {
                st.atime = resolve(a);
            }
            if let Some(m) = set.mtime {
                st.mtime = resolve(m);
            }
            st.ctime = set.ctime.unwrap_or(t);
            path = ns.path_of(ino);
            if !Self::logs(&mut st) {
                // Ephemeral: the next spill writes it.
            } else if let Some(path) = path.clone().filter(|p| !p.is_empty() && st.nlink > 0) {
                let changed_owner = set.uid.is_some() || set.gid.is_some();
                let mut recs = vec![Record::SetAttr {
                    path: path.clone(),
                    obj: st.obj,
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
                    recs.push(Record::SetXattr { path, obj: st.obj, name: acl::ACCESS.to_vec(), value });
                }
                self.emit(&mut deferred, recs)?;
            }
            if let (Some(_), Content::Mem(m)) = (&st.pt, &st.content) {
                // The memfd keeps the node's times (`pt_view`).
                if let Some(fd) = m.fd() {
                    let (a, m) = ((st.atime.sec, st.atime.nsec), (st.mtime.sec, st.mtime.nsec));
                    sys::utimensat(fd, c"", Some(a), Some(m))?;
                }
            }
            out = (self.attr_of(&node, &st), attr_ttl(&st));
        }
        if let (Some(p), Some(d)) = (path, deferred) {
            self.rules_changed(&mut self.ns.write().unwrap(), &[&p], d)?;
        }
        Ok(out)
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
        let _noting = self.noting(&[], &[(parent, name)]);
        let kind = Kind::from_mode(mode).ok_or(err(libc::EINVAL))?;
        if kind == Kind::Dir || kind == Kind::Symlink {
            return Err(err(libc::EINVAL));
        }
        let mut ns = self.ns.write().unwrap();
        let rdev = if matches!(kind, Kind::Char | Kind::Block) { rdev } else { 0 };
        Ok(self.make_node(&mut ns, ctx, parent, name, kind, mode, rdev, umask, None)?.1)
    }

    fn mkdir(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, umask: u32) -> Result<Entry> {
        let _noting = self.noting(&[], &[(parent, name)]);
        let mut ns = self.ns.write().unwrap();
        Ok(self.make_node(&mut ns, ctx, parent, name, Kind::Dir, libc::S_IFDIR | (mode & 0o7777), 0, umask, None)?.1)
    }

    fn symlink(&self, ctx: &Ctx, parent: u64, name: &OsStr, target: &[u8]) -> Result<Entry> {
        let _noting = self.noting(&[], &[(parent, name)]);
        let mut ns = self.ns.write().unwrap();
        Ok(self.make_node(&mut ns, ctx, parent, name, Kind::Symlink, libc::S_IFLNK | 0o777, 0, 0, Some(target))?.1)
    }

    fn create(&self, ctx: &Ctx, parent: u64, name: &OsStr, mode: u32, umask: u32, _flags: u32) -> Result<(Entry, Opened)> {
        let _noting = self.noting(&[], &[(parent, name)]);
        let mut ns = self.ns.write().unwrap();
        let (node, entry) = self.make_node(&mut ns, ctx, parent, name, Kind::File, libc::S_IFREG | (mode & 0o7777), 0, umask, None)?;
        let mut st = node.st.lock().unwrap();
        Ok((entry, self.open_common(&node, &mut st, _flags)))
    }

    fn unlink(&self, _ctx: &Ctx, parent: u64, name: &OsStr) -> Result<()> {
        let _noting = self.noting(&[(parent, name)], &[]);
        self.remove(parent, name, false)
    }

    fn rmdir(&self, _ctx: &Ctx, parent: u64, name: &OsStr) -> Result<()> {
        let _noting = self.noting(&[(parent, name)], &[]);
        self.remove(parent, name, true)
    }

    fn rename(&self, _ctx: &Ctx, parent: u64, name: &OsStr, newparent: u64, newname: &OsStr, flags: u32) -> Result<()> {
        const NOREPLACE: u32 = libc::RENAME_NOREPLACE;
        const EXCHANGE: u32 = libc::RENAME_EXCHANGE;
        if flags & !(NOREPLACE | EXCHANGE) != 0 || flags == NOREPLACE | EXCHANGE {
            return Err(err(libc::EINVAL));
        }
        let _noting = self.noting(&[(parent, name), (newparent, newname)], &[(parent, name), (newparent, newname)]);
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
        // Classes: of the source where it is and where it goes, and of the
        // object it replaces (or exchanges with).
        let c_src = self.class_of(&mut ns, src)?;
        // Where it goes, together with any other names it keeps.
        let c_dst = {
            let saved = ns.links.get(&src).cloned();
            ns.unlink_name(src, parent, name);
            let c = self.classify_node(&mut ns, src, snode.kind == Kind::Dir, Some(&to));
            if let Some(l) = saved {
                ns.links.insert(src, l);
            }
            c
        };
        let c_rep = match dst {
            Some(d) => Some(self.class_of(&mut ns, d)?),
            None => None,
        };
        let sobj = snode.st.lock().unwrap().obj;
        let dobj = dnode.as_ref().map(|d| d.st.lock().unwrap().obj);
        if let Some(dn) = dnode.as_ref().filter(|_| !exchange) {
            // It loses this name, maybe its last.
            self.pin_lower(dn, &mut dn.st.lock().unwrap())?;
        }
        let moves_dir = snode.kind == Kind::Dir || (exchange && dnode.as_ref().is_some_and(|d| d.kind == Kind::Dir));
        let rename_rec = || Record::Rename {
            from: from.clone(),
            to: to.clone(),
            obj: sobj,
            replaced: dobj,
            exchange,
            moves_dir,
            from_parent_mtime: ts(t),
            to_parent_mtime: ts(t),
        };
        use Class::{Ephemeral as E, Persistent as P};
        // A file with several names may lose the last lower name its content
        // is read through (as in `remove`): into RAM before any record.
        for n in std::iter::once(&snode).chain(dnode.as_ref()) {
            if n.kind == Kind::File && ns.links.get(&n.ino).is_some_and(|l| l.len() > 1) {
                self.detach(n, &mut n.st.lock().unwrap())?;
            }
        }
        let s_in_place = Self::eph_in_place(&snode, &snode.st.lock().unwrap());
        let d_in_place = dnode.as_ref().is_some_and(|d| Self::eph_in_place(d, &d.st.lock().unwrap()));
        let sdir = snode.kind == Kind::Dir;
        let ddir = dnode.as_ref().is_some_and(|d| d.kind == Kind::Dir);
        // Removal of an ignored object's own lower copy (see eph_in_place).
        let remove_from = |recs: &mut Vec<Record>| recs.push(Record::Remove { path: from.clone(), obj: sobj, dir: sdir, parent_mtime: ts(t) });
        let remove_to = |recs: &mut Vec<Record>| recs.push(Record::Remove { path: to.clone(), obj: dobj.unwrap(), dir: ddir, parent_mtime: ts(t) });
        let mut recs = Vec::new();
        if exchange {
            let c_back = self.classify_path(&mut ns, &from, ddir);
            let c_rep = c_rep.unwrap();
            match (c_src, c_dst, c_rep, c_back) {
                (P, P, P, P) => recs.push(rename_rec()),
                // Each side stays ignored, or each crosses the boundary:
                // a side that leaves persistence leaves the lower filesystem
                // (forsake); a side that stays or becomes ignored takes its
                // content into RAM, and a side that becomes persistent is
                // adopted by reclassify, below.
                (a, b, c, d) if (a == E && b == E && c == E && d == E) || (a != b && c != d) => {
                    if a == P {
                        recs.extend(self.forsake(&mut ns, src, &from)?);
                    } else {
                        // Content into RAM first: the removals below may
                        // reach the lower filesystem at once.
                        self.mark_moved(&mut ns, src)?;
                        if s_in_place {
                            remove_from(&mut recs);
                        }
                    }
                    if c == P {
                        recs.extend(self.forsake(&mut ns, dst.unwrap(), &to)?);
                    } else {
                        self.mark_moved(&mut ns, dst.unwrap())?;
                        if d_in_place {
                            remove_to(&mut recs);
                        }
                    }
                }
                // One side persistent in both places while the other crosses
                // (only a directory-only rule makes this possible): the lower
                // filesystem cannot express it, so refuse as across devices.
                _ => return Err(err(libc::EXDEV)),
            }
        } else {
            let name_from = self.classify_path(&mut ns, &from, sdir);
            let name_to = self.classify_path(&mut ns, &to, sdir);
            match (c_src, c_dst) {
                // A persistent file with several names: what happens to this
                // name depends on the classes of its old and new paths.
                (P, P) if (name_from, name_to) != (P, P) => {
                    if c_rep == Some(P) || d_in_place {
                        remove_to(&mut recs);
                    }
                    // Even an ignored name of a persistent file may be in the
                    // lower filesystem (loaded from there, or spilled); the
                    // removal matches by identity, so it is harmless if not.
                    remove_from(&mut recs);
                    if name_to == P {
                        if let Some(other) = self.persistent_name(&mut ns, src).filter(|p| *p != from) {
                            recs.push(Record::Link { path: other, obj: sobj, newpath: to.clone(), parent_mtime: ts(t) });
                        }
                    }
                }
                // Over an ignored victim with a lower copy, the lower rename
                // replaces that copy too.
                (P, P) => recs.push(rename_rec()),
                (E, E) => {
                    self.mark_moved(&mut ns, src)?;
                    if s_in_place {
                        remove_from(&mut recs);
                    }
                    if d_in_place {
                        remove_to(&mut recs);
                    }
                }
                (P, E) => {
                    // Leaves the persistent world: its content moves into RAM
                    // and it leaves the lower filesystem, as does the object
                    // it replaces.
                    recs = self.forsake(&mut ns, src, &from)?;
                    if c_rep == Some(P) || d_in_place {
                        remove_to(&mut recs);
                    }
                }
                (E, P) => {
                    // Enters the persistent world: once in place, everything
                    // under it that is not ignored is logged in full (by
                    // reclassify, below).
                    self.mark_moved(&mut ns, src)?;
                    if s_in_place {
                        remove_from(&mut recs);
                    }
                    if c_rep == Some(P) || d_in_place {
                        remove_to(&mut recs);
                    }
                }
            }
        }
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
        // A replaced file that keeps other names may have lost its last kept
        // one: then it turns ignored, and its remaining names were never
        // logged, so their lower copies (if any) cannot be trusted.
        if let (false, Some(dn), Some(Class::Persistent)) = (exchange, &dnode, c_rep) {
            if dn.kind != Kind::Dir
                && ns.links.get(&dn.ino).is_some_and(|l| !l.is_empty())
                && self.classify_node(&mut ns, dn.ino, false, None) == Class::Ephemeral
            {
                let mut st = dn.st.lock().unwrap();
                st.class = Some(Class::Ephemeral);
                st.eph_dirty = true;
                st.moved = true;
            }
        }
        // Classes below the moved object(s) may have changed with their
        // paths: the transitions go in one group with the rename, after it,
        // since they name the new paths.
        let mut post = self.reclassify(&mut ns, src)?;
        if exchange {
            post.extend(self.reclassify(&mut ns, dst.unwrap())?);
        }
        let rule = |p: &Vec<u8>| Classifier::is_rule_file(p) || Classifier::is_index(p);
        if !sdir && (rule(&from) || rule(&to)) {
            // Renaming an ignore file or the index (git renames index.lock
            // over index): transitions first, then the rename.
            self.log_records(post)?;
            self.rules_changed(&mut ns, &[&from, &to], recs)?;
        } else {
            recs.extend(post);
            self.log_records(recs)?;
        }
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
        let _noting = self.noting(&[], &[(newparent, newname)]);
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
        // A file with any name git does not ignore is persistent: a kept name
        // on an ignored file adopts it; an ignored name on a persistent file
        // is not logged (the spill makes that link).
        let class = self.class_of(&mut ns, ino)?;
        let name_class = self.classify_path(&mut ns, &newpath, false);
        let t = now();
        match (class, name_class) {
            (Class::Persistent, Class::Persistent) => {
                let src = self.persistent_name(&mut ns, ino).unwrap_or(path);
                let obj = node.st.lock().unwrap().obj;
                self.log(Record::Link { path: src, obj, newpath, parent_mtime: ts(t) })?;
            }
            (Class::Ephemeral, Class::Ephemeral) => node.st.lock().unwrap().eph_dirty = true,
            _ => {}
        }
        ns.dirs.get_mut(&newparent).unwrap().insert(newname.to_os_string(), ino);
        ns.links.entry(ino).or_default().push((newparent, newname.to_os_string()));
        if class == Class::Ephemeral && name_class == Class::Persistent {
            let recs = self.reclassify(&mut ns, ino)?;
            self.log_records(recs)?;
        } else {
            self.classify_node(&mut ns, ino, false, None);
        }
        drop(ns);
        self.touch_dir(newparent, t)?;
        let mut st = node.st.lock().unwrap();
        st.nlink += 1;
        st.ctime = t;
        Ok(self.entry(&node, &mut st))
    }

    fn open(&self, _ctx: &Ctx, ino: u64, flags: u32) -> Result<Opened> {
        let trunc = flags as i32 & libc::O_TRUNC != 0;
        let _noting = trunc.then(|| self.noting_ino(ino));
        // A writer's class decides passthrough (open_common).
        if trunc || flags as i32 & libc::O_ACCMODE != libc::O_RDONLY {
            self.ensure_class(ino)?;
        }
        let rule = if trunc { self.rule_path(ino) } else { None };
        let _rule_guard = rule.as_ref().map(|_| self.rule_lock.lock().unwrap());
        let mut deferred = rule.as_ref().map(|_| Vec::new());
        let mut path = None;
        let opened = {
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
                path = ns.as_ref().and_then(|ns| ns.path_of(ino));
                if Self::logs(&mut st) && st.nlink > 0 {
                    if let Some(path) = path.clone() {
                        let rec = Record::SetAttr {
                            path,
                            obj: st.obj,
                            mode: None,
                            uid: None,
                            gid: None,
                            size: Some(0),
                            atime: None,
                            mtime: Some(ts(t)),
                        };
                        self.emit(&mut deferred, vec![rec])?;
                    }
                }
            }
            self.open_common(&node, &mut st, flags)
        };
        if let (Some(p), Some(d)) = (path, deferred) {
            self.rules_changed(&mut self.ns.write().unwrap(), &[&p], d)?;
        }
        Ok(opened)
    }

    fn read(&self, ctx: &Ctx, ino: u64, fh: u64, offset: u64, size: u32, out: &mut Vec<u8>) -> Result<()> {
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        Self::pt_sync(&mut st);
        if let Content::Mem(_) = st.content {
            st.used = self.clock.load(Ordering::Relaxed);
        }
        match &st.content {
            Content::Mem(m) => match m.read(offset, size, out) {
                Ok(()) => Ok(()),
                Err(memfile::Error::Io(e)) => Err(e.into()),
                Err(memfile::Error::Corrupt(c)) => {
                    drop(st);
                    out.clear();
                    if !self.repair_block(ino, c.block)? {
                        return Err(Errno::EIO);
                    }
                    self.read(ctx, ino, fh, offset, size, out)
                }
            },
            Content::Lower => {
                let fd = self.lower_fd(&node, &mut st)?;
                st.used = self.clock.load(Ordering::Relaxed);
                if offset >= st.size {
                    return Ok(());
                }
                let n = (size as u64).min(st.size - offset) as usize;
                if let Some(b) = &st.backing {
                    // Evicted: read whole blocks and check them.
                    let first = offset / memfile::BLOCK;
                    let start = first * memfile::BLOCK;
                    let end = (offset + n as u64).next_multiple_of(memfile::BLOCK);
                    let mut buf = vec![0u8; (end - start) as usize];
                    let want = (st.size.min(end) - start) as usize;
                    let got = sys::pread(fd.as_fd(), &mut buf[..want], start)?;
                    let checked = if got < want {
                        Err(memfile::Corrupt { block: (start + got as u64) / memfile::BLOCK })
                    } else {
                        b.sums.check(first, &buf)
                    };
                    if let Err(c) = checked {
                        return Err(self.mem_err(ino, memfile::Error::Corrupt(c)));
                    }
                    out.clear();
                    out.extend_from_slice(&buf[(offset - start) as usize..][..n]);
                    return Ok(());
                }
                out.resize(n, 0);
                let got = sys::pread(fd.as_fd(), out, offset)?;
                out.truncate(got);
                Ok(())
            }
            Content::None => Err(err(libc::EINVAL)),
        }
    }

    fn write(&self, ctx: &Ctx, ino: u64, _fh: u64, offset: u64, data: &[u8], _wflags: u32, flags: u32) -> Result<u32> {
        let _noting = self.noting_ino(ino);
        self.ensure_class(ino)?;
        let rule = self.rule_path(ino);
        let _rule_guard = rule.as_ref().map(|_| self.rule_lock.lock().unwrap());
        let mut deferred = rule.as_ref().map(|_| Vec::new());
        let path;
        let n;
        let killed;
        {
            let ns = self.ns.read().unwrap();
            let node = self.node(ino)?;
            let mut st = node.st.lock().unwrap();
            if node.kind != Kind::File {
                return Err(err(libc::EINVAL));
            }
            Self::pt_sync(&mut st);
            st.used = self.clock.load(Ordering::Relaxed);
            let offset = if flags as i32 & libc::O_APPEND != 0 { st.size } else { offset };
            // As generic_write_checks: refuse at the size limit, cut short before it.
            let max = self.limits.max_file_size;
            if offset >= max {
                return Err(err(libc::EFBIG));
            }
            let data = &data[..data.len().min((max - offset) as usize)];
            if st.class != Some(Class::Ephemeral) {
                self.reserve(data.len() as u64 + 4096)?;
            }
            self.copy_up(&node, &mut st, u64::MAX)?;
            let Content::Mem(m) = &mut st.content else { unreachable!() };
            match m.write(offset, data) {
                Ok(()) => {}
                Err(memfile::Error::Io(e)) => return Err(e.into()),
                Err(memfile::Error::Corrupt(c)) => {
                    // A partial block to merge into is corrupt: repair it, then
                    // write again (rewriting the same bytes is harmless).
                    drop(st);
                    drop(ns);
                    drop(_rule_guard);
                    if !self.repair_block(ino, c.block)? {
                        return Err(Errno::EIO);
                    }
                    return self.write(ctx, ino, _fh, offset, data, _wflags, flags);
                }
            }
            let size = m.size();
            let t = now();
            st.size = size;
            st.mtime = t;
            st.ctime = t;
            // An unprivileged write clears setuid, and setgid when the file
            // is group-executable or the writer is not in its group (the
            // VFS rule). The kernel does this for cached writes, not for
            // direct I/O ones (integrity=full); again here is harmless.
            let kill = if ctx.uid != 0 && st.mode & (libc::S_ISUID | libc::S_ISGID) != 0 {
                let mut m = st.mode & !libc::S_ISUID;
                if st.mode & libc::S_IXGRP != 0 || !caller_in_group(ctx, st.gid) {
                    m &= !libc::S_ISGID;
                }
                (m != st.mode).then_some(m)
            } else {
                None
            };
            if let Some(m) = kill {
                st.mode = m;
            }
            path = ns.path_of(ino);
            if Self::logs(&mut st) && st.nlink > 0 {
                if let Some(path) = path.clone() {
                    let size = Some(st.size);
                    let mut recs =
                        vec![Record::Write { path: path.clone(), obj: st.obj, offset, mtime: ts(t), data: data.to_vec(), size }];
                    if let Some(m) = kill {
                        recs.push(Record::SetAttr {
                            path,
                            obj: st.obj,
                            mode: Some(m & 0o7777),
                            uid: None,
                            gid: None,
                            size: None,
                            atime: None,
                            mtime: Some(ts(t)),
                        });
                    }
                    self.emit(&mut deferred, recs)?;
                }
            }
            n = data.len() as u32;
            killed = kill.is_some();
        }
        if killed {
            // The kernel refreshes size and times after a direct write, not
            // the mode it caches: drop its attributes (no pages, so nothing
            // waits on a read this worker would have to serve).
            if let Some(ch) = self.channel.get() {
                let _ = ch.inval_inode(ino, -1, 0);
            }
        }
        if let (Some(p), Some(d)) = (path, deferred) {
            self.rules_changed(&mut self.ns.write().unwrap(), &[&p], d)?;
        }
        Ok(n)
    }

    fn release(&self, _ctx: &Ctx, ino: u64, _fh: u64, _flags: u32) -> Result<()> {
        self.release_common(ino)
    }

    /// Every close(2), synchronously, after the closing process's mappings
    /// are gone: a passthrough file's changes show in its times from here.
    fn flush(&self, _ctx: &Ctx, ino: u64, _fh: u64, _lock_owner: u64) -> Result<()> {
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        if st.pt.as_ref().is_some_and(|p| p.writable) {
            // Its writes went by the kernel straight to the backing file.
            let _noting = self.noting_ino(ino);
            self.pt_verify(&node, &mut st, false)?;
            drop(st);
        }
        Ok(())
    }

    fn fsync(&self, _ctx: &Ctx, ino: u64, _fh: u64, _datasync: bool) -> Result<()> {
        let relog = self.node(ino).is_ok_and(|n| n.st.lock().unwrap().pt.as_ref().is_some_and(|p| p.relog));
        if relog {
            self.relog(ino)?;
        }
        self.wait_durable()
    }

    fn opendir(&self, _ctx: &Ctx, _ino: u64, _flags: u32) -> Result<Opened> {
        // ENOSYS: the kernel stops sending OPENDIR and RELEASEDIR, and opens
        // every directory as if pavod had answered FOPEN_CACHE_DIR |
        // FOPEN_KEEP_CACHE, which it would: it may keep listings, dropping
        // one when the directory's i_version moves, which every entry change
        // made through it does, and pavod changes no names on its own while
        // mounted. git status opens every directory each time: that pair
        // was 10,600 of its requests on Linux (0.25 s warm).
        Err(Errno::ENOSYS)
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
        // What `reserve` holds back is as good as used: a writer filling
        // exactly the free space reported must succeed.
        let held = self.held_back(&s).div_ceil(s.f_frsize.max(1) as u64);
        Ok(Statfs {
            blocks: s.f_blocks,
            bfree: s.f_bfree.saturating_sub(held),
            bavail: s.f_bavail.saturating_sub(held),
            files: s.f_files,
            ffree: s.f_ffree,
            bsize: s.f_bsize as u32,
            namelen: 255,
            frsize: s.f_frsize as u32,
        })
    }

    fn setxattr(&self, _ctx: &Ctx, ino: u64, name: &OsStr, value: &[u8], flags: u32, setxattr_flags: u32) -> Result<()> {
        let n = name.as_bytes();
        if n.starts_with(b"trusted.pavo.debug.") && self.debug_hooks.load(Ordering::Relaxed) {
            return self.debug_xattr(ino, n, value);
        }
        if n.starts_with(lower::RESERVED_PREFIX) {
            return Err(err(libc::EPERM));
        }
        if value.len() > self.limits.max_xattr_value {
            return Err(err(libc::ENOSPC));
        }
        self.ensure_class(ino)?;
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
                let mut m = (cur_mode & !0o777) | bits;
                // The kernel's in_group_or_capable check, which it leaves to
                // us under FUSE_SETXATTR_EXT.
                if setxattr_flags & pavo_fuse::abi::SETXATTR_ACL_KILL_SGID != 0 {
                    m &= !libc::S_ISGID;
                }
                new_mode = Some(m);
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
        if Self::logs(&mut st) && st.nlink > 0 {
            if let Some(path) = ns.path_of(ino).filter(|p| !p.is_empty()) {
                let mut recs = Vec::new();
                if store {
                    recs.push(Record::SetXattr { path: path.clone(), obj: st.obj, name: n.to_vec(), value: value.to_vec() });
                } else if existed {
                    recs.push(Record::RemoveXattr { path: path.clone(), obj: st.obj, name: n.to_vec() });
                }
                if let Some(m) = new_mode {
                    recs.push(Record::SetAttr {
                        path,
                        obj: st.obj,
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
        if n == b"trusted.pavo.debug.stats" && self.debug_hooks.load(Ordering::Relaxed) {
            let v = self.debug_stats();
            return Ok(if size == 0 { Xattr::Size(v.len() as u32) } else { Xattr::Data(v) });
        }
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
        self.ensure_class(ino)?;
        let ns = self.ns.read().unwrap();
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        let map = self.load_xattrs(&node, &mut st)?;
        map.remove(n).ok_or(err(libc::ENODATA))?;
        st.ctime = now();
        if Self::logs(&mut st) && st.nlink > 0 {
            if let Some(path) = ns.path_of(ino).filter(|p| !p.is_empty()) {
                self.log(Record::RemoveXattr { path, obj: st.obj, name: n.to_vec() })?;
            }
        }
        Ok(())
    }

    fn fallocate(&self, _ctx: &Ctx, ino: u64, _fh: u64, offset: u64, length: u64, mode: u32) -> Result<()> {
        let _noting = self.noting_ino(ino);
        let mode = mode as i32;
        let keep = mode & libc::FALLOC_FL_KEEP_SIZE != 0;
        let op = mode & !libc::FALLOC_FL_KEEP_SIZE;
        let punch = op == libc::FALLOC_FL_PUNCH_HOLE;
        let zero = op == libc::FALLOC_FL_ZERO_RANGE;
        if !(op == 0 || zero || (punch && keep)) {
            return Err(err(libc::EOPNOTSUPP));
        }
        let end = offset.checked_add(length).filter(|&e| e <= self.limits.max_file_size).ok_or(err(libc::EFBIG))?;
        self.ensure_class(ino)?;
        let ns = self.ns.read().unwrap();
        let node = self.node(ino)?;
        let mut st = node.st.lock().unwrap();
        if node.kind != Kind::File {
            return Err(err(libc::ENODEV));
        }
        Self::pt_sync(&mut st);
        if !(punch || zero) && st.class != Some(Class::Ephemeral) {
            self.reserve(length + 4096)?;
        } else if !(punch || zero) {
            // Nothing is reserved for ignored files (they reach the lower
            // filesystem at a spill), but never promise more than it has.
            let s = self.lower.statfs()?;
            if length > s.f_bavail * s.f_frsize.max(1) {
                return Err(err(libc::ENOSPC));
            }
        }
        self.copy_up(&node, &mut st, u64::MAX)?;
        let Content::Mem(m) = &mut st.content else { unreachable!() };
        if punch || zero {
            m.zero_range(offset, length).map_err(|e| self.mem_err(ino, e))?;
        }
        if !punch {
            m.preallocate(offset, length);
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
        if Self::logs(&mut st) && st.nlink > 0 {
            if let Some(path) = ns.path_of(ino) {
                let size = Some(st.size);
                self.log(Record::Fallocate { path, obj: st.obj, mode, offset, len: length, mtime: ts(st.mtime), size })?;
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
        Self::pt_sync(&mut st);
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
        let class = self.class_of(&mut ns, ino)?;
        let t = now();
        let (obj, in_place) = {
            let mut st = node.st.lock().unwrap();
            if !is_dir && ns.links.get(&ino).is_some_and(|l| l.len() > 1) {
                // The file lives on under another name, but the removal may
                // take away the last lower name its content is read through
                // (its other names may be ignored ones the lower filesystem
                // never had): bring the content into RAM before logging it.
                self.detach(&node, &mut st)?;
            }
            self.pin_lower(&node, &mut st)?;
            (st.obj, Self::eph_in_place(&node, &st))
        };
        let rec = (class == Class::Persistent || in_place)
            .then(|| Record::Remove { path: path.clone(), obj, dir: is_dir, parent_mtime: ts(t) });
        let rule = Classifier::is_rule_file(&path) || Classifier::is_index(&path);
        if !rule {
            if let Some(r) = rec.clone() {
                self.log(r)?;
            }
        }
        ns.dirs.get_mut(&parent).unwrap().remove(name);
        ns.unlink_name(ino, parent, name);
        if is_dir {
            ns.dirs.remove(&ino);
        }
        if rule {
            // Removing an ignore file or the index: transitions first.
            self.rules_changed(&mut ns, &[&path], rec.into_iter().collect())?;
        }
        if !is_dir && class == Class::Persistent && ns.links.get(&ino).is_some_and(|l| !l.is_empty()) {
            // The file keeps other names; if none of them is kept any more it
            // turns ignored, and its remaining names were never logged, so
            // their lower copies (if any) cannot be trusted.
            if self.classify_node(&mut ns, ino, false, None) == Class::Ephemeral {
                let mut st = node.st.lock().unwrap();
                st.class = Some(Class::Ephemeral);
                st.eph_dirty = true;
                st.moved = true;
            }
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

    /// An ephemeral node that may have a lower copy (from an earlier spill,
    /// or from before PAVO) at the node's path. Deleting or moving such a
    /// node logs the removal of that copy, so that a stale ignored file can
    /// never come back after a crash under a name that is no longer ignored.
    ///
    /// `moved` does not exempt a node: it says the lower copy's content is
    /// not to be trusted, not that there is none (a rule change marks a file
    /// with several ignored names moved even when they are all in place). The
    /// removal matches by identity, so it is a no-op where nothing is there.
    fn eph_in_place(_node: &Node, st: &NodeState) -> bool {
        st.class == Some(Class::Ephemeral) && st.lower_copy
    }

    /// Whether a change to this node is logged; an ephemeral node is marked
    /// for the next spill instead. A class not yet known logs: an extra
    /// record is harmless, a missing one would lose data.
    fn logs(st: &mut NodeState) -> bool {
        if st.class == Some(Class::Ephemeral) {
            st.eph_dirty = true;
            false
        } else {
            true
        }
    }

    /// Recomputes the class of `top` and of every loaded node below it, and
    /// carries out the transitions (DESIGN.md §7). A node whose class was
    /// never computed was never changed, so it is in place in the lower
    /// filesystem; it inherits the old class of its parent.
    fn reclassify(&self, ns: &mut Ns, top: u64) -> Result<Vec<Record>> {
        self.reclassify_from(ns, top, None)
    }

    /// `reclassify`, with `inherited` the old class `top` had if it has none
    /// cached.
    fn reclassify_from(&self, ns: &mut Ns, top: u64, inherited: Option<Class>) -> Result<Vec<Record>> {
        let mut recs = Vec::new();
        // Links for kept names of persistent files: after every adoption, so
        // the directories they go into exist.
        let mut links = Vec::new();
        // File adoptions, after the walk for the same reason: a file's first
        // kept name may lie in a directory the walk adopts later (another
        // name brought the walk to the file first; the order is a hash
        // map's). Once each: the walk meets a file once per loaded name.
        let mut file_adopts = Vec::new();
        let mut queued = HashSet::new();
        let mut stack: Vec<(u64, Option<Class>)> = vec![(top, inherited)];
        while let Some((ino, inherited)) = stack.pop() {
            let Ok(node) = self.node(ino) else { continue };
            // Recomputed here anyway.
            let cached = {
                let mut st = node.st.lock().unwrap();
                st.recheck_class = false;
                st.class
            };
            let old = cached.or(inherited);
            if ino != ROOT {
                // The name records have used so far, so one the lower
                // filesystem has (when the node was persistent); the
                // reordering below may put another first.
                let prev_first = ns.path_of(ino);
                if prev_first.is_some() {
                    let new = self.classify_node(ns, ino, node.kind == Kind::Dir, None);
                    match (old, new) {
                        (Some(Class::Ephemeral), Class::Persistent) if node.kind == Kind::Dir => {
                            recs.extend(self.adopt(ns, ino)?)
                        }
                        (Some(Class::Ephemeral), Class::Persistent) => {
                            if queued.insert(ino) {
                                file_adopts.push(ino);
                            }
                        }
                        (Some(Class::Persistent), Class::Ephemeral) => {
                            // With one name, the lower copy (after pending
                            // writeback) is current. With several, ignored
                            // names may never have reached the lower fs.
                            let multi = ns.links.get(&ino).is_some_and(|l| l.len() > 1);
                            let mut st = node.st.lock().unwrap();
                            st.class = Some(Class::Ephemeral);
                            st.eph_dirty = multi;
                            st.moved = multi;
                        }
                        _ => {
                            if cached.is_some() || old.is_some() {
                                node.st.lock().unwrap().class = Some(new);
                            }
                        }
                    }
                    // A rule change may have made an ignored name of a
                    // persistent file a kept one, which the lower filesystem
                    // lacks; a link to a name it has is a no-op there. The
                    // link comes from a name the lower filesystem has: the
                    // one records used before, even if it is ignored now
                    // (its kept names may all have changed).
                    if new == Class::Persistent && node.kind != Kind::Dir && ns.links.get(&ino).is_some_and(|l| l.len() > 1) {
                        let names: Vec<Vec<u8>> =
                            ns.links[&ino].iter().filter_map(|(p, n)| ns.child_path(*p, n)).collect();
                        let kept: Vec<Vec<u8>> =
                            names.into_iter().filter(|p| self.classify_path(ns, p, false) == Class::Persistent).collect();
                        let source = match (old, prev_first) {
                            (Some(Class::Persistent), Some(p)) => p,
                            _ => kept[0].clone(),
                        };
                        let obj = node.st.lock().unwrap().obj;
                        let t = ts(now());
                        for newpath in kept.iter().filter(|p| **p != source) {
                            links.push(Record::Link { path: source.clone(), obj, newpath: newpath.clone(), parent_mtime: t });
                        }
                    }
                }
            }
            if node.kind == Kind::Dir {
                if let Some(d) = ns.dirs.get(&ino).filter(|d| d.loaded) {
                    for (child, _) in d.entries.values() {
                        stack.push((*child, old));
                    }
                }
            }
        }
        for ino in file_adopts {
            recs.extend(self.adopt(ns, ino)?);
        }
        recs.extend(links);
        Ok(recs)
    }

    /// An ephemeral node becomes persistent. In place and unchanged, the
    /// lower filesystem already has it; otherwise it is logged in full, under
    /// a fresh identity, as a create that replaces whatever stale copy the
    /// lower filesystem holds at its path (apply.rs).
    fn adopt(&self, ns: &mut Ns, ino: u64) -> Result<Vec<Record>> {
        let node = self.node(ino)?;
        let Some(path) = self.persistent_name(ns, ino).or_else(|| ns.path_of(ino)) else { return Ok(Vec::new()) };
        let all: Vec<Vec<u8>> = ns
            .links
            .get(&ino)
            .map(|l| l.iter().filter_map(|(p, n)| ns.child_path(*p, n)).collect())
            .unwrap_or_default();
        let mut links = Vec::new();
        let mut others = Vec::new();
        for p in all {
            if p == path {
                continue;
            }
            if self.classify_path(ns, &p, node.kind == Kind::Dir) == Class::Persistent {
                links.push(p.clone());
            }
            others.push(p);
        }
        let parent_mtime = self.node(ns.parent_of(ino)).map(|p| p.st.lock().unwrap().mtime).unwrap_or(now());
        let single = ns.links.get(&ino).is_none_or(|l| l.len() <= 1);
        let mut st = node.st.lock().unwrap();
        // Open by passthrough: adopt what is there now, and log the content
        // again later (DESIGN.md §12).
        self.pt_verify(&node, &mut st, false)?;
        if let Some(pt) = &mut st.pt {
            pt.relog = true;
        }
        // Unchanged and in place, the lower filesystem already has it. Only
        // for a single name, though: with several, some names may be ones the
        // lower filesystem never had (a link made while ignored), and records
        // must name one it has.
        if single && st.lower_copy && !st.eph_dirty && !st.moved {
            st.class = Some(Class::Persistent);
            return Ok(Vec::new());
        }
        if node.kind == Kind::File {
            self.copy_up(&node, &mut st, u64::MAX)?;
        }
        if node.kind == Kind::Symlink && st.target.is_none() {
            let h = node.handle.as_ref().ok_or(Errno::EIO)?;
            let fd = self.lower.open_handle(h, libc::O_PATH | libc::O_NOFOLLOW)?;
            st.target = Some(sys::readlinkat(fd.as_fd(), c"")?);
        }
        let xattrs = self.load_xattrs(&node, &mut st)?.clone();
        // The old lower copy may still sit under the other names: remove it
        // there (by its old identity), or the links below would find those
        // names taken. The create replaces it under `path`.
        let old = st.obj;
        let mut group: Vec<Record> = others
            .iter()
            .map(|p| Record::Remove { path: p.clone(), obj: old, dir: false, parent_mtime: ts(parent_mtime) })
            .collect();
        let obj = self.new_obj();
        st.obj = obj;
        group.push(Record::Create {
            path: path.clone(),
            obj,
            kind: node.kind,
            mode: st.mode & 0o7777,
            uid: st.uid,
            gid: st.gid,
            rdev: st.rdev as u64,
            target: st.target.clone().unwrap_or_default(),
            mtime: ts(st.mtime),
            parent_mtime: ts(parent_mtime),
        });
        if let Content::Mem(m) = &st.content {
            let mut off = 0u64;
            while off < st.size {
                let mut chunk = Vec::new();
                m.read(off, 1 << 20, &mut chunk).map_err(|e| self.mem_err(ino, e))?;
                if chunk.is_empty() {
                    break;
                }
                let n = chunk.len() as u64;
                if chunk.iter().any(|&b| b != 0) {
                    group.push(Record::Write {
                        path: path.clone(),
                        obj,
                        offset: off,
                        mtime: ts(st.mtime),
                        data: chunk,
                        size: Some(st.size),
                    });
                }
                off += n;
            }
            group.push(Record::SetAttr {
                path: path.clone(),
                obj,
                mode: None,
                uid: None,
                gid: None,
                size: Some(st.size),
                atime: None,
                mtime: Some(ts(st.mtime)),
            });
        }
        for (name, value) in xattrs {
            group.push(Record::SetXattr { path: path.clone(), obj, name, value });
        }
        for newpath in links {
            group.push(Record::Link { path: path.clone(), obj, newpath, parent_mtime: ts(parent_mtime) });
        }
        st.class = Some(Class::Persistent);
        st.eph_dirty = false;
        st.moved = false;
        st.lower_copy = true;
        Ok(group)
    }

    /// The nodes of the subtree at `top`, loaded completely, parents first.
    fn load_subtree(&self, ns: &mut Ns, top: u64) -> Result<Vec<u64>> {
        let mut out = Vec::new();
        let mut stack = vec![top];
        while let Some(ino) = stack.pop() {
            out.push(ino);
            if self.node(ino)?.kind == Kind::Dir {
                for (child, _) in self.loaded_dir(ns, ino)?.entries.values() {
                    stack.push(*child);
                }
            }
        }
        Ok(out)
    }

    /// Brings everything a node needs into memory, so that it no longer
    /// depends on its lower copy.
    fn detach(&self, node: &Node, st: &mut NodeState) -> Result<()> {
        // A staged copy (`stage`) is at no path, so it can stay.
        if node.kind == Kind::File && !st.backing.as_ref().is_some_and(|b| b.staged.is_some()) {
            self.copy_up(node, st, u64::MAX)?;
        }
        if node.kind == Kind::Symlink && st.target.is_none() {
            if let Some(h) = &node.handle {
                let fd = self.lower.open_handle(h, libc::O_PATH | libc::O_NOFOLLOW)?;
                st.target = Some(sys::readlinkat(fd.as_fd(), c"")?);
            }
        }
        self.load_xattrs(node, st)?;
        Ok(())
    }

    /// An ephemeral subtree moves: its lower copies stay behind (and go at
    /// the next spill), so its content moves into RAM.
    fn mark_moved(&self, ns: &mut Ns, top: u64) -> Result<()> {
        let path = ns.path_of(top).ok_or(Errno::ENOENT)?;
        let under = |p: &[u8]| p == &path[..] || (p.starts_with(&path) && p.get(path.len()) == Some(&b'/'));
        for ino in self.load_subtree(ns, top)? {
            let node = self.node(ino)?;
            // A file still taken for persistent (for names unseen until the
            // load above, or a hard link from outside) is persistent only if
            // a kept name outside the moving subtree remains; otherwise it
            // moves as ephemeral, and is adopted if it lands somewhere kept.
            let cached_p = node.kind != Kind::Dir && node.st.lock().unwrap().class == Some(Class::Persistent);
            let stays = cached_p && {
                let outside: Vec<Vec<u8>> = ns
                    .links
                    .get(&ino)
                    .map(|l| l.iter().filter_map(|(p, n)| ns.child_path(*p, n)).filter(|p| !under(p)).collect())
                    .unwrap_or_default();
                outside.iter().any(|p| self.classify_path(ns, p, false) == Class::Persistent)
            };
            let mut st = node.st.lock().unwrap();
            self.detach(&node, &mut st)?;
            if cached_p && !stays {
                st.class = Some(Class::Ephemeral);
                st.eph_dirty = true;
                st.recheck_class = false;
            }
            st.moved = true;
        }
        Ok(())
    }

    /// A persistent subtree at `path` moves into an ignored place: its
    /// content moves into RAM, and the returned records remove it from the
    /// lower filesystem, children first.
    fn forsake(&self, ns: &mut Ns, top: u64, path: &[u8]) -> Result<Vec<Record>> {
        let nodes = self.load_subtree(ns, top)?;
        let mut recs = Vec::new();
        let t = ts(now());
        // A name moves with the subtree when its (old) path is under `path`.
        let under = |p: &[u8]| p == path || (p.starts_with(path) && p.get(path.len()) == Some(&b'/'));
        for &ino in nodes.iter().rev() {
            let class = self.class_of(ns, ino)?;
            let node = self.node(ino)?;
            let names: Vec<Vec<u8>> = ns
                .links
                .get(&ino)
                .map(|l| l.iter().filter_map(|(p, n)| ns.child_path(*p, n)).collect())
                .unwrap_or_default();
            let (inside, outside): (Vec<Vec<u8>>, Vec<Vec<u8>>) = names.into_iter().partition(|p| under(p));
            let is_dir = node.kind == Kind::Dir;
            // A hard link from outside the subtree that git keeps: the file
            // stays persistent, and only its names in the subtree go.
            let stays = class == Class::Persistent
                && !is_dir
                && outside.iter().any(|p| self.classify_path(ns, p, false) == Class::Persistent);
            let mut st = node.st.lock().unwrap();
            if class == Class::Persistent {
                // Every kept name in the subtree is in the lower filesystem.
                for p in inside.iter().filter(|p| self.classify_path(ns, p, is_dir) == Class::Persistent) {
                    recs.push(Record::Remove { path: p.clone(), obj: st.obj, dir: is_dir, parent_mtime: t });
                }
            }
            if stays {
                continue;
            }
            self.detach(&node, &mut st)?;
            st.class = Some(Class::Ephemeral);
            st.eph_dirty = true;
            st.moved = true;
        }
        Ok(recs)
    }

    /// Writes the ephemeral state to the lower filesystem at a clean unmount,
    /// after writeback has drained (DESIGN.md §7). The lower filesystem then
    /// holds exactly what the mount showed, ignored files included.
    ///
    /// Every lower entry the overlay does not have is a leftover ephemeral
    /// object (the persistent ones are all applied by now) and is deleted.
    /// Ephemeral objects that are new, changed or moved are rewritten whole.
    /// Their paths go to `.pavo/spilling` first, so that recovery can delete
    /// a half-written spill instead of trusting it.
    pub fn spill(&self) -> io::Result<()> {
        if !self.classifier.lock().unwrap().enabled() {
            return Ok(());
        }
        let mut ns = self.ns.write().unwrap();
        let open: Vec<Arc<Node>> = self.nodes.read().unwrap().values().cloned().collect();
        for n in open {
            let mut st = n.st.lock().unwrap();
            self.pt_verify(&n, &mut st, false).map_err(errno_io)?;
        }
        let mut deletes: Vec<Vec<u8>> = Vec::new();
        // (node, the path of this name): a file may have several.
        let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut touch: Vec<u64> = Vec::new();
        let mut links_to_make: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut stack = vec![ROOT];
        while let Some(d) = stack.pop() {
            if !ns.dirs.get(&d).is_some_and(|x| x.loaded) {
                continue;
            }
            let Some(dpath) = ns.path_of(d) else { continue };
            let lower_names: HashSet<Vec<u8>> = match self.lower.open_path(&dpath, libc::O_RDONLY | libc::O_DIRECTORY) {
                Ok(fd) => sys::read_dir(fd.as_fd())?
                    .into_iter()
                    .map(|e| e.name)
                    .filter(|n| !(d == ROOT && n == lower::META_DIR))
                    .collect(),
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => HashSet::new(),
                Err(e) => return Err(e),
            };
            let entries: Vec<(Vec<u8>, u64)> =
                ns.dirs[&d].entries.iter().map(|(n, (i, _))| (n.as_bytes().to_vec(), *i)).collect();
            let names: HashSet<&Vec<u8>> = entries.iter().map(|(n, _)| n).collect();
            for n in &lower_names {
                if !names.contains(n) {
                    deletes.push(join_path(&dpath, n));
                }
            }
            for (name, ino) in &entries {
                let class = self.class_of(&mut ns, *ino).map_err(errno_io)?;
                let node = self.node(*ino).map_err(errno_io)?;
                let (dirty, moved) = {
                    let st = node.st.lock().unwrap();
                    (st.eph_dirty, st.moved)
                };
                // An ignored file with several names is rewritten whole (one
                // name written, the others linked): its lower names need not
                // be one inode.
                let multi = node.kind != Kind::Dir && ns.links.get(ino).is_some_and(|l| l.len() > 1);
                let in_place = !multi && node.st.lock().unwrap().lower_copy && !moved && lower_names.contains(name);
                if class == Class::Ephemeral && !(in_place && (!dirty || node.kind == Kind::Dir)) {
                    if lower_names.contains(name) {
                        deletes.push(join_path(&dpath, name));
                    }
                    writes.push((*ino, join_path(&dpath, name)));
                    continue;
                }
                if class == Class::Ephemeral && dirty {
                    touch.push(*ino); // a directory whose attributes changed
                }
                if class == Class::Persistent && node.kind != Kind::Dir {
                    // An ignored name of a persistent file must be a link to
                    // the file's lower copy (writeback made every kept name).
                    let path = join_path(&dpath, name);
                    if !lower_names.contains(name) {
                        links_to_make.push((*ino, path));
                    } else if let Some(kept) = self.persistent_name(&mut ns, *ino).filter(|k| *k != path) {
                        if !same_lower_inode(&self.lower, &path, &kept) {
                            deletes.push(path.clone());
                            links_to_make.push((*ino, path));
                        }
                    }
                }
                if node.kind == Kind::Dir {
                    stack.push(*ino);
                }
            }
        }
        if deletes.is_empty() && writes.is_empty() && touch.is_empty() && links_to_make.is_empty() {
            return Ok(());
        }
        // Everything to be written must not depend on lower copies we are
        // about to delete.
        let mut subtrees: Vec<(u64, Vec<u8>)> = Vec::new();
        // Persistent files that also have a name inside a rewritten ignored
        // subtree: that name becomes a link to the kept copy.
        let mut persistent_in_subtrees: HashMap<u64, Vec<u8>> = HashMap::new();
        for (ino, path) in &writes {
            for n in self.load_subtree(&mut ns, *ino).map_err(errno_io)? {
                let node = self.node(n).map_err(errno_io)?;
                if node.kind != Kind::Dir && self.class_of(&mut ns, n).map_err(errno_io)? == Class::Persistent {
                    if let Some(kept) = self.persistent_name(&mut ns, n) {
                        persistent_in_subtrees.insert(n, kept);
                        continue;
                    }
                }
                let mut st = node.st.lock().unwrap();
                self.detach(&node, &mut st).map_err(errno_io)?;
            }
            subtrees.push((*ino, path.clone()));
        }
        let mut marker = String::new();
        for (_, p) in &subtrees {
            marker.push_str(&hex(p));
            marker.push('\n');
        }
        let mfd = sys::openat_beneath(self.lower.root(), SPILLING, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o600)?;
        sys::pwrite_all(mfd.as_fd(), marker.as_bytes(), 0)?;
        sys::fdatasync(mfd.as_fd())?;
        drop(mfd);
        self.lower.syncfs()?;
        // One entry that fails is reported and left out; the spill goes on.
        // Stopping would leave the marker, and recovery would then discard
        // every ignored file the spill had written.
        let mut failed = 0u64;
        let note = |failed: &mut u64, what: &str, p: &[u8], e: io::Error| {
            log::error!("spill: {what} {}: {e}", String::from_utf8_lossy(p));
            *failed += 1;
        };
        for p in &deletes {
            if let Err(e) = remove_lower(&self.lower, p) {
                note(&mut failed, "deleting", p, e);
            }
        }
        let mut written: HashMap<u64, Vec<u8>> = HashMap::new();
        // Persistent files are in the lower filesystem under their kept
        // names; ignored names (here and inside rewritten subtrees) link there.
        let mut later_links = Vec::new();
        for (ino, path) in &links_to_make {
            if let Some(kept) = self.persistent_name(&mut ns, *ino) {
                written.insert(*ino, kept);
                later_links.push((*ino, path.clone()));
            }
        }
        written.extend(persistent_in_subtrees);
        for (ino, path) in &subtrees {
            if let Err(e) = self.spill_subtree(&ns, *ino, path, &mut written, &mut failed) {
                note(&mut failed, "writing", path, e);
            }
        }
        // Links to kept copies, once every directory they go into exists.
        for (ino, path) in &later_links {
            if let Err(e) = self.spill_link(*ino, path, &written) {
                note(&mut failed, "linking", path, e);
            }
        }
        for ino in touch {
            if let Some(path) = ns.path_of(ino) {
                let node = self.node(ino).map_err(errno_io)?;
                let st = node.st.lock().unwrap();
                let r = self.lower.parent(&path).and_then(|(dir, name)| set_attrs(dir.as_fd(), &name, node.kind, &st));
                if let Err(e) = r {
                    note(&mut failed, "setting attributes of", &path, e);
                }
            }
        }
        self.lower.syncfs()?;
        let c = cstr(SPILLING)?;
        // SAFETY: valid C string.
        sys::cvt(unsafe { libc::unlinkat(std::os::fd::AsRawFd::as_raw_fd(&self.lower.root()), c.as_ptr(), 0) })?;
        self.lower.syncfs()?;
        if failed > 0 {
            return Err(io::Error::other(format!("{failed} entries could not be spilled (see above); the rest were")));
        }
        Ok(())
    }

    /// Links `path` to the lower copy already written for `ino`.
    fn spill_link(&self, ino: u64, path: &[u8], written: &HashMap<u64, Vec<u8>>) -> io::Result<()> {
        let first = &written[&ino];
        let (dir, name) = self.lower.parent(path)?;
        let (fdir, fname) = self.lower.parent(first)?;
        // SAFETY: valid C strings and descriptors.
        sys::cvt(unsafe {
            libc::linkat(
                std::os::fd::AsRawFd::as_raw_fd(&fdir),
                fname.as_ptr(),
                std::os::fd::AsRawFd::as_raw_fd(&dir),
                name.as_ptr(),
                0,
            )
        })?;
        Ok(())
    }

    fn spill_subtree(
        &self,
        ns: &Ns,
        ino: u64,
        path: &[u8],
        written: &mut HashMap<u64, Vec<u8>>,
        failed: &mut u64,
    ) -> io::Result<()> {
        let node = self.node(ino).map_err(errno_io)?;
        let (dir, name) = self.lower.parent(path)?;
        let dfd = std::os::fd::AsRawFd::as_raw_fd(&dir);
        if written.contains_key(&ino) {
            // Another name of a file already in the lower filesystem.
            return self.spill_link(ino, path, written);
        }
        let mut st = node.st.lock().unwrap();
        // SAFETY (all calls below): valid C strings and descriptors.
        match node.kind {
            Kind::Dir => {
                sys::cvt(unsafe { libc::mkdirat(dfd, name.as_ptr(), 0o700) })?;
            }
            Kind::File if st.backing.as_ref().is_some_and(|b| b.staged.as_ref().is_some_and(|s| s.name.is_some())) => {
                // Evicted to staging: checked, then moved into place.
                let fd = self.lower_fd(&node, &mut st).map_err(errno_io)?;
                let size = st.size;
                let b = st.backing.as_mut().unwrap();
                if let Err(c) = b.sums.verify(fd.as_fd(), size)? {
                    log::error!("spill: {} has a corrupt block ({}); not written", String::from_utf8_lossy(path), c.block);
                    self.counters.corrupt.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                let staged = b.staged.as_mut().unwrap();
                let sdir = self.lower.open_path(lower::STAGING, libc::O_PATH | libc::O_DIRECTORY)?;
                let sname = staged.name.as_ref().unwrap();
                sys::cvt(unsafe {
                    libc::renameat2(
                        std::os::fd::AsRawFd::as_raw_fd(&sdir),
                        sname.as_ptr(),
                        dfd,
                        name.as_ptr(),
                        libc::RENAME_NOREPLACE,
                    )
                })?;
                staged.name = None;
                written.insert(ino, path.to_vec());
            }
            Kind::File => {
                let fd = sys::cvt(unsafe {
                    libc::openat(dfd, name.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, 0o600)
                })?;
                // SAFETY: fresh descriptor we own.
                let fd: OwnedFd = unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) };
                if let Content::Mem(m) = &st.content {
                    let mut off = 0u64;
                    while off < st.size {
                        let mut chunk = Vec::new();
                        match m.read(off, 1 << 20, &mut chunk) {
                            Ok(()) => {}
                            Err(memfile::Error::Io(e)) => return Err(e),
                            Err(memfile::Error::Corrupt(c)) => {
                                // Never write corrupt data down. An ignored file
                                // has no other copy: leave it out.
                                log::error!(
                                    "spill: {} has a corrupt block ({}); not written",
                                    String::from_utf8_lossy(path),
                                    c.block
                                );
                                drop(fd);
                                // SAFETY: valid C string and descriptor.
                                unsafe { libc::unlinkat(dfd, name.as_ptr(), 0) };
                                written.remove(&ino);
                                return Ok(());
                            }
                        }
                        if chunk.is_empty() {
                            break;
                        }
                        if chunk.iter().any(|&b| b != 0) {
                            sys::pwrite_all(fd.as_fd(), &chunk, off)?;
                        }
                        off += chunk.len() as u64;
                    }
                }
                sys::ftruncate(fd.as_fd(), st.size)?;
                written.insert(ino, path.to_vec());
            }
            Kind::Symlink => {
                let t = cstr(st.target.as_deref().unwrap_or_default())?;
                sys::cvt(unsafe { libc::symlinkat(t.as_ptr(), dfd, name.as_ptr()) })?;
                written.insert(ino, path.to_vec());
            }
            Kind::Fifo | Kind::Socket | Kind::Char | Kind::Block => {
                sys::cvt(unsafe { libc::mknodat(dfd, name.as_ptr(), st.mode, st.rdev as libc::dev_t) })?;
                written.insert(ino, path.to_vec());
            }
        }
        if node.kind == Kind::Dir {
            let children: Vec<(Vec<u8>, u64)> = ns
                .dirs
                .get(&ino)
                .map(|d| d.entries.iter().map(|(n, (i, _))| (n.as_bytes().to_vec(), *i)).collect())
                .unwrap_or_default();
            drop(st);
            for (n, child) in children {
                let p = join_path(path, &n);
                if let Err(e) = self.spill_subtree(ns, child, &p, written, failed) {
                    log::error!("spill: writing {}: {e}", String::from_utf8_lossy(&p));
                    *failed += 1;
                }
            }
            let st = node.st.lock().unwrap();
            return set_attrs(dir.as_fd(), &name, node.kind, &st);
        }
        set_attrs(dir.as_fd(), &name, node.kind, &st)
    }

    fn readdir_common(&self, _ctx: &Ctx, ino: u64, _fh: u64, offset: u64, out: &mut DirBuf) -> Result<()> {
        self.prefetch_dir(ino)?;
        // Collect what to send under the namespace lock, then build entries.
        let (parent, items) = {
            let mut ns = self.ns.write().unwrap();
            self.load_dir(&mut ns, ino)?;
            let parent = ns.parent_of(ino);
            let d = ns.dirs.get_mut(&ino).unwrap();
            // A stream stops at the entries that existed when it started (or
            // was rewound): a name renamed or created meanwhile gets a new
            // cookie past the reader, and without the stop a program renaming
            // each entry it reads would never finish (xfstests generic/736).
            // Streams share it: one starting later moves it on, to entries
            // that are new to the others, which POSIX leaves to the
            // filesystem.
            if offset == 0 || d.stream_end.is_none() {
                d.stream_end = Some(d.next_cookie.max(3));
            }
            let end = d.stream_end.unwrap();
            let d = &*d;
            let start = offset.max(2) + 1;
            let items: Vec<(u64, OsString, u64)> = d
                .order
                .range(start..end.max(start))
                .map(|(cookie, name)| (*cookie, name.clone(), d.entries[name].0))
                .collect();
            (parent, items)
        };
        let plus = out.is_plus();
        if offset < 1 && !add_dot(out, plus, self.shown_ino(ino), 1, ".") {
            return Ok(());
        }
        if offset < 2 && !add_dot(out, plus, self.shown_ino(parent), 2, "..") {
            return Ok(());
        }
        for (cookie, name, child) in items {
            let Ok(node) = self.node(child) else { continue };
            let mut st = node.st.lock().unwrap();
            let shown = Self::stat_ino(child, &st);
            if plus {
                let entry = Entry { attr: self.attr_of(&node, &st), generation: 0, entry_ttl: TTL, attr_ttl: attr_ttl(&st) };
                if !out.add_plus(Some(&entry), shown, cookie, dtype(node.kind), &name) {
                    break;
                }
                st.nlookup += 1;
            } else if !out.add(shown, cookie, dtype(node.kind), &name) {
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

const SPILLING: &[u8] = b".pavo/spilling";

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Whether the requesting process has `gid` as its group or a supplementary
/// one (/proc/<pid>/status; unreadable counts as not).
fn caller_in_group(ctx: &Ctx, gid: u32) -> bool {
    if ctx.gid == gid {
        return true;
    }
    std::fs::read_to_string(format!("/proc/{}/status", ctx.pid)).is_ok_and(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("Groups:"))
            .is_some_and(|g| g.split_whitespace().any(|x| x.parse() == Ok(gid)))
    })
}

fn join_path(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = dir.to_vec();
    if !p.is_empty() {
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

fn errno_io(e: Errno) -> io::Error {
    io::Error::from_raw_os_error(e.0)
}

/// Whether two lower paths name the same inode.
fn same_lower_inode(lower: &Lower, a: &[u8], b: &[u8]) -> bool {
    let st = |p: &[u8]| -> Option<(u64, u64)> {
        let (d, n) = lower.parent(p).ok()?;
        let s = sys::fstatat(d.as_fd(), &n, libc::AT_SYMLINK_NOFOLLOW).ok()?;
        Some((s.st_dev, s.st_ino))
    };
    matches!((st(a), st(b)), (Some(x), Some(y)) if x == y)
}

/// Removes a lower path and everything below it; a missing path is fine.
fn remove_lower(lower: &Lower, path: &[u8]) -> io::Result<()> {
    let (dir, name) = match lower.parent(path) {
        Ok(p) => p,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => return Ok(()),
        Err(e) => return Err(e),
    };
    crate::apply::remove_tree(dir.as_fd(), &name)
}

/// Sets owner, mode, xattrs and times of `dir/name` from a node's state.
fn set_attrs(dir: std::os::fd::BorrowedFd, name: &std::ffi::CStr, kind: Kind, st: &NodeState) -> io::Result<()> {
    let dfd = std::os::fd::AsRawFd::as_raw_fd(&dir);
    // SAFETY: valid C strings and descriptors.
    sys::cvt(unsafe { libc::fchownat(dfd, name.as_ptr(), st.uid, st.gid, libc::AT_SYMLINK_NOFOLLOW) })?;
    if kind != Kind::Symlink {
        // SAFETY: as above; not a symlink, so following is harmless.
        sys::cvt(unsafe { libc::fchmodat(dfd, name.as_ptr(), st.mode & 0o7777, 0) })?;
    }
    if let Some(x) = &st.xattrs {
        // An object left in place has the lower copy's xattrs: those the node
        // no longer has go (an ignored directory's removexattr, which is not
        // logged, reached nothing else; the crash test found it). PAVO's own
        // stay.
        for k in sys::listxattrat(dir, name)? {
            if !k.starts_with(lower::RESERVED_PREFIX) && !x.contains_key(&k) {
                match sys::removexattrat(dir, name, &cstr(&k)?) {
                    Err(e) if e.raw_os_error() == Some(libc::ENODATA) => {}
                    r => r?,
                }
            }
        }
        for (k, v) in x {
            sys::setxattrat(dir, name, &cstr(k)?, v, 0)?;
        }
    }
    sys::utimensat(dir, name, Some((st.atime.sec, st.atime.nsec)), Some((st.mtime.sec, st.mtime.nsec)))
}

fn add_dot(out: &mut DirBuf, plus: bool, ino: u64, cookie: u64, name: &str) -> bool {
    let dt = libc::DT_DIR as u32;
    if plus { out.add_plus(None, ino, cookie, dt, OsStr::new(name)) } else { out.add(ino, cookie, dt, OsStr::new(name)) }
}
