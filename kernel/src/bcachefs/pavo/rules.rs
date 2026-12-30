// SPDX-License-Identifier: GPL-2.0

//! Which names are ignored: a table of .gitignore patterns, for the whole
//! tree. It uses nothing of the kernel's, and is tested against git outside it
//! (kernel/tests/rules).
//!
//! The table is text, a rule a line, later ones first in force:
//! - a .gitignore pattern, as in one at the root. Those of a deeper directory
//!   are written to be so by whoever makes the table.
//! - `=PATH`: a file git tracks. It isn't ignored, whatever matches it, and
//!   nor are the directories it's in; what else is in those may be.
//! - `@PATH/`: a git repository is there. The lines after it, to the next such,
//!   are its own, relative to it; those before the first are of one at the
//!   root. What's in a repository is matched with its lines only, so not with
//!   those of one that it's in; and it isn't ignored itself, nor are the
//!   directories it's in. What's in none is matched with nothing.
//! - `#/DIR/`: the lines after it, to the next such, or a `=` or `@`, are those of
//!   the .gitignore in DIR of that repository, and go with it if it's renamed. All
//!   else that begins with a `#` says nothing.
//!
//! A pattern that begins with a "=" is written "\=", and with a "@" "\@".

/// A line of the table.
#[derive(Clone, Copy)]
pub(super) struct Rule {
    start:    u32,
    len:      u32,
    /// The repository it's of: the number of its line's rule, one more, or 0 for
    /// the root's
    repo:     u32,
    /// Its first bytes that aren't wildcards: what it matches begins so
    literal:  u32,
    /// Of those, up to the last slash: the directory all that it matches is in
    dir:      u32,
    /// Where what's matched with begins: at the name, if that is all there is
    /// after "DIR/**/", which is any name in DIR
    tail:     u32,
    kind:     Kind,
    negated:  bool,
    dir_only: bool,
    /// It has a slash, and matches paths; else it matches last components
    path:     bool,
    /// The first byte of what it matches in its directory, or of the name, and
    /// the last: 0 if that can be any. Most rules are done with by these
    first:    u8,
    last:     u8,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Tracked,
    /// Not a pattern, but where a repository is
    Repo,
    /// No wildcards
    Exact,
    /// A "*", then none
    Suffix,
    Glob,
}

/// The most a table may be: rules' offsets are 32 bits, and it's read whole.
pub(super) const TEXT_MAX: usize = 16 << 20;

