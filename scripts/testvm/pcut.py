#!/usr/bin/env python3
"""Power-cut test for PAVO, with dm-log-writes. Runs inside the VM as root.

PAVO's log and its lower ext4 share one dm-log-writes device (split with
dm-linear), so one write log records the order of every write to both.
The crash test's workload runs on top; after each operation a mark goes
into the write log. Then, for many cut points N, the disk is rebuilt the
way a power cut at N could have left it:

  * every write before the last FLUSH before N (the flush made them durable),
  * every FUA write before N,
  * a random subset of the other writes after that flush, in 4 KiB units
    (a volatile write cache may persist any of them, in any combination),

then mounted, recovered with `pavo recover`, and compared: the state must be
one the workload passed through, no older than the last fsync before N and
no newer than the operation in flight at N.
"""

import argparse
import os
import random
import shutil
import struct
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import crashtest as ct  # noqa: E402

WORK = "/var/lib/pavo-pcut"
OPTS = ct.OPTS
SIZE = 4 << 30
LOG_SECTORS = (256 << 20) // 512
MAGIC = 0x6A736677736872
FLUSH, FUA, DISCARD, MARK = 1, 2, 4, 8
UNIT = 4096
REFSUB = "pcut-ref/w"  # apart from the crash test's reference; see ct.SUB

# Fixed workloads (--scenario), cut at every flush point.
SCENARIOS = {
    # On ZFS an fsync commits every namespace change in the intent log, but
    # an xattr only with its own object: before a dirty file moves, writeback
    # fdatasyncs it, which commits the earlier renames and unlinks, not the
    # applied marker or a mark on another object, unless those are ordered
    # with them (DESIGN.md §8, rules 1 and 4). A cut before the next txg
    # sync then replayed the first file's create and write by its old name
    # (the rename's source came back), and a hard link's older write over
    # the newer one made through the name it then lost.
    "rename-sync": [
        # A hard link's marks, first, before writeback's first checkpoint
        # syncs a txg (500 ms). A write is logged by the file's first name,
        # so a mark matters once that name goes: the write through a/f1 is
        # logged as a/f1 and the one through b/f2, after a/f1 is gone, as
        # b/f2; a/f1 then comes back as a link and b/f2 goes. Without the
        # marks, the first write replays by a/f1 over the second, which
        # cannot replay (b/f2 is gone).
        ("write", "a/f1", 0, 5000, 2),
        ("unlink", "a/f1"),
        ("write", "b/f2", 0, 5000, 3),
        ("link", "b/f2", "a/f1"),
        ("unlink", "b/f2"),
        # The marks above turn out to be ordered anyway: before each one,
        # writeback fdatasyncs the same file, which commits its earlier
        # xattrs. An exchange is not: it stamps both pre-PAVO files, the
        # clean one (b/y) gets no fdatasync, ZFS does not commit either with
        # the exchange, and an unstamped file matches any pre-PAVO object's
        # records, so f0's write would replay onto the file now at f0.
        ("write", "f0", 0, 3000, 6),
        ("rename2", "f0", "b/y", ct.RENAME_EXCHANGE),
        # A rename whose fdatasync commits the unlink, then one whose
        # fdatasync commits that rename.
        ("create", "a/p", 0o644),
        ("write", "a/p", 0, 20000, 1),
        ("rename", "a/p", "a/c/p2"),
        ("create", "b/q", 0o644),
        ("write", "b/q", 0, 20000, 4),
        ("rename", "b/q", "b/q2"),
        ("write", "f0", 0, 3000, 5),
        ("rename", "f0", "b/f0"),
    ],
    # A directory that was ignored and is kept again: its create record takes
    # over the directory already in the lower filesystem, in place, so no
    # rename carries its new id into the intent log. The next moved file's
    # fdatasync commits the applied marker; without the id, recovery takes
    # the directory for another object and drops its later records.
    "retrack-dir": [
        ("ignore-add", "c/"),
        ("setxattr", "a/c", "user.b", b"\xbe\xef\xe0"),
        ("chmod", "a/c", 0o750),
        ("ignore-clear",),
        ("create", "a/p", 0o644),
        ("write", "a/p", 0, 20000, 1),
        ("rename", "a/p", "b/p2"),
        ("setxattr", "a/c", "user.c", b"after"),
        ("create", "b/q", 0o644),
        ("write", "b/q", 0, 20000, 4),
        ("rename", "b/q", "b/q2"),
    ],
    # ZFS's intent-log replay can grow a file to its block boundary (OpenZFS
    # PR #19274: a logged write of 32 KiB or more into a last block that is
    # partly used). Replaying the file's records puts the size back, but only
    # at the path they name, which each file here has left: by a rename, an
    # exchange, and the removal of the name it was written by. The files must
    # be on disk first: run with --txg-timeout 1, which the sleep outlasts
    # (it runs twice, on the mount and on the reference).
    "eof-moved": [
        ("write", "a/p", 0, 60000, 1),
        ("write", "a/q", 0, 60000, 3),
        ("create", "b/r", 0o644),
        ("write", "a/s", 0, 60000, 5),
        ("link", "a/s", "b/s2"),
        ("sleep", 2),
        ("write", "a/p", 8192, 40000, 2),
        ("rename", "a/p", "b/p2"),
        ("write", "a/q", 8192, 40000, 4),
        ("rename2", "a/q", "b/r", ct.RENAME_EXCHANGE),
        ("write", "a/s", 8192, 40000, 6),
        ("unlink", "a/s"),
        ("write", "a/t", 0, 20000, 7),
        ("rename", "a/t", "b/t2"),
    ],
}


