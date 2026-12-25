#!/usr/bin/env python3
"""The kernel module, in a test VM as root: files mapped while their contents move
below. mmap(2) finds the file in RAM, and is among those that have it mapped only
later, when the kernel is through with ours: who moves it must not free the pages
between the two, or the mapping has zeros, nor let one that writes be made then, or
what it writes is lost. That's short, so what maps is stopped at any moment by one
of a higher priority on its CPU, for longer than a move takes.
    kmod-mapped.py [--seconds 20] [--mode read|write|twin]
Moves come from renames to a name that isn't ignored. twin: files in RAM with the same
contents, which are there once, in one of the two: that's written to while the other
is mapped, which mustn't see it."""
import argparse, array, errno, mmap, multiprocessing, os, random, shutil, subprocess, tempfile, time, traceback

ap = argparse.ArgumentParser()
ap.add_argument("--seconds", type=float, default=20); ap.add_argument("--mode", choices=("read", "write", "twin"), action="append")
a = ap.parse_args()
top = tempfile.mkdtemp(prefix="kmod-mapped.", dir=os.environ.get("KMOD_TMP", "/var/tmp"))
L, M = top + "/l", top + "/m"
os.mkdir(L); os.mkdir(M); open(top + "/rules", "w").write("*.o\n")
multiprocessing.set_start_method("fork")
cpus = sorted(os.sched_getaffinity(0)); SIZE = 64 << 10

def noise(cpu, stop):
    os.sched_setaffinity(0, {cpu}); os.sched_setscheduler(0, os.SCHED_FIFO, os.sched_param(10))
    r = random.Random(cpu)
    while not stop.is_set():
        time.sleep(r.uniform(.00005, .0008)); end = time.perf_counter() + .0008
        while time.perf_counter() < end: pass

