//! Bounded exhaustive testing of PAVO's class logic (DESIGN.md §7, §13).
//!
//! A flat git work tree with three names, `a`, `b` and `c`, starts in every
//! small state: each name absent or one of two pre-PAVO inodes (so hard
//! links), and any set of the names ignored by `/.gitignore`. Every sequence
//! of successful operations up to a length bound (create, overwrite, unlink,
//! rename, link, symlink, and toggling a name's ignore rule) runs through `Pavo`
//! directly, without FUSE. Then:
//!
//! - **Crash** after every operation j, with writeback having applied the
//!   records of the first k <= j operations (and either checkpointed there
//!   or not): the start state is rebuilt, the k operations' records applied
//!   as writeback applies them, and the rest replayed by recovery. The names
//!   the recovered `.gitignore` keeps must show exactly the reference state
//!   after operation j: which exist, their content, which share an inode.
//! - **Clean unmount**: every record applied, then the spill. The whole tree,
//!   ignored names included, must be the reference's final state.
//!
//! With `EXHAUST_DIRS=1`, the names are `a`, `d/b` and `d/c` in a directory
//! that can also be renamed to `e`; rules `/d/` and `/e/` can ignore it whole
//! (git then lets no negation re-include a name in it). Rules for the names
//! in it are unanchored (`b`), so they follow it. While empty, the directory
//! can be replaced by a symlink to `.` (and back): `/d/` does not match the
//! symlink, records for names that were in the directory must not resolve
//! through it, and nothing may appear in the root under those names.
//!
//! With `EXHAUST_RULES=two`, `.git/info/exclude` is a second rule source
//! (operations toggle a name in it) and `.gitignore` lines may also negate
//! (`!/a`), overriding it, as git does.
//!
//! With `EXHAUST_INDEX=1`, names can also be tracked: an operation toggles
//! a name's path in `.git/index`, written as git does (`index.lock`, then a
//! rename over the index), and start states have any set of the names
//! tracked. A tracked path is never ignored; the recovered index must be
//! the reference's.
//!
//! With `EXHAUST_EVICT=1`, every operation is followed by an eviction of
//! everything (DESIGN.md §6.4). Writeback does not run here, so that stages
//! the ignored files; after the clean unmount staging must be empty.
//!
//! Runs as root (trusted xattrs) on a filesystem with O_DIRECT, e.g. ext4.
//! Usage: pavo-exhaust DIR MAXLEN [WORKER NWORKERS]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pavo_core::apply::{Dirty, apply};
use pavo_core::fs::{Pavo, ROOT};
use pavo_core::limits::Limits;
use pavo_core::log::{self, Log};
use pavo_core::lower::Lower;
use pavo_core::record::Record;
use pavo_core::recovery;
use pavo_fuse::{Ctx, Filesystem, SetAttr};

fn dirs() -> bool {
    std::env::var("EXHAUST_DIRS").is_ok_and(|v| v == "1")
}

/// Name i's path from the root, with the directory at `d` (dloc 0) or `e`.
fn path(i: usize, dloc: u8) -> String {
    match (dirs(), i) {
        (false, _) => ["a", "b", "c"][i].to_string(),
        (true, 0) => "a".to_string(),
        (true, _) => format!("{}/{}", ["d", "e"][dloc as usize], ["b", "c"][i - 1]),
    }
}

