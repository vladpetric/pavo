#!/usr/bin/env python3
"""The kernel module, in a test VM as root: an unmount writes below what's in RAM,
and meanwhile a process takes most of the memory, which has to come from there:
neither it nor anybody else is killed, and all of the files are below after.
    kmod-savehog.py UMOUNT.PAVOFS [rounds]      in $KMOD_TMP, which needs 20 GiB, or /var/tmp
    $KMOD_HOG: how many MiB it takes. $KMOD_PLAIN: the same files are written with
    no PAVO meanwhile, for whether the kernel can do with what that leaves"""
import os, random, shutil, subprocess, sys, tempfile, threading, time

HOG = """
import mmap, sys
open("/proc/self/oom_score_adj", "w").write("1000")
size = int(sys.argv[1]) << 20; m = mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE | 0x4000)
page = b"h" * (4 << 20)
for at in range(0, size, 4 << 20): m[at:at + (4 << 20)] = page
print("got it", flush=True); sys.stdin.read()"""
helper = os.path.abspath(sys.argv[1]); rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 3
top = tempfile.mkdtemp(prefix="kmod-savehog.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
def sh(*a): subprocess.run(a, check=True)
def info(k): return int(next(l for l in open("/proc/meminfo") if l.startswith(k + ":")).split()[1]) >> 10
r = random.Random(7); KB = 64 << 10; block = [r.randbytes(KB) for _ in range(8)]
def data(i): return i.to_bytes(4, "little") + block[i % 8][4:]
def par(f, n, k=8):
    bad = []
    def run(i):
        try: [f(j) for j in range(i, n, k)]
        except Exception as e: bad.append(e)
    ts = [threading.Thread(target=run, args=(i,)) for i in range(k)]; [t.start() for t in ts]; [t.join() for t in ts]
    if bad: raise bad[0]
def write(i):
    with open(f"{M}/{i % 64}/{i}.o", "wb") as f: f.write(data(i))
def check(i):
    with open(f"{L}/{i % 64}/{i}.o", "rb") as f: assert f.read() == data(i), i
free = shutil.disk_usage(top).free >> 30
if free < 20: os.rmdir(top); sys.exit(f"{free} GiB free there, and it needs 20: what's in RAM couldn't be written")
lost = 0; total = info("MemTotal"); n = total * 4 // 10 * 16
# not more than there is: a debug kernel has a lot for itself
most = int(os.environ.get("KMOD_HOG", 0)) or min(total * 8 // 10, info("MemAvailable") * 9 // 10) & ~3
plain = "KMOD_PLAIN" in os.environ
if plain: M = L
try:
    os.mkdir(L); plain or os.mkdir(M); open(top + "/rules", "w").write("*.o\n"); [os.mkdir(f"{L}/{d}") for d in range(64)]
    for k in range(rounds):
        if plain:
            hog = subprocess.Popen([sys.executable, "-c", HOG, str(most)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
            t = time.time(); par(write, n); os.sync(); hog.stdout.readline(); hog.stdin.close(); died = hog.wait(); assert died in (0, -9), died; lost += died != 0
            print(f"{k}: ext4: {n >> 4} MiB written in {time.time() - t:.1f} s; the process that took {most} {'was killed' if died else 'had it'}", flush=True)
            par(check, n); par(lambda i: os.unlink(f"{L}/{i % 64}/{i}.o"), n); continue
        sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size={total * 6 // 10}M", L, M); base = info("Shmem"); par(write, n); had = info("Shmem")
        assert had - base > (n >> 4) * 9 // 10, (base, had, n >> 4)
        t = time.time(); u = subprocess.Popen(["sh", helper, M])
        while not os.path.exists(L + "/.pavo/spill"): assert u.poll() is None and time.time() - t < 60 * float(os.environ.get("KMOD_SLOW", 1)), "nothing is written below"; time.sleep(.01)
        hog = subprocess.Popen([sys.executable, "-c", HOG, str(most)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        hog.stdout.readline(); took = time.time() - t; during = u.poll() is None; rc = u.wait(); un = time.time() - t; hog.stdin.close(); died = hog.wait(); assert died in (0, -9), died; lost += died != 0
        print(f"{k}: {had} MiB in RAM: unmounted in {un:.1f} s, {rc}; the process that took {most} {'was killed' if died else 'had it'} after {took:.1f}{', during it' if during else ''}", flush=True)
        assert rc == 0; par(check, n); par(lambda i: os.unlink(f"{L}/{i % 64}/{i}.o"), n)
    assert not lost, f"killed in {lost} of {rounds}"
    print("ok")
finally:
    plain or subprocess.run(["umount", "-i", "-l", M], check=False, stderr=subprocess.DEVNULL); shutil.rmtree(top, ignore_errors=True)