def sh(*a, check=True):
    return subprocess.run(a, check=check, capture_output=True, text=True)


ZFS = ct.LOWER_FS == "zfs"
POOL = "pcw"  # the lower's pool, when PAVO_LOWER_FS=zfs


def mount_lower(dev, mnt):
    """Mounts the lower filesystem on `dev` (ZFS: imports its pool)."""
    if ZFS:
        sh("zpool", "import", "-N", "-f", "-o", "cachefile=none", "-d", dev, POOL)
        sh("mount", "-t", "zfs", "-o", "zfsutil", POOL, mnt)
    else:
        sh("mount", dev, mnt)


def unmount_lower(mnt, check=True):
    sh("umount", mnt, check=check)
    if ZFS:
        sh("zpool", "export", "-f", POOL, check=check)


def losetup(path):
    return sh("losetup", "--find", "--show", path).stdout.strip()


def linear_pair(dev, prefix):
    total = SIZE // 512
    sh("dmsetup", "create", f"{prefix}log", "--table", f"0 {LOG_SECTORS} linear {dev} 0")
    sh("dmsetup", "create", f"{prefix}lower", "--table", f"0 {total - LOG_SECTORS} linear {dev} {LOG_SECTORS}")
    return f"/dev/mapper/{prefix}log", f"/dev/mapper/{prefix}lower"


def remove_dm(*names):
    for n in names:
        sh("dmsetup", "remove", "--retry", n, check=False)


def parse_log(path):
    """Entries of a dm-log-writes log: (flags, offset, length, data_pos, mark)."""
    with open(path, "rb") as f:
        sup = f.read(32)
        magic, version, nr, secsize = struct.unpack("<QQQI", sup[:28])
        assert magic == MAGIC, "not a dm-log-writes log"
        pos = secsize
        entries = []
        for _ in range(nr):
            f.seek(pos)
            hdr = f.read(secsize)
            sector, nr_sectors, flags, data_len = struct.unpack("<QQQQ", hdr[:32])
            mark = hdr[32:32 + data_len].decode() if flags & MARK else None
            pos += secsize
            entries.append((flags, sector * secsize, nr_sectors * secsize, pos, mark))
            pos += nr_sectors * secsize
    return entries


def build_image(base, lw_path, entries, start, cut, rng, subset):
    """Writes the image a power cut at entry `cut` could leave."""
    img = os.path.join(WORK, "point.img")
    sh("cp", "--sparse=always", base, img)
    last_flush = start
    for i in range(start, cut):
        if entries[i][0] & FLUSH:
            last_flush = i + 1
    with open(lw_path, "rb") as lw, open(img, "r+b") as out:
        for i in range(start, cut):
            flags, off, ln, dpos, _ = entries[i]
            if flags & MARK or ln == 0:
                continue
            if flags & DISCARD:
                if i < last_flush or rng.random() < 0.5:
                    out.seek(off)
                    out.write(b"\0" * ln)
                continue
            lw.seek(dpos)
            data = lw.read(ln)
            if i < last_flush or flags & FUA or not subset:
                out.seek(off)
                out.write(data)
                continue
            for u in range(0, ln, UNIT):
                if rng.random() < 0.5:
                    out.seek(off + u)
                    out.write(data[u:u + UNIT])
    return img


