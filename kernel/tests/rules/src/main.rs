// SPDX-License-Identifier: GPL-2.0

//! The module's table of ignored names (pavo/rules.rs) against git: random
//! patterns and paths, each put to `git check-ignore`, which says what matched
//! it.
//!     rules-check [ROUNDS] [SEED]
//! or, which of the paths on stdin, NUL after each and a "/" at a directory's
//! end, a table ignores:
//!     rules-check --table TABLE
//! or a table once the directory FROM is TO:
//!     rules-check --moved TABLE FROM TO

#[path = "../../../src/bcachefs/pavo/rules.rs"]
mod rules;

use rules::{parse_line, Rules, TEXT_MAX};
use std::io::Write;
use std::process::{Command, Stdio};

fn parse(text: &[u8]) -> (Vec<rules::Rule>, Vec<u32>, Vec<rules::Group>) {
    assert!(text.len() <= TEXT_MAX);
    let (mut pos, mut repo, mut rules) = (0, 0, vec![]);
    while pos < text.len() {
        rules.extend(parse_line(text, &mut pos, &mut repo, rules.len()));
    }
    let mut order = vec![0; rules.len()];
    rules::sort(text, &rules, &mut order);
    let mut groups = vec![];
    rules::groups(text, &rules, &order, |g| Ok::<_, ()>(groups.push(g))).unwrap();
    (rules, order, groups)
}

fn is_ignored(text: &[u8], path: &[u8], is_dir: bool) -> bool {
    let (rules, order, groups) = parse(text);
    Rules { text, rules: &rules, order: &order, groups: &groups }.ignored(path, is_dir)
}

fn move_dir(text: &[u8], from: &[u8], to: &[u8]) -> (Vec<u8>, bool) {
    let (rules, order, groups) = parse(text);
    let base = Rules { text, rules: &rules, order: &order, groups: &groups }.base_of_both(from, to);
    let mut t = vec![];
    let other = rules::moved(text, from, to, base, |p| Ok::<_, ()>(t.extend(p))).unwrap();
    assert!(other || t == text);
    (t, other)
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }
}

/// Few letters, so that they meet the paths.
fn pattern(r: &mut Rng) -> String {
    const PIECES: &[&str] = &[
        "a", "b", "ab", ".", ".o", "*", "*", "*", "?", "**", "/", "/", "**/", "/**", "/**/", "[ab]", "[!a]", "[^b]",
        "[a-b]", "[]a]", "[a", "[[:alpha:]]", "[[:punct:]b]", "[[:nope:]]", "[\\a-b]", "[a-]", "\\a", "\\*", "\\", " ",
        "\\ ", "#", "!", "-", "[[:a]",
    ];
    let mut s = String::new();
    s += r.pick(&["", "", "", "!", "/", "!/", "\\!", "\\#"]);
    // as a .gitignore in a directory is written for the root
    if r.below(2) == 0 {
        for _ in 0..1 + r.below(4) {
            s += r.pick(&["a/", "a/", "b/", "ab/", "a-b/", "./", ".o/"]);
        }
        s += r.pick(&["**/", "**/", ""]);
    }
    for _ in 0..1 + r.below(5) {
        s += r.pick(PIECES);
    }
    s + r.pick(&["", "", "", "/", " "])
}