/// The rule on the line at @pos of @text, None if there's none on it; @pos is
/// moved to the next. @repo is the one its line is in, 0 at first, and @number how
/// many there have been.
pub(super) fn parse_line(text: &[u8], pos: &mut usize, repo: &mut u32, number: usize) -> Option<Rule> {
    let mut start = *pos;
    let mut end = start + text[start..].iter().position(|c| *c == b'\n').unwrap_or(text.len() - start);
    *pos = end + 1;

    let rule = |start: usize, end: usize, kind| Rule {
        start: start as u32, len: (end - start) as u32, repo: *repo, literal: 0, dir: 0, tail: 0, kind, negated: false, dir_only: false, path: true,
        first: 0, last: 0,
    };
    if start < end && text[start] == b'=' {
        return (start + 1 < end).then(|| rule(start + 1, end, Kind::Tracked));
    }
    if start < end && text[start] == b'@' {
        if text[end - 1] == b'/' {
            end -= 1;
        }
        let at = rule(start + 1, end.max(start + 1), Kind::Repo);
        // one at the root begins the root's lines again
        *repo = if at.len == 0 { 0 } else { number as u32 + 1 };
        return (at.len != 0).then_some(at);
    }

    if start < end && text[end - 1] == b'\r' {
        end -= 1;
    }
    end = start + without_trailing_spaces(&text[start..end]);
    if start == end || text[start] == b'#' {
        return None;
    }
    let negated = text[start] == b'!';
    if negated {
        start += 1;
    }
    let dir_only = start < end && text[end - 1] == b'/';
    if dir_only {
        end -= 1;
    }
    let path = text[start..end].contains(&b'/');
    if start < end && text[start] == b'/' {
        start += 1;
    }
    if start == end {
        return None;
    }

    let whole = &text[start..end];
    let mut dir = whole.iter().position(|c| matches!(c, b'*' | b'?' | b'[' | b'\\')).unwrap_or(whole.len());
    dir = whole[..dir].iter().rposition(|c| *c == b'/').map_or(0, |slash| slash + 1);
    let tail = match whole[dir..].strip_prefix(b"**/") {
        Some(name) if path && !name.is_empty() && !name.contains(&b'/') => dir + 3,
        _ => 0,
    };
    let path = path && tail == 0;
    let pattern = &whole[tail..];
    let literal = pattern.iter().position(|c| matches!(c, b'*' | b'?' | b'[' | b'\\'));
    let wild = |s: &[u8]| s.iter().any(|c| matches!(c, b'*' | b'?' | b'[' | b'\\'));
    let kind = if !wild(pattern) {
        Kind::Exact
    } else if !path && pattern[0] == b'*' && !wild(&pattern[1..]) {
        Kind::Suffix
    } else {
        Kind::Glob
    };
    let literal = literal.unwrap_or(pattern.len());
    let at = if path { dir } else { 0 };
    let first = if at < literal { pattern[at] } else { 0 };
    // but for a "*" alone, which has nothing after it
    let last = if kind == Kind::Glob || pattern == b"*" { 0 } else { pattern[pattern.len() - 1] };
    Some(Rule { literal: literal as u32, dir: dir as u32, tail: tail as u32, negated, dir_only, path, first, last, ..rule(start, end, kind) })
}

/// What's after @dir in @path, if that is it or in it: nothing, or from a slash
/// or a line's end on.
fn after<'a>(path: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    path.strip_prefix(dir).filter(|rest| matches!(rest.first(), None | Some(b'/' | b'\n')))
}

/// Whether @c in a name is a wildcard in a pattern, if there's no "\" before it.
fn is_wild(c: u8) -> bool {
    matches!(c, b'*' | b'?' | b'[' | b'\\')
}

/// What's after @dir, a name, in @pattern, which has it escaped.
fn after_escaped<'a>(mut pattern: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    for c in dir {
        if is_wild(*c) {
            pattern = pattern.strip_prefix(b"\\")?;
        }
        pattern = pattern.strip_prefix(core::slice::from_ref(c))?;
    }
    Some(pattern)
}

