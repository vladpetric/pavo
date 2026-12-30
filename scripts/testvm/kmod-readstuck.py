#!/usr/bin/env python3
"""The kernel module, in a test VM as root: somebody reads a file in RAM, to a page
that isn't there yet, and waits for that for long. Other files go below meanwhile, as
RAM is full, and that file too; and it reads what was in it.
    kmod-readstuck.py            in $KMOD_TMP, or /var/tmp"""
import ctypes, fcntl, mmap, os, random, shutil, struct, subprocess, sys, tempfile, threading, time

top = tempfile.mkdtemp(prefix="kmod-readstuck.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
libc = ctypes.CDLL(None, use_errno=True); MB = 1 << 20; PAGE = 4096; r = random.Random(7); limit = 60 * float(os.environ.get("KMOD_SLOW", 1))
block = [r.randbytes(MB) for _ in range(8)]
def data(i, n): return b"".join(bytes([i % 256, j]) + block[(i + j) % 8][2:] for j in range(n))
def sh(*a): subprocess.run(a, check=True)
def shmem(): return int(next(l for l in open("/proc/meminfo") if l.startswith("Shmem:")).split()[1]) >> 10

class Missing:
    """Memory whose page @at isn't there till come()."""
    def __init__(self, size, at):
        self.m = mmap.mmap(-1, size); self.at = ctypes.addressof(ctypes.c_char.from_buffer(self.m)); self.page = self.at + at
        self.fd = libc.syscall(323, os.O_CLOEXEC); assert self.fd >= 0, os.strerror(ctypes.get_errno())
        fcntl.ioctl(self.fd, 0xC018AA3F, struct.pack("QQQ", 0xAA, 0, 0))
        fcntl.ioctl(self.fd, 0xC020AA00, struct.pack("QQQQ", self.page, PAGE, 1, 0))
    def come(self): fcntl.ioctl(self.fd, 0xC020AA04, struct.pack("QQQq", self.page, PAGE, 0, 0))

def go(name, flags, at):
    """A read of 8 MiB, that waits at @at."""
    sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=256M", L, M)
    want = data(0, 8); base = shmem()
    with open(M + "/first.o", "wb") as f: f.write(want)
    time.sleep(1.1)
    mem = Missing(len(want), at); fd = os.open(M + "/first.o", os.O_RDONLY | flags); got = []
    reader = threading.Thread(target=lambda: got.append(libc.read(fd, ctypes.c_void_p(mem.at), ctypes.c_size_t(len(want)))), daemon=True)
    reader.start(); time.sleep(.5); assert reader.is_alive(), "it doesn't wait"
    def write(a=31, b=101):
        for i in range(a, b):
            with open(f"{M}/{i}.o", "wb") as f: f.write(data(i, 8))
    # the worker makes room when there's less than 1/16 left, till it's 1/8
    write(1, 31); t = time.time()
    while shmem() - base > 232 and time.time() - t < limit / 2: time.sleep(.1)
    left = shmem() - base; print(f"{name}: of 248 MiB in RAM {left} are left after {time.time() - t:.1f} s", flush=True)
    t = time.time(); writer = threading.Thread(target=write, daemon=True); writer.start(); writer.join(limit)
    took = time.time() - t; stuck = writer.is_alive(); waits = reader.is_alive(); time.sleep(1.5)
    mem.come(); reader.join(limit); writer.join(limit)
    print(f"{name}: 560 MiB more written in {took:.1f} s{', only once it had its page' if stuck else ''}", flush=True)
    assert waits and not reader.is_alive() and not writer.is_alive()
    n, all_ = got[0], b""
    while n < len(want):
        more = os.pread(fd, len(want) - n, n); assert more; all_ += more; n += len(more)
    wrong = [j for j in range(0, got[0], PAGE) if mem.m[j:j + PAGE][:got[0] - j] != want[j:min(j + PAGE, got[0])]]
    assert not wrong and all_ == want[got[0]:], f"{name}: wrong in {len(wrong)} pages, from {wrong[:1]}"
    os.close(fd); os.close(mem.fd)
    for i in range(1, 101):
        with open(f"{M}/{i}.o", "rb") as f: assert f.read() == data(i, 8), i
    for f in os.listdir(M): os.unlink(M + "/" + f)
    sh("umount", M)
    assert left <= 232 and not stuck, f"{name}: nothing went below"

try:
    os.mkdir(L); os.mkdir(M); open(top + "/rules", "w").write("*.o\n")
    # as most do; and one that the file below serves, past what's made ready for it
    go("a read", 0, 3 * MB); go("a direct read", os.O_DIRECT, 5 * MB)
    print("ok")
finally:
    subprocess.run(["umount", "-l", M], check=False, stderr=subprocess.DEVNULL); shutil.rmtree(top, ignore_errors=True)
