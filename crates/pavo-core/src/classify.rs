//! Classifying paths as persistent or ephemeral, the way git sees them
//! (DESIGN.md §7).
//!
//! * Everything under `.git/` is persistent.
//! * A tracked path (in the index), or a directory with tracked paths below
//!   it, is persistent, even if an ignore rule matches it.
//! * Otherwise a path is ephemeral when git ignores it: an ignore rule
//!   matches it, or any directory above it is ignored (git does not look
//!   inside ignored directories, so a negation cannot re-include anything
//!   there).
//! * Everything else is persistent: new, untracked files survive a crash.
//!
//! Rules come from `.git/info/exclude` and every `.gitignore` from the root
//! down; a deeper file takes precedence. The classifier reads them, and the
//! index, through a callback, so it sees the overlay's current contents.

use bstr::{BStr, ByteSlice};
use gix_glob::pattern::Case;
use gix_ignore::Search;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    Persistent,
    Ephemeral,
}

/// Reads a file of the overlay by path; None when missing or unreadable.
pub type ReadFn<'a> = dyn FnMut(&[u8]) -> Option<Vec<u8>> + 'a;

pub struct Classifier {
    /// The lower root is a git work tree (has `.git`).
    enabled: bool,
    /// Tests only: every path is ignored (`-o test_ignore_all`).
    ignore_all: bool,
    /// Tracked paths and every directory above one.
    tracked: Option<Arc<Tracked>>,
    /// Per directory: the rules that apply to its children, and whether the
    /// directory itself is ignored.
    dirs: HashMap<Vec<u8>, Arc<DirRules>>,
}

#[derive(Default)]
struct Tracked {
    files: HashSet<Vec<u8>>,
    dirs: HashSet<Vec<u8>>,
}

struct DirRules {
    search: Search,
    ignored: bool,
}