/// @text, a table, as it is once the directory @from is @to: the repositories in it,
/// or that it is, are there; and so are the rules of the .gitignore files in it, if
/// both are in one repository, whose paths begin at @base. Those are its last then, as
/// they're of the innermost directories that they are for. A piece at a time, to @f.
/// Whether that's another table.
pub(super) fn moved<E>(text: &[u8], from: &[u8], to: &[u8], base: Option<usize>, mut f: impl FnMut(&[u8]) -> Result<(), E>)
    -> Result<bool, E>
{
    #[derive(PartialEq)]
    enum Of { Others, Moved, Gone }

    let mut other = false;
    let mut left = text;
    while !left.is_empty() {
        // of one repository
        let next = left.windows(2).position(|c| c == b"\n@").map_or(left.len(), |at| at + 1);
        let (mut lines, rest) = left.split_at(next);
        left = rest;
        let mut repo: &[u8] = b"";
        if let Some(at) = lines.strip_prefix(b"@") {
            let end = at.iter().position(|c| *c == b'\n').map_or(at.len(), |end| end + 1);
            repo = at[..end].strip_suffix(b"\n").unwrap_or(&at[..end]);
            repo = repo.strip_suffix(b"/").unwrap_or(repo);
            f(b"@")?;
            match after(&at[..end], from) {
                Some(rest) => {
                    other = true;
                    f(to)?;
                    f(rest)?;
                }
                None => f(&at[..end])?,
            }
            lines = &at[end..];
        }

        let base = base.filter(|base| *repo == from[..base.saturating_sub(1)]);
        let Some((from, to)) = base.map(|base| (&from[base..], &to[base..])) else {
            f(lines)?;
            continue;
        };
        let mut any = false;
        for moving in [false, true] {
            if moving && !any {
                break;
            }
            if moving && !lines.ends_with(b"\n") {
                f(b"\n")?;
            }
            let mut of = Of::Others;
            for line in lines.split_inclusive(|c| *c == b'\n') {
                let dir = line.strip_prefix(b"#/");
                if let Some(dir) = dir {
                    // what was at @to is gone, if its rules aren't yet
                    of = if after(dir, from).is_some() { Of::Moved } else if after(dir, to).is_some() { Of::Gone } else { Of::Others };
                    any |= of == Of::Moved;
                    other |= of != Of::Others;
                } else if line[0] == b'=' {
                    of = Of::Others;
                }
                if !moving && of == Of::Others {
                    f(line)?;
                }
                if !moving || of != Of::Moved {
                    continue;
                }
                if let Some(rest) = dir.and_then(|dir| after(dir, from)) {
                    f(b"#/")?;
                    f(to)?;
                    f(rest)?;
                    continue;
                }
                let (not, pattern) = line.split_at(line.starts_with(b"!") as usize);
                let Some(rest) = pattern.strip_prefix(b"/").and_then(|p| after_escaped(p, from)) else {
                    f(line)?;
                    continue;
                };
                f(not)?;
                f(b"/")?;
                for c in to {
                    if is_wild(*c) {
                        f(b"\\")?;
                    }
                    f(core::slice::from_ref(c))?;
                }
                f(rest)?;
            }
        }
    }
    Ok(other)
}

/// @order, as long as @rules, made the order that a table finds them in: by
/// repository, then by directory, and in one, the last first. A tree has a thousand
/// rules, and a path few that could be its. After all that is what's tracked, by
/// repository and path; and then the repositories, by path.
pub(super) fn sort(text: &[u8], rules: &[Rule], order: &mut [u32]) {
    for (i, o) in order.iter_mut().enumerate() {
        *o = i as u32;
    }
    heapsort(order, |a, b| {
        let key = |i: u32| rules[i as usize].key(text);
        key(*a).cmp(&key(*b)).then(b.cmp(a)).is_lt()
    });
}

/// @v sorted, by whether one is @less than another. core's own sort recurses,
/// with frames that a kernel's stack has no room for.
pub(super) fn heapsort<T>(v: &mut [T], less: impl Fn(&T, &T) -> bool) {
    let sift = |v: &mut [T], mut at: usize, len: usize| loop {
        let mut max = at;
        for child in [2 * at + 1, 2 * at + 2] {
            if child < len && less(&v[max], &v[child]) {
                max = child;
            }
        }
        if max == at {
            return;
        }
        v.swap(at, max);
        at = max;
    };
    let len = v.len();
    for at in (0..len / 2).rev() {
        sift(v, at, len);
    }
    for end in (1..len).rev() {
        v.swap(0, end);
        sift(v, 0, end);
    }
}

impl Rule {
    /// What it's sorted by.
    fn key<'a>(&self, text: &'a [u8]) -> (u8, u32, &'a [u8]) {
        match self.kind {
            Kind::Repo    => (2, 0, self.whole(text)),
            Kind::Tracked => (1, self.repo, self.whole(text)),
            _             => (0, self.repo, self.dir(text)),
        }
    }

    fn whole<'a>(&self, text: &'a [u8]) -> &'a [u8] {
        &text[self.start as usize..][..self.len as usize]
    }

    fn dir<'a>(&self, text: &'a [u8]) -> &'a [u8] {
        &text[self.start as usize..][..self.dir as usize]
    }
}