/// The rule pattern for name i.
fn pattern(i: usize) -> String {
    if dirs() && i > 0 { ["b", "c"][i - 1].to_string() } else { format!("/{}", path(i, 0)) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Create(usize),
    Write(usize),
    Unlink(usize),
    Rename(usize, usize),
    Link(usize, usize),
    /// Creates a symlink at the name.
    Symlink(usize),
    /// Cycles the name's `.gitignore` line: none, ignore, (negate).
    Toggle(usize),
    /// Toggles the name in `.git/info/exclude` (two rule sources only).
    Exclude(usize),
    /// Toggles xattr `user.x` on the file.
    Xattr(usize),
    /// Toggles the `/d/` rule, the `/e/` rule (directories only).
    ToggleDir,
    ToggleDirE,
    /// Renames the directory between `d` and `e` (directories only).
    RenameDir,
    /// Replaces the empty directory with a symlink, or the symlink with an
    /// empty directory (directories only).
    DirLink,
    /// Toggles the name's current path in `.git/index` (index mode only).
    Track(usize),
}

fn evicting() -> bool {
    std::env::var("EXHAUST_EVICT").is_ok_and(|v| v == "1")
}

fn index_mode() -> bool {
    std::env::var("EXHAUST_INDEX").is_ok_and(|v| v == "1")
}

/// A version 2 index listing `paths` (sorted), stat data and ids zero: the
/// classifier reads only the paths.
fn index_bytes(paths: &BTreeSet<String>) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"DIRC");
    b.extend_from_slice(&2u32.to_be_bytes());
    b.extend_from_slice(&(paths.len() as u32).to_be_bytes());
    for p in paths {
        let start = b.len();
        b.extend_from_slice(&[0u8; 24]); // ctime, mtime, dev, ino
        b.extend_from_slice(&0o100644u32.to_be_bytes());
        b.extend_from_slice(&[0u8; 12]); // uid, gid, size
        b.extend_from_slice(&[0u8; 20]); // object id
        b.extend_from_slice(&(p.len().min(0xfff) as u16).to_be_bytes());
        b.extend_from_slice(p.as_bytes());
        let len = b.len() - start;
        b.resize(start + (len + 8) / 8 * 8, 0);
    }
    let mut h = gix_hash::hasher(gix_hash::Kind::Sha1);
    h.update(&b);
    b.extend_from_slice(h.try_finalize().unwrap().as_slice());
    b
}

fn two_sources() -> bool {
    std::env::var("EXHAUST_RULES").is_ok_and(|v| v == "two")
}

fn all_ops() -> Vec<Op> {
    let mut v = Vec::new();
    for i in 0..3 {
        v.extend([Op::Create(i), Op::Write(i), Op::Unlink(i), Op::Symlink(i), Op::Toggle(i), Op::Xattr(i)]);
        if two_sources() {
            v.push(Op::Exclude(i));
        }
        if index_mode() {
            v.push(Op::Track(i));
        }
        if dirs() && i == 0 {
            v.extend([Op::ToggleDir, Op::ToggleDirE, Op::RenameDir, Op::DirLink]);
        }
        for j in 0..3 {
            if i != j {
                v.extend([Op::Rename(i, j), Op::Link(i, j)]);
            }
        }
    }
    v
}

/// The reference: names to files, file contents, the rules.
#[derive(Clone, Debug)]
struct Model {
    names: [Option<u32>; 3],
    /// File contents; a symlink's is `-> target`.
    data: HashMap<u32, String>,
    symlinks: HashSet<u32>,
    /// Files with `user.x`.
    xattr: HashSet<u32>,
    /// Per name, its `.gitignore` line: 0 none, 1 `/n`, 2 `!/n`.
    gi: [u8; 3],
    /// Names in `.git/info/exclude`.
    excl: u8,
    /// `/d/` and `/e/` in `.gitignore`; where the directory is (0 `d`, 1 `e`).
    dir_rule: bool,
    dir_rule_e: bool,
    dloc: u8,
    /// The directory is a symlink.
    dir_link: bool,
    next: u32,
    writes: u32,
    /// Paths in `.git/index`.
    tracked: BTreeSet<String>,
}

