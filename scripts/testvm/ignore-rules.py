#!/usr/bin/env python3
"""The kernel module's table of ignored names (its rules= option) for a work
tree: every .gitignore in it, written as if at the root, .git/info/exclude and
core.excludesFile before them, and the tracked files that these would ignore.
    ignore-rules.py WORKTREE > TABLE
kernel/tools/pavo-rules keeps it up to date. The table's format: kernel/src/bcachefs/pavo/rules.rs."""
import os
import subprocess
import sys


def git(top, *args, check=True):
    """Its output: a table made without it would have tracked files in RAM."""
    return subprocess.run(["git", "-C", top, *args], stdout=subprocess.PIPE, check=check).stdout


def at_root(line, where):
    """LINE, of the .gitignore in directory WHERE, as one for the root."""
    line = line.rstrip(b"\r")
    if not where or not line or line.startswith(b"#"):
        return b"\\" + line if line.startswith(b"=") else line
    neg, line = (b"!", line[1:]) if line.startswith(b"!") else (b"", line)
    # the directory's own name isn't a pattern
    where = b"".join(b"\\" + bytes([c]) if c in b"*?[\\" else bytes([c]) for c in where)
    # with a slash, but for one at its end, it's from there; else at any depth
    inside = b"/" if b"/" in line.rstrip().rstrip(b"/") else b"/**/"
    return neg + b"/" + where + inside + line.removeprefix(b"/")


def main():
    top = os.fsencode(os.path.abspath(sys.argv[1]))
    out = []
    # weakest first
    excludes = git(top, "config", "--type=path", "core.excludesFile", check=False).rstrip(b"\n")
    for name in (excludes, os.path.join(top, git(top, "rev-parse", "--git-path", "info/exclude").rstrip(b"\n"))):
        if name and os.path.exists(name):
            out += [at_root(l, b"") for l in open(name, "rb").read().split(b"\n")]
    # a directory's before those below it
    for d, dirs, files in os.walk(top):
        dirs[:] = sorted(n for n in dirs if n != b".git")
        if b".gitignore" in files:
            where = os.path.relpath(d, top)
            where = b"" if where == b"." else where
            out += [at_root(l, where) for l in open(os.path.join(d, b".gitignore"), "rb").read().split(b"\n")]
    out += [b"=" + p for p in git(top, "ls-files", "-z", "-i", "-c", "--exclude-standard").split(b"\0") if p]
    sys.stdout.buffer.write(b"\n".join(l for l in out if l and not l.startswith(b"#")) + b"\n")


main()