/// @line's length without the spaces at its end, unless they're escaped.
fn without_trailing_spaces(line: &[u8]) -> usize {
    let (mut end, mut i) = (0, 0);
    while i < line.len() {
        if line[i] == b'\\' {
            i = (i + 2).min(line.len());
            end = i;
        } else {
            i += 1;
            if line[i - 1] != b' ' {
                end = i;
            }
        }
    }
    end
}

/// The rules of one directory of a repository: from @first in the order, @count.
#[derive(Clone, Copy)]
pub(super) struct Group {
    first: u32,
    count: u32,
}

/// @f called with each group of @order, which sort() has made, in that order.
pub(super) fn groups<E>(text: &[u8], rules: &[Rule], order: &[u32], mut f: impl FnMut(Group) -> Result<(), E>) -> Result<(), E> {
    let live = order.partition_point(|i| rules[*i as usize].key(text).0 == 0);
    let dir = |at: usize| rules[order[at] as usize].key(text);
    let mut first = 0;
    for at in 1..=live {
        if at == live || dir(at) != dir(first) {
            f(Group { first: first as u32, count: (at - first) as u32 })?;
            first = at;
        }
    }
    Ok(())
}

/// The groups that names in some directory are matched with, the outermost
/// first, by number, one more: 0 is none. What a directory's inode remembers.
pub(super) type Found = [u32; 4];

/// What a directory's path says of all that's in it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Dir {
    /// Nothing: each name is matched
    Mixed,
    /// It's ignored, but for what's tracked
    Ignored,
    /// It's in git's directory, or PAVO's: nothing is ignored
    Never,
}

/// Whether what's in a directory called @name is never ignored: at the @top
/// or not.
fn never(name: &[u8], top: bool) -> bool {
    name == b".git" || top && name == b".pavo"
}

/// A table, parsed.
pub(super) struct Rules<'a> {
    pub(super) text:  &'a [u8],
    pub(super) rules: &'a [Rule],
    /// sort()'s
    pub(super) order: &'a [u32],
    /// groups()'s
    pub(super) groups: &'a [Group],
}