impl Model {
    /// Applies `op` if it would succeed; false if it fails (and is skipped).
    fn step(&mut self, op: Op) -> bool {
        // No name can be in the directory while it is a symlink.
        let blocked = |j: usize| self.dir_link && j > 0;
        match op {
            Op::Create(i) | Op::Symlink(i) => {
                if self.names[i].is_some() || blocked(i) {
                    return false;
                }
                let f = self.next;
                self.next += 1;
                self.names[i] = Some(f);
                if let Op::Symlink(_) = op {
                    self.symlinks.insert(f);
                    self.data.insert(f, format!("-> t{f}"));
                } else {
                    self.data.insert(f, String::new());
                }
            }
            Op::Write(i) => {
                let Some(f) = self.names[i] else { return false };
                if self.symlinks.contains(&f) {
                    return false;
                }
                self.writes += 1;
                self.data.insert(f, format!("w{}\n", self.writes));
            }
            Op::Unlink(i) => {
                if self.names[i].take().is_none() {
                    return false;
                }
            }
            Op::Rename(i, j) => {
                let Some(f) = self.names[i] else { return false };
                // Between two names of one file, rename does nothing; leave
                // it out, it logs nothing either.
                if self.names[j] == Some(f) || blocked(j) {
                    return false;
                }
                self.names[j] = Some(f);
                self.names[i] = None;
            }
            Op::Link(i, j) => {
                let Some(f) = self.names[i] else { return false };
                if self.names[j].is_some() || blocked(j) {
                    return false;
                }
                self.names[j] = Some(f);
            }
            Op::Toggle(i) => self.gi[i] = (self.gi[i] + 1) % if two_sources() { 3 } else { 2 },
            Op::Exclude(i) => self.excl ^= 1 << i,
            Op::ToggleDir => self.dir_rule = !self.dir_rule,
            Op::ToggleDirE => self.dir_rule_e = !self.dir_rule_e,
            Op::RenameDir => self.dloc ^= 1,
            Op::DirLink => {
                if self.names[1].is_some() || self.names[2].is_some() {
                    return false;
                }
                self.dir_link = !self.dir_link;
            }
            Op::Xattr(i) => {
                let Some(f) = self.names[i] else { return false };
                if self.symlinks.contains(&f) {
                    return false;
                }
                if !self.xattr.remove(&f) {
                    self.xattr.insert(f);
                }
            }
            Op::Track(i) => {
                if blocked(i) {
                    return false;
                }
                let p = path(i, self.dloc);
                if !self.tracked.remove(&p) {
                    self.tracked.insert(p);
                }
            }
        }
        true
    }

    /// `.gitignore` overrides `info/exclude`; a tracked path is never
    /// ignored.
    fn ignored(&self, i: usize) -> bool {
        if self.tracked.contains(&path(i, self.dloc)) {
            return false;
        }
        if i > 0 && (if self.dloc == 0 { self.dir_rule } else { self.dir_rule_e }) {
            return true;
        }
        match self.gi[i] {
            1 => true,
            2 => false,
            _ => self.excl & (1 << i) != 0,
        }
    }

    fn rules(&self) -> String {
        let dir = format!("{}{}", if self.dir_rule { "/d/\n" } else { "" }, if self.dir_rule_e { "/e/\n" } else { "" });
        dir
            + &(0..3)
            .filter_map(|i| match self.gi[i] {
                1 => Some(format!("{}\n", pattern(i))),
                2 => Some(format!("!{}\n", pattern(i))),
                _ => None,
            })
            .collect::<String>()
    }

    fn exclude(&self) -> String {
        (0..3).filter(|i| self.excl & (1 << i) != 0).map(|i| format!("{}\n", pattern(i))).collect()
    }
}

#[derive(Clone, Copy, Debug)]
struct Start {
    /// Per name: 0 absent, 1 inode A, 2 inode B.
    map: [u8; 3],
    /// Names `.gitignore` ignores, and names in `info/exclude`.
    ignored: u8,
    excl: u8,
    dir_rule: bool,
    /// Names whose paths are in the index.
    tracked: u8,
}

fn starts() -> Vec<Start> {
    let mut v = Vec::new();
    for m in 0..27u32 {
        let map = [(m % 3) as u8, (m / 3 % 3) as u8, (m / 9) as u8];
        // B only alongside A: the rest is A and B swapped.
        if map.contains(&2) && !map.contains(&1) {
            continue;
        }
        for ignored in 0..8 {
            for excl in 0..if two_sources() { 8 } else { 1 } {
                for dir_rule in [false, true] {
                    if dir_rule && !dirs() {
                        continue;
                    }
                    for tracked in 0..if index_mode() { 8 } else { 1 } {
                        v.push(Start { map, ignored, excl, dir_rule, tracked });
                    }
                }
            }
        }
    }
    v
}

