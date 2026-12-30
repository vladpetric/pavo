#!/usr/bin/env python3
"""The kernel module, in a test VM as root: files in RAM with the same contents,
in two work trees, are there once (pavo/share.rs), and nobody can tell. Stops at
the first failure.
    kmod-share.py"""
import ctypes, errno, mmap, os, random, shutil, subprocess, tempfile, time

top = tempfile.mkdtemp(prefix="kmod-share.", dir=os.environ.get("KMOD_TMP", "/var/tmp"))
LS, MS = [top + "/la", top + "/lb"], [top + "/ma", top + "/mb"]
def sh(*a): subprocess.run(a, check=True)
def mount(i, opts=""): sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=1G{opts}", LS[i], MS[i])
def shmem(): return int(next(l for l in open("/proc/meminfo") if l.startswith("Shmem:")).split()[1]) >> 10
def put(p, d):
    with open(p, "wb") as f: f.write(d)
def get(p):
    with open(p, "rb") as f: return f.read()
def attrs(p): s = os.stat(p); return s.st_ino, s.st_mode, s.st_uid, s.st_size, s.st_mtime_ns, s.st_ctime_ns, s.st_nlink
def until(what, f, seconds=15):
    end = time.time() + seconds * float(os.environ.get("KMOD_SLOW", 1))
    while not f():
        assert time.time() < end, what + f": {shmem() - base} MiB in RAM"
        time.sleep(.1)
def blocks(p): return os.stat(p).st_blocks
def shared(*ps):
    """These have the same contents, and one of them has it."""
    return sum(blocks(p) > 0 for p in ps) == 1

