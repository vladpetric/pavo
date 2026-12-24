#!/usr/bin/env python3
"""The kernel module, in a test VM as root: a RAM layer much too small for what
it's given, so files' contents move below all the time (pavo/content.rs).
    kmod-overflow.py [--size 512M] [--seconds 60] [--threads 8] [--files 400]
                     [--fs ext4|xfs] [--full] [--seed N]
Each thread has files of its own, in RAM by their names, about four times what
fits, and changes them every way there is: writes, appends, cuts, holes, shared
and private mappings, clones, renames, links, deletes with the file still open.
What each should have is known, and compared as it goes, by readers that have
had it open since before; then at the end, from below after the unmount, and
from a mount after that. Then what's deleted has to give back all its room, in
RAM and below. --full: the disk is too small as well, so ENOSPC is no failure,
but what was written before it has to be there."""
import argparse, array, collections, ctypes, errno, mmap, multiprocessing, os, random, shutil, subprocess, sys, tempfile, threading, time, traceback

ap = argparse.ArgumentParser()
ap.add_argument("--size", default="512M"); ap.add_argument("--seconds", type=float, default=60)
ap.add_argument("--threads", type=int, default=8); ap.add_argument("--files", type=int, default=400)
ap.add_argument("--fill", type=float, default=4, help="how much there is, of what fits"); ap.add_argument("--fs", default="ext4"); ap.add_argument("--full", action="store_true")
ap.add_argument("--same", action="store_true", help="few different contents, in files left alone at times: they're shared")
ap.add_argument("--opts", default="", help="more mount options, from a comma on")
ap.add_argument("--tracked", action="store_true", help="nothing in RAM: files below, for their blocks to be shared")
ap.add_argument("--plain", action="store_true", help="on the filesystem below alone: whether the test itself is right")
ap.add_argument("--seed", type=int, default=random.randrange(1 << 30))
a = ap.parse_args()
limit = int(a.size[:-1]) << {"K": 10, "M": 20, "G": 30}[a.size[-1]]
top = tempfile.mkdtemp(prefix="kmod-overflow.", dir=os.environ.get("KMOD_TMP", "/var/tmp"))
L, M, S = top + "/l", top + "/m", top + "/store"
[os.mkdir(d) for d in (L, M)]
def sh(*c): subprocess.run(c, check=True)
sh("truncate", "-s", str(int(limit * (2 if a.full else max(3 * a.fill, 2)))), top + "/img")
if a.fs == "zfs": sh("zpool", "create", "-f", "-m", L, "pavooverflow", top + "/img")
else: sh("mkfs." + a.fs, "-q", top + "/img"); sh("mount", "-o", "loop,discard", top + "/img", L)
open(top + "/rules", "w").write("*.none\n" if a.tracked else "*.o\nout/\n")
def mount(): sh("mount", "--bind", L, M) if a.plain else sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size={a.size}{a.opts}", L, M)
def shmem(): return int(next(l for l in open("/proc/meminfo") if l.startswith("Shmem:")).split()[1]) << 10
def used(p): s = os.statvfs(p); return (s.f_blocks - s.f_bfree) * s.f_frsize
mean = max(int(limit * a.fill) // (a.threads * a.files), 4096)
multiprocessing.set_start_method("fork"); done = multiprocessing.Event()
stop = threading.Event(); bad = []; ops = collections.Counter(); refused = collections.Counter()
names = [{} for _ in range(a.threads)]              # of each thread, a path and its contents, a bytearray

def check(path, fd, want, why):
    at = 0
    while at <= len(want):
        got = os.pread(fd, 1 << 20, at)
        if got != want[at:at + (1 << 20)]:
            n = next((i for i, (x, y) in enumerate(zip(got, want[at:])) if x != y), min(len(got), len(want) - at))
            raise AssertionError(f"{why}: {path}, {len(want)} long, differs at {at + n}: "
                                 f"{got[n:n + 16].hex()}, not {bytes(want[at + n:at + n + 16]).hex()}")
        if not got: break
        at += len(got)

def worker(k):
    r = random.Random(a.seed * 1000 + k); mine = names[k]; seq = 0; held = []; op = os.mkdir
    pool = r.randbytes(4 << 20)
    kinds = [random.Random(i).randbytes(mean + i * 1000 + 1) for i in range(20)]
    def some(n):
        if a.same and n > 100 and r.random() < .7: return r.choice(kinds)
        at = r.randrange(len(pool) - 1); out = pool[at:at + n]
        while len(out) < n: out += pool[:n - len(out)]
        return out
    def length(): return min(int(r.expovariate(1 / mean)) + r.choice((0, 1, 4095, 4096)), mean * 12)
    dirs = [f"{M}/t{k}", f"{M}/t{k}/out", f"{M}/t{k}/out/deep"]
    while dirs and op is os.mkdir:
        try: [os.makedirs(d, exist_ok=True) for d in dirs]; op = None
        except OSError as e: assert a.full and e.errno == errno.ENOSPC, e
    def new_name():
        nonlocal seq; seq += 1
        return f"{r.choice(dirs)}/{seq}.o"
    def pick(): return r.choice(list(mine)) if mine else None
    def create(p=None):
        p = p or new_name(); d = some(length())
        # one that a replace() without room has left is the same file, cut
        mine.setdefault(p, bytearray()); w = mine[p]; del w[:]
        with open(p, "wb", buffering=0) as f:
            at = 0
            while at < len(d):
                n = f.write(d[at:at + r.choice((512, 4096, 100_000, 1 << 20))]); w += d[at:at + n]; at += n
    def pwrite(p, at, d):
        fd = os.open(p, os.O_WRONLY)
        try:
            while d:
                n = os.pwrite(fd, d, at); w = mine[p]
                if len(w) < at: w.extend(bytes(at - len(w)))
                w[at:at + n] = d[:n]; at += n; d = d[n:]
        finally: os.close(fd)
    def append(p): pwrite(p, len(mine[p]), some(length()))
    def overwrite(p): pwrite(p, r.randrange(len(mine[p]) + 1), some(min(length(), 1 << 20)))
    def hole(p): pwrite(p, len(mine[p]) + r.randrange(1 << 20), some(100))
    def cut(p):
        n = r.randrange(len(mine[p]) + 5000); os.truncate(p, n); w = mine[p]
        if n < len(w): del w[n:]
        else: w.extend(bytes(n - len(w)))
    def rewrite(p):
        fd = os.open(p, os.O_WRONLY | os.O_TRUNC); os.close(fd); del mine[p][:]; append(p)
    def mapped(p):
        if len(mine[p]) < 1: return
        fd = os.open(p, os.O_RDWR)
        try:
            with mmap.mmap(fd, 0) as m:
                assert m[:] == mine[p], f"mapping of {p}"
                for _ in range(r.randrange(20)):
                    d = some(min(r.randrange(1, 20000), len(m)))[:len(m)]; at = r.randrange(len(m) - len(d) + 1)
                    m[at:at + len(d)] = d; mine[p][at:at + len(d)] = d
                if r.random() < .3: m.flush()
        finally: os.close(fd)
    def grow_mapped(p):
        """Written by a mapping from before the writes that move it."""
        if len(mine[p]) < 4096: return
        fd = os.open(p, os.O_RDWR)
        try:
            with mmap.mmap(fd, 4096) as m:
                m[:8] = b"before--"; mine[p][:8] = b"before--"
                append(p)
                m[100:108] = b"after---"; mine[p][100:108] = b"after---"
                check(p, fd, mine[p], "after a mapping's write")
        finally: os.close(fd)
    def rename(p):
        q = r.choice((new_name, pick))(); os.rename(p, q); mine[q] = mine[p]
        if q != p: del mine[p]
    def replace(p): t = p[:-2] + ".tmp.o"; create(t); os.rename(t, p); mine[p] = mine.pop(t)
    def link(p):
        """Two names, one file."""
        q = new_name()
        try: os.link(p, q)
        except OSError as e:
            if e.errno == errno.EXDEV: return
            raise
        d = some(5000)
        try: pwrite(p, 0, d); fd = os.open(q, os.O_RDONLY); check(q, fd, mine[p], "the other name"); os.close(fd)
        finally: os.unlink(q)
    def clone(p):
        q = new_name(); mine[q] = bytearray(); i, o = os.open(p, os.O_RDONLY), os.open(q, os.O_WRONLY | os.O_CREAT)
        try:
            while (n := os.copy_file_range(i, o, 1 << 20)): mine[q] = mine[p][:len(mine[q]) + n]
        finally: os.close(i); os.close(o)
    def settle(p):
        """To a name that isn't ignored, and it's gone from ours."""
        q = f"{M}/t{k}/kept-{seq}-{r.random()}"; os.rename(p, q); w = mine.pop(p); fd = os.open(q, os.O_RDONLY)
        try: check(q, fd, w, "settled")
        finally: os.close(fd); os.unlink(q)
    def fallocate(p):
        fd = os.open(p, os.O_RDWR); n = length() + 1
        try: os.posix_fallocate(fd, 0, n)
        finally:
            size = os.fstat(fd).st_size; os.close(fd)
            if size > len(mine[p]): mine[p].extend(bytes(size - len(mine[p])))
    def unlink(p): os.unlink(p); del mine[p]
    def orphan(p):
        """Deleted, and gone on with."""
        w = mine.pop(p); fd = os.open(p, os.O_RDWR); os.unlink(p)
        try:
            d = some(length()); n = os.pwrite(fd, d, len(w)); w += d[:n]; check(p, fd, w, "deleted")
        finally: os.close(fd)
    def hold(p):
        """Open from now till later, when what's read has to be what it is then."""
        fd = os.open(p, os.O_RDONLY)
        if r.random() < .5: os.pread(fd, 100, 0)
        held.append((p, fd, mine[p]))
        if len(held) > 20:
            p, fd, w = held.pop(r.randrange(len(held)))
            try: check(p, fd, w, "held open")
            finally: os.close(fd)
    def read(p):
        fd = os.open(p, os.O_RDONLY)
        try: check(p, fd, mine[p], "read"); assert os.fstat(fd).st_size == len(mine[p])
        finally: os.close(fd)
    change = [append, append, overwrite, overwrite, hole, cut, rewrite, mapped, grow_mapped, rename, replace, link, clone,
              settle, fallocate, orphan, hold, read, read, read, unlink]
    # with no room anywhere, one that writes to a hole by a mapping is killed: on any filesystem
    if a.full: change = [f for f in change if f not in (mapped, grow_mapped)]
    try:
        while not stop.is_set():
            few = len(mine) < a.files
            if a.same: time.sleep(r.choice((0, 0, .001, .01)))
            op = create if few and r.random() < .5 or not mine else unlink if not few and r.random() < .3 else r.choice(change)
            try:
                op() if op is create else op(pick())
                ops[op.__name__] += 1
            except OSError as e:
                if not (a.full and e.errno == errno.ENOSPC): raise
                refused[op.__name__] += 1
                for p in r.sample(list(mine), min(len(mine), 5)): unlink(p)
        for p, fd, w in held: check(p, fd, w, "held open"); os.close(fd)
        for p in mine: read(p)
    except BaseException as e:
        bad.append(f"thread {k}, {op.__name__}: {''.join(traceback.format_exception(e)[-3:])}"); stop.set()

# Files that only grow, each read by others while it's moved: of 8-byte words,
# each its number and the file's
def words(n, i, count): return array.array("Q", range(n << 40 | i, (n << 40 | i) + count)).tobytes()

def process(f, k):
    """@f(k) in a process of its own, for them to be at it at once; how often it did, or what went wrong."""
    q = multiprocessing.SimpleQueue()
    def run():
        ctypes.CDLL(None).prctl(1, 9)       # it goes when its parent does
        try: q.put(f(k))
        except BaseException as e: q.put(f"{f.__name__} {k}: {''.join(traceback.format_exception(e)[-2:])}"); done.set()
    p = multiprocessing.Process(target=run, daemon=True); p.start(); return f.__name__, q, p

def grower(k):
    r = random.Random(a.seed + 77 * k); n = k; p = f"{M}/grow{k}.o"; times = 0
    while not done.is_set():
        n += 100; fd = os.open(p, os.O_RDWR | os.O_CREAT | os.O_EXCL)
        i, most = 0, r.choice((10_000, 300_000, 2_000_000))
        while i < most and not done.is_set():
            c = r.choice((100, 5000, 40_000))
            d = words(n, i, c); at = 0
            try:
                while at < len(d): at += os.write(fd, d[at:])
                i += c
            except OSError as e:
                if not (a.full and e.errno == errno.ENOSPC): raise
                break
        os.unlink(p); os.close(fd)
        times += 1
    return times

def grow_reader(k):
    r = random.Random(a.seed + 99 * k); p = f"{M}/grow{k % 3}.o"; times = 0
    while not done.is_set():
        try: fd = os.open(p, os.O_RDONLY)
        except FileNotFoundError: continue
        n = None; m = None
        try:
            for _ in range(r.choice((1, 3, 30))):
                size = os.fstat(fd).st_size // 8
                if not size: continue
                # ZFS by itself shows zeros past what was the end to who reads a file
                # that grows and is mapped
                if m is None and a.fs != "zfs" and r.random() < .3: m = mmap.mmap(fd, size * 8, prot=mmap.PROT_READ); mapped = size
                i = r.randrange(max(size - 2000, 1)) if r.random() < .5 else 0
                count = min(size - i, r.choice((10, 2000, 20_000)))
                for b, what in ((os.pread(fd, count * 8, i * 8), "read"),
                                (m[i * 8:(i + count) * 8] if m and i + count <= mapped else b"", "mapped")):
                    if len(b) < 8: continue
                    n = n or int.from_bytes(b[:8], "little") >> 40
                    if b != words(n, i, len(b) // 8): raise AssertionError(f"{p}, file {n}: {what} at word {i}, {size} long: "
                                     + next(f"from byte {j}: {b[j:j + 16].hex()}, of {len(b)}" for j, (x, y) in enumerate(zip(b, words(n, i, len(b) // 8))) if x != y))
                times += 1
        finally:
            if m: m.close()
            os.close(fd)
    return times

def everything(at, why):
    for mine in names:
        for p, w in mine.items():
            fd = os.open(at + p[len(M):], os.O_RDONLY); check(p, fd, w, why); os.close(fd)

try:
    print(f"kmod-overflow: seed {a.seed}, {a.size} of RAM on {a.fs}{', and a small disk' if a.full else ''}", flush=True)
    open("/dev/kmsg", "w").write("kmod-overflow: start\n")
    base = shmem(); mount(); empty = used(L)
    ts = [threading.Thread(target=worker, args=(k,)) for k in range(a.threads)]
    others = [process(grower, k) for k in range(3)] + [process(grow_reader, k) for k in range(6)]
    [t.start() for t in ts]
    end = time.time() + a.seconds; most = 0; below = 0
    while time.time() < end and not stop.is_set() and not done.is_set():
        time.sleep(.2); most = max(most, shmem() - base); below = max(below, used(L) - empty)
    stop.set(); done.set(); [t.join() for t in ts]
    for name, q, p in others:
        got = q.get(); p.join()
        if isinstance(got, str): bad.append(got)
        else: ops[name] += got
    assert not bad, "\n".join(bad)
    total = sum(len(w) for m in names for w in m.values())
    print(f"{sum(ops.values())} changes, {sum(refused.values())} refused; {sum(map(len, names))} files of {total >> 20} MiB "
          f"at the end; at most {most >> 20} MiB in RAM, {below >> 20} below", flush=True)
    print(" ".join(f"{k}:{v}" for k, v in sorted(ops.items())))
    if a.plain or a.tracked:
        everything(M, "at the end")
        if a.tracked: time.sleep(5); sh("umount", M); everything(L, "below after the unmount")
        print("ok, plain" if a.plain else "ok, tracked"); sys.exit()
    assert most <= limit + (32 << 20), "over the limit"
    assert a.fill < 1 or below > limit // 4, "nothing much went below"
    if not a.full:
        t = time.time(); sh("umount", M); print(f"unmounted in {time.time() - t:.1f} s")
        everything(L, "below after the unmount"); mount(); everything(M, "in the next mount")
    # one mapped to be written while there was room stays in RAM when there's none: it can't grow, and that's all
    [shutil.rmtree(f"{M}/{d}") for d in os.listdir(M) if d.startswith("t")]; names = []
    if not a.full:
        p = f"{M}/mapped.o"; fd = os.open(p, os.O_RDWR | os.O_CREAT); w = bytearray(b"m" * 8192); os.write(fd, w)
        with mmap.mmap(fd, 8192) as m:
            # one that doesn't fit leaves its room, so smaller ones after
            for size, count in ((1 << 20, (limit >> 20) + 1), (4096, 300)):
                for i in range(count):
                    with open(f"{M}/fill{size}-{i}.o", "wb", buffering=0) as f: f.write(os.urandom(size))
            try:
                for i in range(300): n = os.pwrite(fd, b"n" * 4096, len(w)); w += b"n" * n
                # or others went below for it
            except OSError as e: assert e.errno == errno.ENOSPC, e
            m[:6] = b"mapped"; w[:6] = b"mapped"; check(p, fd, w, "with a mapping, and no room")
        os.close(fd); [os.unlink(f"{M}/{n}") for n in os.listdir(M) if n.startswith(("fill", "mapped"))]
    # what's deleted gives back its room; what was moved after it was, too
    for i in range(0 if a.full else 8):
        fd = os.open(f"{M}/deleted.o", os.O_RDWR | os.O_CREAT); os.unlink(f"{M}/deleted.o")
        for _ in range(9): os.write(fd, b"d" * (limit // 8))
        os.close(fd)
    for d in os.listdir(M):
        if d.startswith("t"): shutil.rmtree(f"{M}/{d}")
    for k in range(3):
        if os.path.exists(f"{M}/grow{k}.o"): os.unlink(f"{M}/grow{k}.o")
    for _ in range(50):
        os.sync(); left = used(L) - empty, shmem() - base
        if left[0] < 8 << 20 and left[1] < 8 << 20: break
        time.sleep(.2)
    assert left[0] < 8 << 20 and left[1] < 8 << 20, f"{left} bytes left below, and in RAM"
    # and it works still
    with open(f"{M}/again.o", "wb") as f: f.write(b"z" * (limit // 2))
    assert not os.path.exists(f"{L}/again.o") and shmem() - base >= limit // 2 - (1 << 20), "it isn't in RAM"
    log = subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-overflow: start")[-1]
    assert not any(w in log for w in ("WARNING", "BUG", "Oops", "error")), log
    print("ok")
finally:
    stop.set(); done.set()
    subprocess.run(["umount", "-l", M], check=False); subprocess.run(["umount", "-l", L], check=False)
    if a.fs == "zfs": subprocess.run(["zpool", "destroy", "-f", "pavooverflow"])
    shutil.rmtree(top, ignore_errors=True)
