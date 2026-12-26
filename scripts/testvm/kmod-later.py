#!/usr/bin/env python3
"""The kernel module with -o later (pavo/queue.rs), in a test VM as root: a disk
that has only what was flushed, cut at some moment (dm-log-writes; REPLAY-LOG is
xfstests' src/log-writes/replay-log). Threads make, replace, append to, rename and
remove files, and fsync(2), msync(2) or syncfs(2) at times. At each cut: a sound
filesystem; what was said to be durable is there; each name has what it had at
that time or since, and one that was replaced was never missing. A file that
wasn't synced may be cut short, or zeros, as on ext4 alone. Stops at the first failure.
    kmod-later.py REPLAY-LOG [CUTS] [SEED] [ROUNDS]
KMOD_PLAIN=1: on ext4 alone, for what it promises itself. KMOD_WHAT="mapped syncfs gone": only these changes."""
import collections, ctypes, mmap, os, random, shutil, subprocess, sys, tempfile, threading, time

replay = sys.argv[1]; cuts = int(sys.argv[2]) if len(sys.argv) > 2 else 40; seed = int(sys.argv[3]) if len(sys.argv) > 3 else int(time.time()) % 100000; rounds = int(sys.argv[4]) if len(sys.argv) > 4 else 3
top = tempfile.mkdtemp(prefix="kmod-later.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M, C = top + "/l", top + "/m", top + "/c"; dm = f"pavo-later-{os.getpid()}"; MB = 192; plain = bool(os.environ.get("KMOD_PLAIN")); only = os.environ.get("KMOD_WHAT", "").split()
libc = ctypes.CDLL(None, use_errno=True)
def sh(*a, **k): return subprocess.run(a, check=True, **k)
def out(*a): return subprocess.run(a, check=True, stdout=subprocess.PIPE, text=True).stdout.strip()

class Model:
    """A thread's names, and all that each has been: None, or what was in it."""
    def __init__(self, k):
        self.k, self.was, self.named, self.full, self.lock = k, collections.defaultdict(lambda: [None]), collections.Counter(), {}, threading.Lock()
    def begins(self, *changes):
        with self.lock:
            for name, now in changes: self.was[name].append(now)
    def durable(self, names=None, data=True):
        with self.lock:
            for n in (list(self.was) if names is None else names):
                self.named[n] = len(self.was[n]) - 1
                if data: self.full[n] = len(self.was[n]) - 1
    def said(self):
        with self.lock: return dict(self.named), dict(self.full)
    def begun(self):
        with self.lock: return {n: len(w) for n, w in self.was.items()}

def work(k, model, stop, r, ops, rarely):
    here = f"{M}/t{k}"; now = {}; seq = 0
    def body(n=None):
        return b"%d.%d:" % (k, seq) + r.randbytes(n or r.choice((10, 3000, 9000, 70000)))
    def put(p, d, sync=False, mode=os.O_WRONLY | os.O_CREAT | os.O_EXCL):
        fd = os.open(p, mode)
        try:
            i = 0
            while i < len(d): i += os.write(fd, d[i:i + 30000])
            if sync: os.fsync(fd)
        finally: os.close(fd)
    try:
        while not stop.is_set():
            seq += 1; name = f"d{r.randrange(4)}/f{r.randrange(12)}"; p = f"{here}/{name}"; have = now.get(name); d = os.path.dirname(p)
            what = r.choice(only or ("new", "new", "new", "gone", "gone", "replace", "replace", "append", "rename", "mapped", "rmdir", "ignored") + ("fsync", "fsyncdir", "syncfs", "replace-sync", "dsync") * (not rarely or r.random() < .05))
            if not os.path.isdir(d): os.mkdir(d)
            if what == "new" and have is None:
                b = body(); s = r.random() < .1 and not rarely; model.begins((name, b)); put(p, b, s); now[name] = b
                if s: model.durable([name])
            elif what == "dsync" and have is None:
                # each write is durable, by the open or by itself
                b = body(); model.begins((name, b)); fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_EXCL | (os.O_DSYNC if len(b) % 2 else 0))
                try:
                    i = 0
                    while i < len(b): i += os.pwritev(fd, [b[i:]], i, os.RWF_DSYNC)
                finally: os.close(fd)
                model.durable([name]); now[name] = b
            elif what == "gone" and have is not None: model.begins((name, None)); os.unlink(p); del now[name]
            elif what.startswith("replace"):
                b = body(); s = what.endswith("sync"); put(p + ".tmp", b, s); model.begins((name, b)); os.rename(p + ".tmp", p); now[name] = b
                if s:
                    fd = os.open(d, os.O_RDONLY); os.fsync(fd); os.close(fd); model.durable([name])
            elif what == "append" and have is not None:
                b = body(); model.begins((name, have + b)); put(p, b, mode=os.O_WRONLY | os.O_APPEND); now[name] = have + b
            elif what == "rename" and have is not None:
                to = f"d{r.randrange(4)}/g{seq}"
                if os.path.isdir(f"{here}/{os.path.dirname(to)}"):
                    # it's at both or none if they're looked at one by one: that it's lost is what isn't allowed, below
                    model.begins((to, have), (name, None)); os.rename(p, f"{here}/{to}"); model.begins((to, None)); os.unlink(f"{here}/{to}"); del now[name]
            elif what == "mapped" and have is None:
                b = body(); model.begins((name, b"")); fd = os.open(p, os.O_RDWR | os.O_CREAT | os.O_EXCL); s = r.random() < .5
                # its size is there first, and zeros: that isn't a beginning of it, till it's synced
                with model.lock: model.was[name].append(("zeros", b))
                os.ftruncate(fd, len(b)); m = mmap.mmap(fd, len(b)); m[:] = b
                if s: m.flush(); model.begins((name, b)); model.durable([name])
                m.close(); os.close(fd); now[name] = b
                if not s:
                    with model.lock: model.was[name].append(("zeros", b))
            elif what == "rmdir":
                for f in os.listdir(d):
                    n = f"{os.path.basename(d)}/{f}"
                    if n in now: model.begins((n, None)); del now[n]
                    os.unlink(f"{d}/{f}")
                os.rmdir(d)
            elif what == "ignored":
                put(p + f".{seq}.o", b"o"); os.unlink(p + f".{seq}.o")
            elif what == "fsync" and have is not None: fd = os.open(p, os.O_RDONLY); os.fsync(fd); os.close(fd); model.durable([name])
            elif what == "fsyncdir":
                fd = os.open(d, os.O_RDONLY); os.fsync(fd); os.close(fd); model.durable([n for n in list(model.was) if n.startswith(os.path.basename(d) + "/")], data=False)
            elif what == "syncfs": fd = os.open(here, os.O_RDONLY); assert libc.syncfs(fd) == 0; os.close(fd); model.durable()
            else: continue
            ops[what] += 1
            if r.random() < .05:
                assert {n for n in now} == {f"{x}/{f}" for x in os.listdir(here) for f in os.listdir(f"{here}/{x}")}, "names"
                for n in r.sample(list(now), min(3, len(now))):
                    with open(f"{here}/{n}", "rb") as f: assert f.read() == now[n], (n, "contents")
            time.sleep(r.random() * .002)
    except BaseException as e: work.failed.append(e); stop.set(); raise

