#!/usr/bin/env python3
"""Crash-consistency test for PAVO. Runs inside the test VM as root.

Each round:
  1. seeds the lower filesystem and a reference directory (ext4) with the
     same tree (these are PAVO "base" objects: unstamped, pre-existing);
  2. mounts PAVO and runs a random workload against the mount and, in
     lockstep, against the reference. Any difference in an operation's
     outcome (success vs errno) is a semantic bug;
  3. after every operation records the hash of the reference state;
  4. at a random point kills the daemon with SIGKILL, either between
     operations or while one runs (from another thread);
  5. recovers (`pavo recover`) and requires the lower state to equal one of
     the recorded states, no older than the last fsync.

The comparison covers names, types, modes, owners, sizes, contents, symlink
targets, hard-link groups and user xattrs. It does not cover times.
"""

import argparse
import ctypes
import errno
import hashlib
import os
import random
import shutil
import signal
import subprocess
import sys
import threading
import time

LIBC = ctypes.CDLL("libc.so.6", use_errno=True)
LIBC.syscall.restype = ctypes.c_long
SYS_RENAMEAT2 = 316
RENAME_NOREPLACE, RENAME_EXCHANGE = 1, 2
FALLOC_FL_KEEP_SIZE, FALLOC_FL_PUNCH_HOLE, FALLOC_FL_ZERO_RANGE = 1, 2, 0x10
AT_FDCWD = -100

LOWER = "/mnt/lower"
MNT = "/mnt/pavo"
LOG_DEV = "/dev/disk/by-id/virtio-pavolog"
# The test tree, one level below an empty directory: symlink targets in the
# workload escape at most one level, and must find the same nothing there.
SUB = "ct/w"
SKIP_TOP = {".pavo", "lost+found"}
REF_DEV = "/dev/disk/by-id/virtio-pavoscratch"
REF_MNT = "/mnt/ref"


def renameat2(a, b, flags):
    r = LIBC.syscall(SYS_RENAMEAT2, AT_FDCWD, a.encode(), AT_FDCWD, b.encode(), flags)
    if r < 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e))


def fallocate(fd, mode, off, ln):
    r = LIBC.fallocate(fd, mode, ctypes.c_long(off), ctypes.c_long(ln))
    if r < 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e))


def manifest(root):
    """A canonical description of the tree under root."""
    out = []
    inodes = {}
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        rel_dir = os.path.relpath(dirpath, root)
        if rel_dir == ".":
            dirnames[:] = [d for d in dirnames if d not in SKIP_TOP]
            filenames = [f for f in filenames if f not in SKIP_TOP]
        for name in sorted(dirnames + filenames):
            p = os.path.join(dirpath, name)
            rel = os.path.normpath(os.path.join(rel_dir, name))
            st = os.lstat(p)
            fmt = st.st_mode & 0o170000
            line = [rel, oct(st.st_mode), str(st.st_uid), str(st.st_gid)]
            if fmt == 0o100000:
                with open(p, "rb") as f:
                    data = f.read()
                line += [str(len(data)), hashlib.sha256(data).hexdigest()[:16]]
                if st.st_nlink > 1:
                    inodes.setdefault(st.st_ino, []).append(rel)
            elif fmt == 0o120000:
                line.append("->" + os.readlink(p))
            try:
                for x in sorted(os.listxattr(p, follow_symlinks=False)):
                    if x.startswith("user."):
                        line.append(x + "=" + os.getxattr(p, x, follow_symlinks=False).hex())
            except OSError:
                pass
            out.append(" ".join(line))
    for paths in sorted(sorted(v) for v in inodes.values()):
        out.append("LINKS " + " ".join(paths))
    return "\n".join(out)


def digest(root):
    return manifest(root)


def _size(line):
    parts = line.split()
    return int(parts[4]) if len(parts) > 5 and parts[1].startswith("0o100") else None


