#!/usr/bin/env python3
"""The log's writer (pavo/log.rs), in a test VM as root, by itself: a module built
with BCACHEFS_TESTS=1. Its threads append changes that nobody made, and the disk
is copied as it is at some moment, as a power cut would leave it: what recovery
reads there is a beginning of what was written, with all that was said to be
durable. And with dm-log-writes, whose disk has nothing that wasn't flushed: if
its replay-log is given, as xfstests has it. Stops at the first failure.
    kmod-log.py LOG-CHECK [CUTS] [SEED] [REPLAY-LOG]"""
import os, random, shutil, subprocess, sys, tempfile, threading, time

check = sys.argv[1]; cuts = int(sys.argv[2]) if len(sys.argv) > 2 else 60; seed0 = int(sys.argv[3]) if len(sys.argv) > 3 else int(time.time()) % 100000
top = tempfile.mkdtemp(prefix="kmod-log.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); TEST = "/sys/fs/pavofs/logtest"; dm = f"pavo-log-{os.getpid()}"; r = random.Random(seed0)
def sh(*a, **k): return subprocess.run(a, check=True, **k)
def out(*a): return subprocess.run(a, check=True, stdout=subprocess.PIPE, text=True).stdout.strip()
def acked(): return int(open(TEST).read())
def start(seed, threads, count):
    """In a thread: the write returns when all is done."""
    # what the one before was told isn't about this one
    try: open(TEST, "w").write("forget")
    except OSError: pass
    assert acked() == 0
    def run():
        try:
            with open(TEST, "w") as f: f.write(f"{top}/fs/log {seed} {threads} {count}")
        except OSError as e: failed.append(e)
    failed = []; t = threading.Thread(target=run); t.failed = failed; t.start(); return t
def look(at, seed, threads, ack, *count):
    p = subprocess.run([check, "--made-up", at, str(seed), str(threads), str(ack), *map(str, count)], capture_output=True, text=True)
    assert p.returncode == 0, f"seed {seed0}, {seed} {threads}: " + p.stderr.strip()[-600:]; return p.stdout.strip()
loop = None; loops = []
try:
    for d in ("fs", "after"): os.mkdir(f"{top}/{d}")
    sh("truncate", "-s", "256M", top + "/img"); loop = out("losetup", "-f", "--show", "--direct-io=on", top + "/img")
    sh("dmsetup", "create", dm, "--table", f"0 {256 << 11} linear {loop} 0"); sh("mkfs." + os.environ.get("KMOD_FS", "ext4"), "-q", "/dev/mapper/" + dm); sh("mount", "/dev/mapper/" + dm, top + "/fs")
    # all of it, and then that it's all there: a small log, which is gone around often
    for threads, count, size in ((1, 300, 32 << 20), (1, 3000, 8 << 20), (8, 3000, 8 << 20), (32, 600, 16 << 20)):
        sh(check, "--format", top + "/fs/log", str(size)); seed = r.randrange(1 << 30); t = start(seed, threads, count); t.join(); assert not t.failed, t.failed
        print(f"{threads} threads:", look(top + "/fs/log", seed, threads, acked(), count), flush=True)
        # one that wasn't recovered isn't begun again
        t = start(seed, 1, 1); t.join(); assert t.failed, "a log with records was started"
    found = 0
    for n in range(cuts):
        threads = r.choice((1, 4, 16)); size = r.choice((2, 8, 32)) << 20; seed = r.randrange(1 << 30); sh(check, "--format", top + "/fs/log", str(size)); os.sync()
        t = start(seed, threads, r.choice((2000, 8000))); time.sleep(r.random() * .3)
        # what it says before the cut
        ack = acked(); sh("dmsetup", "suspend", "--noflush", "--nolockfs", dm); shutil.copyfile(top + "/img", top + "/cut"); sh("dmsetup", "resume", dm)
        t.join(); assert not t.failed, t.failed
        sh("mount", "-o", "loop", top + "/cut", top + "/after"); said = look(top + "/after/log", seed, threads, ack); sh("umount", top + "/after"); found += int(said.split()[0]) > 0
    print(f"{cuts} cuts ok, {found} of them with changes to recover", flush=True)

    # what a disk with a cache has after a cut: what was flushed, and no more
    if len(sys.argv) > 4:
        # a slow one, if there's dm-delay: what's told too early is told long before
        slow = subprocess.run(["modprobe", "dm-delay"], stderr=subprocess.DEVNULL).returncode == 0 or "delay" in out("dmsetup", "targets")
        lw = dm + "w"; sh("truncate", "-s", "64M", top + "/d.img"); sh("truncate", "-s", "3G", top + "/w.img"); marks = done = 0
        for threads, count, size in ((1, 400, 4 << 20), (8, 400, 8 << 20), (16, 1200, 4 << 20)):
            sh("mkfs.ext4", "-qF", top + "/d.img"); sh("mount", "-o", "loop", top + "/d.img", top + "/after"); sh(check, "--format", top + "/after/log", str(size)); sh("umount", top + "/after"); shutil.copyfile(top + "/d.img", top + "/base")
            a, b = (out("losetup", "-f", "--show", f"{top}/{x}.img") for x in "dw"); loops += [a, b]
            sh("umount", top + "/fs") if os.path.ismount(top + "/fs") else None
            if slow: sh("dmsetup", "create", dm + "s", "--table", f"0 {64 << 11} delay {a} 0 0 {a} 0 15")
            sh("dmsetup", "create", lw, "--table", f"0 {64 << 11} log-writes {'/dev/mapper/' + dm + 's' if slow else a} {b}"); sh("mount", "/dev/mapper/" + lw, top + "/fs"); seed = r.randrange(1 << 30); t = start(seed, threads, count); said = []
            while t.is_alive():
                ack = acked(); sh("dmsetup", "message", lw, "0", "mark", f"a{len(said)}"); said.append(ack); time.sleep(.004)
            t.join(); assert not t.failed, t.failed
            said.append(acked()); sh("dmsetup", "message", lw, "0", "mark", f"a{len(said) - 1}"); sh("umount", top + "/fs"); [sh("dmsetup", "remove", "--retry", x) for x in [lw] + [dm + "s"] * slow]
            # the first with something, too: before any checkpoint
            for m in sorted({i for i, x in enumerate(said) if x and x != said[i - 1]} if slow else {next(i for i, x in enumerate(said) if x), *r.sample(range(len(said)), min(len(said), max(cuts // 3, 1)))}):
                shutil.copyfile(top + "/base", top + "/cut"); c = out("losetup", "-f", "--show", top + "/cut"); loops.append(c)
                sh(sys.argv[4], "--log", b, "--replay", c, "--end-mark", f"a{m}", stdout=subprocess.DEVNULL); sh("losetup", "-d", c); loops.remove(c)
                # as it is: the log's file was all there before
                sh("mount", "-o", "loop,ro,noload", top + "/cut", top + "/after"); shutil.copyfile(top + "/after/log", top + "/log"); sh("umount", top + "/after"); look(top + "/log", seed, threads, said[m]); marks += 1; done += said[m] > 0
            for x in (a, b): sh("losetup", "-d", x); loops.remove(x)
        print(f"{marks} cuts with only what was flushed ok, {done} of them with something durable" + ", on a slow disk" * slow, flush=True)
    print("ok")
finally:
    [subprocess.run(["umount", "-l", f"{top}/{d}"], check=False, stderr=subprocess.DEVNULL) for d in ("after", "fs")]
    subprocess.run(["dmsetup", "remove", "--retry", dm], check=False, stderr=subprocess.DEVNULL)
    [subprocess.run(["dmsetup", "remove", "--retry", dm + x], check=False, stderr=subprocess.DEVNULL) for x in "ws"]
    for x in loops + [loop] * bool(loop): subprocess.run(["losetup", "-d", x], check=False, stderr=subprocess.DEVNULL)
    shutil.rmtree(top, ignore_errors=True)