impl Rules<'_> {
    fn pattern(&self, r: &Rule) -> &[u8] {
        &self.text[r.start as usize..][..r.len as usize][r.tail as usize..]
    }

    /// The rule whose key() is or comes first after @key, in the order; its place
    /// there.
    fn from(&self, key: (u8, u32, &[u8])) -> usize {
        self.order.partition_point(|i| self.rules[*i as usize].key(self.text) < key)
    }

    fn at(&self, place: usize) -> Option<&Rule> {
        self.order.get(place).map(|i| &self.rules[*i as usize])
    }

    /// The repository at the directory @path, if one is.
    fn repo_at(&self, path: &[u8]) -> Option<u32> {
        let place = self.from((2, 0, path));
        self.at(place).filter(|r| r.kind == Kind::Repo && r.whole(self.text) == path).map(|_| self.order[place] + 1)
    }

    /// The repository that what's in the directory @dir is in, and where paths in
    /// it begin: the innermost one, or the root's.
    fn repo_of(&self, dir: &[u8]) -> (u32, usize) {
        // most tables have none
        if self.order.last().is_none_or(|i| self.rules[*i as usize].kind != Kind::Repo) {
            return (0, 0);
        }
        let mut end = dir.len();
        while end != 0 {
            if let Some(repo) = self.repo_at(&dir[..end]) {
                return (repo, end + 1);
            }
            end = dir[..end].iter().rposition(|c| *c == b'/').unwrap_or(0);
        }
        (0, 0)
    }

    /// Where paths begin in the repository that both @from and @to are in, or that
    /// what's at them is: None if that's not the same one.
    pub(super) fn base_of_both(&self, from: &[u8], to: &[u8]) -> Option<usize> {
        let of = |path: &[u8]| self.repo_of(&path[..path.iter().rposition(|c| *c == b'/').unwrap_or(0)]);
        (of(from).0 == of(to).0).then(|| of(from).1)
    }

    /// Those that names in the directory @dir are matched with. None if there are
    /// more than fit.
    pub(super) fn found(&self, dir: &[u8]) -> Option<Found> {
        let (repo, base) = self.repo_of(dir);
        self.found_in(repo, dir.get(base..).unwrap_or_default())
    }

    /// found(), of @dir in @repo, relative to that.
    fn found_in(&self, repo: u32, dir: &[u8]) -> Option<Found> {
        let mut found = Found::default();
        let mut n = 0;
        let mut add = |is: &dyn Fn(&[u8]) -> core::cmp::Ordering| -> Option<()> {
            let of = |g: &Group| &self.rules[self.order[g.first as usize] as usize];
            if let Ok(g) = self.groups.binary_search_by(|g| of(g).repo.cmp(&repo).then_with(|| is(of(g).dir(self.text)))) {
                *found.get_mut(n)? = g as u32 + 1;
                n += 1;
            }
            Some(())
        };
        // the root's, and then of each directory on the way, with its slash: that
        // of the last one isn't there
        add(&|d| d.cmp(b""))?;
        for end in (0..dir.len()).filter(|i| dir[*i] == b'/') {
            add(&|d| d.cmp(&dir[..end + 1]))?;
        }
        if !dir.is_empty() {
            add(&|d| d.iter().cmp(dir.iter().chain(b"/")))?;
        }
        Some(found)
    }

    /// Whether what's at @path is ignored: relative to the root, with no
    /// slash at either end. All that's in an ignored directory is, but what's
    /// tracked, or in a repository there. git's own directory never is, nor PAVO's.
    #[allow(dead_code)] // the test's: the module remembers what dir() says
    pub(super) fn ignored(&self, path: &[u8], is_dir: bool) -> bool {
        let dir = path.iter().rposition(|c| *c == b'/').map_or(&path[..0], |slash| &path[..slash]);
        self.ignored_in(self.dir(dir), self.found(dir).as_ref(), path, is_dir)
    }

    /// ignored(), @path being in a directory of which dir() says @dir, and
    /// found() @found.
    pub(super) fn ignored_in(&self, dir: Dir, found: Option<&Found>, path: &[u8], is_dir: bool) -> bool {
        let start = path.iter().rposition(|c| *c == b'/').map_or(0, |slash| slash + 1);
        let name = &path[start..];
        if dir == Dir::Never || name.is_empty() || never(name, start == 0) {
            return false;
        }
        // no rules on the way: nor did any say that the directory is
        if found.is_some_and(|f| f[0] == 0) {
            return false;
        }
        let (repo, base) = self.repo_of(&path[..start.saturating_sub(1)]);
        let inside = &path[base..];
        (dir == Dir::Ignored || self.excluded(repo, found, inside, name, is_dir)) && !self.tracked(repo, inside) && !self.has_repo(path)
    }

    /// What the directory @path says of what's in it.
    pub(super) fn dir(&self, path: &[u8]) -> Dir {
        let mut all = Dir::Mixed;
        let (mut start, mut repo, mut base) = (0, 0, 0);
        while start < path.len() {
            let end = path[start..].iter().position(|c| *c == b'/').map_or(path.len(), |n| start + n);
            let name = &path[start..end];
            if never(name, start == 0) {
                return Dir::Never;
            }
            if let Some(inner) = self.repo_at(&path[..end]) {
                (all, repo, base) = (Dir::Mixed, inner, end + 1);
            } else if all == Dir::Mixed {
                let found = self.found_in(repo, path[base..start].strip_suffix(b"/").unwrap_or_default());
                if self.excluded(repo, found.as_ref(), &path[base..end], name, true) {
                    all = Dir::Ignored;
                }
            }
            start = end + 1;
        }
        all
    }

    /// By a pattern that matches @path itself, whose last component is @name:
    /// the last one that does says. @path is relative to its @repo. @found: its
    /// directory's, or all.
    fn excluded(&self, repo: u32, found: Option<&Found>, path: &[u8], name: &[u8], is_dir: bool) -> bool {
        let mut last: Option<u32> = None;
        match found {
            Some(found) => for g in found.iter().take_while(|g| **g != 0) {
                self.last_in(&self.groups[*g as usize - 1], path, name, is_dir, &mut last);
            },
            None => for g in self.groups {
                let first = &self.rules[self.order[g.first as usize] as usize];
                if first.repo == repo && path.starts_with(first.dir(self.text)) {
                    self.last_in(g, path, name, is_dir, &mut last);
                }
            },
        }
        last.is_some_and(|i| !self.rules[i as usize].negated)
    }

    /// The last rule of @g that matches made @last, if it's later. @path is in its
    /// directory.
    fn last_in(&self, g: &Group, path: &[u8], name: &[u8], is_dir: bool, last: &mut Option<u32>) {
        let order = &self.order[g.first as usize..][..g.count as usize];
        let dir = self.rules[order[0] as usize].dir as usize;
        let (start, first, end) = (path[dir], name[0], name[name.len() - 1]);
        for i in order {
            let r = &self.rules[*i as usize];
            if last.is_some_and(|last| last > *i) {
                return;
            }
            let begins = if r.path { start } else { first };
            if r.first != 0 && r.first != begins || r.last != 0 && r.last != end {
                continue;
            }
            if self.matches(r, path, name, is_dir) {
                *last = Some(*i);
                return;
            }
        }
    }

    fn matches(&self, r: &Rule, path: &[u8], name: &[u8], is_dir: bool) -> bool {
        if r.kind == Kind::Tracked || r.dir_only && !is_dir {
            return false;
        }
        let (pattern, text) = (self.pattern(r), if r.path { path } else { name });
        match r.kind {
            Kind::Exact  => pattern == text,
            Kind::Suffix => text.ends_with(&pattern[1..]),
            _ => text.starts_with(&pattern[..r.literal as usize]) && glob(pattern, text),
        }
    }

    /// Whether git tracks @path of @repo, or something in it.
    fn tracked(&self, repo: u32, path: &[u8]) -> bool {
        self.any((1, repo, path))
    }

    /// Whether @path is a repository, or there's one in it.
    pub(super) fn has_repo(&self, path: &[u8]) -> bool {
        self.any((2, 0, path))
    }

    /// Whether there's a rule for @key's path, or for one in it.
    fn any(&self, key: (u8, u32, &[u8])) -> bool {
        let (class, repo, path) = key;
        let is = |place: usize, rest: &dyn Fn(&[u8]) -> bool| self.at(place).map(|r| r.key(self.text))
            .is_some_and(|(c, n, p)| c == class && n == repo && p.strip_prefix(path).is_some_and(rest));
        if is(self.from(key), &|rest| rest.is_empty()) {
            return true;
        }
        // "PATH/" is after "PATH-"
        let inside = self.order.partition_point(|i| {
            let (c, n, p) = self.rules[*i as usize].key(self.text);
            (c, n).cmp(&(class, repo)).then_with(|| p.iter().cmp(path.iter().chain(b"/"))).is_lt()
        });
        is(inside, &|rest| rest.first() == Some(&b'/'))
    }
}