def partial_write_ok(got, before, after, op):
    """Whether `got` is `before` with the write `op` partly applied: the
    kernel may split one write(2) into several FUSE writes, and neither POSIX
    nor ext4 makes a write atomic across a crash. Every other path must match
    `before` exactly; the target must exist with a size between its old and
    its new size."""
    if op[0] not in ("write", "append"):
        return False
    # Follow symlinks, as open() did.
    links = {}
    for l in before.splitlines() + after.splitlines():
        parts = l.split()
        if len(parts) >= 5 and parts[4].startswith("->"):
            links[parts[0]] = parts[4][2:]
    target = op[1]
    for _ in range(40):
        if target not in links:
            break
        dest = links[target]
        target = os.path.normpath(os.path.join(os.path.dirname(target), dest)) if not dest.startswith("/") else dest
    if target.startswith("..") or target.startswith("/"):
        return False
    group = {target}
    for l in before.splitlines() + after.splitlines():
        if l.startswith("LINKS ") and target in l.split()[1:]:
            group.update(l.split()[1:])
    def rest(m):
        return [l for l in m.splitlines() if l.split(" ", 1)[0] not in group and not (
            l.startswith("LINKS ") and group & set(l.split()[1:]))]
    if rest(got) != rest(before):
        return False
    line = lambda m: next((l for l in m.splitlines() if l.split(" ", 1)[0] == target), None)
    g, b, a = line(got), line(before), line(after)
    if g is None or a is None or _size(g) is None:
        return False
    lo = _size(b) if b is not None and _size(b) is not None else 0
    return min(lo, _size(a)) <= _size(g) <= max(lo, _size(a))


class Workload:
    """Random operations on a small namespace, so they collide often."""

    DIRS = ["", "a", "b", "a/c", "b/d"]
    NAMES = ["f0", "f1", "f2", "f3", "x", "y", "zz"]

    def __init__(self, rng):
        self.rng = rng

    def path(self):
        d = self.rng.choice(self.DIRS)
        n = self.rng.choice(self.NAMES + ["a", "b", "c", "d"])
        return os.path.join(d, n) if d else n

    def op(self):
        r = self.rng
        k = r.choices(
            ["write", "create", "truncate", "unlink", "mkdir", "rmdir", "rename", "rename2", "link", "symlink",
             "chmod", "setxattr", "rmxattr", "punch", "fsync", "syncfs", "append"],
            weights=[20, 8, 5, 6, 5, 3, 8, 3, 4, 3, 3, 3, 2, 3, 3, 1, 4])[0]
        p = self.path()
        if k == "write":
            return (k, p, r.randrange(0, 200_000), r.randrange(1, 65536), r.randrange(256))
        if k == "append":
            return (k, p, r.randrange(1, 20000), r.randrange(256))
        if k == "create":
            return (k, p, r.choice([0o644, 0o600, 0o755]))
        if k == "truncate":
            return (k, p, r.randrange(0, 250_000))
        if k in ("unlink", "rmdir", "fsync"):
            return (k, p)
        if k == "mkdir":
            return (k, p, r.choice([0o755, 0o700]))
        if k in ("rename", "link", "symlink"):
            return (k, p, self.path())
        if k == "rename2":
            return (k, p, self.path(), r.choice([RENAME_NOREPLACE, RENAME_EXCHANGE]))
        if k == "chmod":
            return (k, p, r.choice([0o644, 0o600, 0o755, 0o4755, 0o2711]))
        if k == "setxattr":
            return (k, p, "user." + r.choice("abc"), os.urandom(r.randrange(0, 40)))
        if k == "rmxattr":
            return (k, p, "user." + r.choice("abc"))
        if k == "punch":
            return (k, p, r.randrange(0, 200_000), r.randrange(1, 50_000), r.choice([True, False]))
        return (k,)


def data_for(seed, n):
    return random.Random(seed).randbytes(n)