fn parent_of(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => &path[..i],
        None => b"",
    }
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = dir.to_vec();
    if !p.is_empty() {
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

impl Classifier {
    pub fn new(enabled: bool) -> Classifier {
        Classifier { enabled, ignore_all: false, tracked: None, dirs: HashMap::new() }
    }

    /// Tests only: takes every path for ignored, so suites written for plain
    /// filesystems run through the ignored-file paths (passthrough, spill).
    pub fn ignore_everything(&mut self) {
        self.enabled = true;
        self.ignore_all = true;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The index changed: reload it on next use.
    pub fn invalidate_index(&mut self) {
        self.tracked = None;
    }

    /// The index changed: reloads it and returns the paths whose tracked
    /// state changed, with whether each is a directory (files and the
    /// directories above them count separately). Only these can change
    /// class: a path's class depends on its own tracked state and on the
    /// rules, and a directory's rules do not depend on the index. None when
    /// no index was loaded before, so the old state is unknown.
    pub fn reload_index(&mut self, read: &mut ReadFn) -> Option<Vec<(Vec<u8>, bool)>> {
        let old = self.tracked.take()?;
        let new = self.tracked(read);
        let mut changed: Vec<(Vec<u8>, bool)> = old.files.symmetric_difference(&new.files).map(|p| (p.clone(), false)).collect();
        changed.extend(old.dirs.symmetric_difference(&new.dirs).map(|p| (p.clone(), true)));
        Some(changed)
    }

    /// The ignore file governing `dir`'s subtree changed: drop the cached
    /// rule sets of `dir` and of every directory below it (each holds its
    /// ancestors' rules). The root's covers everything.
    pub fn invalidate_rules_under(&mut self, dir: &[u8]) {
        if dir.is_empty() {
            self.dirs.clear();
            return;
        }
        self.dirs.retain(|d, _| !(d.starts_with(dir) && (d.len() == dir.len() || d[dir.len()] == b'/')));
    }

    /// The directory whose subtree a rule file governs: a `.gitignore`'s own,
    /// the root for `.git/info/exclude`. Patterns in a `.gitignore` match
    /// only paths below its directory.
    pub fn rule_scope(path: &[u8]) -> &[u8] {
        if path == b".git/info/exclude" { b"" } else { parent_of(path) }
    }

    /// Whether a change to `path` can change classes.
    pub fn is_rule_file(path: &[u8]) -> bool {
        path == b".git/info/exclude" || path == b".gitignore" || path.ends_with(b"/.gitignore")
    }

    pub fn is_index(path: &[u8]) -> bool {
        path == b".git/index"
    }

    fn tracked(&mut self, read: &mut ReadFn) -> Arc<Tracked> {
        if let Some(t) = &self.tracked {
            return t.clone();
        }
        let t = Arc::new(load_index(read).unwrap_or_default());
        self.tracked = Some(t.clone());
        t
    }

    fn rules(&mut self, dir: &[u8], read: &mut ReadFn) -> Arc<DirRules> {
        if let Some(r) = self.dirs.get(dir) {
            return r.clone();
        }
        let r = if dir.is_empty() {
            let mut search = Search::default();
            let parse = gix_ignore::search::Ignore::default();
            if let Some(b) = read(b".git/info/exclude") {
                // Relative to the work tree root, not to .git/info.
                let _ = search.add_patterns_buffer(&b, ".git/info/exclude", None, parse);
            }
            if let Some(b) = read(b".gitignore") {
                let _ = search.add_patterns_buffer(&b, ".gitignore", Some(Path::new("")), parse);
            }
            DirRules { search, ignored: false }
        } else {
            let parent = parent_of(dir).to_vec();
            let prules = self.rules(&parent, read);
            let ignored = prules.ignored || matches_ignored(&prules.search, dir, true);
            let mut search = prules.search.clone();
            if !ignored {
                let f = join(dir, b".gitignore");
                if let Some(b) = read(&f) {
                    let source = PathBuf::from(String::from_utf8_lossy(&f).into_owned());
                    let _ = search.add_patterns_buffer(
                        &b,
                        source,
                        Some(Path::new("")),
                        gix_ignore::search::Ignore::default(),
                    );
                }
            }
            DirRules { search, ignored }
        };
        let r = Arc::new(r);
        self.dirs.insert(dir.to_vec(), r.clone());
        r
    }

    /// The class of `path` (relative to the root; never empty).
    pub fn classify(&mut self, path: &[u8], is_dir: bool, read: &mut ReadFn) -> Class {
        if !self.enabled || path == b".git" || path.starts_with(b".git/") {
            return Class::Persistent;
        }
        if self.ignore_all {
            return Class::Ephemeral;
        }
        let tracked = self.tracked(read);
        if tracked.files.contains(path) || (is_dir && tracked.dirs.contains(path)) {
            return Class::Persistent;
        }
        let rules = self.rules(parent_of(path), read);
        if rules.ignored || matches_ignored(&rules.search, path, is_dir) {
            Class::Ephemeral
        } else {
            Class::Persistent
        }
    }
}

fn matches_ignored(search: &Search, path: &[u8], is_dir: bool) -> bool {
    match search.pattern_matching_relative_path(BStr::new(path), Some(is_dir), Case::Sensitive) {
        Some(m) => !m.pattern.is_negative(),
        None => false,
    }
}

fn load_index(read: &mut ReadFn) -> Option<Tracked> {
    let data = read(b".git/index")?;
    let (state, _) = gix_index::State::from_bytes(
        &data,
        filetime::FileTime::now(),
        gix_index::hash::Kind::Sha1,
        Default::default(),
    )
    .ok()?;
    let mut t = Tracked::default();
    let backing = state.path_backing();
    for e in state.entries() {
        let p = e.path_in(backing).as_bytes().to_vec();
        let mut d = parent_of(&p);
        while !d.is_empty() {
            if !t.dirs.insert(d.to_vec()) {
                break;
            }
            d = parent_of(d);
        }
        t.files.insert(p);
    }
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn files(m: &[(&str, &str)]) -> HashMap<Vec<u8>, Vec<u8>> {
        m.iter().map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec())).collect()
    }

    #[test]
    fn basic_rules() {
        let fs = files(&[
            (".gitignore", "target/\n*.o\n!keep.o\n/root-only\n"),
            ("src/.gitignore", "gen.rs\n"),
            (".git/info/exclude", "*.swp\n"),
        ]);
        let mut read = |p: &[u8]| fs.get(p).cloned();
        let mut c = Classifier::new(true);
        use Class::*;
        for (path, dir, want) in [
            ("target", true, Ephemeral),
            ("target/debug/x", false, Ephemeral),
            ("a/target", true, Ephemeral),
            ("a/target", false, Persistent), // "target/" only matches dirs
            ("x.o", false, Ephemeral),
            ("keep.o", false, Persistent),
            ("target/keep.o", false, Ephemeral), // no re-include inside an ignored dir
            ("root-only", false, Ephemeral),
            ("a/root-only", false, Persistent),
            ("src/gen.rs", false, Ephemeral),
            ("gen.rs", false, Persistent),
            ("f.swp", false, Ephemeral),
            (".git/x.o", false, Persistent),
            ("src/main.rs", false, Persistent),
        ] {
            assert_eq!(c.classify(path.as_bytes(), dir, &mut read), want, "{path}");
        }
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new(args[0]).args(&args[1..]).current_dir(dir).output().unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// Differential test against git itself: random ignore rules and paths,
    /// classified by us and by `git check-ignore` (which also honours the
    /// index: tracked paths are never reported).
    #[test]
    fn matches_git_check_ignore() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let mut seed = 0x1234_5678_u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let names = ["a", "b", "c", "x.o", "y.log", "build", "gen"];
        let patterns = ["*.o", "build/", "/a", "b", "!x.o", "c/", "*.log", "!gen", "a/b", "**/c/x.o", "gen/", "/build"];
        for round in 0..200 {
            let dir = std::env::temp_dir().join(format!("pavo-classify-{}-{round}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            sh(&dir, &["git", "init", "-q"]);
            let mut overlay: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
            // Ignore files at a few levels.
            for at in ["", "a", "a/b", "b"] {
                if rnd(2) == 0 {
                    continue;
                }
                let mut body = String::new();
                for _ in 0..rnd(4) + 1 {
                    body.push_str(patterns[rnd(patterns.len() as u64) as usize]);
                    body.push('\n');
                }
                let rel = if at.is_empty() { ".gitignore".to_string() } else { format!("{at}/.gitignore") };
                std::fs::create_dir_all(dir.join(at)).unwrap();
                std::fs::write(dir.join(&rel), &body).unwrap();
                overlay.insert(rel.into_bytes(), body.into_bytes());
            }
            // Random paths; some tracked.
            let mut paths = Vec::new();
            for _ in 0..30 {
                let depth = rnd(3) + 1;
                let comps: Vec<&str> = (0..depth).map(|_| names[rnd(names.len() as u64) as usize]).collect();
                paths.push(comps.join("/"));
            }
            paths.sort();
            paths.dedup();
            // Keep only paths that do not conflict (a file cannot also be a dir).
            let mut kept: Vec<String> = Vec::new();
            for p in paths {
                if kept.iter().any(|k| p.starts_with(&format!("{k}/")) || k.starts_with(&format!("{p}/"))) {
                    continue;
                }
                kept.push(p);
            }
            // Not where an ignore file's directory (or the file) already is.
            kept.retain(|p| {
                !dir.join(p).exists() && !Path::new(p).ancestors().skip(1).any(|a| dir.join(a).is_file())
            });
            for p in &kept {
                let f = dir.join(p);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, "x").unwrap();
            }
            for p in kept.iter().filter(|_| rnd(3) == 0) {
                sh(&dir, &["git", "add", "-f", p]);
            }
            if let Ok(b) = std::fs::read(dir.join(".git/index")) {
                overlay.insert(b".git/index".to_vec(), b);
            }
            let mut read = |p: &[u8]| overlay.get(p).cloned();
            let mut c = Classifier::new(true);
            // Every file and every directory above one.
            let mut all: Vec<(String, bool)> = kept.iter().map(|p| (p.clone(), false)).collect();
            for p in &kept {
                let mut d = Path::new(p).parent();
                while let Some(x) = d.filter(|x| !x.as_os_str().is_empty()) {
                    all.push((x.to_string_lossy().into_owned(), true));
                    d = x.parent();
                }
            }
            all.sort();
            all.dedup();
            let tracked_dirs = load_index(&mut read).unwrap_or_default().dirs;
            for (p, is_dir) in all {
                // A directory with tracked files below it is persistent for us
                // (its tracked children must reach the log); git reports the
                // directory itself by its rules alone.
                if is_dir && tracked_dirs.contains(p.as_bytes()) {
                    continue;
                }
                let arg = if is_dir { format!("{p}/") } else { p.clone() };
                let git_says = Command::new("git").args(["check-ignore", "-q", "--", &arg]).current_dir(&dir).status().unwrap().success();
                let ours = c.classify(p.as_bytes(), is_dir, &mut read) == Class::Ephemeral;
                assert_eq!(ours, git_says, "round {round}: {arg}\nrules: {:?}", overlay.keys().map(|k| String::from_utf8_lossy(k).into_owned()).collect::<Vec<_>>());
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