try:
    for d in LS + MS: os.mkdir(d)
    open(top + "/rules", "w").write("*.o\nout/\n"); os.sync()
    sh("truncate", "-s", "8G", top + "/img"); sh("mkfs.ext4", "-q", top + "/img"); os.mkdir(top + "/fs"); sh("mount", "-o", "loop", top + "/img", top + "/fs")
    LS = [top + "/fs/a", top + "/fs/b"]; [os.mkdir(d) for d in LS]
    open("/dev/kmsg", "w").write("kmod-share: start\n")
    # one that's full, and left so: the first file after it is looked at as it's closed
    sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=16M", LS[0], MS[0])
    for i in range(70): put(f"{MS[0]}/z{i}.o", os.urandom(256 << 10))
    sh("umount", MS[0]); [os.unlink(f"{LS[0]}/z{i}.o") for i in range(70)]
    base = shmem(); mount(0); mount(1); r = random.Random(3)

    # two trees with the same 200 MiB, and one file each that differs
    data = {f"f{i}.o": r.randbytes(r.choice((1, 100, 4096, 5000, 1 << 20, 3 << 20))) for i in range(200)}
    data["holes.o"] = bytes(1 << 20) + b"x" * 5000 + bytes(1 << 20); total = sum(map(len, data.values())) >> 20
    for m in MS:
        for n, d in data.items(): put(f"{m}/{n}", d)
        put(m + "/own.o", m.encode() * 1000)
    fd = os.open(MS[1] + "/holes.o", os.O_WRONLY | os.O_TRUNC); os.pwrite(fd, b"x" * 5000, 1 << 20); os.ftruncate(fd, len(data["holes.o"])); os.close(fd)
    before = {p: attrs(p) for m in MS for p in (f"{m}/{n}" for n in data)}
    early = {n: os.open(f"{MS[0]}/{n}", os.O_RDONLY) for n in data}
    half = {n: os.open(f"{MS[1]}/{n}", os.O_RDONLY) for n in data}; [os.read(fd, 50) for fd in half.values()]
    assert shmem() - base >= 2 * total - 8, "it isn't in RAM"
    watched = 0
    def halved():
        global watched
        for p in random.sample(sorted(before), 40): assert attrs(p) == before[p], (p, attrs(p), before[p]); watched += 1
        return shmem() - base <= total + 8
    until("not shared", halved)
    same = [[f"{m}/{n}" for m in MS for n in data if data[n] == d] for d in set(data.values())]
    try: until("not all shared", lambda: all(shared(*ps) for ps in same))
    except AssertionError as e: raise AssertionError(f"{e}: " + "; ".join(str([(p[len(top):], len(data[os.path.basename(p)]), blocks(p)) for p in ps]) for ps in same if not shared(*ps))) from None
    assert blocks(MS[0] + "/own.o") > 0
    for p, a in before.items(): assert attrs(p) == a, (p, attrs(p), a)
    for m in MS:
        for n, d in data.items(): assert get(f"{m}/{n}") == d, n
    for fds in early, half:
        for n, fd in fds.items(): assert os.pread(fd, 1 << 23, 0) == data[n], n; os.close(fd)
    print(f"shared: {2 * total} MiB in {shmem() - base}; {watched} looks at attributes meanwhile", flush=True)

    # each way to change one, or use it, and the other three stay as they are
    big = r.randbytes(300_000); names = [f"{m}/{n}" for m in MS for n in ("x.o", "y.o")]
    def every():
        for p in names:
            if os.path.lexists(p): os.unlink(p)
            put(p, big); os.chmod(p, 0o640)
        until("four not shared", lambda: shared(*names))
    def write(p): fd = os.open(p, os.O_RDWR); os.pwrite(fd, b"new", 100); os.close(fd); return big[:100] + b"new" + big[103:]
    def append(p):
        with open(p, "ab") as f: f.write(b"more")
        return big + b"more"
    def cut(p): os.truncate(p, 1000); return big[:1000]
    def longer(p): os.truncate(p, 400_000); return big + bytes(100_000)
    def again(p): put(p, b"other"); return b"other"
    def mapped(p):
        fd = os.open(p, os.O_RDWR); m = mmap.mmap(fd, 0); m[5:8] = b"map"; m.close(); os.close(fd); return big[:5] + b"map" + big[8:]
    def private(p):
        fd = os.open(p, os.O_RDONLY); m = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE); m[5:8] = b"map"; assert m[:8] == big[:5] + b"map"; m.close(); os.close(fd); return big
    def seen(p):
        """A shared mapping to read sees what's written later."""
        fd = os.open(p, os.O_RDONLY); m = mmap.mmap(fd, 0, prot=mmap.PROT_READ); assert m[:] == big
        out = write(p); assert m[:] == out; m.close(); os.close(fd); return out
    def held(p):
        """So does who has it open."""
        fd = os.open(p, os.O_RDONLY); assert os.read(fd, 100) == big[:100]; out = write(p); assert os.pread(fd, 1 << 20, 0) == out; os.close(fd); return out
    def only_open(p): a = attrs(p); os.close(os.open(p, os.O_RDWR)); assert attrs(p) == a, "opening it changed it"; return big
    def mode(p): os.chmod(p, 0o600); os.setxattr(p, "user.a", b"1"); assert shared(*names); return big
    def settled(p): q = p[:-1] + "c"; os.rename(p, q); assert get(q) == big; os.rename(q, p); return big
    def clone(p):
        i, o = os.open(p, os.O_RDONLY), os.open(p + ".o", os.O_CREAT | os.O_RDWR | os.O_TRUNC); n = 0
        while (k := os.copy_file_range(i, o, 1 << 20)): n += k
        assert os.pread(o, 1 << 20, 0) == big; n = 0; os.lseek(o, 0, 0); os.ftruncate(o, 0)
        while (k := os.sendfile(o, i, n, 1 << 20)): n += k
        assert os.pread(o, 1 << 20, 0) == big; os.close(i); os.close(o); os.unlink(p + ".o"); return big
    def link(p): os.link(p, p + "l.o"); out = write(p + "l.o"); assert get(p) == out; os.unlink(p + "l.o"); return out
    def deleted(p):
        fd = os.open(p, os.O_RDONLY); os.unlink(p); assert os.pread(fd, 1 << 20, 0) == big
        w = os.open(f"/proc/self/fd/{fd}", os.O_RDWR); os.pwrite(w, b"zz", 0); assert os.pread(fd, 1 << 20, 0) == b"zz" + big[2:]; os.close(w); os.close(fd); return None
    def replaced(p): put(p + ".t.o", b"t"); os.rename(p + ".t.o", p); return b"t"
    def reclaimed(p): open("/proc/sys/vm/drop_caches", "w").write("3"); return big
    for f in (write, append, cut, longer, again, mapped, private, seen, held, only_open, mode, settled, clone, link, deleted, replaced, reclaimed):
        for i in (0, 3):
            every(); others = {p: attrs(p) for p in names if p != names[i]}
            want = f(names[i])
            assert (get(names[i]) == want) if want is not None else not os.path.exists(names[i]), f.__name__
            for p, a in others.items(): assert get(p) == big and attrs(p) == a, (f.__name__, p)
        print(f.__name__, "ok", flush=True)

    # Somebody opens each file to write to it, or is reading it, just when the
    # worker gets to it: it takes them in the order they were written, so one
    # that's shared says that the next is about to be
    def follow(act, size, count, seed):
        """@act(path, contents), in a process of its own, on each file as it's shared; what went wrong."""
        r = random.Random(seed); ds = [r.randbytes(size) for _ in range(count)]
        ps = [[f"{m}/r{i}.o" for i in range(count)] for m in MS]
        for m in ps:
            for p, d in zip(m, ds): put(p, d)
        def child():
            for i in range(1, count):
                end = time.time() + 10
                while blocks(ps[1][i - 1]) and blocks(ps[0][i - 1]) and os.stat(ps[1][i - 1]).st_size == size and time.time() < end: pass
                spin = time.perf_counter() + r.random() * 2 * size / 1e9 + r.random() * 3e-4
                while time.perf_counter() < spin: pass
                act(ps[1][i], ds[i])
        pid = os.fork()
        if pid == 0:
            try: child(); os._exit(0)
            except BaseException as e: print(f"{act.__name__}: {e!r}"[:300], flush=True); os._exit(1)
        assert os.waitpid(pid, 0)[1] == 0, act.__name__
        for p, d in zip(ps[0], ds): assert get(p) == d, "the other one"
        for m in ps: [os.unlink(p) for p in m]
    def strike(p, d):
        fd = os.open(p, os.O_RDWR); os.pwrite(fd, b"struck", 10); w = d[:10] + b"struck" + d[16:]
        time.sleep(.0005); assert os.pread(fd, len(d), 0) == w, "what was written"; os.close(fd); assert get(p) == w, "later"
    def reading(p, d):
        fd = os.open(p, os.O_RDONLY); end = time.perf_counter() + .004
        while time.perf_counter() < end: assert os.pread(fd, len(d), 0) == d, "what was read"
        os.close(fd)
    for seed in range(4): follow(strike, 5000, 1500, seed)
    print("written to as they're shared ok", flush=True)
    for seed in range(2): follow(reading, 2 << 20, 60, seed)
    print("read as they're shared ok", flush=True)

    # RAM so full that sharing has no room for a copy, nor time to wait: what's the
    # same is still found, and what went below comes to share what's in RAM
    sh("umount", MS[0]); sh("umount", MS[1]); base = shmem()
    for i in (0, 1): sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=64M", LS[i], MS[i])
    used = lambda: (os.sync(), subprocess.run(["df", "--output=used", "-BM", top + "/fs"], capture_output=True, text=True).stdout.split()[-1])[1]
    few = {f"few{i}.o": r.randbytes(1 << 20) for i in range(56)}; below = int(used()[:-1])
    for m in MS:
        for n, d in few.items(): put(f"{m}/{n}", d)
    then = {f"{m}/{n}": attrs(f"{m}/{n}") for m in MS for n in few}
    went = int(used()[:-1]) - below
    until("not all shared with little room", lambda: shmem() - base <= 58 and int(used()[:-1]) - below <= 2 or
          # of some, both may be below before they're looked at, on a slow kernel
          "KMOD_SLOW" in os.environ and shmem() - base + (int(used()[:-1]) - below) // 2 <= 58)
    for m in MS:
        for n, d in few.items(): p = f"{m}/{n}"; assert get(p) == d and attrs(p) == then[p], p
    print(f"little room: {went} MiB of the second 56 went below, and came back", flush=True)
    # each changed, renamed out, or deleted, whichever has the data
    for i, (n, d) in enumerate(few.items()):
        a, b = (f"{m}/{n}" for m in (MS if i % 2 else MS[::-1]))
        if i % 4 == 0: fd = os.open(a, os.O_RDWR); os.pwrite(fd, b"new", 0); os.close(fd); assert get(a) == b"new" + d[3:]
        elif i % 4 == 1: os.rename(a, a + ".c"); assert get(a + ".c") == d; os.unlink(a + ".c")
        elif i % 4 == 2: os.unlink(a)
        else:
            fd = os.open(b, os.O_RDONLY); m = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
            with open(a, "r+b") as f: f.write(b"new")
            assert m[:] == d and get(a) == b"new" + d[3:]; m.close(); os.close(fd)
        assert get(b) == d and attrs(b) == then[b], (i % 4, b)
    [os.unlink(f"{m}/{n}") for m in MS for n in os.listdir(m) if n.startswith("few")]
    until("room kept", lambda: shmem() - base <= 2 and int(used()[:-1]) - below <= 2)
    print("little room, changed ok", flush=True)
    sh("umount", MS[0]); sh("umount", MS[1]); mount(0); mount(1)

    # an unmount leaves what the other tree has too, whichever's file has the data,
    # which is the second one's, and whatever became of the one that goes
    def nothing(a, b): return big, big
    def goes_changed(a, b): return write(a), big
    def stays_changed(a, b): return big, write(b)
    for f in (nothing, goes_changed, stays_changed):
        for i in (0, 1):
            for as_mapped, second in ((m, n) for m in ("not", "till it's changed", "still") for n in (0, 1)):
                what = f"{f.__name__}, {i}, mapped: {as_mapped}, second: {('the one that goes', 'the other')[second]}"; a, b = f"{MS[i]}/w.o", f"{MS[1 - i]}/w.o"
                for p in (a, b) if second else (b, a): put(p, big); time.sleep(.05)
                until("two not shared", lambda: shared(a, b))
                # one that's private is of the shared data; one that isn't has the file own its data
                if as_mapped != "not": fd = os.open(b, os.O_RDONLY); m = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ); assert m[:9] == big[:9]; os.close(fd)
                gone, stays = f(a, b)
                if as_mapped == "till it's changed": m.close()
                sh("umount", MS[i]); assert get(LS[i] + "/w.o") == gone, what
                assert get(b) == stays, what
                if as_mapped == "still": assert m[:] in (big, stays), what + ": the mapping"; m.close()
                sh("umount", MS[1 - i]); assert get(LS[1 - i] + "/w.o") == stays, what
                mount(0); mount(1); os.unlink(a); os.unlink(b)
        print(f"unmounted, {f.__name__} ok", flush=True)

    # an unmount takes its own, and writes them all
    every(); want = {n: get(f"{MS[0]}/{n}") for n in list(data) + ["x.o", "y.o", "own.o"]}
    sh("umount", MS[0])
    for n, d in want.items(): assert get(f"{LS[0]}/{n}") == d, n
    for n, d in data.items(): assert get(f"{MS[1]}/{n}") == d, n
    # all gone: no object is left
    for n in os.listdir(MS[1]):
        if n.endswith(".o"): os.unlink(f"{MS[1]}/{n}")
    until("RAM kept after all was deleted", lambda: shmem() - base <= 2)
    # one that's left at once, with files still to be looked at
    mount(0)
    for i in range(500): put(f"{MS[0]}/z{i}.o", big[:5000])
    sh("umount", MS[0]); sh("umount", MS[1]); assert get(LS[0] + "/z7.o") == big[:5000]
    # not if it isn't wanted
    mount(0, ",noshare"); put(MS[0] + "/n1.o", big); put(MS[0] + "/n2.o", big); time.sleep(4); assert not shared(MS[0] + "/n1.o", MS[0] + "/n2.o"); sh("umount", MS[0])
    log = subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-share: start")[-1]
    assert not any(w in log for w in ("WARNING", "BUG", "Oops", "not written", "Busy inodes", "error")), log
    print("ok")
finally:
    [subprocess.run(["umount", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in MS + [top + "/fs"]]
    shutil.rmtree(top, ignore_errors=True)
