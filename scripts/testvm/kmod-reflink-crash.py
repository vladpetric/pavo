#!/usr/bin/env python3
"""The kernel module, in a test VM as root: the filesystem below, XFS, crashes
(its own shutdown) while files are given the same blocks (pavo/reflink.rs). What
was fsynced is all there after, in each of them.
    kmod-reflink-crash.py [ROUNDS] [SEED]"""
import os, random, shutil, subprocess, sys, tempfile, time

rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 20; r = random.Random(int(sys.argv[2]) if len(sys.argv) > 2 else 1)
top = tempfile.mkdtemp(prefix="kmod-reflink-crash.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); F, M = top + "/fs", top + "/m"
def sh(*a, **k): return subprocess.run(a, check=True, **k)
some = none = 0
try:
    os.mkdir(F); os.mkdir(M); open(top + "/rules", "w").write("*.o\n")
    sh("truncate", "-s", "2G", top + "/img"); sh("mkfs.xfs", "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", F)
    for i in range(rounds):
        sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules", F, M)
        kinds = [r.randbytes(r.choice((5000, 1 << 16, 1 << 20))) for _ in range(20)]; want = {}
        for k in range(120):
            d = kinds[k % 20]; p = f"r{i}-{k}.c"
            with open(f"{M}/{p}", "wb") as f: f.write(d); f.flush(); os.fsync(f.fileno())
            want[p] = d
        blocks = lambda: (lambda s: s.f_bfree)(os.statvfs(F))
        free = blocks(); 
        # from the first that's shared on; what's shared has to be in its log
        while blocks() <= free: time.sleep(.002)
        time.sleep(r.random() * .03)
        sh("xfs_io", "-x", "-c", r.choice(("shutdown", "shutdown -f", "shutdown -f")), F)
        subprocess.run(["umount", M], check=True); sh("umount", F); sh("mount", "-o", "loop", top + "/img", F)
        if blocks() > free: some += 1
        else: none += 1
        for p, d in want.items():
            with open(f"{F}/{p}", "rb") as f: assert f.read() == d, (i, p)
        for p in os.listdir(F): os.unlink(f"{F}/{p}")
    sh("umount", F); sh("xfs_repair", "-n", top + "/img", stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    print(f"crashed {rounds} times, {some} with some of it shared, {none} before; all there\nok")
finally:
    for d in (M, F): subprocess.run(["umount", "-l", d], check=False, stderr=subprocess.DEVNULL)
    shutil.rmtree(top, ignore_errors=True)
