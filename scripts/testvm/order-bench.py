#!/usr/bin/env python3
# Runs inside the test VM, as root: `order-bench.py BUILD...` (frozen builds
# under /opt/pavo-BUILD-bin), on the default disk set. Measures the cost of
# Lower::order_xattrs (a syncfs before some namespace records) on a ZFS
# lower. The builds run interleaved, ROUNDS rounds. Each round: a fresh pool with N pre-PAVO files per set,
# then four phases, each in its own mount: hard-link every f (stamps base
# objects), remove every f (names of linked files), remove every p (plain
# files: no syncfs in either arm, the control), exchange x pairs. A phase's
# time is its ops plus the unmount, which waits for writeback to drain.
import ctypes, os, subprocess, sys, time

N = int(os.environ.get("N", "10000"))
ROUNDS = int(os.environ.get("ROUNDS", "2"))
LOWER, MNT = "/mnt/lower", "/mnt/pavo"
LOWER_DEV = "/dev/disk/by-id/virtio-pavotest"
LOG_DEV = "/dev/disk/by-id/virtio-pavolog"
POOL = "pavosb"
LOGF = "/var/tmp/syncfs-bench.log"
libc = ctypes.CDLL(None, use_errno=True)
AT_FDCWD, RENAME_EXCHANGE = -100, 2


def sh(*a):
    subprocess.run(a, check=True, stdout=subprocess.DEVNULL)


def fresh():
    subprocess.run(["zpool", "destroy", "-f", POOL], capture_output=True)
    os.makedirs(LOWER, exist_ok=True)
    sh("zpool", "create", "-f", "-o", "ashift=12", "-o", "cachefile=none", "-O", f"mountpoint={LOWER}", "-O", "xattr=sa",
       "-O", "acltype=posix", "-O", "atime=off", "-O", "compression=lz4", "-O", "dnodesize=auto",
       POOL, LOWER_DEV)
    sh("git", "init", "-q", LOWER)
    for s in "fpx":
        os.makedirs(f"{LOWER}/{s}")
        for i in range(N):
            with open(f"{LOWER}/{s}/{i}", "wb") as f:
                f.write(os.urandom(4096))
    sh("pavo", "format-log", LOG_DEV, "--size", "1G")
    sh("zpool", "sync", POOL)


def mount():
    with open(LOGF, "ab") as lf:
        d = subprocess.Popen(["pavo", "mount", "--lower", LOWER, "--log", LOG_DEV, "-o", "integrity=serve", MNT],
                         stdout=lf, stderr=lf, stdin=subprocess.DEVNULL, start_new_session=True)
    for _ in range(400):
        if any(l.split()[1] == MNT and l.split()[2] == "fuse.pavo" for l in open("/proc/mounts")):
            return d
        time.sleep(0.025)
    raise RuntimeError("mount failed")


def umount(d):
    sh("umount", MNT)
    d.wait()


def exchange(a, b):
    if libc.renameat2(AT_FDCWD, a.encode(), AT_FDCWD, b.encode(), RENAME_EXCHANGE) != 0:
        raise OSError(ctypes.get_errno(), f"exchange {a} {b}")


PHASES = {
    "link": lambda: [os.link(f"{MNT}/f/{i}", f"{MNT}/f/{i}.l") for i in range(N)],
    "rm-linked": lambda: [os.unlink(f"{MNT}/f/{i}") for i in range(N)],
    "rm-plain": lambda: [os.unlink(f"{MNT}/p/{i}") for i in range(N)],
    "exchange": lambda: [exchange(f"{MNT}/x/{i}", f"{MNT}/x/{i + 1}") for i in range(0, N, 2)],
}


def arm(name):
    os.environ["PATH"] = f"/opt/pavo-{name}-bin:" + os.environ["PATH"]
    fresh()
    out = []
    for ph, fn in PHASES.items():
        d = mount()
        pid = str(d.pid)
        perf = subprocess.Popen(["perf", "stat", "-x,", "-e", "syscalls:sys_enter_syncfs", "-p", pid],
                                stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True)
        time.sleep(0.5)
        a = time.monotonic()
        fn()
        b = time.monotonic()
        umount(d)
        c = time.monotonic()
        n = perf.communicate()[1].strip().splitlines()[-1].split(",")[0]
        out.append(f"{ph} {b - a:.2f}+{c - b:.2f}s/{n}")
    os.environ["PATH"] = os.environ["PATH"].split(":", 1)[1]
    return out


for r in range(1, ROUNDS + 1):
    for name in sys.argv[1:]:
        print(f"round {r} {name}: " + "  ".join(arm(name)), flush=True)
subprocess.run(["zpool", "destroy", "-f", POOL], capture_output=True)
