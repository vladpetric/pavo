#!/usr/bin/env python3
"""The kernel module, in a test VM as root: what a remount read-only has saved
stays what it was, though files with the same contents are found later
(pavo/share.rs), of this mount or another; and it can change again after.
    kmod-saved.py"""
import os, random, shutil, subprocess, sys, tempfile, time

top = tempfile.mkdtemp(prefix="kmod-saved.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
def sh(*a): subprocess.run(a, check=True)
def put(p, d):
    with open(p, "wb") as f: f.write(d)
def get(p):
    with open(p, "rb") as f: return f.read()
def mount(k): sh("mount", "-i", "-t", "pavofs", "-o", f"rules={top}/rules,size=32M", f"{L}{k}", f"{M}{k}")
try:
    r = random.Random(3); sh("truncate", "-s", "1G", top + "/img"); os.mkdir(top + "/fs"); sh("mkfs.ext4", "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", top + "/fs")
    L = top + "/fs/l"; [os.mkdir(d + k) for d in (L, M) for k in "12"]; open(top + "/rules", "w").write("*.o\n")
    kinds = [r.randbytes(1 << 20) for _ in range(12)]
    for other in (False, True):
        mount("1"); mount("2"); want = {}
        # four times what fits, so most are below, and each more than once: too
        # new for any to have been looked at
        for i in range(120):
            p = f"{i}.o"; want[p] = kinds[i % 12]; put(f"{M}1/{p}", want[p])
        sh("mount", "-i", "-o", "remount,ro", M + "1")
        if other:
            for i in range(12): put(f"{M}2/{i}.o", kinds[i])
        time.sleep(5)
        for p, d in want.items(): assert get(f"{M}1/{p}") == d, ("read-only", other, p)
        if other: sh("mount", "-i", "-o", "remount,rw", M + "1"); put(M + "1/3.o", b"new"); want["3.o"] = b"new"; time.sleep(4); sh("mount", "-i", "-o", "remount,ro", M + "1"); time.sleep(3)
        sh("umount", "-i", M + "1"); sh("umount", "-i", M + "2")
        lost = [p for p, d in want.items() if get(f"{L}1/{p}") != d]
        assert not lost, f"{len(lost)} of {len(want)} files saved aren't what they were, {other=}: {lost[:5]}"
        for k in "12": shutil.rmtree(L + k); os.mkdir(L + k)
    print("ok")
finally:
    [subprocess.run(["umount", "-il", d], check=False, stderr=subprocess.DEVNULL) for d in (M + "1", M + "2", top + "/fs")]; shutil.rmtree(top, ignore_errors=True)