def like(data, w, synced=0):
    """@data is @w cut short; and what wasn't @synced may be zeros, from anywhere in a page on, as ext4 has a file's size on disk first.
    What's copied to a mapping isn't there in order (glibc's memcpy has the first bytes last), and a page may go to disk meanwhile: each byte is right, or zero."""
    if isinstance(w, tuple): return len(data) == len(w[1]) and all(a == b or not a for a, b in zip(data, w[1]))
    if w is None or len(data) > len(w) or len(data) < synced or data[:synced] != w[:synced]: return False
    return all(w.startswith(data[i:i + 4096].rstrip(b"\0"), i) for i in range(0, len(data), 4096))

def shape(data, w):
    """For a failure: the runs of @data that are zeros, right by the last of @w, or neither."""
    b = next((x[1] if isinstance(x, tuple) else x for x in reversed(w) if x), b""); runs = []
    for i, a in enumerate(data):
        k = "zeros" if not a else "right" if i < len(b) and a == b[i] else "wrong"
        if not runs or runs[-1][0] != k and (a or data[i:i + 8] == bytes(len(data[i:i + 8]))): runs.append([k, i])
    return f"{len(data)} bytes: {data[:12]}, {runs[:12]} of {len(runs)}"

def look(models, said, begun):
    short = kept = 0
    for m, (named, full), upto in zip(models, said, begun):
        base = f"{C}/t{m.k}"; found = {}
        for d in os.listdir(base):
            for f in os.listdir(f"{base}/{d}"):
                if f.endswith(".tmp") or f.startswith(".pavo.") or plain and f.endswith(".o"): continue
                with open(f"{base}/{d}/{f}", "rb") as x: found[f"{d}/{f}"] = x.read()
        for n in found: assert n in upto, f"{n} was never made"
        for n, last in upto.items():
            w = m.was[n][:last]; first = named.get(n, 0); f = full.get(n, -1); data = found.get(n); ok = False
            for i in range(first, len(w)):
                if data is None: ok = w[i] is None
                else:
                    # what was synced, and only added to since, is all there
                    b = w[i][1] if isinstance(w[i], tuple) else w[i]; whole = w[f] if f >= 0 and i >= f and isinstance(w[f], bytes) and b is not None and b.startswith(w[f]) else b""
                    ok = like(data, w[i], len(whole)); short += ok and b != data
                if ok: break
            assert ok, (f"seed {seed}: t{m.k}/{n} is {'missing' if data is None else shape(data, w)}; from {first} (all of {f}) of "
                        f"{[(x if x is None else (x[0], len(x[1])) if isinstance(x, tuple) else (x[:12], len(x))) for x in w[-8:]]}, {len(w)} in all")
            kept += data is not None and first > 0
    return short, kept

