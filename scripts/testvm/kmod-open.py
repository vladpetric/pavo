#!/usr/bin/env python3
"""The kernel module, in a test VM as root: files open only for reading, which
have none open below till they need it (pavo/file.rs), and the ACLs that the VFS
keeps with our inodes. Everything is done to a file in RAM and to one below.
Stops at the first failure.
    kmod-open.py [SECONDS]      SECONDS: how long readers race with changes
KMOD_PLAIN=1: that race alone, on ext4 alone."""
import ctypes, errno, fcntl, mmap, os, random, shutil, subprocess, sys, tempfile, threading, time

top = tempfile.mkdtemp(prefix="kmod-open.", dir=os.environ.get("KMOD_TMP", "/var/tmp"))
L, M = top + "/l", top + "/m"
os.mkdir(L); os.mkdir(M); os.chmod(top, 0o755)
def sh(*a): subprocess.run(a, check=True)
sh("truncate", "-s", "3G", top + "/img"); sh("mkfs.ext4", "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", L)
open(top + "/rules", "w").write("*.o\n")
plain = bool(os.environ.get("KMOD_PLAIN"))
def mount(opts=""): sh("mount", "--bind", L, M) if plain else sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules{opts}", L, M)
def data(n, seed=0): return random.Random(seed).randbytes(n)
def put(p, d):
    with open(p, "wb") as f: f.write(d)
def ro(p, flags=0): return os.open(p, os.O_RDONLY | flags)
def all_of(fd, step=1 << 20, at=0):
    out = b""
    while chunk := os.pread(fd, step, at):
        out += chunk; at += len(chunk)
    return out
def as_user(uid, f):
    """What @f returns, by @uid, who is in no other group; in a child."""
    pid = os.fork()
    if pid == 0:
        try:
            os.setgroups([]); os.setgid(uid); os.setuid(uid)
            os._exit(1 if f() else 0)
        except PermissionError: os._exit(0)
        except BaseException: os._exit(9)
    r = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
    assert r in (0, 1), r
    return r == 1
def drop(): os.sync(); open("/proc/sys/vm/drop_caches", "w").write("1\n")

def contents(x):
    p, d = f"{M}/f{x}", data(300_001)
    put(p, d)
    # by sizes that cross folios, the end, and past it
    for step in (1, 511, 4096, 65537, 1 << 20):
        fd = ro(p); assert all_of(fd, step, 299_000 if step == 1 else 0) == d[299_000 if step == 1 else 0:], step
        assert os.pread(fd, 10, len(d)) == b"" == os.pread(fd, 10, 1 << 40); os.close(fd)
    # partly in the page cache
    drop(); fd = ro(p); assert os.pread(fd, 100, 150_000) == d[150_000:150_100]; os.close(fd)
    fd = ro(p); assert all_of(fd, 1 << 20) == d; os.close(fd)
    # holes, and a file that's nothing else
    fd = os.open(p, os.O_RDWR | os.O_CREAT | os.O_TRUNC); os.pwrite(fd, b"end", 1 << 20); os.close(fd)
    fd = ro(p); assert all_of(fd, 1 << 21) == bytes(1 << 20) + b"end"; os.close(fd)
    put(p, b""); fd = ro(p); assert os.read(fd, 10) == b""; os.close(fd)

def while_open(x):
    """Changes to the file between its open and its first read."""
    p, d, e = f"{M}/g{x}", data(50_000, 1), data(70_000, 2)
    def fresh():
        put(p, d); return ro(p)
    fd = fresh(); os.unlink(p); assert all_of(fd) == d and os.fstat(fd).st_nlink == 0; os.close(fd)
    fd = fresh(); os.unlink(p); put(p, e); assert all_of(fd) == d; os.close(fd)      # another file by its name
    fd = fresh(); os.rename(p, p + ".new" + x); assert all_of(fd) == d; os.close(fd); os.unlink(p + ".new" + x)
    put(p + ".2" + x, e); fd = fresh(); os.rename(p + ".2" + x, p); assert all_of(fd) == d; os.close(fd)
    fd = fresh(); os.truncate(p, 1000); assert all_of(fd) == d[:1000]; os.close(fd)
    fd = fresh(); w = os.open(p, os.O_WRONLY); os.pwrite(w, e[:100], 5000); assert all_of(fd) == d[:5000] + e[:100] + d[5100:]
    os.close(w); assert all_of(fd) == d[:5000] + e[:100] + d[5100:]; os.close(fd)
    fd = fresh(); os.chmod(p, 0); assert all_of(fd) == d; os.close(fd); os.chmod(p, 0o644)
    # read a part, and then the change
    fd = fresh(); assert os.read(fd, 100) == d[:100]; put(p, e); assert all_of(fd) == e; os.close(fd)
    if x == ".o":                                                                     # it gets a name below
        fd = fresh(); os.rename(p, M + "/settled"); assert all_of(fd) == d; assert os.path.exists(L + "/settled"); os.close(fd)
        fd = fresh(); os.read(fd, 10); os.rename(p, M + "/settled"); assert all_of(fd) == d; os.close(fd)