def check_point(img, op_done, durable, history, ops, debug=False, fulls=None):
    """history holds kept manifests (paths git does not ignore); fulls the
    full ones, for link groups."""
    dev = losetup(img)
    logdev, lowerdev = linear_pair(dev, "pcr")
    mnt = "/mnt/pc-lower"
    os.makedirs(mnt, exist_ok=True)
    try:
        mount_lower(lowerdev, mnt)
        if debug:
            print(sh("ls", "-laR", os.path.join(mnt, ct.SUB), os.path.join(mnt, ".pavo"), check=False).stdout)
            print(sh("getfattr", "-d", "-m", "trusted", "-e", "hex", os.path.join(mnt, ".pavo"), check=False).stdout)
            print(sh("pavo", "dump-log", logdev, check=False).stdout[-3000:])
        r = sh("pavo", "recover", "--lower", mnt, "--log", logdev, check=False)
        if r.returncode != 0:
            return f"recover failed: {r.stderr.strip()}"
        got = ct.kept_manifest(mnt, ct.SUB, ct.manifest(os.path.join(mnt, ct.SUB)))
        ok = [k for k in range(durable, min(op_done + 1, len(history) - 1) + 1) if history[k] == got]
        # Any op after the last durable one may be cut part way, not only
        # the one in flight: an op's records reach the disk in log order, but
        # a completed op's last ones may still have been in a group commit
        # (an append that creates its file: the create kept, the write not).
        for k in range(durable, min(op_done, len(ops) - 1) + 1):
            if ok:
                break
            full = fulls[k] + "\n" + fulls[k + 1] if fulls else ""
            if ct.partial_write_ok(got, history[k], history[k + 1], ops[k], full):
                ok = [k]
        if not ok:
            with open("/var/tmp/pcut-got.txt", "w") as f:
                f.write(got)
            if op_done < len(ops):
                # The in-flight op's inputs, to rerun partial_write_ok on.
                for name, text in [("before", history[op_done]), ("after", history[op_done + 1]),
                                   ("full", fulls[op_done] + "\n" + fulls[op_done + 1] if fulls else ""),
                                   ("op", repr(ops[op_done]))]:
                    with open(f"/var/tmp/pcut-{name}.txt", "w") as f:
                        f.write(text)
            older = [k for k, h in enumerate(history) if h == got]
            import difflib
            for best in range(durable, min(op_done + 1, len(history) - 1) + 1):
                for l in list(difflib.unified_diff(history[best].splitlines(), got.splitlines(),
                                                   f"expected (op {best})", "recovered", lineterm=""))[:30]:
                    print("   ", l)
            print("    recover:", r.stdout.strip(), r.stderr.strip()[-300:])
            return f"state matches no op in {durable}..{op_done + 1} (matches {older[:5]})"
        return None
    finally:
        unmount_lower(mnt, check=False)
        remove_dm("pcrlog", "pcrlower")
        sh("losetup", "-d", dev, check=False)


def clear_leftovers():
    """Undoes what a run that stopped early (a divergence, an error) left:
    the mount and its daemon, the lower, the dm devices, the loop devices."""
    sh("umount", "/mnt/pc-pavo", check=False)
    for _ in range(100):
        if subprocess.run(["pgrep", "-f", "pavo mount --lower /mnt/pc-wlower "], capture_output=True).returncode:
            break
        time.sleep(0.05)
    else:
        sh("pkill", "-KILL", "-f", "pavo mount --lower /mnt/pc-wlower ", check=False)
    unmount_lower("/mnt/pc-wlower", check=False)
    if ZFS:
        sh("zpool", "export", "-f", POOL, check=False)
    remove_dm("pcwlog", "pcwlower", "pclw", "pcrlog", "pcrlower")
    for line in sh("losetup", "-a", check=False).stdout.splitlines():
        if WORK in line:
            sh("losetup", "-d", line.split(":", 1)[0], check=False)


