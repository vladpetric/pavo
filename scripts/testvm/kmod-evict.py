#!/usr/bin/env python3
"""The kernel module, in a test VM as root: room made in RAM (pavo/evict.rs).
What goes below is what nobody has used for longest, when the RAM layer is
nearly full and when the machine is short of memory; never what's in use, and
nothing changes by it. Stops at the first failure.
    kmod-evict.py          in $KMOD_TMP, which needs 20 GiB, or /var/tmp"""
import array, ctypes, errno, fcntl, mmap, os, random, shutil, subprocess, tempfile, time

top = tempfile.mkdtemp(prefix="kmod-evict.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
def sh(*a): subprocess.run(a, check=True)
def info(k): return int(next(l for l in open("/proc/meminfo") if l.startswith(k + ":")).split()[1]) >> 10
def put(p, d):
    with open(p, "wb") as f: f.write(d)
def get(p):
    with open(p, "rb") as f: return f.read()
def in_ram(p):
    """A file below has a map of its blocks, and one in RAM none."""
    fd = os.open(p, os.O_RDONLY)
    try: fcntl.ioctl(fd, 0xC020660B, array.array("Q", [0, (1 << 63) - 1, 0, 4] + [0] * 28)); return False
    except OSError as e: assert e.errno in (errno.EOPNOTSUPP, errno.EBADR), e; return True
    finally: os.close(fd)
def attrs(p): s = os.stat(p); return s.st_ino, s.st_mode, s.st_size, s.st_mtime_ns, s.st_nlink
def until(what, f, seconds=20):
    end = time.time() + seconds * float(os.environ.get("KMOD_SLOW", 1))
    while not f():
        assert time.time() < end, what() if callable(what) else what
        time.sleep(.2)
MB = 1 << 20; hog = None
try:
    os.mkdir(L); os.mkdir(M); open(top + "/rules", "w").write("*.o\nout/\n")
    sh("truncate", "-s", "20G", top + "/img"); sh("mkfs.ext4", "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", L)
    # as a disk is: without a cache of its own, which takes memory to write to
    sh("losetup", "--direct-io=on", subprocess.run(["findmnt", "-no", "SOURCE", L], stdout=subprocess.PIPE, text=True).stdout.strip())
    open("/dev/kmsg", "w").write("kmod-evict: start\n"); r = random.Random(6)
    sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=256M", L, M); os.makedirs(M + "/out/deep"); base = info("Shmem")

    # one that's mostly holes would take 2 MiB in RAM for each byte written
    for how in ("truncate", "write"):
        p = M + "/image.o"; fd = os.open(p, os.O_RDWR | os.O_CREAT)
        if how == "truncate": os.ftruncate(fd, 4 << 30)
        else: os.pwrite(fd, b"end", (4 << 30) - 3)
        for i in range(500): os.pwrite(fd, b"%8d" % i, i * (8 << 20) + 5000)
        for i in range(500): assert os.pread(fd, 9, i * (8 << 20) + 5000) == b"%8d\0" % i
        s = os.fstat(fd); assert s.st_size == 4 << 30 and s.st_blocks < 8 << 11, s; assert info("Shmem") - base < 16; os.close(fd); os.unlink(p)
    # many, which have to be sorted
    for i in range(30000): put(f"{M}/s{i}.o", b"s" * 100 + b"%d" % i)
    big = r.randbytes(150 * MB)
    with open(M + "/big1.o", "wb") as f:
        for i in range(150): f.write(big[i * MB:(i + 1) * MB]); time.sleep(.05)
    time.sleep(3)
    for i in range(0, 30000, 97): assert get(f"{M}/s{i}.o") == b"s" * 100 + b"%d" % i
    # written faster than room can be made, it may be below itself
    assert get(M + "/big1.o") == big; gone = 30000 - sum(in_ram(f"{M}/s{i}.o") for i in range(30000))
    itself = not in_ram(M + "/big1.o"); assert gone > 1000 or itself, gone; print(f"{gone} of 30000 small files went for a large one{', which is below, too' if itself else ''}", flush=True)
    sh("find", M, "-name", "*.o", "-delete"); until(lambda: f"{info('Shmem') - base} MiB kept", lambda: info("Shmem") - base <= 3)

    # 160 MiB, then some of it used again, and then more than there's room for
    data = {f"{M}/{'out/deep/' if i % 2 else ''}old{i}.o": r.randbytes(MB) for i in range(160)}; old = list(data)
    for p, d in data.items(): put(p, d); os.utime(p, ns=(10**18, 10**18))
    before = {p: attrs(p) for p in old}
    again = old[:20]; [get(p) for p in again]
    held = os.open(old[20], os.O_RDWR); os.utime(old[20], ns=(10**18, 10**18))
    fd = os.open(old[21], os.O_RDONLY); view = mmap.mmap(fd, 0, prot=mmap.PROT_READ); os.utime(old[21], ns=(10**18, 10**18))
    time.sleep(1.1); new = []
    for i in range(140):
        p = f"{M}/new{i}.o"; new.append(p); data[p] = r.randbytes(MB); put(p, data[p]); time.sleep(.02 * float(os.environ.get("KMOD_SLOW", 1)))
    time.sleep(2)
    where = {p: in_ram(p) for p in data}
    kept = [sum(where[p] for p in ps) for ps in (old[22:], again, new)]
    print(f"in RAM: {kept[0]} of 138 not used since, {kept[1]} of 20 that were, {kept[2]} of 140 new", flush=True)
    assert where[old[20]] and where[old[21]], "one in use went below"
    # what's written faster than the disk takes goes there itself
    assert kept[1] == 20 and kept[2] >= (136 if float(os.environ.get("KMOD_SLOW", 1)) == 1 else 126) and 60 <= kept[0] <= 90, kept
    assert 16 <= 256 - (info("Shmem") - base) <= 48, "room left: " + str(256 - info("Shmem") + base)
    for p, d in data.items(): assert get(p) == d, p
    for p, a in before.items(): assert attrs(p) == a, (p, attrs(p), a)
    assert view[:] == data[old[21]]; view.close(); os.close(fd); os.close(held)
    # and what went is written to, renamed and deleted as ever
    gone = [p for p in old if not where[p]]
    with open(gone[0], "ab") as f: f.write(b"more")
    assert get(gone[0]) == data[gone[0]] + b"more"; os.rename(gone[1], M + "/kept.c"); assert get(M + "/kept.c") == data[gone[1]]
    [os.unlink(p) for p in data if p not in gone[:2]]; sh("umount", M)

    # One that's mapped to be written to can't go: the others do, when it grows. Unless it's
    # all of it: then there is no room
    sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=64M", L, M)
    for turn in range(12):
        fd = os.open(M + "/grows.o", os.O_RDWR | os.O_CREAT | os.O_TRUNC); os.pwrite(fd, bytes(4096), 0)
        with mmap.mmap(fd, 4096) as m:
            for i in range(52): put(f"{M}/other{i}.o", big[i * MB:(i + 1) * MB])
            m[:6] = b"before"; at = 4096
            while at < 40 * MB: at += os.pwrite(fd, big[at:40 * MB], at)
            m[6:11] = b"after"; assert os.pread(fd, 41 * MB, 0) == b"beforeafter" + bytes(4085) + big[4096:40 * MB], turn
            assert in_ram(M + "/grows.o")
            if turn == 11:
                try:
                    while True: at += os.pwrite(fd, big[:MB], at)
                except OSError as e: assert e.errno == errno.ENOSPC and 56 * MB <= at <= 64 * MB, (e, at)
        os.close(fd)
        for i in range(52): assert get(f"{M}/other{i}.o") == big[i * MB:(i + 1) * MB], (turn, i)
        [os.unlink(p.path) for p in os.scandir(M) if p.name.endswith(".o")]
    print("others went for one that's mapped ok", flush=True); sh("umount", M)

    # What's written by a mapping has others go, too, if RAM has filled up since
    sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=64M", L, M); base = info("Shmem")
    def fits():
        fd = holes("fits.o", 40 * MB); os.close(fd); r = in_ram(M + "/fits.o"); os.unlink(M + "/fits.o"); return r
    def freed():
        """What's deleted is out of RAM, and there's room for others: tmpfs says so a moment later."""
        until(lambda: f"{info('Shmem') - base} MiB kept", lambda: info("Shmem") - base <= 3); until("no room again", fits)
    def apart(f, *a):
        """How it ends, in a process of its own: a fault may kill it."""
        pid = os.fork()
        if pid == 0:
            ctypes.CDLL(None).prctl(4, 0) # PR_SET_DUMPABLE: a crash report of it would fill the disk
            try: f(*a); os._exit(0)
            except BaseException as e: print(f"{e!r}"[:300], flush=True); os._exit(1)
        return pid
    def ended(pid): return os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
    def holes(name, size):
        fd = os.open(f"{M}/{name}", os.O_RDWR | os.O_CREAT | os.O_TRUNC); os.ftruncate(fd, size); return fd
    def fill(m, how, at, size):
        if how == "write": m[at:at + size] = big[at:at + size]
        elif how == "read": assert m[at:at + size] == bytes(size)
        else:
            # the kernel's own copy to it
            fd = os.open(top + "/big", os.O_RDONLY); assert os.preadv(fd, [memoryview(m)[at:at + size]], at) == size; os.close(fd)
    put(top + "/big", big[:40 * MB])
    for turn, how in enumerate(("write", "read", "copy") * 3):
        freed(); fd = holes("mapped.o", 40 * MB); m = mmap.mmap(fd, 40 * MB); assert in_ram(M + "/mapped.o"), (turn, info("Shmem") - base)
        for i in range(52): put(f"{M}/other{i}.o", big[i * MB:(i + 1) * MB])
        # several at once, too
        pids = [apart(fill, m, how, i * 10 * MB, 10 * MB) for i in range(4)] if turn > 2 else [apart(fill, m, how, 0, 40 * MB)]
        ends = [ended(pid) for pid in pids]; assert not any(ends), f"by a mapping, {how}: ended by {ends}"
        assert os.pread(fd, 41 * MB, 0) == (bytes(40 * MB) if how == "read" else big[:40 * MB]), how; assert in_ram(M + "/mapped.o"); m.close(); os.close(fd)
        for i in range(52): assert get(f"{M}/other{i}.o") == big[i * MB:(i + 1) * MB], (turn, i)
        [os.unlink(p.path) for p in os.scandir(M) if p.name.endswith(".o")]
    print("others went for what a mapping wrote ok", flush=True)
    # with none that can go it's as on a full disk, soon; and there's room again after
    freed(); fds = [holes(f"both{i}.o", 28 * MB) for i in range(2)]; third = holes("both2.o", 6 * MB); maps = [mmap.mmap(fd, 28 * MB) for fd in fds] + [mmap.mmap(third, 6 * MB)]
    [os.ftruncate(fd, 40 * MB) for fd in fds]; assert all(in_ram(f"{M}/both{i}.o") for i in range(3)); [m.resize(40 * MB) for m in maps[:2]]
    t = time.time(); ends = [ended(apart(fill, m, "write", 0, 40 * MB)) for m in maps[:2]]; assert ends == [0, -7], ends
    assert time.time() - t < 30 * float(os.environ.get("KMOD_SLOW", 1)), time.time() - t
    maps[0].close(); os.close(fds[0]); os.unlink(M + "/both0.o"); assert ended(apart(fill, maps[1], "write", 0, 40 * MB)) == 0
    assert maps[1][:] == big[:40 * MB]; [m.close() for m in maps[1:]]; os.close(fds[1]); os.close(third); [os.unlink(f"{M}/both{i}.o") for i in (1, 2)]
    print("none could go for a mapping ok", flush=True)
    freed()
    # one with more holes than there's room for goes when it gets them, not when it's mapped
    for i in range(52): put(f"{M}/other{i}.o", big[i * MB:(i + 1) * MB])
    fd = holes("large.o", 40 * MB); assert not in_ram(M + "/large.o"), "it isn't below before it's mapped"
    small = holes("small.o", 64 << 10); assert in_ram(M + "/small.o"); os.close(small)
    with mmap.mmap(fd, 40 * MB) as m: assert ended(apart(fill, m, "write", 0, 40 * MB)) == 0
    assert os.pread(fd, 41 * MB, 0) == big[:40 * MB]; os.close(fd); print("too many holes ok", flush=True); sh("umount", M)

    # mapped to be written to just as they are moved
    sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=64M", L, M)
    def mapper(k):
        q = random.Random(k); n = 0; end = time.time() + 25
        while time.time() < end:
            p = f"{M}/w{q.randrange(6)}.o"
            try: fd = os.open(p, os.O_RDWR)
            except FileNotFoundError: continue
            with mmap.mmap(fd, 4096, offset=4096 * k) as m:
                stamp = b"%d-%d;" % (k, n); n += 1; time.sleep(q.random() * .001); m[:len(stamp)] = stamp
                assert os.pread(fd, len(stamp), 4096 * k) == stamp, (p, stamp, os.pread(fd, len(stamp), 4096 * k))
            os.close(fd); time.sleep(q.random() * .01)
    pids = []
    for k in range(4):
        pid = os.fork()
        if pid == 0:
            try: mapper(k); os._exit(0)
            except BaseException as e: print(f"{e!r}"[:300], flush=True); os._exit(1)
        pids.append(pid)
    end = time.time() + 24; went = 0; block = r.randbytes(8 * MB)
    while time.time() < end:
        for i in range(6): put(f"{M}/w{i}.t.o", block); os.utime(f"{M}/w{i}.t.o", ns=(10**18, 10**18)); os.rename(f"{M}/w{i}.t.o", f"{M}/w{i}.o")
        for i in range(12): put(f"{M}/more{i}.o", r.randbytes(MB)); time.sleep(.01)
        time.sleep(.1); went += 6 - sum(in_ram(f"{M}/w{i}.o") for i in range(6))
    assert not any(os.waitpid(pid, 0)[1] for pid in pids), "what was written by a mapping isn't there"
    assert went > 20, went; print(f"mapped while {went} were moved ok", flush=True); sh("umount", M)

    # the machine: a process that needs nearly all of it gets it
    total = info("MemTotal"); sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size={total * 6 // 10}M", L, M); base = info("Shmem")
    n = total * 5 // 10 // 64; block = [r.randbytes(MB) for _ in range(8)]
    for i in range(n):
        with open(f"{M}/m{i}.o", "wb") as f:
            for j in range(64): f.write(i.to_bytes(4, "little") + bytes([j]) + block[(i + j) % 8][5:])
    had = info("Shmem") - base
    hog = subprocess.Popen(["python3", "-c", f"""
import mmap, sys, time
m = mmap.mmap(-1, {total * 7 // 10} << 20, flags=mmap.MAP_PRIVATE)
for at in range(0, len(m), 1 << 20):
    m[at:at + (1 << 20)] = b"h" * (1 << 20); time.sleep(.0004)
print("got it", flush=True); sys.stdin.read()"""], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    assert hog.stdout.readline() == "got it\n", "the hog was killed"
    print(f"{had} MiB of files in RAM, of {total}, went to {info('Shmem') - base} for a process that took {total * 7 // 10}", flush=True)
    for i in range(0, n, 7):
        with open(f"{M}/m{i}.o", "rb") as f:
            for j in range(64): assert f.read(MB) == i.to_bytes(4, "little") + bytes([j]) + block[(i + j) % 8][5:], (i, j)
    hog.kill(); hog.wait(); [os.unlink(f"{M}/m{i}.o") for i in range(n)]
    sh("umount", M)
    log = subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-evict: start")[-1]
    assert not any(w in log for w in ("WARNING", "BUG", "Oops", "Busy inodes", "Out of memory", "oom-kill")), log[-3000:]
    print("ok")
finally:
    if hog: hog.kill()
    [subprocess.run(["umount", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in (M, L)]; shutil.rmtree(top, ignore_errors=True)