fn path(r: &mut Rng) -> String {
    let name = |r: &mut Rng| (0..1 + r.below(3)).map(|_| r.pick(&["a", "b", ".", ".o", "ab", "*", "-", "!", " ", "["]))
        .collect::<String>();
    loop {
        let p = (0..1 + r.below(6)).map(|_| match r.below(2) {
            0 => ["a", "a", "b", "ab", "a-b"][r.below(5)].to_string(),
            _ => name(r),
        }).collect::<Vec<_>>().join("/");
        if !p.split('/').any(|c| c == "." || c == "..") {
            return p;
        }
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--table") {
        let table = std::fs::read(std::env::args().nth(2).expect("a table")).unwrap();
        let (rules, order, groups) = parse(&table);
        let mut paths = vec![];
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut paths).unwrap();
        for p in paths.split(|c| *c == 0).filter(|p| !p.is_empty()) {
            let is_dir = p.ends_with(b"/");
            if (Rules { text: &table, rules: &rules, order: &order, groups: &groups }).ignored(p.strip_suffix(b"/").unwrap_or(p), is_dir) {
                std::io::stdout().write_all(&[p, b"\0"].concat()).unwrap();
            }
        }
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--moved") {
        let arg = |n| std::os::unix::ffi::OsStringExt::into_vec(std::env::args_os().nth(n).expect("TABLE FROM TO"));
        let (table, from, to) = (std::fs::read(std::env::args().nth(2).unwrap()).unwrap(), arg(3), arg(4));
        std::io::stdout().write_all(&move_dir(&table, &from, &to).0).unwrap();
        return;
    }
    let arg = |n, d| std::env::args().nth(n).map_or(d, |s: String| s.parse().expect("a number"));
    let (rounds, seed) = (arg(1, 2000), arg(2, 1));
    let dir = std::env::temp_dir().join(format!("rules-check.{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let git = |args: &[&str]| {
        let mut c = Command::new("git");
        c.arg("--git-dir").arg(dir.join("git")).arg("--work-tree").arg(".").args(args).current_dir(dir.join("work")).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
        c
    };
    std::fs::create_dir(dir.join("work")).unwrap();
    assert!(git(&["init", "-q"]).status().unwrap().success());
    std::fs::remove_dir(dir.join("work")).unwrap();

    let (mut asked, mut ignored, mut wrong) = (0, 0, 0);
    let mut r = Rng(seed as u64 * 0x9e37_79b9 + 1);
    for _ in 0..rounds {
        let text = (0..1 + [5, 5, 40][r.below(3)] * r.below(5) / 5).map(|_| pattern(&mut r) + "\n").collect::<String>();
                // git looks whether it's a directory; what doesn't exist is a file
        let work = dir.join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join(".gitignore"), &text).unwrap();
        let paths: Vec<String> = (0..40).map(|_| path(&mut r)).collect();
        for p in &paths {
            if r.below(3) == 0 {
                std::fs::create_dir_all(work.join(p)).unwrap();
            }
        }
        let mut c = git(&["check-ignore", "-z", "--stdin", "--verbose", "--non-matching", "--no-index"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all((paths.join("\0") + "\0").as_bytes()).unwrap();
        let out = c.wait_with_output().unwrap();
        // source, line, pattern, path
        let out = String::from_utf8(out.stdout).unwrap();
        let says: Vec<&str> = out.split('\0').collect();
        let is_dir: Vec<bool> = paths.iter().map(|p| work.join(p).is_dir()).collect();
        std::fs::remove_dir_all(&work).unwrap();
        assert_eq!(says.len(), paths.len() * 4 + 1, "git answered {out:?}");
        for ((p, is_dir), says) in paths.iter().zip(is_dir).zip(says.chunks(4)) {
            assert_eq!(p, says[3]);
            let git = !says[2].is_empty() && !says[2].starts_with('!');
            let ours = is_ignored(text.as_bytes(), p.as_bytes(), is_dir);
            asked += 1;
            ignored += git as usize;
            if ours != git {
                wrong += 1;
                if wrong <= 20 {
                    println!("{p:?}, directory: {is_dir}: git says {git} (by {:?}), we {ours}, of {text:?}", says[2]);
                }
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    tracked();
    deep();
    repos();
    println!("{asked} paths, {ignored} ignored, {wrong} wrong");
    std::process::exit((wrong != 0 || ignored * 10 < asked) as i32);
}

/// More directories with rules on the way than an inode remembers.
fn deep() {
    let dirs = ["a", "b", "c", "d", "e", "f", "g"];
    let mut table = String::from("t0\n");
    for n in 1..=dirs.len() {
        table += &format!("/{}/**/t{n}\n/{}/u{n}\n", dirs[..n].join("/"), dirs[..n].join("/"));
    }
    for depth in 0..=dirs.len() {
        for n in 0..=dirs.len() {
            let at = |name: String| [&dirs[..depth].iter().map(|d| d.to_string()).collect::<Vec<_>>()[..], &[name]].concat().join("/");
            assert!(is_ignored(table.as_bytes(), at(format!("t{n}")).as_bytes(), false) == (n <= depth), "t{n} at {depth}");
            assert!(is_ignored(table.as_bytes(), at(format!("u{n}")).as_bytes(), false) == (n == depth && n > 0), "u{n} at {depth}");
        }
    }
}

/// What git has no notion of: the table's "=" lines, and .git.
fn tracked() {
    let t = b"*.o\nout/\n*.lock\n=out/kept/x.o\n=a.o\n=dir\n";
    for (path, is_dir, want) in [
        ("a.o", false, false), ("b.o", false, true), ("d/a.o", false, true), ("out", true, false),
        ("out/kept", true, false), ("out/kept/x.o", false, false), ("out/kept/y", false, true), ("out/k", true, true),
        ("out/kep", true, true), (".git/index.lock", false, false), ("sub/.git/x.o", false, false),
        ("index.lock", false, true), (".pavo/x.o", false, false), ("a/.pavo/x.o", false, true), ("", true, false),
    ] {
        assert_eq!(is_ignored(t, path.as_bytes(), is_dir), want, "{path}");
    }
}

/// Repositories in a tree, and in each other: each has its own rules only.
fn repos() {
    let t = b"*.o\nvendor/\n/in/x\n=kept.o\n@in/\n*.a\n/x.b\nout/\n=t.a\n=out/k\n@in/deep/er/\n!*.a\n*.c\n@vendor/we[ird/dep/\n*.o\n";
    for (path, is_dir, want) in [
        ("a.o", false, true), ("kept.o", false, false), ("in", true, false), ("in/a.o", false, false), ("in/x", false, false),
        ("in/a.a", false, true), ("in/s/a.a", false, true), ("in/x.b", false, true), ("x.b", false, false), ("a.a", false, false),
        ("in/t.a", false, false), ("in/s/t.a", false, true), ("in/out", true, false), ("in/out/k", false, false), ("in/out/l", false, true),
        ("in/deep", true, false), ("in/deep/a.a", false, true), ("in/deep/er", true, false), ("in/deep/er/a.a", false, false),
        ("in/deep/er/a.c", false, true), ("in/a.c", false, false), ("vendor", true, false), ("vendor/a", false, true),
        ("vendor/we[ird", true, false), ("vendor/we[ird/a", false, true), ("vendor/we[ird/dep", true, false),
        ("vendor/we[ird/dep/a", false, false), ("vendor/we[ird/dep/a.o", false, true), ("vendor/we[ird/dep/.git/a.o", false, false),
        ("in-/a.o", false, true), ("in-/a.a", false, false), ("i", true, false), ("vendor/we", true, true),
    ] {
        assert_eq!(is_ignored(t, path.as_bytes(), is_dir), want, "{path}");
    }
    // moved, with what's in them
    for (t, from, to, want) in [
        ("*.o\n@a/\n*.a\n@a/b/\n*.b\n@ab/\n*.c\n@a\n*.d\n", "a", "x/y", "*.o\n@x/y/\n*.a\n@x/y/b/\n*.b\n@ab/\n*.c\n@x/y\n*.d\n"),
        // and .gitignore files: the last then, and in the place of what was there
        ("/a/x\n#/a/\n/a/x\n!/a/**/y\n#/a/b/\n/a/b/**/z\n#/ab/\n/ab/**/t\n#/c/\n/c/**/u\n=a/x\n", "a", "c",
         "/a/x\n#/ab/\n/ab/**/t\n=a/x\n#/c/\n/c/x\n!/c/**/y\n#/c/b/\n/c/b/**/z\n"),
        ("#/a*/\n/a\\*/x", "a*", "[b", "\n#/[b/\n/\\[b/x"),
        // of its repository, not of another, nor in another
        ("#/a/\n/a/x\n@r/\n#/a/\n/a/x\n@r/s/\n#/a/\n/a/x\n", "r/a", "r/b", "#/a/\n/a/x\n@r/\n#/b/\n/b/x\n@r/s/\n#/a/\n/a/x\n"),
        ("@r/\n#/a/\n/a/x\n@r/s/\n*.o\n", "r/a", "r/s/a", "@r/\n#/a/\n/a/x\n@r/s/\n*.o\n"),
        ("*.o\n#/a-b/\n/a-b/x\n# /a/\n", "a", "c", "*.o\n#/a-b/\n/a-b/x\n# /a/\n"),
    ] {
        let (is, other) = move_dir(t.as_bytes(), from.as_bytes(), to.as_bytes());
        assert_eq!((String::from_utf8(is).unwrap().as_str(), other), (want, t != want), "{from} to {to} in {t:?}");
    }
    // the root's no repository; and one there says so by itself
    for (t, path, want) in [("@a/\n*.o\n", "x.o", false), ("@a/\n*.o\n", "a/x.o", true), ("@a/\n*.o\n@\n*.c\n", "x.c", true),
                            ("@a/\n*.o\n@\n*.c\n", "a/x.c", false), ("\\@a\n", "@a", true), ("@a\n*.o\n", "a/b/x.o", true)] {
        assert_eq!(is_ignored(t.as_bytes(), path.as_bytes(), false), want, "{path} by {t:?}");
    }
}
