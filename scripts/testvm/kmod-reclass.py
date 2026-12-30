#!/usr/bin/env python3
"""The kernel module, in a test VM as root: what isn't ignored any more is moved
out of RAM (pavo/reclass.rs), and is on disk when the remount is done, by a
crash then; and pavo-rules sees to it when a .gitignore or the index changes.
Stops at the first failure.
    kmod-reclass.py [SECONDS] [TOOLS]          TOOLS: kernel/tools; KMOD_FS=xfs: over that"""
import ctypes, fcntl, mmap, os, random, shutil, stat, struct, subprocess, sys, tempfile, threading, time, traceback

here = os.path.dirname(os.path.abspath(__file__)); seconds = float(sys.argv[1]) if len(sys.argv) > 1 else 30
tools = sys.argv[2] if len(sys.argv) > 2 else here
top = tempfile.mkdtemp(prefix="kmod-reclass.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
def sh(*a, **k): return subprocess.run(a, check=True, **k)
def rules(text): open(top + "/rules", "w").write(text)
def remount(ok=True):
    r = subprocess.run(["mount", "-o", f"remount,rules={top}/rules", M], capture_output=True, text=True)
    assert (r.returncode == 0) == ok, (r.returncode, r.stderr); return r
def put(p, d, mode="wb"):
    with open(p, mode) as f: f.write(d)
def get(p):
    with open(p, "rb") as f: return f.read()
libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
later = open("/sys/module/bcachefs/parameters/pavo_later").read() == "Y\n" if os.path.exists("/sys/module/bcachefs/parameters/pavo_later") else False
def below(p):
    if later and os.path.ismount(M): sh("sync", "-f", M)
    return os.path.lexists(L + "/" + p)
def fresh(fs="ext4"):
    sh("truncate", "-s", "2G", top + "/img"); sh("mkfs." + fs, "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", L)
def pavo(*o): sh("mount", "-t", "pavofs", "-o", ",".join([f"rules={top}/rules", *o]), L, M)
def some_names(fd, size=1 << 16):
    """What one getdents64(2) says: names, numbers, and where to go on after each."""
    buf = ctypes.create_string_buffer(size); n = libc.syscall(217, fd, buf, size); at = 0; got = []
    if n < 0: raise OSError(ctypes.get_errno(), "getdents64")
    while at < n:
        ino, off, size, _ = struct.unpack_from("<QqHB", buf, at); got.append((buf.raw[at + 19:at + size].split(b"\0")[0].decode(), ino, off)); at += size
    return got
def all_names(fd, size=1 << 16):
    got = []
    while some := some_names(fd, size): got += some
    return got
def dot_numbers(fd):
    """Of . and .., which Python's listings leave out."""
    return {n: ino for n, ino, _ in all_names(fd) if n in (".", "..")}
def crash():
    """The disk as it is now, and no more: ext4's EXT4_IOC_SHUTDOWN, without its log."""
    fd = os.open(L, os.O_RDONLY); fcntl.ioctl(fd, 0x8004587D, struct.pack("I", 2)); os.close(fd)
    # umount.pavofs wouldn't: what's in RAM can't be saved
    sh("umount", "-i", M, stderr=subprocess.DEVNULL); sh("umount", L); sh("mount", "-o", "loop", top + "/img", L)
watch = None
try:
    os.mkdir(L); os.mkdir(M); open("/dev/kmsg", "w").write("kmod-reclass: start\n"); r = random.Random(5)
    fresh(os.environ.get("KMOD_FS", "ext4")); rules("*.o\nout/\n"); pavo()

    # one of each kind, and how it was used
    big = r.randbytes(5 << 20); put(M + "/a.o", b"a"); put(M + "/big.o", big); os.symlink("a.o", M + "/link.o"); os.mkfifo(M + "/fifo.o", 0o640)
    os.makedirs(M + "/out/deep/er"); put(M + "/out/one", b"one"); put(M + "/out/deep/two", b"two"); put(M + "/out/deep/er/x.tmp", b"x")
    os.symlink("deep/two", M + "/out/sym"); os.chmod(M + "/out/deep", 0o2750); os.chown(M + "/out/deep/two", 12, 34); os.chmod(M + "/out/deep/two", 0o604)
    os.setxattr(M + "/a.o", "user.k", b"v"); os.utime(M + "/a.o", ns=(10**18, 10**18 + 7)); os.utime(M + "/out/deep/two", ns=(10**18, 10**18 + 9))
    writer = open(M + "/w.o", "wb", buffering=0); writer.write(b"before,"); reader = open(M + "/a.o", "rb"); mapped = open(M + "/big.o", "rb"); view = mmap.mmap(mapped.fileno(), 0, prot=mmap.PROT_READ); mapped.close()
    d = os.open(M + "/out/deep", os.O_RDONLY); assert sorted(os.listdir(d)) == ["er", "two"]
    put(M + "/gone.o", b"gone"); gone = open(M + "/gone.o", "r+b", buffering=0); os.unlink(M + "/gone.o"); assert not below("a.o") and not below("out")
    def like(p): s = os.lstat(p); return s[:1] + s[4:6] + (() if stat.S_ISDIR(s.st_mode) else (s.st_size, s.st_nlink, s.st_mtime_ns))
    everything = [p + "/" + n for p, ds, fs in os.walk(M) for n in ds + fs if n != "lost+found"]; was = {p: like(p) for p in everything}
    rules("*.tmp\n"); remount()
    assert {p: like(p) for p in everything} == was, [(p, was[p], like(p)) for p in everything if was[p] != like(p)]
    for p in ("a.o", "big.o", "link.o", "fifo.o", "w.o", "out/one", "out/sym", "out/deep/two", "out/deep/er"): assert below(p), p
    assert not below("out/deep/er/x.tmp") and get(M + "/out/deep/er/x.tmp") == b"x"
    assert get(M + "/big.o") == big == view[:] == get(L + "/big.o"); assert os.getxattr(L + "/a.o", "user.k") == b"v" and os.readlink(L + "/link.o") == "a.o"
    writer.write(b"after"); assert get(M + "/w.o") == b"before,after"; reader.seek(0); assert reader.read() == b"a"
    gone.write(b"GO"); gone.seek(0); assert gone.read() == b"GOne"; assert sorted(os.listdir(d)) == ["er", "two"] == sorted(os.listdir(M + "/out/deep"))
    for n in ("new", "y.tmp"): os.close(os.open(n, os.O_CREAT | os.O_WRONLY, dir_fd=d))
    assert below("out/deep/new") and not below("out/deep/y.tmp") and sorted(os.listdir(d)) == ["er", "new", "two", "y.tmp"], os.listdir(d)
    os.rename(M + "/out/deep/er", M + "/er"); assert get(M + "/er/x.tmp") == b"x"; os.rename(M + "/er", M + "/out/deep/er")
    os.fsync(writer.fileno()); view.close(); writer.close(); reader.close(); gone.close(); os.close(d); print("each kind ok", flush=True)
    crash(); assert get(L + "/big.o") == big and get(L + "/out/one") == b"one" and get(L + "/w.o") == b"before,after" and not below("out/deep/er/x.tmp"); print("after a crash ok", flush=True)

    # a directory has its number still, by whatever way it's asked for: rm and find look twice
    def numbers(top_):
        got = {}
        for p, ds, _ in os.walk(top_):
            for e in os.scandir(p): got.setdefault(e.path, set()).update({e.inode(), e.stat(follow_symlinks=False).st_ino} if e.is_dir() else ())
            fd = os.open(p, os.O_RDONLY); dots = dot_numbers(fd); got.setdefault(p, set()).update({dots["."], os.fstat(fd).st_ino, os.stat(p).st_ino}); os.close(fd)
            if p != top_: got[os.path.dirname(p)].add(dots[".."])
        return {p: n for p, n in got.items() if n}
    rules("out/\n"); pavo(); os.makedirs(M + "/out/i/j/k"); os.mkdir(M + "/out/i/l"); put(M + "/out/i/j/f", b"f"); held = os.open(M + "/out/i/j", os.O_RDONLY)
    first = numbers(M + "/out"); assert all(len(n) == 1 for n in first.values()), first; rules("*.tmp\n"); remount(); assert below("out/i/j/k")
    assert numbers(M + "/out") == first, (first, numbers(M + "/out")); assert {os.fstat(held).st_ino} == first[M + "/out/i/j"]; os.close(held)
    # not only while their names are in memory, and those beside them have theirs
    os.makedirs(M + "/plain/p"); put("/proc/sys/vm/drop_caches", b"2"); assert numbers(M + "/out") == first; all_ = numbers(M); assert all(len(n) == 1 for n in all_.values()), all_
    assert len({min(n) for n in all_.values()}) == len(all_)
    os.rename(M + "/out/i/j", M + "/j"); assert numbers(M + "/j")[M + "/j"] == first[M + "/out/i/j"]; os.rename(M + "/j", M + "/out/i/j")
    print("numbers of directories ok", flush=True)

    # one that's read in parts says each name once, whatever moves meanwhile: all of it,
    # with the directory, or some of what's in it; from any place it has said, too
    for d, before, after in (("big1", "big1/\n", "#\n"), ("big2", "*.o\n", "#\n"), ("big3", "*.o\n*.t\n", "*.t\n")):
        for size in (1024, 4096, 32768):
            rules(before); remount(); os.mkdir(f"{M}/{d}"); names = {f"{k}-{'n' * (k % 90)}.{'otc'[k % 3]}" for k in range(3000)}; [put(f"{M}/{d}/{n}", b"") for n in names]; names |= {".", ".."}
            fd = os.open(f"{M}/{d}", os.O_RDONLY); got = some_names(fd, size); assert len(got) < 3000; rules(after); remount(); got += (rest := all_names(fd, size))
            said = [n for n, _, _ in got]; assert len(said) == len(set(said)) and set(said) == names, (d, size, len(said), len(set(said) - names), len(names - set(said)))
            k = len(rest) // 2; libc.syscall(8, fd, ctypes.c_long(rest[k][2]), 0); assert all_names(fd, size) == rest[k + 1:]; assert not some_names(fd, size)
            os.lseek(fd, 0, os.SEEK_SET); assert {n for n, _, _ in all_names(fd, size)} == names
            # and it can be emptied as it's read, from the start and in the middle of it
            os.lseek(fd, 0, os.SEEK_SET); left = set(names)
            while some := some_names(fd, size): [os.unlink(n, dir_fd=fd) for n, _, _ in some if n[0] != "."]; left -= {n for n, _, _ in some}
            os.close(fd); assert not left; os.rmdir(f"{M}/{d}")
    print("listings in parts ok", flush=True)

    # directories removed while they're moved, which stops nothing else from it: a table again and
    # again, that looks at each that was
    broke = []; done = threading.Event()
    def meanwhile():
        try:
            while not done.is_set(): remount()
        except BaseException as e: broke.append(e)
    def removes(a):
        try: shutil.rmtree(a)
        except BaseException as e: broke.append((e.__traceback__.tb_frame.f_code.co_name, traceback.format_exc()[-700:], os.path.lexists(e.filename or "/none")))
    for i in range(40):
        rules("out/\n"); remount(); shutil.rmtree(M + "/out"); [os.makedirs(f"{M}/out/{a}/{b}/c") for a in range(12) for b in range(12)]; rules("*.tmp\n"); done.clear()
        os.makedirs(M + "/plain/out/x"); put(M + "/plain/out/x/f", b"kept"); t = threading.Thread(target=meanwhile); t.start(); time.sleep(r.random() * .01)
        rs = [threading.Thread(target=removes, args=(f"{M}/out/{a}",)) for a in range(12)]; [x.start() for x in rs]; [x.join() for x in rs]; done.set(); t.join(); assert not broke, (i, broke)
        remount(); assert below("plain/out/x/f"); shutil.rmtree(M + "/plain/out")
    sh("umount", M); print("removed meanwhile ok", flush=True)

    # what can't be moved is said, and is moved when it can be
    rules("*.o\nout/\n"); pavo(); put(M + "/m.o", b"m" * 5000); fd = os.open(M + "/m.o", os.O_RDWR); view = mmap.mmap(fd, 5000); os.close(fd); put(M + "/n.o", b"n")
    os.link(M + "/n.o", M + "/n2.o"); put(M + "/p.o", b"p"); rules("*.tmp\n"); remount(False)
    assert "3 files that aren't ignored any more are still only in RAM" in subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-reclass: start")[-1]
    assert below("p.o") and not below("m.o") and not below("n.o"); view[:2] = b"MM"; view.close(); os.unlink(M + "/n2.o"); remount()
    assert get(L + "/m.o")[:3] == b"MMm" and get(L + "/n.o") == b"n"; put(M + "/q.o", b"q"); assert below("q.o")
    # and a table given while it's read-only
    rules("*.o\n"); remount(); put(M + "/ro.o", b"ro"); sh("mount", "-o", "remount,ro", M); rules("*.tmp\n"); sh("mount", "-o", f"remount,ro,rules={top}/rules", M)
    sh("mount", "-o", "remount,rw", M); assert get(L + "/ro.o") == b"ro" == get(M + "/ro.o"); print("what can't be moved ok", flush=True); sh("umount", M)

    # by any table, while everything changes; and then a crash
    tables = ["*.o\nout/\n", "*.t\n", "out/\n*.t\n", "*.o\n!keep*\n", "/d1/\nout/*\n!out/keep*\n", "# nothing\n"]
    end = time.time() + seconds; rounds = 0; subprocess.run(f"rm -rf {L}/*", shell=True, check=True)
    while time.time() < end:
        rules(r.choice(tables[:3])); pavo("size=64M"); stop = threading.Event(); errors = []; mine = [{} for _ in range(4)]
        def work(k):
            q = random.Random(rounds * 10 + k); have = mine[k]; n = 0
            try:
                while not stop.is_set():
                    # not more than the disk has, however long a remount takes
                    n += 1; what = q.random() if sum(map(len, have.values())) < 200 << 20 else .75; have_names = list(have)
                    if what < .55 or not have_names:
                        dirs = q.choice(["", "out/", "d1/", f"out/s{q.randrange(3)}/", f"d2/s{q.randrange(3)}/out/"]); os.makedirs(M + "/" + dirs, exist_ok=True)
                        p = dirs + q.choice(["", "keep"]) + f"{k}-{n}" + q.choice([".o", ".t", ".c"]); data = q.randbytes(q.choice([0, 9, 5000, 200000])); put(f"{M}/{p}", data); have[p] = data
                    elif what < .7: p = q.choice(have_names); put(f"{M}/{p}", b"+" * 77, "ab"); have[p] += b"+" * 77
                    elif what < .8: p = q.choice(have_names); os.unlink(f"{M}/{p}"); del have[p]
                    elif what < .9:
                        p = q.choice(have_names); to = os.path.dirname(p) + ("/" if "/" in p else "") + f"{k}-{n}r" + q.choice([".o", ".t", ".c"]); os.rename(f"{M}/{p}", f"{M}/{to}"); have[to] = have.pop(p)
                    else: p = q.choice(have_names); assert get(f"{M}/{p}") == have[p], p
            except BaseException as e: errors.append((k, repr(e)[:300])); stop.set()
        ts = [threading.Thread(target=work, args=(k,)) for k in range(4)]; [t.start() for t in ts]
        for _ in range(r.randrange(2, 7)): time.sleep(r.random() * .1); t = r.choice(tables); rules(t); remount()
        stop.set(); [t.join() for t in ts]; assert not errors, errors
        if r.random() < .5: t = r.choice(tables); rules(t); remount()
        have = {p: d for m in mine for p, d in m.items()}
        # git says what's ignored
        sh("git", "init", "-q", top + "/g"); put(top + "/g/.gitignore", t.encode()); out = subprocess.run(["git", "-C", top + "/g", "check-ignore", "--stdin", "-z", "--no-index"], input=b"\0".join(p.encode() for p in have) + b"\0", stdout=subprocess.PIPE).stdout
        ignored = {p.decode() for p in out.split(b"\0") if p}
        for p, d in have.items():
            assert get(f"{M}/{p}") == d, p; assert p in ignored or below(p), (p, t)
        found = {os.path.relpath(f"{a}/{n}", M) for a, _, ns in os.walk(M) for n in ns}; assert found == set(have), found ^ set(have)
        if r.random() < .5:
            rules(tables[0]); os.sync(); remount(); rules(tables[-1]); remount(); crash()
            for p, d in have.items(): assert get(f"{L}/{p}") == d, ("after a crash", p, len(d))
        else:
            sh("umount", M)
            for p, d in have.items(): assert get(f"{L}/{p}") == d, ("after an unmount", p)
        subprocess.run(f"rm -rf {L}/*", shell=True, check=True); rounds += 1
    print(f"{rounds} rounds of changes ok", flush=True)

    # by itself
    git = lambda *a: sh("git", "-C", M, "-c", "user.name=x", "-c", "user.email=x@x", *a, stdout=subprocess.DEVNULL)
    sh("git", "init", "-q", L); put(L + "/.gitignore", b"*.dat\nout/\n"); sh("git", "-C", L, "add", "."); subprocess.run(["systemctl", "stop", "pavo-rules"], stderr=subprocess.DEVNULL)
    assert subprocess.run([tools + "/mount.pavofs", top + "/rules", M], stderr=subprocess.DEVNULL).returncode, "mounted, and no directory"
    # as mount(8) would by its name; and it starts pavo-rules
    sh(tools + "/mount.pavofs", L, M, "-o", "size=64M"); watch = True; took = []
    def soon(what, *ps):
        t = time.time()
        while not all(below(p) for p in ps): assert time.time() - t < 10 * float(os.environ.get("KMOD_SLOW", 1)), (what, subprocess.run(["journalctl", "-u", "pavo-rules", "-n", "5", "-o", "cat"], capture_output=True, text=True).stdout); time.sleep(.005)
        took.append(time.time() - t)
    put(M + "/notes.dat", b"work"); put(M + "/forced.dat", b"work"); put(M + "/x.dat", b"x"); time.sleep(.5); assert not below("notes.dat")
    git("add", "-f", "forced.dat"); soon("git add -f", "forced.dat"); assert not below("notes.dat")
    put(M + "/.gitignore", b"out/\n"); soon("an edit", "notes.dat", "x.dat")
    os.mkdir(M + "/out"); put(M + "/out/r", b"r"); put(M + "/new", b"# none\n"); os.rename(M + "/new", M + "/.gitignore"); soon("a rename", "out/r")
    put(M + "/.gitignore", b"*.dat\n"); time.sleep(1); put(M + "/again.dat", b"1"); assert not below("again.dat"); os.unlink(M + "/.gitignore"); soon("its end", "again.dat")
    put(M + "/.git/info/exclude", b"*.e\n"); time.sleep(1); put(M + "/1.e", b"1"); assert not below("1.e"); put(M + "/.git/info/exclude", b""); soon("info/exclude", "1.e")
    os.mkdir(M + "/sub"); put(M + "/sub/.gitignore", b"*.s\n"); time.sleep(1); put(M + "/sub/1.s", b"1"); assert not below("sub/1.s"); put(M + "/sub/.gitignore", b"#\n"); soon("one in a directory", "sub/1.s")
    # one is for all, and it holds nothing up
    os.mkdir(top + "/l2"); os.mkdir(top + "/m2"); sh("git", "init", "-q", top + "/l2"); put(top + "/l2/.gitignore", b"*.z\n"); sh(tools + "/mount.pavofs", top + "/l2", top + "/m2", "-o", "size=64M")
    put(top + "/m2/1.z", b"1"); time.sleep(.5); assert not os.path.exists(top + "/l2/1.z"); put(top + "/m2/.gitignore", b"\n"); t = time.time()
    while not os.path.exists(top + "/l2/1.z"): assert time.time() - t < 10; time.sleep(.01)
    assert subprocess.run(["pgrep", "-cf", "pavo-rule[s] .*ignore-rules.py$"], capture_output=True, text=True).stdout.strip() == "1"
    # nor is the mount busy for it, right after a change
    for i in range(40): put(top + "/m2/.gitignore", b"*.%d\n" % i); time.sleep(r.random() * .1); sh(tools + "/umount.pavofs", top + "/m2"); sh(tools + "/mount.pavofs", top + "/l2", top + "/m2", "-o", "size=64M")
    sh(tools + "/umount.pavofs", top + "/m2"); sh(tools + "/umount.pavofs", M); print("by itself, in " + ", ".join(f"{t * 1000:.0f}" for t in took) + " ms", flush=True)
    log = subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-reclass: start")[-1]
    assert not any(w in log for w in ("WARNING", "BUG", "Oops", "Busy inodes", "hung_task")), log[-3000:]
    print("ok")
finally:
    if watch: subprocess.run(["systemctl", "stop", "pavo-rules"], check=False)
    [subprocess.run(["umount", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in (M, L)]; shutil.rmtree(top, ignore_errors=True)
