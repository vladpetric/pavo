#!/usr/bin/env python3
"""The kernel module, in a test VM as root: programs that write files that stay in
RAM, faster than a disk takes them, when others have most of the memory for good:
they wait for room, and nobody is killed. Files of 64 MiB, then one large one, then
small ones.
    kmod-writers.py [rounds]      in $KMOD_TMP, which needs 20 GiB, or /var/tmp
KMOD_LEFT=2000: MiB that the others leave, of what's available. KMOD_GB=8: written, a round.
KMOD_PLAIN=1: with no PAVO, for whether the kernel can do with what's left. KMOD_KIND=2: only
small files (0: 64 MiB, 1: one large one)."""
import mmap, os, random, shutil, subprocess, sys, tempfile, threading, time

HOLD = """
import ctypes, mmap, sys
open("/proc/self/oom_score_adj", "w").write("-999"); assert ctypes.CDLL(None).mlockall(3) == 0
m = mmap.mmap(-1, int(sys.argv[1]) << 20, flags=mmap.MAP_PRIVATE | 0x8000); print("held", flush=True); sys.stdin.read()"""
MB = 1 << 20; r = random.Random(7); block = [r.randbytes(MB) for _ in range(8)]
def data(i, j): return i.to_bytes(4, "little") + bytes([j]) + block[(i + j) % 8][5:]
def par(f, n, k=8):
    ts = [threading.Thread(target=lambda i=i: [f(j) for j in range(i, n, k)]) for i in range(k)]
    t = time.time(); [x.start() for x in ts]; [x.join() for x in ts]; return time.time() - t
def write(i):
    with open(f"{sys.argv[2]}/m{i}.o", "wb") as f: [f.write(data(i, j % 256)[:size]) for j in range(each)]
def read(i):
    with open(f"{sys.argv[2]}/m{i}.o", "rb") as f:
        for j in range(each): assert f.read(size) == data(i, j % 256)[:size], (i, j)
if sys.argv[1:2] == ["write"]:
    n, each, size = map(int, sys.argv[3:]); bad = []; threading.excepthook = lambda a: (bad.append(a), print(a.exc_value, flush=True))
    w = par(write, n); print(f"written in {w:.1f} s, read in {par(read, n):.1f}", flush=True); sys.exit(bool(bad))

top = tempfile.mkdtemp(prefix="kmod-writers.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
def sh(*a): subprocess.run(a, check=True)
def info(k): return int(next(l for l in open("/proc/meminfo") if l.startswith(k + ":")).split()[1]) >> 10
rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 5; gb = int(os.environ.get("KMOD_GB", 8)); lost = 0; plain = "KMOD_PLAIN" in os.environ
free = shutil.disk_usage(top).free >> 30
if free < 20: os.rmdir(top); sys.exit(f"{free} GiB free there, and it needs 20: what's in RAM couldn't be written")
try:
    os.mkdir(L); os.mkdir(M); open(top + "/rules", "w").write("*.o\n"); total = info("MemTotal")
    for k in range(rounds):
        kind = [(gb * 16, 64, MB), (1, gb * 1024, MB), (gb << 14, 1, 64 << 10)][int(os.environ.get("KMOD_KIND", k % 3))]
        hold = subprocess.Popen([sys.executable, "-c", HOLD, str(info("MemAvailable") - int(os.environ.get("KMOD_LEFT", 2000)))], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        assert hold.stdout.readline() == "held\n"
        plain or sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size={total * 6 // 10}M", L, M); left = info("MemAvailable")
        p = subprocess.run([sys.executable, __file__, "write", M, *map(str, kind)], stdout=subprocess.PIPE, text=True); lost += p.returncode != 0
        print(f"{k}: with {left} MiB, {kind[0]} files of {kind[1] * kind[2] >> 10} KiB {'ended with ' + str(p.returncode) if p.returncode else ''} {p.stdout.strip()}", flush=True)
        for f in os.listdir(M): os.unlink(f"{M}/{f}")
        plain or sh("umount", M); hold.stdin.close(); lost += hold.wait() != 0
    assert not lost, f"killed, or wrong, in {lost} of {rounds}"
    print("ok")
finally:
    [subprocess.run(["umount", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in (M,)]; shutil.rmtree(top, ignore_errors=True)
