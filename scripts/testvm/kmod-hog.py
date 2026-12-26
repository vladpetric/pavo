#!/usr/bin/env python3
"""The kernel module, in a test VM as root: a process that takes memory as fast
as it can gets it from files in RAM, rather than being killed; and eight do,
every other round. But one that wants more than there is, is killed, soon.
    kmod-hog.py [rounds]          in $KMOD_TMP, which needs 20 GiB, or /var/tmp
KMOD_MANY=8: so many every round. It's done on the filesystem that's there, and then
on one in a file: writing to that takes memory for the file's own blocks, too, and at
times waits so long that somebody is killed (DESIGN.md). With a debug kernel that's a
known failure: the last line says so, and it isn't "ok". With any other it fails.
KMOD_LOOP=0: only the first; 1: only the second."""
import os, random, shutil, subprocess, sys, tempfile, time

if "KMOD_LOOP" not in os.environ:
    for loop in "01":
        p = subprocess.Popen([sys.executable] + sys.argv, env={**os.environ, "KMOD_LOOP": loop}, stdout=subprocess.PIPE, text=True)
        print("in a file:" if loop == "1" else "on what's there:", flush=True)
        for line in p.stdout: print(line, end="", flush=True)
        if p.wait(): sys.exit(p.returncode if p.returncode > 0 else 1)
    sys.exit()

top = tempfile.mkdtemp(prefix="kmod-hog.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
def sh(*a): subprocess.run(a, check=True)
def info(k): return int(next(l for l in open("/proc/meminfo") if l.startswith(k + ":")).split()[1]) >> 10
rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 5; MB = 1 << 20; killed = 0; r = random.Random(7)
HOG = """
import mmap, sys
open("/proc/self/oom_score_adj", "w").write("1000")
size = int(sys.argv[1]) << 20; m = mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE | 0x4000)
page = b"h" * (4 << 20)
for at in range(0, size, 4 << 20): m[at:at + (4 << 20)] = page
print("got it", flush=True); sys.stdin.read()"""
free = shutil.disk_usage(top).free >> 30
if free < 20: os.rmdir(top); sys.exit(f"{free} GiB free there, and it needs 20: what's in RAM couldn't be written")
try:
    os.mkdir(L); os.mkdir(M); open(top + "/rules", "w").write("*.o\n")
    loop = os.environ["KMOD_LOOP"] == "1"
    if loop: sh("truncate", "-s", "20G", top + "/img"); sh("mkfs.ext4", "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", L)
    # as a disk is: without a cache of its own, which takes memory to write to
    if loop: sh("losetup", "--direct-io=on", subprocess.run(["findmnt", "-no", "SOURCE", L], stdout=subprocess.PIPE, text=True).stdout.strip())
    total = info("MemTotal"); n = total * 5 // 10 // 64; block = [r.randbytes(MB) for _ in range(8)]
    for k in range(rounds):
        sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size={total * 6 // 10}M", L, M); base = info("Shmem")
        for i in range(n):
            with open(f"{M}/m{i}.o", "wb") as f:
                for j in range(64): f.write(i.to_bytes(4, "little") + bytes([j]) + block[(i + j) % 8][5:])
        had = info("Shmem") - base; time.sleep(r.random())
        many = int(os.environ.get("KMOD_MANY", 8 if k % 2 else 1)); want = total * 7 // 10 // many // 4 * 4; t = time.time()
        hogs = [subprocess.Popen([sys.executable, "-c", HOG, str(want)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) for _ in range(many)]
        # each keeps what it has till all have
        [h.stdout.readline() for h in hogs]; took = time.time() - t; left = info("Shmem") - base
        for h in hogs: h.stdin.close()
        # one can have been killed for another, too, when it had all it wanted
        lost = sum(h.wait() != 0 for h in hogs); killed += lost > 0
        print(f"{k}: {had} MiB in RAM went to {left}: {many} wanted {want} MiB each, {lost} killed, {took:.1f} s", flush=True)
        for i in range(0, n, 7):
            with open(f"{M}/m{i}.o", "rb") as f:
                for j in range(64): assert f.read(MB) == i.to_bytes(4, "little") + bytes([j]) + block[(i + j) % 8][5:], (i, j)
        for i in range(n): os.unlink(f"{M}/m{i}.o")
        sh("umount", M)
    sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size={total * 6 // 10}M", L, M)
    for i in range(40):
        with open(f"{M}/m{i}.o", "wb") as f: [f.write(b) for b in block * 8]
    t = time.time(); h = subprocess.run([sys.executable, "-c", HOG, str(total * 2)], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
    print(f"one that wanted {total * 2} MiB ended with {h.returncode} after {time.time() - t:.1f} s", flush=True)
    assert h.returncode == -9 and time.time() - t < 60 * float(os.environ.get("KMOD_SLOW", 1))
    for i in range(40):
        with open(f"{M}/m{i}.o", "rb") as f: assert all(f.read(MB) == b for b in block * 8), i
        os.unlink(f"{M}/m{i}.o")
    sh("umount", M)
    known = loop and os.path.exists("/proc/lockdep_stats")
    assert not killed or known, f"some killed in {killed} of {rounds}"
    print(f"KNOWN FAILURE: in a file, with a debug kernel, some killed in {killed} of {rounds}" if killed else "ok")
finally:
    [subprocess.run(["umount", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in (M, L)]; shutil.rmtree(top, ignore_errors=True)