impl Start {
    fn model(&self) -> Model {
        let gi = std::array::from_fn(|i| (self.ignored >> i) & 1);
        let mut m =
            Model {
            names: [None; 3],
            data: HashMap::new(),
            xattr: HashSet::new(),
            symlinks: HashSet::new(),
            gi,
            excl: self.excl,
            dir_rule: self.dir_rule,
            dir_rule_e: false,
            dloc: 0,
            dir_link: false,
            next: 3,
            writes: 0,
            tracked: (0..3).filter(|i| self.tracked & (1 << i) != 0).map(|i| path(i, 0)).collect(),
        };
        for i in 0..3 {
            if self.map[i] != 0 {
                let f = self.map[i] as u32;
                m.names[i] = Some(f);
                m.data.insert(f, format!("base{f}\n"));
            }
        }
        m
    }

    /// The lower filesystem before PAVO: a git work tree.
    fn build(&self, dir: &Path) {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir.join(".git/info")).unwrap();
        if dirs() {
            fs::create_dir_all(dir.join("d")).unwrap();
        }
        let m = self.model();
        fs::write(dir.join(".gitignore"), m.rules()).unwrap();
        fs::write(dir.join(".git/info/exclude"), m.exclude()).unwrap();
        if index_mode() {
            fs::write(dir.join(".git/index"), index_bytes(&m.tracked)).unwrap();
        }
        let mut first: HashMap<u8, PathBuf> = HashMap::new();
        for i in 0..3 {
            let ino = self.map[i];
            if ino == 0 {
                continue;
            }
            let p = dir.join(path(i, 0));
            match first.get(&ino) {
                Some(src) => fs::hard_link(src, &p).unwrap(),
                None => {
                    fs::write(&p, format!("base{ino}\n")).unwrap();
                    first.insert(ino, p);
                }
            }
        }
    }
}

fn ctx() -> Ctx {
    Ctx { uid: 0, gid: 0, pid: std::process::id() }
}

fn ino(fs: &Pavo, path: &str) -> u64 {
    path.split('/').fold(ROOT, |dir, name| fs.lookup(&ctx(), dir, OsStr::new(name)).expect("lookup").attr.ino)
}

fn overwrite(fs: &Pavo, name: &str, data: &str) -> Result<(), String> {
    let c = ctx();
    let i = ino(fs, name);
    fs.setattr(&c, i, &SetAttr { size: Some(0), ..Default::default() }).map_err(|e| format!("truncate: {e:?}"))?;
    if !data.is_empty() {
        let o = fs.open(&c, i, libc::O_RDWR as u32).map_err(|e| format!("open: {e:?}"))?;
        fs.write(&c, i, o.fh, 0, data.as_bytes(), 0, libc::O_RDWR as u32).map_err(|e| format!("write: {e:?}"))?;
        let _ = fs.release(&c, i, o.fh, 0);
    }
    Ok(())
}