def run_op(root, op):
    """Applies op under root. Returns 'ok' or the errno name. True for 'durable' ops."""
    k = op[0]
    j = lambda p: os.path.join(root, p)
    try:
        if k == "write":
            fd = os.open(j(op[1]), os.O_WRONLY | os.O_CREAT, 0o644)
            try:
                os.pwrite(fd, data_for(op[4], op[3]), op[2])
            finally:
                os.close(fd)
        elif k == "append":
            fd = os.open(j(op[1]), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
            try:
                os.write(fd, data_for(op[3], op[2]))
            finally:
                os.close(fd)
        elif k == "create":
            os.close(os.open(j(op[1]), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, op[2]))
        elif k == "truncate":
            os.truncate(j(op[1]), op[2])
        elif k == "unlink":
            os.unlink(j(op[1]))
        elif k == "mkdir":
            os.mkdir(j(op[1]), op[2])
        elif k == "rmdir":
            os.rmdir(j(op[1]))
        elif k == "rename":
            os.rename(j(op[1]), j(op[2]))
        elif k == "rename2":
            renameat2(j(op[1]), j(op[2]), op[3])
        elif k == "link":
            os.link(j(op[1]), j(op[2]))
        elif k == "symlink":
            os.symlink(op[2], j(op[1]))
        elif k == "chmod":
            # Linux has no lchmod; treat a symlink as lchmod would.
            if os.path.islink(j(op[1])):
                return "EOPNOTSUPP"
            os.chmod(j(op[1]), op[2])
        elif k == "setxattr":
            os.setxattr(j(op[1]), op[2], op[3], follow_symlinks=False)
        elif k == "rmxattr":
            os.removexattr(j(op[1]), op[2], follow_symlinks=False)
        elif k == "punch":
            fd = os.open(j(op[1]), os.O_WRONLY)
            try:
                mode = FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE if op[4] else FALLOC_FL_ZERO_RANGE
                fallocate(fd, mode, op[2], op[3])
            finally:
                os.close(fd)
        elif k == "fsync":
            fd = os.open(j(op[1]), os.O_RDONLY | os.O_NOFOLLOW)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        elif k == "syncfs":
            fd = os.open(root, os.O_RDONLY)
            try:
                LIBC.syncfs(fd)
            finally:
                os.close(fd)
        return "ok"
    except OSError as e:
        return errno.errorcode.get(e.errno, str(e.errno))


def seed(root, rng):
    """The pre-existing tree: dirs, files, a hard link, a symlink, an xattr."""
    os.makedirs(os.path.join(root, "a/c"), exist_ok=True)
    os.makedirs(os.path.join(root, "b"), exist_ok=True)
    for i, p in enumerate(["f0", "a/f1", "a/c/x", "b/y"]):
        with open(os.path.join(root, p), "wb") as f:
            f.write(data_for(1000 + i, 5000 * (i + 1)))
    os.link(os.path.join(root, "a/f1"), os.path.join(root, "b/f2"))
    os.symlink("../f0", os.path.join(root, "a/zz"))
    os.setxattr(os.path.join(root, "f0"), "user.a", b"seed")


def sh(*args, check=True):
    return subprocess.run(args, check=check, capture_output=True, text=True)


# Only the daemon serving our lower; other tests may run their own.
OURS = f"pavo mount --lower {LOWER} "


def pavo_running():
    return subprocess.run(["pgrep", "-f", OURS], capture_output=True).returncode == 0


def wait_no_pavo():
    for _ in range(600):
        if not pavo_running():
            return
        time.sleep(0.05)
    raise RuntimeError("pavo did not exit")


def mount_pavo():
    with open("/var/log/pavo-crashtest.log", "ab") as logf:
        subprocess.Popen(["pavo", "mount", "--lower", LOWER, "--log", LOG_DEV, MNT],
                         stdout=logf, stderr=logf, stdin=subprocess.DEVNULL, start_new_session=True)
    for _ in range(400):
        with open("/proc/mounts") as f:
            if any(l.split()[1] == MNT and l.split()[2] == "fuse.pavo" for l in f):
                return
        time.sleep(0.025)
    raise RuntimeError("mount failed; see /var/log/pavo-crashtest.log")


def crash():
    subprocess.run(["pkill", "-KILL", "-f", OURS])
    subprocess.run(["umount", "-l", MNT], capture_output=True)
    wait_no_pavo()


class Failure(Exception):
    pass


def one_round(rng, round_no, n_ops, cycles, verbose):
    # The reference is ext4, like the lower filesystem: tmpfs differs in
    # details (no FALLOC_FL_ZERO_RANGE, say) that are not PAVO's to copy.
    ref = REF_MNT
    os.makedirs(ref, exist_ok=True)
    if not os.path.ismount(ref):
        sh("mkfs.ext4", "-q", "-F", REF_DEV)
        sh("mount", REF_DEV, ref)
    shutil.rmtree(os.path.join(ref, SUB.split("/")[0]), ignore_errors=True)
    os.makedirs(os.path.join(ref, SUB))
    # Fresh lower and log.
    if os.path.ismount(MNT):
        sh("umount", MNT)
        wait_no_pavo()
    sh("umount", LOWER, check=False)
    sh("mkfs.ext4", "-q", "-F", "/dev/disk/by-id/virtio-pavotest")
    sh("mount", "/dev/disk/by-id/virtio-pavotest", LOWER)
    os.makedirs(os.path.join(LOWER, SUB))
    sh("pavo", "format-log", LOG_DEV, "--size", "256M")
    seed(os.path.join(ref, SUB), rng)
    seed(os.path.join(LOWER, SUB), rng)

    wl = Workload(rng)
    oplog = []  # (history index after the op, op, outcome)
    history = [digest(os.path.join(ref, SUB))]
    durable = 0  # index into history that must survive
    for cycle in range(cycles):
        mount_pavo()
        mroot = os.path.join(MNT, SUB)
        # Before any new op, the mount must show the recovered state.
        got = digest(mroot)
        if got != history[-1]:
            raise Failure(f"round {round_no} cycle {cycle}: mount does not show the recovered state")
        ops = [wl.op() for _ in range(n_ops)]
        kill_at = rng.randrange(1, n_ops + 1)
        async_kill = rng.random() < 0.5
        inflight = None
        start = len(history) - 1
        for i, op in enumerate(ops):
            if async_kill and i == kill_at - 1:
                # Kill while this op runs (or just before or after it).
                t = threading.Timer(rng.random() * 0.003, crash)
                t.start()
            rm = run_op(mroot, op)
            rr = run_op(os.path.join(ref, SUB), op)
            if async_kill and i == kill_at - 1:
                t.join()
                # The op raced with the crash: its outcome on the mount is
                # unknown, and the reference may be one op ahead.
                if verbose:
                    print(f"  async kill during op {i}: {op[:2]} mount={rm} ref={rr}")
                history.append(digest(os.path.join(ref, SUB)))
                inflight = op
                break
            if rm != rr:
                import difflib
                mm = manifest(mroot)
                for l in list(difflib.unified_diff(history[-1].splitlines(), mm.splitlines(), "reference before op", "mount now", lineterm=""))[:30]:
                    print("   ", l)
                for idx, o, res in oplog[-8:]:
                    print(f"    op->{idx}: {o} {res}")
                raise Failure(f"round {round_no} cycle {cycle} op {i} {op}: mount {rm}, reference {rr}")
            history.append(digest(os.path.join(ref, SUB)))
            oplog.append((len(history) - 1, op[:4], rm))
            if op[0] in ("fsync", "syncfs") and rm == "ok":
                durable = len(history) - 1
            if not async_kill and i == kill_at - 1:
                crash()
                break
        else:
            crash()
        # Recover and compare.
        r = sh("pavo", "recover", "--lower", LOWER, "--log", LOG_DEV, check=False)
        if r.returncode != 0:
            raise Failure(f"round {round_no} cycle {cycle}: recover failed: {r.stderr.strip()}")
        got = digest(os.path.join(LOWER, SUB))
        matches = [i for i in range(start, len(history)) if history[i] == got]
        if not matches and inflight is not None and partial_write_ok(got, history[-2], history[-1], inflight):
            # Continue from the state actually reached.
            matches = [len(history) - 1]
            history[-1] = got
        if not matches:
            # Keep the evidence: the closest expected state and the ops.
            import difflib
            best = min(range(start, len(history)),
                       key=lambda i: sum(1 for l in difflib.unified_diff(history[i].splitlines(), got.splitlines(), lineterm="") if l[:1] in "+-"))
            with open("/var/tmp/crash-got.txt", "w") as f:
                f.write(got)
            with open("/var/tmp/crash-exp.txt", "w") as f:
                f.write(history[best])
            print(f"closest expected state: after op {best}")
            for l in list(difflib.unified_diff(history[best].splitlines(), got.splitlines(), "expected", "recovered", lineterm=""))[:40]:
                print("   ", l)
            for idx, o, res in oplog:
                if idx >= max(start, best - 12):
                    print(f"    op->{idx}: {o} {res}")
            raise Failure(f"round {round_no} cycle {cycle}: recovered state matches no prefix "
                          f"(ops {start}..{len(history) - 1}); see /var/tmp/crash-got.txt")
        k = max(matches)
        if k < durable:
            raise Failure(f"round {round_no} cycle {cycle}: recovered state {k} is older than the last fsync {durable}")
        if verbose:
            print(f"  cycle {cycle}: recovered to op {k} of {start}..{len(history) - 1} (durable {durable})")
        # The reference continues from the recovered state.
        if k != len(history) - 1:
            # Rebuild the reference from the lower state.
            shutil.rmtree(os.path.join(ref, SUB))
            shutil.copytree(os.path.join(LOWER, SUB), os.path.join(ref, SUB), symlinks=True)
            history.append(digest(os.path.join(ref, SUB)))
            if history[-1] != got:
                raise Failure("reference copy does not reproduce the recovered state")
        durable = len(history) - 1
    return True


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=20)
    ap.add_argument("--start-round", type=int, default=0)
    ap.add_argument("--ops", type=int, default=150)
    ap.add_argument("--cycles", type=int, default=4)
    ap.add_argument("--seed", type=int, default=None)
    ap.add_argument("-v", "--verbose", action="store_true")
    a = ap.parse_args()
    seed0 = a.seed if a.seed is not None else random.randrange(1 << 30)
    print(f"crashtest seed {seed0}")
    for rnd in range(a.start_round, a.start_round + a.rounds):
        rng = random.Random(seed0 * 1000 + rnd)
        try:
            one_round(rng, rnd, a.ops, a.cycles, a.verbose)
        except Failure as e:
            print(f"FAIL (seed {seed0}, round {rnd}): {e}")
            return 1
        print(f"round {rnd}: ok")
    print("all rounds passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
