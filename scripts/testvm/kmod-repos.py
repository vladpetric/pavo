#!/usr/bin/env python3
"""The kernel module, in a test VM as root: a directory with git repositories in it,
side by side and in each other, is mounted, and each has its own rules; what one
tracks is there after a crash, whatever those around it ignore. And they come, go
and move while it's mounted. Stops at the first failure.
    kmod-repos.py [SECONDS] [TOOLS]          TOOLS: kernel/tools"""
import errno, fcntl, os, random, shutil, struct, subprocess, sys, tempfile, threading, time

here = os.path.dirname(os.path.abspath(__file__)); seconds = float(sys.argv[1]) if len(sys.argv) > 1 else 30
tools = sys.argv[2] if len(sys.argv) > 2 else here; slow = float(os.environ.get("KMOD_SLOW", 1))
top = tempfile.mkdtemp(prefix="kmod-repos.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); L, M = top + "/l", top + "/m"
os.environ.update(HOME=top, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="protocol.file.allow", GIT_CONFIG_VALUE_0="always",
                  GIT_AUTHOR_NAME="x", GIT_AUTHOR_EMAIL="x@x", GIT_COMMITTER_NAME="x", GIT_COMMITTER_EMAIL="x@x")
later = os.path.exists("/sys/module/pavofs/parameters/pavo_later") and open("/sys/module/pavofs/parameters/pavo_later").read() == "Y\n"
def sh(*a, **k): return subprocess.run(a, check=True, **k)
def git(at, *a): return subprocess.run(["git", "-C", at, *a], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout
def put(p, d=b"x", mode="wb"):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, mode) as f: f.write(d)
def get(p):
    with open(p, "rb") as f: return f.read()
def below(p):
    if later and os.path.ismount(M): sh("sync", "-f", M)
    return os.path.lexists(f"{L}/{p}")
def repo(at, rules=b"", **files):
    os.makedirs(at, exist_ok=True); git(at, "init", "-q"); put(at + "/.gitignore", rules)
    for n, d in files.items(): put(f"{at}/{n}", d)
    git(at, "add", "-f", "."); git(at, "commit", "-q", "-m", "x")
def pavo(*o): sh(tools + "/mount.pavofs", L, M, "-o", ",".join(["size=256M", *o]))
def unmount(): sh(tools + "/umount.pavofs", M)
def crash():
    """The disk as it is now, and no more: ext4's EXT4_IOC_SHUTDOWN, without its log."""
    os.sync(); busy = open("/run/pavofs/updating", "a"); fcntl.flock(busy, fcntl.LOCK_EX); fd = os.open(L, os.O_RDONLY); fcntl.ioctl(fd, 0x8004587D, struct.pack("I", 2)); os.close(fd)
    sh("umount", "-i", M, stderr=subprocess.DEVNULL); busy.close(); sh("umount", L); sh("mount", "-o", "loop", top + "/img", L)
def journal(): return subprocess.run(["journalctl", "-u", "pavo-rules", "-n", "15", "-o", "cat"], capture_output=True, text=True).stdout
took = {}
def soon(what, f):
    t = time.time()
    while not f(): assert time.time() - t < 10 * slow, (what, journal()); time.sleep(.005)
    took[what] = time.time() - t
probes = 0
def is_kept(d, name):
    """Whether what's made as NAME in the directory D is only in RAM."""
    global probes; probes += 1; p = f"{d}/{name.replace('N', str(probes))}"; put(f"{M}/{p}"); r = not below(p); os.unlink(f"{M}/{p}"); return r
try:
    os.mkdir(L); os.mkdir(M); open("/dev/kmsg", "w").write("kmod-repos: start\n"); r = random.Random(7); subprocess.run(["systemctl", "stop", "pavo-rules"], stderr=subprocess.DEVNULL)
    sh("truncate", "-s", "3G", top + "/img"); sh("mkfs.ext4", "-q", top + "/img"); sh("mount", "-o", "loop", top + "/img", L)

    # nothing in it yet
    pavo(); assert not is_kept("", "N.o"); repo(M + "/first", b"*.o\n"); soon("the first one", lambda: is_kept("first", "N.o")); shutil.rmtree(M + "/first/.git"); soon("its end", lambda: not is_kept("first", "N.o")); unmount(); shutil.rmtree(L + "/first")

    # what's there when it's mounted. That itself is no repository
    repo(L + "/one", b"*.o\nout/\nvendor/\n", main=b"1"); repo(L + "/one/vendor/dep", b"*.log\n/build/\n", lib=b"2", **{"kept.log": b"3", "blob.o": b"4"})
    repo(L + "/two", b"*.c\n", a=b"5"); repo(L + "/weird [dir]*", b"*.tmp\n", a=b"6"); os.mkdir(L + "/none"); put(L + "/none/.gitignore", b"*\n"); pavo()
    for d, n, kept in [("one", "N.o", True), ("one/out", "N", True), ("one", "N.c", False), ("one/vendor", "N", True), ("one/vendor/dep", "N.o", False),
                       ("one/vendor/dep", "N.log", True), ("one/vendor/dep/build", "N", True), ("one/vendor/dep/sub", "N", False), ("two", "N.c", True), ("two", "N.o", False),
                       ("weird [dir]*", "N.tmp", True), ("weird [dir]*", "N.o", False), ("none", "N.o", False), ("", "N.o", False)]:
        assert is_kept(d, n) == kept, (d, n, kept)
    # the work in the inner one: what's tracked, what's new, and a commit
    D = M + "/one/vendor/dep"; put(D + "/lib", b"changed"); put(D + "/kept.log", b"changed too"); put(D + "/blob.o", b"and this"); put(D + "/new.c", b"new")
    put(D + "/build/x", b"made"); put(M + "/one/main.o", b"made"); git(D, "commit", "-q", "-a", "-m", "work"); head = git(D, "rev-parse", "HEAD"); put(D + "/lib", b"changed again")
    crash(); D = L + "/one/vendor/dep"
    assert (get(D + "/lib"), get(D + "/kept.log"), get(D + "/blob.o"), get(D + "/new.c")) == (b"changed again", b"changed too", b"and this", b"new")
    assert git(D, "rev-parse", "HEAD") == head and not below("one/vendor/dep/build/x") and not below("one/main.o"); git(D, "fsck", "--strict"); print("each its own, and after a crash ok", flush=True)

    # they come, go and move
    pavo(); W = M + "/none"; put(W + "/a.o"); os.unlink(W + "/.gitignore"); assert below("none/a.o")
    git(W, "init", "-q"); put(W + "/.gitignore", b"*.o\n"); soon("git init", lambda: is_kept("none", "N.o"))
    git(M, "clone", "-q", L + "/two", "cloned"); soon("git clone", lambda: is_kept("cloned", "N.c")); assert not is_kept("cloned", "N.o")
    # where all is ignored: it's below once it's known to be one
    git(M + "/one", "clone", "-q", L + "/two", "vendor/new"); soon("a clone in what's ignored", lambda: below("one/vendor/new/a") and below("one/vendor/new/.git/HEAD"))
    soon("its rules", lambda: is_kept("one/vendor/new", "N.c")); assert not is_kept("one/vendor/new", "N.o") and is_kept("one/vendor", "N")
    git(M + "/two", "worktree", "add", "-q", "-b", "side", M + "/one/out/side"); soon("a work tree", lambda: below("one/out/side/a") and is_kept("one/out/side", "N.c"))
    put(M + "/one/out/side/f.c", b"forced"); assert not below("one/out/side/f.c"); git(M + "/one/out/side", "add", "-f", "f.c"); soon("git add -f in it", lambda: below("one/out/side/f.c"))
    git(M + "/one", "submodule", "add", "-q", L + "/two", "sub"); soon("a submodule", lambda: is_kept("one/sub", "N.c") and not is_kept("one/sub", "N.o"))
    put(M + "/one/sub/f.c", b"forced"); git(M + "/one/sub", "add", "-f", "f.c"); soon("git add -f in that", lambda: below("one/sub/f.c"))
    put(M + "/two/x.c", b"made"); sh("mv", M + "/two", M + "/second"); assert get(M + "/second/x.c") == b"made"; soon("mv", lambda: is_kept("second", "N.c")); assert not is_kept("two", "N.c")
    os.rmdir(M + "/two"); put(M + "/cloned/y.c", b"made"); assert not below("cloned/y.c"); shutil.rmtree(M + "/cloned/.git"); soon("rm -r .git", lambda: below("cloned/y.c")); assert not is_kept("cloned", "N.c")
    put(M + "/one/vendor/made", b"made"); os.rename(M + "/one/.git", M + "/one/git"); soon("a .git's rename", lambda: below("one/vendor/made")); os.rename(M + "/one/git", M + "/one/.git"); soon("and back", lambda: is_kept("one/vendor", "N"))
    # by rename(2) itself: what's in RAM goes with a repository, and nothing's left of its rules
    put(M + "/second/s/y.c", b"made"); assert not below("second/s/y.c"); os.rename(M + "/second", M + "/third"); assert is_kept("third", "N.c") and get(M + "/third/s/y.c") == b"made" and not below("third/s/y.c")
    os.makedirs(M + "/second"); assert not is_kept("second", "N.c"); os.rmdir(M + "/second"); time.sleep(.5); assert is_kept("third", "N.c") and not below("third/s/y.c")
    put(M + "/third/.gitignore", b"*.d\n"); soon("its rules after that", lambda: is_kept("third", "N.d") and below("third/s/y.c")); put(M + "/third/.gitignore", b"*.c\n"); soon("and again", lambda: is_kept("third", "N.c"))
    os.makedirs(M + "/deep/er"); os.rename(M + "/third", M + "/deep/er/r"); assert is_kept("deep/er/r", "N.c"); os.rename(M + "/deep", M + "/deeper"); assert is_kept("deeper/er/r", "N.c"); os.rename(M + "/deeper/er/r", M + "/second")
    put(M + "/second/e/.gitignore", b"*.q\n"); soon("one in a directory", lambda: is_kept("second/e", "N.q")); os.rename(M + "/second/e", M + "/second/g"); soon("that directory's rename", lambda: is_kept("second/g", "N.q"))
    os.mkdir(M + "/second/e"); assert not is_kept("second/e", "N.q")
    # with what's in RAM by its rules: by rename(2), by git, to where others are weaker, and in place of an empty one that had some
    G = M + "/second"; put(G + "/g/in/made.q", b"made"); put(G + "/g/src", b"s"); assert not below("second/g/in/made.q"); git(G, "add", "g"); at = "g"
    put(G + "/h/.gitignore", b"!*.q\n"); put(G + "/i/.gitignore", b"*.z\n"); soon("others", lambda: is_kept("second/i", "N.z")); os.unlink(G + "/i/.gitignore"); soon("and none", lambda: not is_kept("second/i", "N.z"))
    for to, how in [("g2", os.rename), ("h/g", os.rename), ("i", os.rename), ("j k*", lambda a, b: git(G, "add", "-A") + git(G, "mv", os.path.relpath(a, G), os.path.relpath(b, G)))]:
        how(f"{G}/{at}", f"{G}/{to}"); assert get(f"{G}/{to}/in/made.q") == b"made" and (slow > 2 or is_kept("second/" + to, "N.q") and not is_kept("second/" + to, "N.z") and not below(f"second/{to}/in/made.q")), to
        os.mkdir(f"{G}/{at}"); assert not is_kept("second/" + at, "N.q"), at; os.rmdir(f"{G}/{at}"); time.sleep(.5); soon("still", lambda: is_kept("second/" + to, "N.q")); assert slow > 2 or not below(f"second/{to}/in/made.q"), to; at = to
    # while a table is being made, which would be too old: few get in, and those only have more written
    late = 0
    for k in range(30):
        put(f"{G}/i/.gitignore", b"*.z%d\n" % k); time.sleep(r.random() * .1); os.rename(f"{G}/{at}", f"{G}/l{k}"); at = f"l{k}"; time.sleep(.4)
        late += below(f"second/{at}/in/made.q"); os.unlink(f"{G}/{at}/in/made.q"); soon("still", lambda: is_kept("second/" + at, "N.q")); put(f"{G}/{at}/in/made.q", b"made")
    assert late <= 3 or slow > 2, late; print(f"{late} of 30 written below for a rename while a table was made", flush=True)
    # not by a rule that's for the name, nor to a name that no table can have
    def refused(a, b):
        try: os.rename(a, b)
        except OSError as e: return e.errno == errno.EXDEV
    put(G + "/.gitignore", b"*.c\n/p/o\n"); soon("one for a name", lambda: is_kept("second/p/o", "N")); put(G + "/p/o/x", b"made"); assert refused(G + "/p", G + "/q") and get(G + "/p/o/x") == b"made" and refused(G, M + "/new\n*") and get(G + "/p/o/x") == b"made"
    put(G + "/.gitignore", b"*.c\n")
    # what the outer one tracks is, if the inner one ignores it
    put(M + "/one/was/t.log", b"tracked"); git(M + "/one", "add", "was/t.log"); put(M + "/one/was/.gitignore", b"*.log\n"); git(M + "/one/was", "init", "-q"); soon("one in what's tracked", lambda: is_kept("one/was", "N.log"))
    os.unlink(M + "/one/was/t.log"); put(M + "/one/was/t.log", b"again"); assert below("one/was/t.log")
    # a rename in RAM, of one that's not known yet; and more at once than are told of
    os.makedirs(M + "/one/out/t/r"); git(M + "/one/out/t/r", "init", "-q"); put(M + "/one/out/t/r/w", b"work"); os.rename(M + "/one/out/t", M + "/one/out/u"); soon("renamed at once", lambda: below("one/out/u/r/w"))
    for i in range(400): put(f"{M}/second/d{i}/.gitignore", b"*.%d\n" % i)
    soon("400 at once", lambda: is_kept("second/d0", "N.0") and is_kept("second/d399", "N.399")); assert not is_kept("second/d1", "N.0")
    print("they come, go and move ok: " + ", ".join(f"{w} {t * 1000:.0f} ms" for w, t in took.items()), flush=True)
    have = {p + "/" + n for p, _, ns in os.walk(M) for n in ns if not os.path.islink(p + "/" + n)}; was = {p: get(p) for p in have}; unmount()
    for p, d in was.items(): assert get(L + p[len(M):]) == d, p
    print("after an unmount ok", flush=True)

    # a mount with rules of its own keeps them, whatever had its number before; a slow
    # systemctl makes mount.pavofs take its time
    os.mkdir(top + "/bin"); put(top + "/bin/systemctl", b'#!/bin/sh\nsleep 1.5\nexec "$REAL" "$@"\n'); os.chmod(top + "/bin/systemctl", 0o755); real, path = shutil.which("systemctl"), os.environ["PATH"]
    marks = [f"/run/pavofs/0-{n}.auto" for n in range(1, 500)]
    try:
        [put(m, b"") for m in marks]; os.environ.update(REAL=real, PATH=f"{top}/bin:{path}"); put(top + "/own", b"@one/\n*.own\n"); pavo("rules=" + top + "/own"); os.environ["PATH"] = path; time.sleep(1.5); assert is_kept("one", "N.own") and not is_kept("one", "N.o"), "another's rules"; unmount()
    finally: os.environ["PATH"] = path; [os.unlink(m) for m in marks if os.path.exists(m)]
    pavo(); assert is_kept("one", "N.o"); mark = "/run/pavofs/0-%d.auto" % os.minor(os.stat(M).st_dev); assert os.path.exists(mark); unmount(); assert not os.path.exists(mark), "a mark that's left"
    print("rules of its own ok", flush=True)

    # at random, by some at once; and then a crash
    end = time.time() + seconds; rounds = files = lost = 0
    while time.time() < end:
        subprocess.run(f"rm -rf {L}/*", shell=True, check=True); [repo(f"{L}/{a}", r.choice([b"*.o\nin*/\n", b"*.t\n", b"out/\n"]), f=b"f") for a in ("a", "a/in1", "b")]; pavo(); errors = []; mine = [{} for _ in range(4)]; rq = r.randrange(1 << 30)
        def work(k):
            q = random.Random(rq + k); have = mine[k]; n = 0; stop = time.time() + 3
            try:
                while time.time() < stop:
                    n += 1; what = q.random(); d = q.choice(["", "a", "a/in1", "a/in1/out", "a/in2", "a/out", "b", "b/in3/x", "c"])
                    if what < .6 or not have: p = f"{d}/{k}-{n}{q.choice(['.o', '.t', '.c'])}".lstrip("/"); data = q.randbytes(q.choice([0, 9, 5000, 100000])); put(f"{M}/{p}", data); have[p] = data
                    elif what < .75: p = q.choice(list(have)); put(f"{M}/{p}", b"+" * 77, "ab"); have[p] += b"+" * 77
                    elif what < .85: p = q.choice(list(have)); assert get(f"{M}/{p}") == have[p], p
                    elif what < .9: put(f"{M}/{d}/.gitignore", q.choice([b"*.o\n", b"*.t\nout/\n", b"!*.o\n", b"\n"]))
                    elif k == 0 and d and not os.path.lexists(f"{M}/{d}/.git"): os.makedirs(f"{M}/{d}", exist_ok=True); git(f"{M}/{d}", "init", "-q")
                    elif k == 0 and d and what > .97 and os.path.isdir(f"{M}/{d}/.git"): shutil.rmtree(f"{M}/{d}/.git")
            except BaseException as e: errors.append((k, repr(e)[:400]))
        ts = [threading.Thread(target=work, args=(k,)) for k in range(4)]; [t.start() for t in ts]; [t.join() for t in ts]; assert not errors, errors
        have = {p: d for m in mine for p, d in m.items()}; at = {}
        for p in have:
            d = os.path.dirname(p)
            while d and not os.path.lexists(f"{M}/{d}/.git"): d = os.path.dirname(d)
            if d: at.setdefault(d, []).append(p)
        ignored = set()
        for d, ps in at.items():
            out = subprocess.run(["git", "-C", f"{M}/{d}", "check-ignore", "--stdin", "-z", "--no-index"], input=b"\0".join(os.path.relpath(p, d).encode() for p in ps), stdout=subprocess.PIPE).stdout
            ignored |= {f"{d}/{p.decode()}" for p in out.split(b"\0") if p}
        cares = [p for p in have if p not in ignored]; soon("all of a round", lambda: all(os.path.lexists(f"{L}/{p}") for p in cares) if not later else all(below(p) for p in cares[:1]) and all(os.path.lexists(f"{L}/{p}") for p in cares))
        for p, d in have.items(): assert get(f"{M}/{p}") == d, p
        if r.random() < .6:
            crash()
            for p in cares: assert get(f"{L}/{p}") == have[p], ("after a crash", p, len(have[p]))
        else:
            unmount()
            for p, d in have.items(): assert get(f"{L}/{p}") == d, ("after an unmount", p)
        rounds += 1; files += len(have); lost += len(ignored)
    print(f"{rounds} rounds of changes, {files} files, {lost} ignored, ok", flush=True)
    log = subprocess.run(["dmesg"], capture_output=True, text=True).stdout.split("kmod-repos: start")[-1]
    assert not any(w in log for w in ("WARNING", "BUG", "Oops", "Busy inodes", "hung_task")), log[-3000:]
    print("ok")
finally:
    subprocess.run(["systemctl", "stop", "pavo-rules"], check=False, stderr=subprocess.DEVNULL)
    [subprocess.run(["umount", "-i", "-l", d], check=False, stderr=subprocess.DEVNULL) for d in (M, L)]; shutil.rmtree(top, ignore_errors=True)
