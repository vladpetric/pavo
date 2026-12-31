#!/usr/bin/env python3
"""The kernel module's table of ignored names (its rules= option) for a directory:
of each git repository in it, wherever that is, and whether others are in it or it's
in one: every .gitignore, .git/info/exclude and core.excludesFile before them, and
the tracked files that these would ignore. What's in no repository isn't ignored.
    ignore-rules.py DIRECTORY > TABLE
kernel/tools/pavo-rules keeps it up to date, with this as a module. The table's
format: kernel/src/bcachefs/pavo/rules.rs. As root, git runs as each repository's
owner: what's in one could have it run any program."""
import os
import pwd
import stat
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor


def at_root(line, where):
    """LINE, of the .gitignore in directory WHERE, as one for the root."""
    line = line.rstrip(b"\r")
    if not where or not line or line.startswith(b"#"):
        return b"\\" + line if line.startswith((b"=", b"@")) else line
    neg, line = (b"!", line[1:]) if line.startswith(b"!") else (b"", line)
    # the directory's own name isn't a pattern
    where = b"".join(b"\\" + bytes([c]) if c in b"*?[\\" else bytes([c]) for c in where)
    # with a slash, but for one at its end, it's from there; else at any depth
    inside = b"/" if b"/" in line.rstrip().rstrip(b"/") else b"/**/"
    return neg + b"/" + where + inside + line.removeprefix(b"/")


def lines_of(path, flags=0):
    """A file of patterns: None if there's none that git would read."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | flags)
    except OSError:
        return None
    with open(fd, "rb") as f:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return None
        return f.read().removeprefix(b"\xef\xbb\xbf").split(b"\n")


def stamp(path):
    """Another, if the file has changed."""
    try:
        s = os.stat(path)
        return s.st_ino, s.st_size, s.st_mtime_ns
    except OSError:
        return None


def inside(path, of):
    """Whether PATH is OF, or in it."""
    return not of or path == of or path.startswith(of + b"/")


def split(path):
    d, _, name = path.rpartition(b"/")
    return d, name


class Repo:
    """One, or what has a .git and isn't yet: nothing in that is ignored."""
    def __init__(self, at):
        self.at = at
        self.ignores = {}       # directory, relative to it: its .gitignore's lines
        self.rules = b""
        self.within = set()     # what repositories it's in track of what's in it
        self.reads = {}         # what git reads of it but .gitignore files: how it was
        self.gitdir = None
        self.wrong = None       # why it has no rules


