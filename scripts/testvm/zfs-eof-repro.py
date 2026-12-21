#!/usr/bin/env python3
"""ZFS-only reproducer, no PAVO: does a power cut leave a file grown to its
block boundary (OpenZFS PR #19274)? In the test VM, as root.

A file of SIZE bytes is written and the pool synced (txg). Then a write of
LEN bytes into the file's last, partial 128 KiB block, and an fsync: the
intent log commits it, and the txg has not synced yet. The disk is a
dm-log-writes device; the image a power cut right after that fsync leaves
(everything up to the last flush) is imported, and the file's size read.

  zfs-eof-repro.py [--slog] [--immediate BYTES] [--rounds N]
"""

import argparse
import os
import struct
import subprocess
import sys

WORK = "/var/lib/pavo-zfsrepro"
POOL = "zrep"
SIZE = 234006
OFF, LEN = 131072, 50610  # inside the last block (131072..262143)
MAGIC = 0x6A736677736872
FLUSH, FUA, MARK = 1, 2, 8


def sh(*a, check=True):
    r = subprocess.run(a, capture_output=True, text=True)
    if check and r.returncode:
        raise RuntimeError(f"{a}: {r.stderr.strip()}")
    return r


def parse_log(path):
    with open(path, "rb") as f:
        magic, _, nr, secsize = struct.unpack("<QQQI", f.read(28))
        assert magic == MAGIC
        pos, out = secsize, []
        for _ in range(nr):
            f.seek(pos)
            hdr = f.read(secsize)
            sector, nsec, flags, dlen = struct.unpack("<QQQQ", hdr[:32])
            mark = hdr[32:32 + dlen].decode() if flags & MARK else None
            pos += secsize
            out.append((flags, sector * secsize, nsec * secsize, pos, mark))
            pos += nsec * secsize
    return out


def one(slog, rnd):
    sh("zpool", "destroy", "-f", POOL, check=False)
    for n in ("zrdata", "zrlog", "zr"):
        sh("dmsetup", "remove", "--retry", n, check=False)
    sh("sh", "-c", f"losetup -a | grep {WORK} | cut -d: -f1 | xargs -r -n1 losetup -d")
    os.makedirs(WORK, exist_ok=True)
    base, lw = f"{WORK}/base.img", f"{WORK}/lw.img"
    for p, sz in ((base, 2 << 30), (lw, 4 << 30)):
        with open(p, "wb") as f:
            f.truncate(sz)
    lb, llw = (sh("losetup", "--find", "--show", p).stdout.strip() for p in (base, lw))
    sh("dmsetup", "create", "zr", "--table", f"0 {(2 << 30) // 512} log-writes {lb} {llw}")
    vdevs = ["/dev/mapper/zr"]
    half = (2 << 30) // 512 // 2
    if slog:
        # The log device's writes are logged too: one dm-log-writes device,
        # split in two.
        sh("dmsetup", "create", "zrdata", "--table", f"0 {half} linear /dev/mapper/zr 0")
        sh("dmsetup", "create", "zrlog", "--table", f"0 {half} linear /dev/mapper/zr {half}")
        vdevs = ["/dev/mapper/zrdata", "log", "/dev/mapper/zrlog"]
    mnt = "/mnt/zrep"
    os.makedirs(mnt, exist_ok=True)
    sh("zpool", "create", "-f", "-o", "ashift=12", "-o", "cachefile=none", "-O", f"mountpoint={mnt}",
       "-O", "xattr=sa", "-O", "atime=off", "-O", "compression=lz4", "-O", "recordsize=128K", POOL, *vdevs)
    f = os.path.join(mnt, "f")
    want = bytearray(os.urandom(SIZE))
    with open(f, "wb") as fh:
        fh.write(want)
        os.fsync(fh.fileno())
    sh("zpool", "sync", POOL)
    sh("dmsetup", "message", "zr", "0", "mark", "start")
    fd = os.open(f, os.O_WRONLY)
    new = os.urandom(LEN)
    want[OFF:OFF + LEN] = new
    os.pwrite(fd, new, OFF)
    os.fsync(fd)
    os.close(fd)
    sh("dmsetup", "message", "zr", "0", "mark", "fsynced")
    # Then the cut: nothing after the fsync survives.
    sh("zpool", "export", "-f", POOL)
    if slog:
        sh("dmsetup", "remove", "zrlog")
        sh("dmsetup", "remove", "zrdata")
    sh("dmsetup", "remove", "zr")
    sh("losetup", "-d", lb)
    sh("losetup", "-d", llw)
    entries = parse_log(lw)
    start = next(i for i, e in enumerate(entries) if e[4] == "start")
    done = next(i for i, e in enumerate(entries) if e[4] == "fsynced")
    # The base image at "start": replay the log up to it, then up to the
    # last flush before "fsynced".
    last_flush = start
    for i in range(start, done):
        if entries[i][0] & FLUSH:
            last_flush = i + 1
    img = f"{WORK}/cut.img"
    with open(img, "wb") as out:
        out.truncate(2 << 30)
    with open(lw, "rb") as src, open(img, "r+b") as out:
        for i, (flags, off, ln, dpos, _) in enumerate(entries[:done]):
            if flags & MARK or ln == 0 or (i >= last_flush and not flags & FUA):
                continue
            src.seek(dpos)
            out.seek(off)
            out.write(src.read(ln))
    li = sh("losetup", "--find", "--show", img).stdout.strip()
    try:
        devs = ["-d", li]
        if slog:
            sh("dmsetup", "create", "zrdata", "--table", f"0 {half} linear {li} 0")
            sh("dmsetup", "create", "zrlog", "--table", f"0 {half} linear {li} {half}")
            devs = ["-d", "/dev/mapper/zrdata", "-d", "/dev/mapper/zrlog"]
        sh("zpool", "import", "-f", "-o", "cachefile=none", *devs, POOL)
        got = open(f, "rb").read()
        same = got == bytes(want)
        verdict = "ok" if same else ("GROWN" if len(got) != SIZE else "CONTENT DIFFERS")
        print(f"round {rnd}: size after the cut {len(got)}, fsynced content {'intact' if same else 'not'} ({verdict})")
        return same
    finally:
        sh("zpool", "export", "-f", POOL, check=False)
        sh("dmsetup", "remove", "--retry", "zrlog", check=False)
        sh("dmsetup", "remove", "--retry", "zrdata", check=False)
        sh("losetup", "-d", li, check=False)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--slog", action="store_true")
    ap.add_argument("--immediate", type=int, default=None, help="zfs_immediate_write_sz for the run")
    ap.add_argument("--rounds", type=int, default=3)
    a = ap.parse_args()
    param = "/sys/module/zfs/parameters/zfs_immediate_write_sz"
    old = open(param).read().strip()
    if a.immediate is not None:
        open(param, "w").write(str(a.immediate))
    try:
        ok = sum(one(a.slog, r) for r in range(a.rounds))
    finally:
        open(param, "w").write(old)
    print(f"{ok}/{a.rounds} kept their size (slog={a.slog}, zfs_immediate_write_sz={a.immediate or old})")
    return 0 if ok == a.rounds else 1


if __name__ == "__main__":
    sys.exit(main())