/// Runs `op` on PAVO; `m` is the reference after it.
fn run(fs: &Pavo, op: Op, m: &Model) -> Result<(), String> {
    let c = ctx();
    // Parent directory and last component of each name (where the
    // directory is: only RenameDir moves it, below).
    let name = |i: usize| path(i, m.dloc);
    let base = |i: usize| name(i).rsplit('/').next().unwrap().to_string();
    let n = |i: usize| std::ffi::OsString::from(base(i));
    let dir = |i: usize| match name(i).rsplit_once('/') {
        Some((d, _)) => ino(fs, d),
        None => ROOT,
    };
    match op {
        Op::Create(i) => {
            let (e, o) = fs
                .create(&c, dir(i), &n(i), 0o644, 0, (libc::O_RDWR | libc::O_CREAT | libc::O_EXCL) as u32)
                .map_err(|e| format!("{e:?}"))?;
            let _ = fs.release(&c, e.attr.ino, o.fh, 0);
            Ok(())
        }
        Op::Symlink(i) => {
            let target = &m.data[&m.names[i].unwrap()][3..];
            fs.symlink(&c, dir(i), &n(i), target.as_bytes()).map(|_| ()).map_err(|e| format!("{e:?}"))
        }
        Op::Write(i) => overwrite(fs, &name(i), &m.data[&m.names[i].unwrap()]),
        Op::Unlink(i) => fs.unlink(&c, dir(i), &n(i)).map_err(|e| format!("{e:?}")),
        Op::Rename(i, j) => fs.rename(&c, dir(i), &n(i), dir(j), &n(j), 0).map_err(|e| format!("{e:?}")),
        Op::Link(i, j) => fs.link(&c, ino(fs, &name(i)), dir(j), &n(j)).map(|_| ()).map_err(|e| format!("{e:?}")),
        Op::Toggle(_) | Op::ToggleDir | Op::ToggleDirE => overwrite(fs, ".gitignore", &m.rules()),
        Op::RenameDir => {
            let (from, to) = if m.dloc == 1 { ("d", "e") } else { ("e", "d") };
            fs.rename(&c, ROOT, OsStr::new(from), ROOT, OsStr::new(to), 0).map_err(|e| format!("{e:?}"))
        }
        Op::DirLink => {
            let d = OsStr::new(["d", "e"][m.dloc as usize]);
            if m.dir_link {
                fs.rmdir(&c, ROOT, d).map_err(|e| format!("rmdir: {e:?}"))?;
                fs.symlink(&c, ROOT, d, b".").map(|_| ()).map_err(|e| format!("symlink: {e:?}"))
            } else {
                fs.unlink(&c, ROOT, d).map_err(|e| format!("unlink: {e:?}"))?;
                fs.mkdir(&c, ROOT, d, 0o755, 0).map(|_| ()).map_err(|e| format!("mkdir: {e:?}"))
            }
        }
        Op::Exclude(_) => overwrite(fs, ".git/info/exclude", &m.exclude()),
        Op::Track(_) => {
            let git = ino(fs, ".git");
            let (e, o) = fs
                .create(&c, git, OsStr::new("index.lock"), 0o644, 0, (libc::O_RDWR | libc::O_CREAT | libc::O_EXCL) as u32)
                .map_err(|e| format!("index.lock: {e:?}"))?;
            fs.write(&c, e.attr.ino, o.fh, 0, &index_bytes(&m.tracked), 0, libc::O_RDWR as u32).map_err(|e| format!("write: {e:?}"))?;
            let _ = fs.release(&c, e.attr.ino, o.fh, 0);
            fs.rename(&c, git, OsStr::new("index.lock"), git, OsStr::new("index"), 0).map_err(|e| format!("rename: {e:?}"))
        }
        Op::Xattr(i) => {
            let f = ino(fs, &name(i));
            if m.xattr.contains(&m.names[i].unwrap()) {
                fs.setxattr(&c, f, OsStr::new("user.x"), b"1", 0, 0).map_err(|e| format!("{e:?}"))
            } else {
                fs.removexattr(&c, f, OsStr::new("user.x")).map_err(|e| format!("{e:?}"))
            }
        }
    }
}

/// What the lower filesystem shows: the rules, and per name (inode, content).
fn has_xattr(p: &Path) -> bool {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
    let mut b = [0u8; 8];
    // SAFETY: valid C strings and buffer.
    unsafe { libc::lgetxattr(c.as_ptr(), c"user.x".as_ptr(), b.as_mut_ptr().cast(), b.len()) >= 0 }
}

fn observe(dir: &Path, m: &Model) -> (String, String, [Option<(u64, String, bool)>; 3]) {
    let rules = fs::read_to_string(dir.join(".gitignore")).unwrap_or_else(|_| "<missing>".into());
    let exclude = fs::read_to_string(dir.join(".git/info/exclude")).unwrap_or_else(|_| "<missing>".into());
    let names = std::array::from_fn(|i| {
        let p = dir.join(path(i, m.dloc));
        let md = fs::symlink_metadata(&p).ok()?;
        let data = if md.file_type().is_symlink() {
            format!("-> {}", fs::read_link(&p).unwrap().display())
        } else {
            fs::read_to_string(&p).unwrap_or_else(|_| "<unreadable>".into())
        };
        Some((md.ino(), data, has_xattr(&p)))
    });
    (rules, exclude, names)
}

