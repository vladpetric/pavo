#!/usr/bin/env python3
"""`pavo mount` and `pavo umount`, for who isn't root, in a test VM as root, with PAVO
installed by install.sh. Two users are made, and one of them tries what it mustn't be
able to: to mount or unmount what's not its own, to have root read or run anything for
it, and to have a name mean something else by the time that root goes by it.
    kmod-users.py [SECONDS]         of the races"""
import fcntl, os, pwd, shutil, stat, subprocess, sys, tempfile, time

seconds = float(sys.argv[1]) if len(sys.argv) > 1 else 20
top = tempfile.mkdtemp(prefix="kmod-users.", dir=os.environ.get("KMOD_TMP", "/var/tmp")); os.chmod(top, 0o755); A, B = "pavo-t-a", "pavo-t-b"
def sh(*a, **k): return subprocess.run(a, check=True, **k)
def as_(user, *a, **k):
    """A run as USER, by a login's groups: its output, and what it returned."""
    p = pwd.getpwnam(user); return subprocess.run(a, user=p.pw_uid, group=p.pw_gid, extra_groups=os.getgrouplist(user, p.pw_gid), cwd=k.pop("cwd", f"{top}/{user}"), stdin=subprocess.DEVNULL,
        env={"HOME": f"{top}/{user}", "PATH": os.environ["PATH"], "USER": user, "LANG": "C.UTF-8"}, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, **k)
def ok(user, *a): r = as_(user, *a); assert r.returncode == 0, (a, r.stdout); return r.stdout
def no(user, what, *a): r = as_(user, *a); assert r.returncode and what in r.stdout, (a, what, r.returncode, r.stdout)
def mounts(): return [l.split()[4] for l in open("/proc/self/mountinfo") if " - pavofs " in l]
def soon(what, f):
    t = time.time()
    while not f(): assert time.time() - t < 20, what; time.sleep(.02)
