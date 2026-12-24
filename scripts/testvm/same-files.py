#!/usr/bin/env python3
"""How much of some work trees is the same files, which could be stored once:
    same-files.py DIR...
Of the tracked files and of the ignored ones, by whole-file SHA-256: how many
there are, how many different ones, and what one copy of each would save, in one
tree and across all of them. And how fast one CPU hashes."""
import collections, hashlib, os, subprocess, sys, time

def listed(d, *how):
    out = subprocess.run(["git", "-C", d, "ls-files", "-z", *how], capture_output=True, check=True).stdout
    return [p for p in out.decode(errors="surrogateescape").split("\0") if p]
def pages(n): return -(-n // 4096) * 4096
seen = {"tracked": [], "ignored": []}; spent = hashed = 0
for d in sys.argv[1:]:
    for kind, how in (("tracked", ()), ("ignored", ("-o", "-i", "--exclude-standard"))):
        files = {}
        for p in listed(d, *how):
            q = os.path.join(d, p)
            if os.path.islink(q) or not os.path.isfile(q): continue
            b = open(q, "rb").read(); t = time.process_time()
            files[p] = hashlib.sha256(b"blob %d\0" % len(b) + b).digest(), len(b)
            spent += time.process_time() - t; hashed += len(b)
        seen[kind].append(files)
print(f"{'':28} {'files':>8} {'MiB':>8} {'different':>10} {'MiB':>8} {'saved':>6}")
def row(what, files):
    files = [f for f in files if f[1]]
    if not files: return
    all_, one = sum(pages(n) for _, n in files), sum(pages(n) for _, n in set(files))
    print(f"{what:28} {len(files):8} {all_ >> 20:8} {len(set(files)):10} {one >> 20:8} {100 * (all_ - one) // all_:5}%")
for kind, trees in seen.items():
    row(f"{kind}, one tree", trees[0].values()); row(f"{kind}, all {len(trees)}", [f for t in trees for f in t.values()])
    if len(trees) > 1:
        a, b = trees[:2]; differ = collections.Counter()
        for p in a.keys() & b.keys():
            if a[p] != b[p]: differ[os.path.splitext(p)[1] or os.path.basename(p)] += a[p][1]
        print(f"  the same path, and not the same: {sum(a[p] != b[p] for p in a.keys() & b.keys())} of {len(a.keys() & b.keys())}; "
              + ", ".join(f"{k} {v >> 20} MiB" for k, v in differ.most_common(6)))
print(f"hashed at {hashed / spent / 2**30:.2f} GiB/s of one CPU")
