#!/usr/bin/env python3
"""The kernel module, in a test VM as root: files below with the same contents
get the same blocks (pavo/reflink.rs), where the filesystem below can, and
nobody can tell. Stops at the first failure.
    kmod-reflink.py xfs|btrfs|zfs|ext4"""
import mmap, os, random, shutil, subprocess, sys, tempfile, threading, time

fs = sys.argv[1]; can = fs != "ext4"
top = tempfile.mkdtemp(prefix="kmod-reflink.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); F = top + "/fs"; pool = "pavoreflink"
LS, MS = [F + "/a", F + "/b"], [top + "/ma", top + "/mb"]
def sh(*a): subprocess.run(a, check=True)
def mount(i, opts=""): sh("mount", "-t", "pavofs", "-o", f"rules={top}/rules{opts}", LS[i], MS[i])
def used():
    os.sync()
    if fs == "zfs":
        sh("zpool", "sync", pool); return int(subprocess.run(["zpool", "list", "-Hpo", "allocated", pool], capture_output=True, text=True).stdout) >> 20
    if fs == "btrfs": sh("btrfs", "filesystem", "sync", F)
    s = os.statvfs(F); return (s.f_blocks - s.f_bfree) * s.f_frsize >> 20
def put(p, d):
    with open(p, "wb") as f: f.write(d)
def get(p):
    with open(p, "rb") as f: return f.read()
def attrs(p): s = os.stat(p); return s.st_ino, s.st_mode, s.st_uid, s.st_size, s.st_mtime_ns, s.st_nlink
def until(what, f, seconds=40):
    end = time.time() + seconds
    while not f():
        assert time.time() < end, f"{what}: {used() - empty} MiB"
        time.sleep(.5)

try:
    for d in [F] + MS: os.mkdir(d)
    open(top + "/rules", "w").write("*.o\n")
    sh("truncate", "-s", "3G", top + "/img")
    if fs == "zfs": sh("modprobe", "zfs"); sh("zpool", "create", "-f", "-O", "compression=off", "-m", F, pool, top + "/img")
    else: sh("mkfs." + fs, "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", F)
    for d in LS: os.mkdir(d)
    open("/dev/kmsg", "w").write("kmod-reflink: start\n"); r = random.Random(4)
    mount(0); mount(1); empty = used()

    data = {f"f{i}.c": r.randbytes(r.choice((1, 100, 4096, 5000, 131072, 1 << 20, (3 << 20) + 5))) for i in range(200)}
    data["holes.c"] = bytes(1 << 20) + b"x" * 5000 + bytes(1 << 20); total = sum(map(len, data.values())) >> 20
    # the first is written, and gone from memory; the second finds it
    for n, d in data.items(): put(f"{MS[0]}/{n}", d)
    time.sleep(4 if can else 0)
    for n, d in data.items(): put(f"{MS[1]}/{n}", d)
    for m in MS: put(m + "/own.c", m.encode() * 1000)
    before = {p: attrs(p) for m in MS for p in (f"{m}/{n}" for n in data)}
    early = {n: os.open(f"{MS[1]}/{n}", os.O_RDONLY) for n in data}
    full = used() - empty
    if can: until("not the same blocks", lambda: used() - empty <= total * 1.15 + 8)
    else: time.sleep(6); assert used() - empty >= 2 * total - 8
    now = used() - empty
    for p, a in before.items(): assert attrs(p) == a, (p, attrs(p), a)
    for m in MS:
        for n, d in data.items(): assert get(f"{m}/{n}") == d, n
    for n, fd in early.items(): assert os.pread(fd, 1 << 23, 0) == data[n]; os.close(fd)
    print(f"{fs}: {2 * total} MiB in {now} (at first {full})", flush=True)

    # each its own to change
    for i, (n, d) in enumerate(data.items()):
        a, b = (f"{m}/{n}" for m in (MS if i % 2 else MS[::-1]))
        if i % 5 == 0: fd = os.open(a, os.O_RDWR); os.pwrite(fd, b"new", 0); os.close(fd); assert get(a) == b"new" + d[3:]
        elif i % 5 == 1: os.rename(a, a + ".x"); assert get(a + ".x") == d
        elif i % 5 == 2: os.unlink(a)
        elif i % 5 == 3: os.truncate(a, len(d) // 2); assert get(a) == d[:len(d) // 2]
        elif len(d) > 10:
            fd = os.open(a, os.O_RDWR); m = mmap.mmap(fd, 0); m[2:5] = b"map"; m.close(); os.close(fd); assert get(a) == d[:2] + b"map" + d[5:]
        assert get(b) == d and attrs(b) == before[b], (i % 5, b)
    print("changed ok", flush=True)

    if can:
        # written to while they're looked at
        same = r.randbytes(1 << 16); put(MS[0] + "/same.c", same); time.sleep(3)
        for turn in range(3):
            ps = [f"{MS[1]}/w{turn}-{k}.c" for k in range(400)]
            for p in ps: put(p, same)
            r.shuffle(ps); time.sleep(1.8); end = time.time() + 3
            for k, p in enumerate(ps):
                fd = os.open(p, os.O_WRONLY); os.pwrite(fd, b"%8d" % k, 4096 * (k % 16)); os.close(fd)
                time.sleep(max(0, (end - time.time()) / (len(ps) - k)))
            time.sleep(.5)
            for k, p in enumerate(ps): at = 4096 * (k % 16); assert get(p) == same[:at] + b"%8d" % k + same[at + 8:], p
        print("written to meanwhile ok", flush=True)

        # what was there before the mount is known once it's been read
        for m in MS:
            for n in os.listdir(m): os.unlink(f"{m}/{n}")
        sh("umount", MS[0]); sh("umount", MS[1])
        for i, l in enumerate(LS): [put(f"{l}/g{k}.c", random.Random(k).randbytes(1 << 20)) for k in range(100)]
        mount(0); mount(1); had = used() - empty; assert had >= 195, had
        for m in MS: [get(f"{m}/g{k}.c") for k in range(100)]
        until("read, and not the same blocks", lambda: used() - empty <= 120)
        print("read ok", flush=True)

        # what's found isn't what it was any more: changed behind our back, at the
        # very time, by its own filesystem's users
        stop = threading.Event(); n = 0
        def change():
            q = random.Random(5)
            while not stop.is_set():
                k = q.randrange(20); fd = os.open(f"{LS[0]}/h{k}.c", os.O_RDWR | os.O_CREAT)
                os.pwrite(fd, q.randbytes(4096), q.randrange(64) * 4096); os.close(fd)
        for k in range(20): put(f"{MS[0]}/h{k}.c", random.Random(k).randbytes(1 << 18))
        time.sleep(3); t = threading.Thread(target=change); t.start()
        for turn in range(8):
            for k in range(20): put(f"{MS[1]}/h{k}-{turn}.c", random.Random(k).randbytes(1 << 18)); n += 1
            time.sleep(.6)
        time.sleep(3); stop.set(); t.join()
        for turn in range(8):
            for k in range(20): assert get(f"{MS[1]}/h{k}-{turn}.c") == random.Random(k).randbytes(1 << 18), (k, turn)
        print("changed underneath ok", flush=True)
    sh("umount", MS[0]); sh("umount", MS[1])
    # nothing holds the filesystem below
    mount(0, ",noshare"); put(MS[0] + "/n1.c", bytes(1 << 20)); sh("umount", MS[0])
    if fs == "zfs": sh("zpool", "export", pool); sh("zpool", "import", "-d", top, pool); sh("zpool", "scrub", "-w", pool); assert "No known data errors" in subprocess.run(["zpool", "status", pool], capture_output=True, text=True).stdout
    else: sh("umount", F); sh("mount", "-o", "loop", top + "/img", F)
    log = subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-reflink: start")[-1]
    assert not any(w in log for w in ("WARNING", "BUG", "Oops", "Busy inodes")), log
    print("ok")
finally:
    [subprocess.run(["umount", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in MS]
    if fs == "zfs": subprocess.run(["zpool", "destroy", "-f", pool])
    subprocess.run(["umount", "-l", F], check=False, stderr=subprocess.DEVNULL); shutil.rmtree(top, ignore_errors=True)
