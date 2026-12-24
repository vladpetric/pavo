#!/usr/bin/env python3
"""The log's writer (pavo/log.rs), in a test VM as root, by itself: a module built
with BCACHEFS_TESTS=1. Its threads append changes that nobody made, and the disk
is copied as it is at some moment, as a power cut would leave it: what recovery
reads there is a beginning of what was written, with all that was said to be
durable. Stops at the first failure.
    kmod-log.py LOG-CHECK [CUTS] [SEED]"""
import os, random, shutil, subprocess, sys, tempfile, threading, time

check = sys.argv[1]; cuts = int(sys.argv[2]) if len(sys.argv) > 2 else 60; seed0 = int(sys.argv[3]) if len(sys.argv) > 3 else int(time.time()) % 100000
top = tempfile.mkdtemp(prefix="kmod-log.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); TEST = "/sys/fs/pavofs/logtest"; dm = f"pavo-log-{os.getpid()}"; r = random.Random(seed0)
def sh(*a, **k): return subprocess.run(a, check=True, **k)
def out(*a): return subprocess.run(a, check=True, stdout=subprocess.PIPE, text=True).stdout.strip()
def acked(): return int(open(TEST).read())
def start(seed, threads, count):
    """In a thread: the write returns when all is done."""
    def run():
        try:
            with open(TEST, "w") as f: f.write(f"{top}/fs/log {seed} {threads} {count}")
        except OSError as e: failed.append(e)
    failed = []; t = threading.Thread(target=run); t.failed = failed; t.start(); return t
def look(at, seed, threads, ack, *count):
    p = subprocess.run([check, "--made-up", at, str(seed), str(threads), str(ack), *map(str, count)], capture_output=True, text=True)
    assert p.returncode == 0, f"seed {seed0}, {seed} {threads}: " + p.stderr.strip()[-600:]; return p.stdout.strip()
loop = None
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
    print(f"{cuts} cuts ok, {found} of them with changes to recover")
    print("ok")
finally:
    [subprocess.run(["umount", "-l", f"{top}/{d}"], check=False, stderr=subprocess.DEVNULL) for d in ("after", "fs")]
    subprocess.run(["dmsetup", "remove", "--retry", dm], check=False, stderr=subprocess.DEVNULL)
    if loop: subprocess.run(["losetup", "-d", loop], check=False)
    shutil.rmtree(top, ignore_errors=True)