def other_calls(x):
    """As a file's first use, each: what has to be opened below is."""
    p, d = f"{M}/h{x}", data(100_000, 3)
    put(p, d); libc = ctypes.CDLL(None, use_errno=True)
    def each(f):
        fd = ro(p)
        try: f(fd)
        finally: os.close(fd)
    def mapped(fd):
        with mmap.mmap(fd, 0, prot=mmap.PROT_READ) as m: assert m[:] == d
    each(mapped); each(os.fsync); each(lambda fd: os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_WILLNEED))
    def direct(fd):
        fcntl.fcntl(fd, fcntl.F_SETFL, os.O_DIRECT)
        m = mmap.mmap(-1, 8192); assert os.preadv(fd, [m], 4096) == 8192 and m[:] == d[4096:12288]
    each(direct)
    def seek(fd): assert os.lseek(fd, 0, os.SEEK_DATA) == 0 and os.lseek(fd, 0, os.SEEK_HOLE) >= len(d) and os.lseek(fd, -5, os.SEEK_END) == len(d) - 5
    each(seek)
    def send(fd):
        put(p + ".to" + x, b""); w = os.open(p + ".to" + x, os.O_RDWR); n = 0
        while (k := os.sendfile(w, fd, n, 1 << 20)): n += k
        assert all_of(w) == d; os.close(w)
    each(send)
    def copied(fd):
        w = os.open(p + ".to" + x, os.O_RDWR | os.O_TRUNC); n = 0
        while (k := os.copy_file_range(fd, w, 1 << 20)): n += k
        assert all_of(w) == d; os.close(w)
    each(copied)
    def refused(fd):
        for f in (lambda: os.write(fd, b"x"), lambda: os.ftruncate(fd, 1)):
            try: f(); assert False
            except OSError as e: assert e.errno in (errno.EBADF, errno.EINVAL), e
    each(refused)
    # to an address that isn't there
    def fault(fd): assert libc.pread(fd, ctypes.c_void_p(8), 100, 0) == -1 and ctypes.get_errno() == errno.EFAULT
    each(fault)
    # two threads the first to need it
    for _ in range(300):
        fd = ro(p); go = threading.Barrier(4); bad = []
        def t():
            go.wait()
            with mmap.mmap(fd, 0, prot=mmap.PROT_READ) as m:
                if m[:100] != d[:100]: bad.append(1)
        ts = [threading.Thread(target=t) for _ in range(4)]; [a.start() for a in ts]; [a.join() for a in ts]; os.close(fd); assert not bad
    # a directory's, and a program
    fd = ro(M); assert "h" + x in os.listdir(fd); os.close(fd)
    shutil.copy("/usr/bin/true", M + "/true" + x); sh(M + "/true" + x)

def atime(x):
    p = f"{M}/t{x}"; put(p, b"x" * 100)
    os.utime(p, ns=(10**18, 2 * 10**18)); fd = ro(p); os.read(fd, 10); os.close(fd)
    assert os.stat(p).st_atime_ns != 10**18
    os.utime(p, ns=(10**18, 2 * 10**18)); fd = ro(p, os.O_NOATIME); os.read(fd, 10); os.close(fd)
    assert os.stat(p).st_atime_ns == 10**18