class Tree:
    """The repositories in the directory TOP, and their rules."""
    def __init__(self, top):
        self.top = os.fsencode(os.path.abspath(top))
        self.repos = {}
        self.rescan(b"")

    def path(self, *parts):
        return os.path.join(self.top, *[p for p in parts if p])

    def git(self, repo, *args, check=True):
        """Its output: a table made without it would have tracked files in RAM."""
        at, who = self.path(repo.at), {}
        env = {**os.environ, "GIT_OPTIONAL_LOCKS": "0", "GIT_LITERAL_PATHSPECS": "1"}
        if os.geteuid() == 0:
            s = os.stat(at)
            try:
                home = pwd.getpwuid(s.st_uid).pw_dir
            except KeyError:
                home = "/"
            env = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": home, "GIT_OPTIONAL_LOCKS": "0", "GIT_LITERAL_PATHSPECS": "1"}
            who = {"user": s.st_uid, "group": s.st_gid, "extra_groups": []}
        return subprocess.run(["git", "-C", at, *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=check, env=env, cwd="/", **who).stdout

    def around(self, path):
        """The innermost repository that PATH is in, not at."""
        while path:
            path = split(path)[0]
            if path in self.repos:
                return self.repos[path]
        return None

    def rescan(self, at):
        """What's in the directory AT looked for again: it's new, or elsewhere, or
        gone, or a repository now or not any more."""
        outer = self.around(at)
        for p in [p for p in self.repos if inside(p, at)]:
            del self.repos[p]
        if outer:
            for d in [d for d in outer.ignores if inside(os.path.join(outer.at, d) if d else outer.at, at)]:
                del outer.ignores[d]
        left, new = [(at, outer)], []
        while left:
            d, repo = left.pop()
            try:
                if stat.S_ISLNK(os.lstat(self.path(d)).st_mode) and d:
                    continue
                with os.scandir(self.path(d) or b"/") as entries:
                    names = {e.name: e.is_dir(follow_symlinks=False) for e in entries}
            except (FileNotFoundError, NotADirectoryError, PermissionError):
                continue
            if b".git" in names:
                repo = self.repos[d] = Repo(d)
                new.append(repo)
            if repo and b".gitignore" in names:
                self.read_ignore(repo, d)
            left += [(os.path.join(d, n), repo) for n, is_dir in names.items() if is_dir and n != b".git" and (d or n != b".pavo")]
        while outer:
            new.append(outer)
            outer = self.around(outer.at)
        self.refresh(new)

    def read_ignore(self, repo, d):
        rel = d[len(repo.at):].lstrip(b"/")
        lines = lines_of(self.path(d, b".gitignore"), os.O_NOFOLLOW)
        if lines is None:
            repo.ignores.pop(rel, None)
        else:
            repo.ignores[rel] = lines

    def refresh(self, repos):
        """What git says of these read again."""
        repos = list({r.at: r for r in repos}.values())
        if len(repos) > 1:
            with ThreadPoolExecutor(min(len(repos), 16)) as pool:
                list(pool.map(self.ask, repos))
        elif repos:
            self.ask(repos[0])
        # those that one has within it, of its own
        for r in repos:
            inner = [i for i in self.repos.values() if i is not r and inside(i.at, r.at)]
            for i in inner:
                i.within = {w for w in i.within if w[0] != r.at}
            if r.wrong or not inner:
                continue
            for n in range(0, len(inner), 500):
                paths = [os.path.relpath(i.at, r.at or b".") for i in inner[n:n + 500]]
                try:
                    tracked = self.git(r, "ls-files", "-z", "-c", "--", *paths)
                except (OSError, subprocess.CalledProcessError) as e:
                    # it's on its way out, or in: what's in it is told of
                    r.rules, r.wrong = b"", str(e)
                    break
                for f in tracked.split(b"\0"):
                    f = os.path.join(r.at, f) if f else b""
                    i = self.around(f)
                    if f and i is not r and i:
                        i.within.add((r.at, f[len(i.at) + 1:] if i.at else f))

    def ask(self, repo):
        """REPO's rules made anew: none, if git doesn't say what they are."""
        git = self.path(repo.at, b".git")
        repo.rules, repo.wrong, repo.gitdir = b"", None, None
        # till it's one: git makes .git first, and what's in it later
        repo.reads = {p: stamp(p) for p in [git] + [os.path.join(git, n) for n in (b"HEAD", b"objects", b"refs", b"config")]}
        try:
            # at the top of one, the first is empty; in no repository of its own,
            # it's that of one further up
            said = self.git(repo, "rev-parse", "--show-prefix", "--git-path", "index", "--git-path", "info/exclude", "--absolute-git-dir").split(b"\n")
            if len(said) != 5 or said[0]:
                raise ValueError("it isn't the top of a work tree")
            index, exclude = (os.path.join(self.path(repo.at), p) for p in said[1:3])
            repo.gitdir = said[3]
            repo.reads = {p: stamp(p) for p in (index, exclude, os.path.join(repo.gitdir, b"config"))}
            excludes = self.git(repo, "config", "-z", "--type=path", "core.excludesFile", check=False).rstrip(b"\0")
            if not excludes:
                excludes = os.path.join(os.fsencode(self.home(repo)), b".config/git/ignore")
            excludes = os.path.join(self.path(repo.at), excludes)
            repo.reads[excludes] = stamp(excludes)
            # weakest first, and a directory's before those below it
            out = [l for l in (at_root(l, b"") for p in (excludes, exclude) for l in lines_of(p) or []) if not l.startswith(b"#")]
            for where in sorted(repo.ignores, key=lambda d: d.split(b"/") if d else []):
                lines = [l for l in (at_root(l, where) for l in repo.ignores[where]) if l and not l.startswith(b"#")]
                # whose they are, for a rename of it to take them along
                out += [b"#/" + where + b"/"] * bool(where and lines) + lines
            tracked = [p for p in self.git(repo, "ls-files", "-z", "-i", "-c", "--exclude-standard").split(b"\0") if p]
            if any(b"\n" in p for p in tracked) or any(b"\n" in d for d in repo.ignores):
                raise ValueError("a name has a newline in it")
            repo.rules = b"".join(l + b"\n" for l in out if l) + b"".join(b"=" + p + b"\n" for p in tracked)
        except (OSError, ValueError, subprocess.CalledProcessError) as e:
            repo.wrong = (e.stderr.decode(errors="replace").strip() if isinstance(e, subprocess.CalledProcessError) else "") or str(e)

    def home(self, repo):
        if os.geteuid() != 0:
            return os.path.expanduser("~")
        try:
            return pwd.getpwuid(os.stat(self.path(repo.at)).st_uid).pw_dir
        except KeyError:
            return "/"

    def changed(self, paths):
        """What the module says has changed, relative to the top: a .gitignore, or
        what's in a .git, or a directory with all that's in it."""
        again, whole = {}, set()
        for p in paths:
            parts = p.split(b"/")
            if b".git" in parts:
                at = b"/".join(parts[:parts.index(b".git")])
                if (at in self.repos) != os.path.lexists(self.path(at, b".git")):
                    whole.add(at)
                git = self.path(at, b".git")
                # and those that have theirs in it: of submodules, and work trees
                again.update({r.at: r for r in self.repos.values() if r.at == at or r.gitdir and inside(r.gitdir, git)})
            elif parts[-1] == b".gitignore":
                d = split(p)[0]
                repo = self.repos.get(d) or self.around(d)
                if repo:
                    self.read_ignore(repo, d)
                    again[repo.at] = repo
            else:
                whole.add(p)
        # a repository may have its .git in one that has moved; and one that wasn't
        # any may be now
        again.update({r.at: r for r in self.repos.values() if r.wrong or r.gitdir and any(inside(r.gitdir, self.path(at)) for at in whole)})
        for at in sorted(whole):
            if not any(inside(at, other) for other in whole if other != at):
                self.rescan(at)
        self.refresh([r for r in again.values() if self.repos.get(r.at) is r])

    def table(self):
        # what can't be said has nothing ignored, nor has what it's in
        silent = [at for at in self.repos if b"\n" in at]
        out = []
        for at in sorted(self.repos):
            repo = self.repos[at]
            if b"\n" in at or any(inside(s, at) for s in silent):
                continue
            within = {w[1] for w in repo.within}
            rules = b"" if any(b"\n" in w for w in within) else repo.rules + b"".join(b"=" + w + b"\n" for w in sorted(within) if repo.rules)
            out.append((b"@" + at + b"/\n" if at else b"") + rules)
        # the kernel doesn't read an empty file
        return b"".join(out) or b"\n"


def main():
    tree = Tree(sys.argv[1])
    for r in tree.repos.values():
        if r.wrong:
            print(f"ignore-rules: {os.fsdecode(r.at) or '.'}: nothing is ignored: {r.wrong}", file=sys.stderr)
    sys.stdout.buffer.write(tree.table())


if __name__ == "__main__":
    main()
