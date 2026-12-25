#!/usr/bin/env python3
"""The kernel module with -o later (pavo/queue.rs), in a test VM as root: what's
seen is the same before and after a change is below, whatever is asked meanwhile;
and what happens with no room below. kmod-later.py has the power cuts. Stops at
the first failure.
    kmod-queue.py [SEED]"""
import ctypes, errno, os, random, shutil, subprocess, sys, tempfile, threading, time

seed = int(sys.argv[1]) if len(sys.argv) > 1 else int(time.time()) % 100000; r = random.Random(seed); print("kmod-queue: seed", seed, flush=True)
top = tempfile.mkdtemp(prefix="kmod-queue.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"; libc = ctypes.CDLL(None, use_errno=True)
def sh(*a, **k): return subprocess.run(a, check=True, **k)
def fresh(size):
    sh("truncate", "-s", "0", top + "/img"); sh("truncate", "-s", size, top + "/img"); sh("mkfs.ext4", "-qF", "-E", "lazy_itable_init=0,lazy_journal_init=0", top + "/img"); sh("mount", "-o", "loop", top + "/img", L); mount()
def mount(): sh("mount", "-i", "-t", "pavofs", "-o", f"later,rules={top}/rules", L, M)
def down(): sh("umount", "-i", M); sh("umount", L)
def syncfs():
    fd = os.open(M, os.O_RDONLY); ret = libc.syncfs(fd); e = ctypes.get_errno(); os.close(fd); return 0 if ret == 0 else e
def put(p, d):
    with open(p, "wb", buffering=0) as f:
        n = 0
        while n < len(d): n += f.write(d[n:])
def get(p):
    with open(p, "rb") as f: return f.read()
def seen(root=M):
    """All that stat(2) says of everything, but where it is, and what's in it."""
    s = {}
    for p, ds, fs in os.walk(root):
        for n in [""] * (p == root) + ds + fs:
            q = os.path.join(p, n); st = os.lstat(q); name = os.path.relpath(q, root)
            if "lost+found" in name: continue
            s[name] = (st.st_ino, st.st_mode, st.st_nlink, st.st_uid, st.st_mtime_ns, st.st_ctime_ns, st.st_size if n in fs else 0, get(q) if n in fs else None)
    return s
def same(a, b, why): assert a == b, (why, [(k, (a.get(k) or [])[:7], (b.get(k) or [])[:7]) for k in {*a, *b} if a.get(k) != b.get(k)][:4])
def refused(f, *e):
    try: f()
    except OSError as x: assert x.errno in e, x; return True
    return False
try:
    os.mkdir(L); os.mkdir(M); open(top + "/rules", "w").write("*.o\n")

    # the same before, after, with nothing in memory, and mounted again
    fresh("1G")
    for d in ("a", "a/b", "c"): os.mkdir(f"{M}/{d}")
    for i in range(300): put(f"{M}/{r.choice(('a', 'a/b', 'c'))}/{i}", r.randbytes(r.choice((0, 5, 5000, 200_000, 300_000))))
    put(M + "/a/x.o", b"x"); assert syncfs() == 0; time.sleep(.05)
    for p, ds, fs in list(os.walk(M)):
        for f in fs:
            if r.random() < .3 and f != "x.o": os.unlink(f"{p}/{f}")
            elif r.random() < .3 and f != "x.o": put(f"{p}/{f}.new", b"new"); os.rename(f"{p}/{f}.new", f"{p}/{f}")
            elif r.random() < .1: os.chmod(f"{p}/{f}", 0o600)
    was = seen(); assert syncfs() == 0; same(was, seen(), "after a sync"); open("/proc/sys/vm/drop_caches", "w").write("3"); same(was, seen(), "with nothing in memory")
    below = {k: v[7] for k, v in seen(L).items()}; assert below == {k: v[7] for k, v in was.items() if k != "a/x.o"}, "not the same below"
    # directories' links and x.o's own numbers are those of a place in RAM
    down(); sh("mount", "-o", "loop", top + "/img", L); mount(); now = seen(); files = {k: v for k, v in was.items() if v[7] is not None and k != "a/x.o"}; same(files, {k: now.get(k) for k in files}, "mounted again")
    print("the same after ok", flush=True)

    # the number it keeps is its own business, and not a copy's
    p = next(k for k, v in files.items() if v[0] >= 1 << 62); assert os.listxattr(f"{M}/{p}") == [] and "trusted.pavo.ino" in os.listxattr(f"{L}/{p}")
    assert refused(lambda: os.getxattr(f"{M}/{p}", "trusted.pavo.ino"), errno.ENODATA) and refused(lambda: os.setxattr(f"{M}/{p}", "trusted.pavo.ino", b"0" * 16), errno.EPERM)
    sh("cp", "-a", f"{L}/{p}", L + "/copy"); assert "trusted.pavo.ino" in os.listxattr(L + "/copy") and os.stat(M + "/copy").st_ino == os.stat(L + "/copy").st_ino != os.stat(f"{M}/{p}").st_ino
    print("its number ok", flush=True)

    # gone, and still open; made again with the same name, a directory's too
    put(M + "/a/k", b"one"); assert syncfs() == 0; fd = os.open(M + "/a/k", os.O_RDWR); os.unlink(M + "/a/k"); st = os.fstat(fd); assert st.st_nlink == 0 and not os.path.lexists(M + "/a/k") and os.path.lexists(L + "/a/k")
    put(M + "/a/k", b"two"); os.pwrite(fd, b"ONE", 0); assert get(M + "/a/k") == b"two" and os.pread(fd, 9, 0) == b"ONE" and os.listdir(M + "/a").count("k") == 1; assert syncfs() == 0
    assert get(L + "/a/k") == b"two" and os.pread(fd, 9, 0) == b"ONE" and os.fstat(fd).st_nlink == 0; os.close(fd)
    os.mkdir(M + "/e"); [put(f"{M}/e/{i}", b"e") for i in range(50)]; assert syncfs() == 0; [os.unlink(f"{M}/e/{i}") for i in range(49)]; assert refused(lambda: os.rmdir(M + "/e"), errno.ENOTEMPTY); os.unlink(M + "/e/49"); os.rmdir(M + "/e")
    assert not os.path.lexists(M + "/e"); os.mkdir(M + "/e"); put(M + "/e/0", b"again"); assert os.listdir(M + "/e") == ["0"]; os.rename(M + "/e", M + "/f"); assert get(M + "/f/0") == b"again"; os.link(M + "/f/0", M + "/f/1"); assert os.stat(M + "/f/0").st_nlink == 2
    os.unlink(M + "/f/0"); assert get(M + "/f/1") == b"again"; assert syncfs() == 0 and os.listdir(L + "/f") == ["1"] and not os.path.lexists(L + "/e"); print("names used again ok", flush=True)

    # many at once, and gone before they were ever there
    os.mkdir(M + "/many")
    def some(k):
        for i in range(8000): put(f"{M}/many/{k}.{i}", b"%d" % i)
        for i in range(8000):
            if i % 8: os.unlink(f"{M}/many/{k}.{i}")
    ts = [threading.Thread(target=some, args=(k,)) for k in range(4)]; [t.start() for t in ts]; [t.join() for t in ts]; want = sorted(f"{k}.{i}" for k in range(4) for i in range(0, 8000, 8))
    assert sorted(os.listdir(M + "/many")) == want; assert syncfs() == 0; assert sorted(os.listdir(L + "/many")) == want == sorted(os.listdir(M + "/many")); sh("rm", "-r", M + "/many"); assert syncfs() == 0 and not os.path.lexists(L + "/many"); down(); print("many ok", flush=True)

    # a listing that goes on while they go below has each once, and none that's gone
    fresh("1G"); os.mkdir(M + "/d"); want = set()
    for n in range(40):
        for i in range(r.choice((20, 900))): put(f"{M}/d/{n}.{i}", b""); want.add(f"{n}.{i}")
        for x in r.sample(sorted(want), len(want) // 3): os.unlink(f"{M}/d/{x}"); want.remove(x)
        time.sleep(r.random() * .6); got = []
        with os.scandir(M + "/d") as it:
            for i, e in enumerate(it):
                got.append(e.name)
                if i % 200 == 0: time.sleep(.02)
        assert len(got) == len(set(got)) and set(got) == want, (n, len(got), len(want), sorted(want - set(got))[:3], sorted(set(got) - want)[:3])
    # and an unmount waits for all
    for i in range(3000): put(f"{M}/d/last.{i}", b"%d" % i)
    down(); sh("mount", "-o", "loop", top + "/img", L); assert set(os.listdir(L + "/d")) == want | {f"last.{i}" for i in range(3000)} and get(L + "/d/last.2999") == b"2999"; sh("umount", L); print("listings, and an unmount ok", flush=True)

    # a disk that's full says so to who writes, and what's removed makes room at once
    fresh("300M"); had = {}; full = 0
    for n in range(4000):
        d = r.randbytes(r.choice((3000, 50_000, 250_000, 900_000))); p = f"{M}/{n}"
        try: put(p, d); had[p] = d
        except OSError as e:
            assert e.errno == errno.ENOSPC, e; full += 1; os.unlink(p)
            for q in r.sample(list(had), len(had) // 3): os.unlink(q); del had[q]
            put(p, d); had[p] = d
            if full == 6: break
    assert full == 6 and all(get(p) == d for p, d in had.items()); assert syncfs() == 0; down(); sh("e2fsck", "-fn", top + "/img", stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    sh("mount", "-o", "loop", top + "/img", L); assert {f"{M}/{n}": get(f"{L}/{n}") for n in os.listdir(L) if n != "lost+found"} == had; sh("umount", L); print("a full disk ok", flush=True)

    # and one that somebody else fills, when it's told that there's room
    fresh("300M"); put(M + "/first", b"1"); assert syncfs() == 0; had = {f"{M}/{n}": r.randbytes(200_000) for n in range(60)}; [put(p, d) for p, d in had.items()]
    fd = os.open(L + "/hog", os.O_WRONLY | os.O_CREAT); n = 256 << 20
    while n >= 4096:
        try: os.posix_fallocate(fd, os.fstat(fd).st_size, n)
        except OSError: n //= 2
    os.close(fd); e = syncfs(); assert e == errno.ENOSPC, f"the sync said {e}"; stuck = [p for p in had if not os.path.lexists(L + p[len(M):])]; assert stuck and all(get(p) == d for p, d in had.items())
    fd = os.open(stuck[0], os.O_RDONLY); assert refused(lambda: os.fsync(fd), errno.ENOSPC); os.close(fd); assert refused(lambda: put(M + "/more", bytes(500_000)), errno.ENOSPC)
    os.unlink(M + "/more"); os.unlink(stuck[1]); del had[stuck[1]]; os.unlink(L + "/hog"); time.sleep(1.5); assert syncfs() == 0; assert {p: get(L + p[len(M):]) for p in had} == had and not os.path.lexists(L + stuck[1][len(M):])
    put(M + "/after", b"a"); assert not os.path.lexists(L + "/after") and syncfs() == 0 and get(L + "/after") == b"a"; down(); print(f"filled by another ok, {len(stuck)} files waited", flush=True)
    print("ok")
finally:
    [subprocess.run(["umount", "-i", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in (M, L)]; shutil.rmtree(top, ignore_errors=True)