def run(seed, n_ops, n_cuts, debug_cut=None, scenario=None):
    rng = random.Random(seed)
    clear_leftovers()
    shutil.rmtree(WORK, ignore_errors=True)
    os.makedirs(WORK)
    base, lw = os.path.join(WORK, "base.img"), os.path.join(WORK, "lw.img")
    with open(base, "wb") as f:
        f.truncate(SIZE)
    with open(lw, "wb") as f:
        f.truncate(16 << 30)
    lb, llw = losetup(base), losetup(lw)
    sh("dmsetup", "create", "pclw", "--table", f"0 {SIZE // 512} log-writes {lb} {llw}")
    logdev, lowerdev = linear_pair("/dev/mapper/pclw", "pcw")
    mnt, lower = "/mnt/pc-pavo", "/mnt/pc-wlower"
    os.makedirs(mnt, exist_ok=True)
    os.makedirs(lower, exist_ok=True)
    # Reference, as in the crash test.
    ref = ct.REF_MNT
    os.makedirs(ref, exist_ok=True)
    if not os.path.ismount(ref):
        sh("mkfs.ext4", "-q", "-F", ct.REF_DEV)
        sh("mount", ct.REF_DEV, ref)
    shutil.rmtree(os.path.join(ref, REFSUB.split("/")[0]), ignore_errors=True)
    os.makedirs(os.path.join(ref, REFSUB))
    if not os.path.isdir(os.path.join(ref, ".git")):
        sh("git", "init", "-q", ref)
    with open(os.path.join(ref, ".gitignore"), "wb") as f:
        f.write(ct.ROOT_IGNORE)
    ct.seed(os.path.join(ref, REFSUB), rng)

    if ZFS:
        sh("zpool", "create", "-f", "-o", "ashift=12", "-o", "cachefile=none", "-O", "mountpoint=none",
           "-O", "xattr=sa", "-O", "acltype=posix", "-O", "atime=off", "-O", "compression=lz4",
           "-O", "dnodesize=auto", POOL, lowerdev)
        sh("mount", "-t", "zfs", "-o", "zfsutil", POOL, lower)
    else:
        sh("mkfs.ext4", "-q", "-F", lowerdev)
        sh("mount", lowerdev, lower)
    os.makedirs(os.path.join(lower, ct.SUB))
    sh("git", "init", "-q", lower)
    with open(os.path.join(lower, ".gitignore"), "wb") as f:
        f.write(ct.ROOT_IGNORE)
    ct.seed(os.path.join(lower, ct.SUB), rng)
    sh("pavo", "format-log", logdev, "--size", "200M")
    unmount_lower(lower)
    sh("sync")
    sh("dmsetup", "message", "pclw", "0", "mark", "start")
    mount_lower(lowerdev, lower)
    with open("/var/log/pavo-pcut.log", "ab") as logf:
        subprocess.Popen(["pavo", "mount", "--lower", lower, "--log", logdev, *OPTS, mnt],
                         stdout=logf, stderr=logf, stdin=subprocess.DEVNULL, start_new_session=True)
    for _ in range(400):
        if os.path.ismount(mnt):
            break
        time.sleep(0.025)
    # Kept manifests: after a power cut only what git does not ignore counts.
    # The ref repo's subdirectory differs from the lower's (REFSUB vs SUB),
    # but manifests are relative to it, so they compare.
    fulls = []

    def keep():
        m = ct.manifest(os.path.join(ref, REFSUB))
        fulls.append(m)
        return ct.kept_manifest(ref, REFSUB, m)

    history = [keep()]
    durable_after = [0]  # durable_after[i]: last fsync index once op i is done
    wl = ct.Workload(rng)
    ops = []
    script = SCENARIOS[scenario] if scenario else None
    for i in range(len(script) if script else n_ops):
        op = script[i] if script else wl.op()
        ops.append(op)
        rm, rr = ct.run_both(os.path.join(mnt, ct.SUB), os.path.join(ref, REFSUB), op)
        if rm != rr:
            print(f"FAIL: op {i} {op}: mount {rm}, reference {rr}")
            return 1
        if ct.EVICT and rng.random() < ct.EVICT:
            os.setxattr(mnt, "trusted.pavo.debug.evict", b"")
        history.append(keep())
        durable_after.append(len(history) - 1 if op[0] in ("fsync", "syncfs") and rm == "ok" else durable_after[-1])
        sh("dmsetup", "message", "pclw", "0", "mark", f"op{i + 1}")
    sh("umount", mnt)
    for _ in range(600):
        if subprocess.run(["pgrep", "-f", f"pavo mount --lower {lower} "], capture_output=True).returncode:
            break
        time.sleep(0.05)
    unmount_lower(lower)
    remove_dm("pcwlog", "pcwlower", "pclw")
    sh("losetup", "-d", lb)
    sh("losetup", "-d", llw)

    entries = parse_log(lw)
    start = next(i for i, e in enumerate(entries) if e[4] == "start") + 1
    # The state at the start mark is the base for every point.
    start_img = os.path.join(WORK, "start.img")
    with open(start_img, "wb") as f:
        f.truncate(SIZE)
    with open(lw, "rb") as src, open(start_img, "r+b") as out:
        for flags, off, ln, dpos, _ in entries[:start]:
            if flags & MARK or ln == 0:
                continue
            if flags & DISCARD:
                out.seek(off)
                out.write(b"\0" * ln)
            else:
                src.seek(dpos)
                out.seek(off)
                out.write(src.read(ln))
    # Ops completed before each entry.
    done_before = []
    done = 0
    for e in entries:
        done_before.append(done)
        if e[4] and e[4].startswith("op"):
            done = int(e[4][2:])
    flush_points = [i + 1 for i, e in enumerate(entries) if i >= start and e[0] & (FLUSH | FUA)]
    cuts = sorted(set(rng.sample(flush_points, min(len(flush_points), n_cuts // 2)) +
                      [rng.randrange(start, len(entries) + 1) for _ in range(n_cuts // 2)]))
    if scenario:
        cuts = flush_points
    if debug_cut is not None:
        cuts = [debug_cut]
        for i in range(start, min(debug_cut + 3, len(entries))):
            f, off, ln, _, mark = entries[i]
            print(f"  entry {i}: flags {f:#x} off {off} len {ln} {mark or ''}")
    print(f"pcut seed {seed}: {len(entries) - start} logged writes, {len(cuts)} cut points")
    for n, cut in enumerate(cuts):
        op_done = done_before[cut] if cut < len(entries) else done
        durable = durable_after[op_done]
        for subset in (False, True):
            img = build_image(start_img, lw, entries, start, cut, random.Random(seed * 7919 + cut), subset)
            err = check_point(img, op_done, durable, history, ops, debug_cut is not None and not subset, fulls)
            if err:
                print(f"FAIL (seed {seed}) cut {cut} (ops done {op_done}, durable {durable}, subset {subset}): {err}")
                # Keep the pre-recovery image and the workload for analysis.
                img = build_image(start_img, lw, entries, start, cut, random.Random(seed * 7919 + cut), subset)
                sh("cp", "--sparse=always", img, "/var/tmp/pcut-fail.img")
                with open("/var/tmp/pcut-fail-ops.txt", "w") as f:
                    for i, o in enumerate(ops):
                        f.write(f"op {i + 1}: {o[:4]}\n")
                print("    saved /var/tmp/pcut-fail.img and /var/tmp/pcut-fail-ops.txt")
                return 1
    print(f"pcut seed {seed}: all {len(cuts)} cut points recovered correctly")
    return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=int, default=None)
    ap.add_argument("--ops", type=int, default=120)
    ap.add_argument("--cuts", type=int, default=60)
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--debug-cut", type=int, default=None)
    ap.add_argument("--txg-timeout", type=int, default=None,
                    help="ZFS: seconds between txg syncs. A checkpoint on ZFS completes with a txg, by default every "
                         "5 s, so a short run sees none complete before its unmount")
    ap.add_argument("--scenario", choices=sorted(SCENARIOS), default=None)
    a = ap.parse_args()
    if a.txg_timeout is not None:
        with open("/sys/module/zfs/parameters/zfs_txg_timeout", "w") as f:
            f.write(str(a.txg_timeout))
    seed0 = a.seed if a.seed is not None else random.randrange(1 << 30)
    for r in range(a.runs):
        if run(seed0 + r, a.ops, a.cuts, a.debug_cut, a.scenario):
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