/// Compares the lower filesystem with `m`: the names `m` keeps, or all.
fn compare(dir: &Path, m: &Model, all: bool) -> Result<(), String> {
    let (rules, exclude, got) = observe(dir, m);
    if rules != m.rules() {
        return Err(format!(".gitignore is {rules:?}, want {:?}", m.rules()));
    }
    if exclude != m.exclude() {
        return Err(format!("info/exclude is {exclude:?}, want {:?}", m.exclude()));
    }
    if index_mode() && fs::read(dir.join(".git/index")).ok() != Some(index_bytes(&m.tracked)) {
        return Err(format!("the index does not list {:?}", m.tracked));
    }
    if dirs() {
        // `/d/` does not match the symlink: it is always kept.
        let d = dir.join(["d", "e"][m.dloc as usize]);
        let kind = fs::symlink_metadata(&d).map(|md| md.file_type());
        let want_dir = !m.dir_link && (all || !m.ignored(1));
        if m.dir_link && fs::read_link(&d).ok() != Some(PathBuf::from(".")) {
            return Err(format!("{}: got {kind:?}, want a symlink to .", d.display()));
        }
        if want_dir && !kind.as_ref().is_ok_and(|k| k.is_dir()) {
            return Err(format!("{}: got {kind:?}, want a directory", d.display()));
        }
        // Nothing resolved through the symlink into the root.
        for stray in ["b", "c"] {
            if fs::symlink_metadata(dir.join(stray)).is_ok() {
                return Err(format!("stray /{stray}"));
            }
        }
    }
    let checked: Vec<usize> = (0..3).filter(|&i| all || !m.ignored(i)).collect();
    for &i in &checked {
        match (&got[i], m.names[i]) {
            (None, None) => {}
            (Some((_, data, x)), Some(f)) if *data == m.data[&f] && *x == m.xattr.contains(&f) => {}
            (g, f) => {
                return Err(format!("{}: got {g:?}, want {:?}", path(i, m.dloc), f.map(|f| (&m.data[&f], m.xattr.contains(&f)))));
            }
        }
    }
    for &i in &checked {
        for &j in &checked {
            if let (Some((x, ..)), Some((y, ..)), Some(p), Some(q)) = (&got[i], &got[j], m.names[i], m.names[j]) {
                if i < j && (x == y) != (p == q) {
                    return Err(format!("{} and {}: same inode {}, same file {}", path(i, m.dloc), path(j, m.dloc), x == y, p == q));
                }
            }
        }
    }
    Ok(())
}

struct Case<'a> {
    start: Start,
    ops: &'a [Op],
}