loops = []; slow = False
try:
    for d in (L, M, C): os.mkdir(d)
    open(top + "/rules", "w").write("*.o\n"); r = random.Random(seed); sh("modprobe", "dm-log-writes"); subprocess.run(["modprobe", "dm-delay"], stderr=subprocess.DEVNULL); slow = "delay" in out("dmsetup", "targets"); total = collections.Counter(); n_cuts = 0
    for rnd in range(rounds):
        sh("truncate", "-s", "0", top + "/d.img"); sh("truncate", "-s", f"{MB}M", top + "/d.img"); sh("truncate", "-s", "0", top + "/w.img"); sh("truncate", "-s", "12G", top + "/w.img"); sh("mkfs.ext4", "-qF", "-E", "lazy_itable_init=0,lazy_journal_init=0", top + "/d.img"); sh("cp", "--sparse=always", top + "/d.img", top + "/base")
        sh("mount", "-o", "loop", top + "/base", L); [os.mkdir(f"{L}/t{k}") for k in range(4)]; sh("umount", L); sh("cp", "--sparse=always", top + "/base", top + "/d.img")
        a, b = (out("losetup", "-f", "--show", f"{top}/{x}.img") for x in "dw"); loops += [a, b]
        if slow: sh("dmsetup", "create", dm + "s", "--table", f"0 {MB << 11} delay {a} 0 0 {a} 0 5")
        sh("dmsetup", "create", dm, "--table", f"0 {MB << 11} log-writes {'/dev/mapper/' + dm + 's' if slow else a} {b}"); sh("mount", "-o", "commit=1", "/dev/mapper/" + dm, L)
        if plain: sh("mount", "--bind", L, M)
        else: sh("mount", "-i", "-t", "pavofs", "-o", f"later,rules={top}/rules", L, M); assert ",later" in open("/proc/mounts").read()
        models = [Model(k) for k in range(4)]; stop = threading.Event(); work.failed = []; ops = collections.Counter(); rarely = rnd % 3 == 2
        ts = [threading.Thread(target=work, args=(k, models[k], stop, random.Random(seed * 100 + rnd * 10 + k), ops, rarely)) for k in range(4)]; [t.start() for t in ts]
        marks = []; end = time.time() + 6
        while time.time() < end and not stop.is_set():
            said = [m.said() for m in models]; sh("dmsetup", "message", dm, "0", "mark", f"a{len(marks)}"); marks.append((said, [m.begun() for m in models])); time.sleep(r.random() * .03)
        stop.set(); [t.join() for t in ts]; assert not work.failed, work.failed
        sh("umount", "-i", M); sh("umount", L); [sh("dmsetup", "remove", "--retry", x) for x in [dm] + [dm + "s"] * slow]; short = kept = 0
        for i in sorted(r.sample(range(len(marks)), min(cuts, len(marks)))):
            sh("cp", "--sparse=always", top + "/base", top + "/cut"); c = out("losetup", "-f", "--show", top + "/cut"); loops.append(c)
            sh(replay, "--log", b, "--replay", c, "--end-mark", f"a{i}", stdout=subprocess.DEVNULL); sh("mount", c, C)
            try: s, k = look(models, *marks[i]); short += s; kept += k
            finally: sh("umount", C)
            sh("e2fsck", "-fn", c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); sh("losetup", "-d", c); loops.remove(c); n_cuts += 1
        for x in (a, b): sh("losetup", "-d", x); loops.remove(x)
        total += ops; print(f"round {rnd}: {sum(ops.values())} changes {dict(ops)}; {len(marks)} moments, {min(cuts, len(marks))} looked at: {kept} names said to be there are, {short} weren't synced and are cut short", flush=True)
    print(f"{n_cuts} cuts, none lost what was durable\nok")
finally:
    [subprocess.run(["umount", "-i", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in (M, L, C)]
    [subprocess.run(["dmsetup", "remove", "--retry", x], check=False, stderr=subprocess.DEVNULL) for x in [dm] + [dm + "s"] * slow]
    for x in loops: subprocess.run(["losetup", "-d", x], check=False, stderr=subprocess.DEVNULL)
    shutil.rmtree(top, ignore_errors=True)
