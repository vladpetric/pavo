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
//!
//! A pattern that begins with a "=" is written "\=".

/// A line of the table.
#[derive(Clone, Copy)]
pub(super) struct Rule {
    start:    u32,
    len:      u32,
    /// Its first bytes that aren't wildcards: what it matches begins so
    literal:  u32,
    /// Of those, up to the last slash: the directory all that it matches is in
    dir:      u32,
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
    /// No wildcards
    Exact,
    /// A "*", then none
    Suffix,
    Glob,
}

/// The most a table may be: rules' offsets are 32 bits, and it's read whole.
pub(super) const TEXT_MAX: usize = 16 << 20;

/// The rule on the line at @pos of @text, None if there's none on it; @pos is
/// moved to the next.
pub(super) fn parse_line(text: &[u8], pos: &mut usize) -> Option<Rule> {
    let mut start = *pos;
    let mut end = start + text[start..].iter().position(|c| *c == b'\n').unwrap_or(text.len() - start);
    *pos = end + 1;

    let rule = |start: usize, end: usize, kind| Rule {
        start: start as u32, len: (end - start) as u32, literal: 0, dir: 0, kind, negated: false, dir_only: false, path: true,
        first: 0, last: 0,
    };
    if start < end && text[start] == b'=' {
        return (start + 1 < end).then(|| rule(start + 1, end, Kind::Tracked));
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

    let pattern = &text[start..end];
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
    let dir = pattern[..literal].iter().rposition(|c| *c == b'/').map_or(0, |slash| slash + 1);
    let first = if dir < literal { pattern[dir] } else { 0 };
    // but for a "*" alone, which has nothing after it
    let last = if kind == Kind::Glob || pattern == b"*" { 0 } else { pattern[pattern.len() - 1] };
    Some(Rule { literal: literal as u32, dir: dir as u32, negated, dir_only, path, first, last, ..rule(start, end, kind) })
}

/// @order, as long as @rules, made the order that a table finds them in: by
/// directory, and in one, the last first. A tree has a thousand rules, and a
/// path few that could be its. What's tracked is after all that.
pub(super) fn sort(text: &[u8], rules: &[Rule], order: &mut [u32]) {
    for (i, o) in order.iter_mut().enumerate() {
        *o = i as u32;
    }
    heapsort(order, |a, b| {
        let key = |i: u32| (rules[i as usize].kind == Kind::Tracked, rules[i as usize].dir(text));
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
}

impl Rules<'_> {
    fn pattern(&self, r: &Rule) -> &[u8] {
        &self.text[r.start as usize..][..r.len as usize]
    }

    /// Whether what's at @path is ignored: relative to the root, with no
    /// slash at either end. All that's in an ignored directory is, but what's
    /// tracked. git's own directory never is, nor PAVO's.
    #[allow(dead_code)] // the test's: the module remembers what dir() says
    pub(super) fn ignored(&self, path: &[u8], is_dir: bool) -> bool {
        let dir = path.iter().rposition(|c| *c == b'/').map_or(&path[..0], |slash| &path[..slash]);
        self.ignored_in(self.dir(dir), path, is_dir)
    }

    /// ignored(), @path being in a directory of which dir() says @dir.
    pub(super) fn ignored_in(&self, dir: Dir, path: &[u8], is_dir: bool) -> bool {
        let start = path.iter().rposition(|c| *c == b'/').map_or(0, |slash| slash + 1);
        let name = &path[start..];
        if dir == Dir::Never || name.is_empty() || never(name, start == 0) {
            return false;
        }
        (dir == Dir::Ignored || self.excluded(path, name, is_dir)) && !self.tracked(path)
    }

    /// What the directory @path says of what's in it.
    pub(super) fn dir(&self, path: &[u8]) -> Dir {
        let mut all = Dir::Mixed;
        let mut start = 0;
        while start < path.len() {
            let end = path[start..].iter().position(|c| *c == b'/').map_or(path.len(), |n| start + n);
            let name = &path[start..end];
            if never(name, start == 0) {
                return Dir::Never;
            }
            if all == Dir::Mixed && self.excluded(&path[..end], name, true) {
                all = Dir::Ignored;
            }
            start = end + 1;
        }
        all
    }

    /// By a pattern that matches @path itself, whose last component is @name:
    /// the last one that does says.
    fn excluded(&self, path: &[u8], name: &[u8], is_dir: bool) -> bool {
        let mut last: Option<u32> = None;
        let order = &self.order[..self.order.partition_point(|i| self.rules[*i as usize].kind != Kind::Tracked)];
        let end = path[path.len() - 1];
        // those of the root, then of each directory it's in
        let mut dir = 0;
        loop {
            let first = order.partition_point(|i| self.rules[*i as usize].dir(self.text) < &path[..dir]);
            let count = order[first..].partition_point(|i| self.rules[*i as usize].dir(self.text) == &path[..dir]);
            for i in &order[first..first + count] {
                let r = &self.rules[*i as usize];
                if last.is_some_and(|last| last > *i) {
                    break;
                }
                let start = if r.path { path[dir] } else { name[0] };
                if r.first != 0 && r.first != start || r.last != 0 && r.last != end {
                    continue;
                }
                if self.matches(r, path, name, is_dir) {
                    last = Some(*i);
                    break;
                }
            }
            match path[dir..].iter().position(|c| *c == b'/') {
                Some(slash) => dir += slash + 1,
                None => return last.is_some_and(|i| !self.rules[i as usize].negated),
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

    /// Whether git tracks @path, or something in it.
    fn tracked(&self, path: &[u8]) -> bool {
        self.rules.iter().any(|r| {
            r.kind == Kind::Tracked && self.pattern(r).strip_prefix(path)
                .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
        })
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