/// Whether @p matches all of @t, as git's wildmatch() with WM_PATHNAME does.
/// No recursion: of what a failure can go back to, only the last "*", and the
/// last "**" before it, can make a difference.
fn glob(p: &[u8], t: &[u8]) -> bool {
    let (mut pi, mut ti) = (0, 0);
    // where to go on in @p, and in @t, one further each time
    let mut star: Option<(usize, usize)> = None;
    let mut starstar: Option<(usize, usize)> = None;

    loop {
        if pi < p.len() && p[pi] == b'*' {
            let first = pi;
            while pi < p.len() && p[pi] == b'*' {
                pi += 1;
            }
            let bounded = (first == 0 || p[first - 1] == b'/') && (pi == p.len() || p[pi] == b'/');
            if pi - first > 1 && bounded {
                if pi == p.len() {
                    return true;
                }
                // "**/": what's after it, at the start of any component
                pi += 1;
                starstar = Some((pi, ti));
                star = None;
            } else {
                star = Some((pi, ti));
            }
            continue;
        }

        if pi == p.len() && ti == t.len() {
            return true;
        }
        if pi < p.len() && ti < t.len() {
            if let Some(next) = one(p, pi, t[ti]) {
                (pi, ti) = (next, ti + 1);
                continue;
            }
        }

        if let Some((after, at)) = star {
            if at < t.len() && t[at] != b'/' {
                star = Some((after, at + 1));
                (pi, ti) = (after, at + 1);
                continue;
            }
        }
        let Some((after, at)) = starstar else { return false };
        let Some(slash) = t[at..].iter().position(|c| *c == b'/') else { return false };
        starstar = Some((after, at + slash + 1));
        star = None;
        (pi, ti) = (after, at + slash + 1);
    }
}