def get(p): return open(p).read()
def drop(m): subprocess.run(["umount", "-l", m], stderr=subprocess.DEVNULL)
try:
    for u in (A, B): subprocess.run(["userdel", u], stderr=subprocess.DEVNULL); sh("useradd", "-M", "-d", f"{top}/{u}", "-s", "/bin/sh", u); os.mkdir(f"{top}/{u}", 0o755); shutil.chown(f"{top}/{u}", u, u)
    H, O = f"{top}/{A}", f"{top}/{B}"
    for u in (A, B): ok(u, "sh", "-c", "mkdir src work other; git init -q src/app; echo '*.o' > src/app/.gitignore")
    no(A, "in the group pavo", "pavo", "mount", "src", "work"); sh("gpasswd", "-a", A, "pavo", stdout=subprocess.DEVNULL)

    # what's its own: by a member, and as any mount is
    ok(A, "pavo", "mount", "src", "work"); assert mounts() == [H + "/work"]
    ok(A, "sh", "-c", "echo 1 > work/app/x.o; echo 2 > work/app/x.c"); os.sync(); assert not os.path.exists(H + "/src/app/x.o") and get(H + "/src/app/x.c") == "2\n"
    ok(A, "sh", "-c", "echo '*.c' > work/app/.gitignore"); soon("its rules", lambda: os.path.exists(H + "/src/app/x.o")); ok(A, "sh", "-c", "echo 3 > work/app/y.c; echo '*.o' > work/app/.gitignore; echo 4 > work/app/z.o"); soon("again", lambda: os.path.exists(H + "/src/app/y.c"))
    who = [l.split() for l in subprocess.run(["ps", "-eo", "user:20,args"], stdout=subprocess.PIPE, text=True).stdout.splitlines() if "--serve " + H in l and "sudo" not in l]; assert who and {w[0] for w in who} == {A}, who
    no(A, "PAVO mount already", "pavo", "mount", "src", "work/app"); no(A, "on pavofs", "pavo", "mount", "work/app", "other")
    p = subprocess.Popen(["sleep", "60"], cwd=H + "/work"); no(A, "in use", "pavo", "umount", "work"); p.kill(); p.wait(); ok(A, "sh", "-c", "echo > work/still"); os.unlink(H + "/work/still")
    ok(A, "sh", "-c", "echo 5 > work/app/w.o"); ok(A, "pavo", "umount", "work"); assert mounts() == [] and get(H + "/src/app/w.o") == "5\n" and not [f for f in os.listdir("/run/pavofs") if f.endswith((".auto", ".user"))]; print("its own ok", flush=True)

    # not another's, nor root's, by any name; nor with options, nor on anything
    os.symlink(O + "/src", H + "/link"); os.symlink("/etc", H + "/etc")
    for a in (O + "/src", "link", "etc", "/etc", "/"): no(A, "has to be yours", "pavo", "mount", a, "work"); no(A, "has to be yours", "pavo", "mount", "src", a)
    ok(A, "sh", "-c", "mkdir -p full/x"); no(A, "isn't empty", "pavo", "mount", "src", "full"); no(A, "usage", "pavo", "mount", "-o", "suid", "src", "work"); no(A, "usage", "pavo", "remount", "src"); no(A, "", "sudo", "-n", "/usr/local/lib/pavofs/pavo-rules"); no(A, "", "sudo", "-n", "mount", "-t", "pavofs", "src", "work")
    ok(A, "mkdir", "bad\n[Service]\nExecStart=x"); no(A, "such a name", "pavo", "mount", "src", "bad\n[Service]\nExecStart=x"); d = tempfile.mkdtemp(dir="/dev/shm"); shutil.chown(d, A); no(A, "is on tmpfs", "pavo", "mount", d, "work"); os.rmdir(d)
    os.mkdir(top + "/shut", 0o700); os.mkdir(top + "/shut/a"); shutil.chown(top + "/shut/a", A); no(A, "Permission denied", "pavo", "mount", top + "/shut/a", "work")
    sh("mount", "-t", "pavofs", O + "/src", O + "/work"); no(A, "has to be yours", "pavo", "umount", O + "/work"); no(B, "", "pavo", "umount", "work"); sh("umount", O + "/work")
    sh("mount", "-t", "pavofs", H + "/src", H + "/work"); no(A, "haven't mounted", "pavo", "umount", "work"); sh("umount", H + "/work"); no(A, "nothing of PAVO", "pavo", "umount", "work"); no(A, "", "pavo", "umount", "src"); assert mounts() == []; print("not others' ok", flush=True)

    # nobody gains by what's in it: programs of root's, devices, files that only root can read
    shutil.copy("/usr/bin/id", H + "/src/id"); os.chmod(H + "/src/id", 0o4755); os.mknod(H + "/src/null", stat.S_IFCHR | 0o666, os.makedev(1, 3)); os.chmod(H + "/src/null", 0o666); open(H + "/src/secret", "w").write("s"); os.chmod(H + "/src/secret", 0o600)
    # and by what git is told: to run a program, and to read a file
    open(H + "/run", "w").write(f"#!/bin/sh\nid -un >> {H}/ran\n"); os.chmod(H + "/run", 0o755); ok(A, "git", "-C", "src/app", "config", "core.fsmonitor", H + "/run"); ok(A, "git", "-C", "src/app", "config", "core.excludesFile", "/etc/shadow")
    ok(A, "pavo", "mount", "src", "work"); ok(A, "sh", "-c", "echo '*.q' > work/app/.gitignore; echo > work/app/1.q"); soon("its rules", lambda: ok(A, "sh", "-c", "echo > work/app/2.q") == "" and not os.path.exists(H + "/src/app/2.q") or os.unlink(H + "/work/app/2.q"))
    assert ok(A, "work/id", "-u").strip() == str(pwd.getpwnam(A).pw_uid); no(A, "Permission denied", "cat", "work/null"); no(A, "Permission denied", "cat", "work/secret"); assert set(get(H + "/ran").split()) <= {A} if os.path.exists(H + "/ran") else True
    rules = [f"/run/pavofs/{f}" for f in os.listdir("/run/pavofs") if f.endswith(".rules")]; assert rules
    for f in rules: assert not os.stat(f).st_mode & 0o077 and "root:" not in get(f) and "$" not in get(f), f
    ok(A, "pavo", "umount", "work"); print("nothing gained ok", flush=True)

    # mounted again while it's still being unmounted: it waits, and neither fails
    def unmounts():
        """Whether an unmount has its lock."""
        with open("/run/pavofs/updating", "a") as f:
            try: fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB); return False
            except BlockingIOError: return True
    for k in range(12):
        ok(A, "pavo", "mount", "src", "work"); ok(A, sys.executable, "-c", f"for i in range(60000): open('work/app/%d.o' % i, 'w').write('{k}')")
        p = subprocess.Popen(["umount", H + "/work"]) if k % 2 else subprocess.Popen([sys.executable, "-c", "import sys, subprocess; sys.exit(subprocess.run(['setpriv', '--reuid', sys.argv[1], '--regid', sys.argv[2], '--init-groups', 'pavo', 'umount', 'work'], cwd=sys.argv[3]).returncode)", str(pwd.getpwnam(A).pw_uid), str(pwd.getpwnam(A).pw_gid), H])
        while p.poll() is None and not unmounts(): time.sleep(.001)
        assert p.poll() is None, "unmounted before anything could be tried"; time.sleep(k // 2 * .02); ok(A, "pavo", "mount", "src", "work"); assert p.wait() == 0, "not unmounted"
        assert mounts() == [H + "/work"] and all(get(f"{H}/src/app/{i}.o") == str(k) for i in range(0, 60000, 97)); ok(A, "pavo", "umount", "work")
    print("mounted again ok", flush=True)

    # a path that's another's from one moment to the next: with a mount of theirs there
    sh("mount", "-t", "pavofs", O + "/src", O + "/work"); os.mkdir(O + "/work/keep"); open(O + "/work/app/b.o", "w").write("theirs"); before = [l for l in open("/proc/self/mountinfo") if f" {O}/work " in l]
    ok(A, "sh", "-c", f"mkdir -p p1/src/app p1/work; git init -q p1/src/app; ln -s {O} p2; ln -s p1 p")
    swap = subprocess.Popen([sys.executable, "-c", "import os, sys\nos.setgid(int(sys.argv[2])); os.setuid(int(sys.argv[1])); os.chdir(sys.argv[3])\nwhile True:\n    for t in ('p2', 'p1'): os.symlink(t, 'n'); os.rename('n', 'p')", str(pwd.getpwnam(A).pw_uid), str(pwd.getpwnam(A).pw_gid), H])
    end = time.time() + seconds; n = done = 0
    while time.time() < end:
        n += 1; r = as_(A, "pavo", "mount", "p/src", "p/work"); done += r.returncode == 0; r = as_(A, "pavo", "umount", "p/work"); now = mounts()
        assert O + "/work" in now and all(m in (O + "/work", H + "/p1/work") for m in now), now; assert get(O + "/work/app/b.o") == "theirs" and not os.path.exists(O + "/src/app/b.o")
        open(O + "/work/keep/w", "w").close()
        if H + "/p1/work" in now and n % 5 == 0: ok(A, "pavo", "umount", "p1/work")
    swap.kill(); swap.wait(); assert before == [l for l in open("/proc/self/mountinfo") if f" {O}/work " in l]; assert done, "it never got to mount"; print(f"races ok: {n} rounds, {done} mounted", flush=True)
    print("ok")
finally:
    for m in mounts():
        if m.startswith(top): drop(m)
    for u in (A, B): subprocess.run(["pkill", "-u", u], stderr=subprocess.DEVNULL); subprocess.run(["gpasswd", "-d", u, "pavo"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); subprocess.run(["userdel", u], stderr=subprocess.DEVNULL)
    shutil.rmtree(top, ignore_errors=True)