def contents(n): return array.array("Q", range(n << 20, (n << 20) + SIZE // 8)).tobytes()

def reader(k, cpu, stop, bad, times):
    os.sched_setaffinity(0, {cpu}); n = 0
    while not stop.is_set():
        try: fd = os.open(M + "/f.o", os.O_RDONLY)
        except FileNotFoundError: continue
        want = os.pread(fd, SIZE, 0)
        for _ in range(30):
            with mmap.mmap(fd, SIZE, mmap.MAP_PRIVATE if n % 2 else mmap.MAP_SHARED, mmap.PROT_READ) as m:
                n += 1
                if m[:] != want: bad.put(f"file {int.from_bytes(want[:8], 'little') >> 20} mapped as {m[:16].hex()}"); stop.set()
        os.close(fd)
    times.put(n)

def writer(k, cpu, stop, bad, times):
    os.sched_setaffinity(0, {cpu}); n = 0
    while not stop.is_set():
        try: fd = os.open(M + "/f.o", os.O_RDWR)
        except FileNotFoundError: continue
        for _ in range(30):
            n += 1; at = k * 8; mine = n.to_bytes(8, "little")
            with mmap.mmap(fd, SIZE) as m: m[at:at + 8] = mine
            got = os.pread(fd, 8, at)
            if got != mine: bad.put(f"written by a mapping: {mine.hex()}, and there is {got.hex()}"); stop.set()
            time.sleep(.00005)          # with none that writes, at times, or it can't be moved
        os.close(fd)
    times.put(n)

def twin_reader(k, cpu, stop, bad, times, at):
    os.sched_setaffinity(0, {cpu}); n = 0; r = random.Random(k)
    while not stop.is_set():
        # the one that's about to matter, or any while they come to be shared
        now = at.value; i = now if now >= 0 else r.randrange(PAIRS); which = at.other if now >= 0 else r.randrange(2)
        try: fd = os.open(f"{M}/t{i}.{which}.o", os.O_RDONLY)
        except FileNotFoundError: continue
        want = contents(at.round * PAIRS + i)[:SIZE]
        for _ in range(20 if now >= 0 else 1):
            if at.value != now: break
            with mmap.mmap(fd, SIZE, mmap.MAP_PRIVATE, mmap.PROT_READ) as m:
                n += 1; got = m[:]
                # looked at again, once what's written has had time to be
                if got == want and now >= 0 and n % 4 == 0: time.sleep(.0003); got = m[:]
                if got != want and at.value == now:
                    j = next(j for j in range(SIZE) if got[j] != want[j])
                    bad.put(f"twin {i}.{which} mapped, from byte {j}: {got[j:j + 16].hex()}, not {want[j:j + 16].hex()}"); stop.set()
        os.close(fd)
    times.put(n)

PAIRS = 200
class At:
    """What the readers of twins are to map."""
    def __init__(self): self.a = multiprocessing.RawArray("q", [-1, 0, 0])
    value = property(lambda s: s.a[0], lambda s, v: s.a.__setitem__(0, v))
    other = property(lambda s: s.a[1], lambda s, v: s.a.__setitem__(1, v))
    round = property(lambda s: s.a[2], lambda s, v: s.a.__setitem__(2, v))

def twins():
    stop, bad, times, at = multiprocessing.Event(), multiprocessing.SimpleQueue(), multiprocessing.SimpleQueue(), At()
    some = cpus[1:7]; written = 0; shared = 0
    end = time.time() + a.seconds
    while time.time() < end and not stop.is_set():
        ps = []
        for i in range(PAIRS):
            for w in range(2):
                with open(f"{M}/t{i}.{w}.o", "wb", buffering=0) as f: f.write(contents(at.round * PAIRS + i))
        ps = [multiprocessing.Process(target=twin_reader, args=(k, c, stop, bad, times, at), daemon=True) for k, c in enumerate(some)]
        ps += [multiprocessing.Process(target=noise, args=(c, stop), daemon=True) for c in some]
        os.sched_setaffinity(0, set(cpus) - set(some)); [p.start() for p in ps]
        blocks = lambda i, w: os.stat(f"{M}/t{i}.{w}.o").st_blocks
        time.sleep(3.5 * float(os.environ.get("KMOD_SLOW", 1)))
        for i in range(PAIRS):
            if stop.is_set(): break
            has = [blocks(i, w) > 0 for w in range(2)]
            if sum(has) != 1: continue
            shared += 1; host = has.index(True); at.other = 1 - host; at.value = i; time.sleep(random.uniform(.0005, .002))
            p = f"{M}/t{i}.{host}.o"
            if i % 2:
                # a mapping that would see what's written later gives it data of its own, too
                fd = os.open(p, os.O_RDONLY); m = mmap.mmap(fd, SIZE, mmap.MAP_SHARED, mmap.PROT_READ); os.close(fd)
            fd = os.open(p, os.O_WRONLY); os.pwrite(fd, b"\xee" * SIZE, 0); os.close(fd); written += 1
            time.sleep(.001); at.value = -2 if stop.is_set() else i
            if i % 2: m.close()
        stop.set(); maps = sum(times.get() for _ in some); [p.join() for p in ps]
        if not bad.empty(): break
        stop.clear(); at.value = -1; at.round += 1
        for i in range(PAIRS):
            for w in range(2): os.unlink(f"{M}/t{i}.{w}.o")
    os.sched_setaffinity(0, set(cpus))
    assert bad.empty(), f"twin, after {written} were written to: {bad.get()}"
    assert written > PAIRS // 4, f"twin: only {written} written to"
    print(f"twin: {written} written to, of {at.round * PAIRS}", flush=True)

def run(mode):
    if mode == "twin": return twins()
    stop, bad, times = multiprocessing.Event(), multiprocessing.SimpleQueue(), multiprocessing.SimpleQueue()
    some = cpus[1:9] if mode == "read" else cpus[1:3]
    ps = [multiprocessing.Process(target=reader if mode == "read" else writer, args=(k, c, stop, bad, times), daemon=True) for k, c in enumerate(some)]
    ps += [multiprocessing.Process(target=noise, args=(c, stop), daemon=True) for c in some]
    os.sched_setaffinity(0, set(cpus) - set(some)); [p.start() for p in ps]
    end = time.time() + a.seconds; n = moved = busy = 0
    while time.time() < end and not stop.is_set():
        n += 1
        with open(f"{M}/new.o", "wb", buffering=0) as f: f.write(contents(n))
        os.rename(f"{M}/new.o", f"{M}/f.o"); time.sleep(random.uniform(.0002, .003))
        while not stop.is_set():
            try: os.rename(f"{M}/f.o", f"{M}/kept"); moved += 1; break
            except OSError as e:
                if e.errno != errno.EXDEV: raise
                busy += 1
        os.unlink(f"{M}/kept") if os.path.exists(f"{M}/kept") else None
    stop.set(); maps = sum(times.get() for _ in some); [p.join() for p in ps]
    os.sched_setaffinity(0, set(cpus))
    assert bad.empty(), f"{mode}, after {moved} moves: {bad.get()}"
    assert moved > 100 and maps > 1000, f"{mode}: only {moved} moves, and {maps} mappings"
    print(f"{mode}: {moved} moves, {busy} put off, {maps} mappings", flush=True)

subprocess.run(["mount", "-t", "pavofs", "-o", f"rules={top}/rules,size=64M", L, M], check=True)
try:
    for mode in a.mode or ("read", "write", "twin"): run(mode)
    print("ok")
finally:
    subprocess.run(["umount", "-l", M], check=False); shutil.rmtree(top, ignore_errors=True)
