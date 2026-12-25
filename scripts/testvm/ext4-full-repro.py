#!/usr/bin/env python3
"""ext4 alone, with no PAVO: files written while the disk is nearly full have pages
of zeros once nothing is cached, though every write and the syncfs(2) after them
said all was well, and the kernel's log says nothing. Linux 7.3.10, with ext4's own
options; not with nodelalloc, nor with dioread_lock. DEV is overwritten.
    ext4-full-repro.py DEV-or-IMAGE ext4|xfs OPTIONS|- [SEED] [REPS]"""
import errno, os, random, subprocess, sys
dev, fs, opts, seed, reps = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]) if len(sys.argv) > 4 else 1, int(sys.argv[5]) if len(sys.argv) > 5 else 25; r = random.Random(seed); M = "/mnt/ez"; os.makedirs(M, exist_ok=True)
def sh(*a): subprocess.run(a, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
def put(p, d):
    fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL)
    try:
        n = 0
        while n < len(d): n += os.write(fd, d[n:])
    finally: os.close(fd)
for rep in range(reps):
    if not dev.startswith("/dev"): sh("truncate", "-s", "0", dev); sh("truncate", "-s", "300M", dev)
    sh(*(["mkfs.ext4", "-qF", dev, "300M"] if fs == "ext4" else ["mkfs.xfs", "-qf", "-d", "size=300M", dev])); sh("mount", *(["-o", "loop"] if not dev.startswith("/dev") else []), *(["-o", opts] if opts != "-" else []), dev, M)
    had = {}; full = 0
    try:
        for n in range(4000):
            d = r.randbytes(r.choice((3000, 50_000, 250_000, 900_000))); p = f"{M}/{n}"
            try: put(p, d); had[p] = d
            except OSError as e:
                assert e.errno == errno.ENOSPC; full += 1; os.path.exists(p) and os.unlink(p)
                for q in r.sample(list(had), len(had) // 3): os.unlink(q); del had[q]
                try: put(p, d); had[p] = d
                except OSError: os.path.exists(p) and os.unlink(p)
                if full == 6: break
        fd = os.open(M, os.O_RDONLY); os.fsync(fd); os.close(fd); subprocess.run(["sync", "-f", M], check=True)
        assert all(open(p, "rb").read() == d for p, d in had.items()), "before"
        open("/proc/sys/vm/drop_caches", "w").write("3"); bad = []
        for p, d in had.items():
            x = open(p, "rb").read()
            if x != d: z = [i for i in range(0, len(d), 4096) if x[i:i + 4096] != d[i:i + 4096]]; bad.append((p, len(d), len(z), z[0] // 4096, z[-1] // 4096, not any(any(x[i:i + 4096]) for i in z)))
    finally: sh("umount", M)
    if bad: print(f"rep {rep}: BAD (file, size, bad pages, first, last, all zeros)", bad[:4]); break
else: print("ok", reps)