/// @c against what's at @i of @p, no "*": where that ends, if it matches.
fn one(p: &[u8], i: usize, c: u8) -> Option<usize> {
    match p[i] {
        b'?'  => (c != b'/').then_some(i + 1),
        b'\\' => (p.get(i + 1) == Some(&c)).then_some(i + 2),
        b'['  => class(p, i + 1, c),
        l     => (l == c).then_some(i + 1),
    }
}

/// The bracket expression whose inside starts at @i. One that doesn't end
/// matches nothing.
fn class(p: &[u8], mut i: usize, c: u8) -> Option<usize> {
    let negated = matches!(p.get(i)?, b'!' | b'^');
    if negated {
        i += 1;
    }
    let mut matched = false;
    let mut prev: Option<u8> = None;
    let mut first = true;
    loop {
        let mut l = *p.get(i)?;
        if l == b']' && !first {
            break;
        }
        first = false;
        if l == b'-' && prev.is_some() && *p.get(i + 1)? != b']' {
            i += 1;
            let mut hi = p[i];
            if hi == b'\\' {
                i += 1;
                hi = *p.get(i)?;
            }
            matched |= prev.is_some_and(|lo| lo <= c && c <= hi);
            prev = None;
        } else if l == b'[' && *p.get(i + 1)? == b':' {
            let name = i + 2;
            let close = name + p[name..].iter().position(|c| *c == b']')?;
            if close == name || p[close - 1] != b':' {
                // not one after all: a "["
                matched |= c == b'[';
                prev = Some(b'[');
            } else {
                matched |= named(&p[name..close - 1], c)?;
                prev = None;
                i = close;
            }
        } else {
            if l == b'\\' {
                i += 1;
                l = *p.get(i)?;
            }
            matched |= l == c;
            prev = Some(l);
        }
        i += 1;
    }
    (matched != negated && c != b'/').then_some(i + 1)
}

fn named(name: &[u8], c: u8) -> Option<bool> {
    Some(match name {
        b"alnum"  => c.is_ascii_alphanumeric(),
        b"alpha"  => c.is_ascii_alphabetic(),
        b"blank"  => c == b' ' || c == b'\t',
        b"cntrl"  => c.is_ascii_control(),
        b"digit"  => c.is_ascii_digit(),
        b"graph"  => c.is_ascii_graphic(),
        b"lower"  => c.is_ascii_lowercase(),
        b"print"  => c.is_ascii_graphic() || c == b' ',
        b"punct"  => c.is_ascii_punctuation(),
        b"space"  => matches!(c, b' ' | b'\t'..=b'\r'),
        b"upper"  => c.is_ascii_uppercase(),
        b"xdigit" => c.is_ascii_hexdigit(),
        _         => return None,
    })
}