def acls(x):
    d = f"{M}/dir{x}"; p = d + "/f" + x; os.mkdir(d, 0o755); put(p, b"secret"); os.chmod(p, 0o644)
    def reads(uid): return as_user(uid, lambda: open(p, "rb").read() == b"secret")
    assert reads(1001) and reads(1002)
    for what in (d, p):
        bits = "r-x" if what == d else "r--"
        sh("setfacl", "-m", "u:1001:---", what); assert not reads(1001) and reads(1002), what
        sh("setfacl", "-m", "u:1001:" + bits, what); assert reads(1001)
        os.chmod(what, 0o700); assert not reads(1001) and not reads(1002)            # the mask
        os.chmod(what, 0o750); assert reads(1001) and not reads(1002), what
        sh("setfacl", "-x", "u:1001", what); assert not reads(1001)
        sh("setfacl", "-b", what); os.chmod(what, 0o755); assert reads(1001) and reads(1002)
    # a new inode of ours finds them
    sh("setfacl", "-m", "u:1001:---", d)
    if x != ".o": sh("umount", M); mount()
    assert not reads(1001) and reads(1002)
    sh("setfacl", "-b", d); sh("setfacl", "-d", "-m", "u:1001:---", d)
    q = d + "/new" + x; put(q, b"n"); os.chmod(q, 0o644)
    assert not as_user(1001, lambda: open(q).read()) and as_user(1002, lambda: open(q).read())

def moved():
    """A file read by who opened it before its contents went below."""
    sh("umount", M); mount(",size=64M")
    d = data(20 << 20, 5); put(M + "/big.o", d)
    first = [ro(M + "/big.o") for _ in range(3)]; os.pread(first[1], 100, 0)
    m = mmap.mmap(first[2], 0, prot=mmap.PROT_READ)
    blocks = shutil.disk_usage(L).used
    with open(M + "/big.o", "ab") as f: f.write(b"y" * (60 << 20))
    assert shutil.disk_usage(L).used - blocks > 60 << 20, "it didn't overflow"
    for fd in first: assert os.pread(fd, len(d), 0) == d; assert os.pread(fd, 10, 79 << 20) == b"y" * 10; os.close(fd)
    assert m[:] == d; m.close(); os.unlink(M + "/big.o"); sh("umount", M); mount()

def races(x, seconds):
    """Readers, each with a new open, of files that are replaced, grown and cut:
    each file is one byte over and over."""
    end = time.time() + seconds; bad = []; n = [0]
    def writer(k):
        r = random.Random(k); p = f"{M}/r{k}{x}"
        while time.time() < end and not bad:
            c = bytes([r.randrange(1, 255)]); size = r.randrange(1, 200_000); put(p + ".tmp" + x, c * size); os.rename(p + ".tmp" + x, p)
            if r.random() < .3: os.truncate(p, r.randrange(1, min(size, 4999) + 1))
            if r.random() < .1: drop()
    def reader(k):
        r = random.Random(100 + k)
        while time.time() < end and not bad:
            try: fd = ro(f"{M}/r{r.randrange(3)}{x}")
            except FileNotFoundError: continue
            b = all_of(fd, r.choice((1000, 4096, 1 << 18))); size = os.fstat(fd).st_size; os.close(fd); n[0] += 1
            # what's being cut off may read as zeros, and as data after them, on any
            # filesystem: but only past the size that it's cut to, which is there first
            z = b.find(0)
            if len(set(b) - {0}) > 1 or 0 <= z < size: bad.append((k, len(b), sorted(set(b)), z, size))
    ts = [threading.Thread(target=writer, args=(k,)) for k in range(3)] + [threading.Thread(target=reader, args=(k,)) for k in range(5)]
    [t.start() for t in ts]; [t.join() for t in ts]
    assert not bad, bad
    return n[0]

try:
    os.sync(); open("/dev/kmsg", "w").write("kmod-open: start\n"); mount()
    for x in (".o", ".c"):
        for f in () if plain else (contents, while_open, other_calls, atime, acls): f(x); print(f.__name__, x, "ok", flush=True)
        print("races", x, races(x, float(sys.argv[1]) if len(sys.argv) > 1 else 10), "reads ok", flush=True)
    if not plain: moved()
    print("moved ok")
    log = subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-open: start")[-1]
    assert not any(w in log for w in ("WARNING", "BUG", "Oops")), log
finally:
    [subprocess.run(["umount", "-l", d], check=False) for d in (M, L)]
    shutil.rmtree(top, ignore_errors=True)