/// Runs one case; Err describes the first failure.
fn check(work: &Path, case: &Case) -> Result<(), String> {
    let lower_dir = work.join("lower");
    let log_path = work.join("log");
    case.start.build(&lower_dir);
    log::format(&log_path, Some(16 << 20)).map_err(|e| format!("format: {e}"))?;
    let lower = Arc::new(Lower::open(&lower_dir).unwrap());
    lower.ensure_meta().unwrap();
    let r = recovery::recover(&lower, &log_path).map_err(|e| format!("recover: {e}"))?;
    let lg = Log::start(&log_path, &r.sb, r.end).map_err(|e| format!("log: {e}"))?;
    let fs = Pavo::new(lower.clone(), Some(lg.clone()), Limits::unlimited()).map_err(|e| format!("new: {e}"))?;

    let mut models = vec![case.start.model()];
    let mut heads = vec![lg.head()];
    for (k, &op) in case.ops.iter().enumerate() {
        let mut m = models.last().unwrap().clone();
        assert!(m.step(op));
        run(&fs, op, &m).map_err(|e| format!("op {k} {op:?}: {e}"))?;
        if evicting() {
            fs.evict(u64::MAX, 0, std::time::Duration::ZERO);
        }
        models.push(m);
        heads.push(lg.head());
    }
    lg.wait_durable(lg.head()).map_err(|e| format!("durable: {e}"))?;
    let recs: Vec<(u64, Record)> = log::recover(&log_path).map_err(|e| format!("read log: {e}"))?.records;

    // Crashes.
    let crash_dir = work.join("crash");
    let n = case.ops.len();
    for j in 0..=n {
        for k in 0..=j {
            for checkpointed in [false, true] {
                if checkpointed && k == 0 {
                    continue;
                }
                case.start.build(&crash_dir);
                let l = Lower::open(&crash_dir).unwrap();
                l.ensure_meta().unwrap();
                l.bind_log(r.sb.uuid);
                let mut dirty = Dirty::Set(HashSet::new());
                // Writeback checkpoints just before a directory move (rule 3):
                // recovery never replays what came before one it applied.
                let mut floor = 0;
                for (lsn, rec) in recs.iter().filter(|(lsn, _)| *lsn < heads[k]) {
                    if rec.moves_dir() {
                        floor = *lsn;
                    }
                    apply(&l, *lsn, rec, &mut dirty).map_err(|e| format!("writeback lsn {lsn}: {e}"))?;
                }
                let from = if checkpointed { heads[k] } else { floor };
                let replay: Vec<(u64, Record)> =
                    recs.iter().filter(|(lsn, _)| *lsn >= from && *lsn < heads[j]).cloned().collect();
                recovery::replay(&l, &replay, |_| Ok(())).map_err(|e| format!("replay: {e}"))?;
                compare(&crash_dir, &models[j], false).map_err(|e| {
                    format!("crash after op {j}, writeback through op {k}{}: {e}", if checkpointed { " (checkpointed)" } else { "" })
                })?;
            }
        }
    }

    // Clean unmount: writeback drains, then the spill.
    let mut dirty = Dirty::Set(HashSet::new());
    for (lsn, rec) in &recs {
        apply(&lower, *lsn, rec, &mut dirty).map_err(|e| format!("writeback lsn {lsn}: {e}"))?;
    }
    lg.shutdown();
    fs.spill().map_err(|e| format!("spill: {e}"))?;
    compare(&lower_dir, models.last().unwrap(), true).map_err(|e| format!("clean unmount: {e}"))?;
    drop(fs);
    let left: Vec<_> = fs::read_dir(lower_dir.join(".pavo/staging")).unwrap().flatten().map(|e| e.file_name()).collect();
    if !left.is_empty() {
        return Err(format!("clean unmount: left in staging: {left:?}"));
    }
    Ok(())
}

/// Every sequence of successful operations of exactly `len` from `m`.
fn sequences(m: &Model, len: usize, ops: &[Op], prefix: &mut Vec<Op>, out: &mut Vec<Vec<Op>>) {
    if prefix.len() == len {
        out.push(prefix.clone());
        return;
    }
    for &op in ops {
        let mut next = m.clone();
        if next.step(op) {
            prefix.push(op);
            sequences(&next, len, ops, prefix, out);
            prefix.pop();
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: pavo-exhaust DIR MAXLEN [WORKER NWORKERS]");
        std::process::exit(2);
    }
    let base = PathBuf::from(&args[1]);
    let maxlen: usize = args[2].parse().unwrap();
    let (worker, nworkers): (usize, usize) =
        if args.len() >= 5 { (args[3].parse().unwrap(), args[4].parse().unwrap()) } else { (0, 1) };
    let work = base.join(format!("w{worker}"));
    fs::create_dir_all(&work).unwrap();
    let ops = all_ops();
    let verbose = std::env::var_os("EXHAUST_VERBOSE").is_some();
    let (mut cases, mut failures) = (0u64, 0u64);
    for (si, start) in starts().iter().enumerate() {
        if si % nworkers != worker {
            continue;
        }
        for len in 1..=maxlen {
            let mut seqs = Vec::new();
            sequences(&start.model(), len, &ops, &mut Vec::new(), &mut seqs);
            for seq in &seqs {
                cases += 1;
                if verbose {
                    eprintln!("case start {start:?} ops {seq:?}");
                }
                if let Err(e) = check(&work, &Case { start: *start, ops: seq }) {
                    failures += 1;
                    println!("FAIL start {start:?} ops {seq:?}: {e}");
                    if failures >= 20 {
                        println!("worker {worker}: stopping after {failures} failures ({cases} cases)");
                        return;
                    }
                }
            }
        }
    }
    println!("worker {worker}: {cases} cases, {failures} failures");
}
