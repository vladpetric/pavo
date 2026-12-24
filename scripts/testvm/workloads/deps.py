#!/usr/bin/env python3
"""What each module needs of the ones before it: the file deps, for build.sh.

deps.py DIR, where DIR has been built with SERIAL set. A file in DIR/prefix is
from the module during whose build it was made (its ctime). A module needs those
whose files are in what its build has written down: make's and ninja's
dependencies, CMake's inputs and what it said that it found, configure's and
meson's results. The compiler's and the other tools' are not here (they are
written by hand): all else needs them all.
"""
import bisect
import os
import re
import sys

root = sys.argv[1]
prefix = f"{root}/prefix"
W = b"/run/w/prefix/"  # as the build sees it

done = sorted((os.stat(f"{root}/build/.done/{m}").st_mtime, m) for m in os.listdir(f"{root}/build/.done"))
ends = [t for t, _ in done]
names = [m for _, m in done]


def owner(path):
    try:
        t = os.lstat(path).st_ctime
    except OSError:
        return None
    i = bisect.bisect_left(ends, t)
    return names[i] if i < len(names) else None


owners, libs = {}, {}
for d, _, files in os.walk(prefix):
    for f in files:
        p = f"{d}/{f}"
        owners[p] = owner(p)
        if m := re.match(r"lib(.+)\.so$", f):
            libs[m[1].encode()] = owners[p]

RECORDS = re.compile(
    r"build\.ninja|\.ninja_deps|CMakeCache\.txt|config\.(status|log)|meson-log\.txt|Makefile|link\.txt|config\.mk"
    r"|DependInfo\.cmake|Makefile\.cmake|compiler_depend\..*|.*\.(d|Po|Plo|pc)"
)
with open(f"{root}/build/modules.mk") as h:
    order = [m.removeprefix(".done/") for m in h.readline().split()[1:]]
order = [m for m in order[order.index("meson") + 1 :] if m in names]
needs = {}
for m in order:
    found = set()
    for d, _, files in os.walk(f"{root}/build/{m}"):
        for f in files:
            if not RECORDS.fullmatch(f):
                continue
            with open(f"{d}/{f}", "rb") as h:
                data = h.read()
            for p in re.findall(re.escape(W) + rb"([^\s\"';:,()\\\0<>|&$]+)", data):
                p = os.path.normpath(f"{prefix}/{os.fsdecode(p)}")
                found.add(owners.get(p) or (owner(os.path.realpath(p)) if os.path.isfile(p) else None))
            if f != "config.log":  # there, what was only tried, too
                found |= {libs.get(x) for x in re.findall(rb"(?<![\w-])-l([\w+.-]+)", data)}
    # QML modules: looked for, but in no file that is a target's input
    with open(f"{root}/log/{m}.log", encoding="utf-8", errors="replace") as h:
        for q in re.findall(r"^-- Found (\S+)-QMLModule: TRUE", h.read(), re.M):
            found.add(owner(f"{prefix}/usr/qml/{q.replace('.', '/')}/qmldir"))
    needs[m] = found - {None, m}

# without what comes with another one's
closure = {}
for m in order:
    before = {n for n in needs[m] if n in closure}
    closure[m] = before.union(*(closure[n] for n in before))
    direct = {n for n in before if not any(n in closure[o] for o in before)}
    print(f"{m}: {' '.join(sorted(direct, key=order.index))}".rstrip())
