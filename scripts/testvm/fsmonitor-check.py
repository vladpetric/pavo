#!/usr/bin/env python3
"""pavod as git's fsmonitor (DESIGN.md §11), end to end with a real git.

Mounts PAVO over a small clone, points git at pavod's socket, then makes
random changes through the mount (file and directory operations, ignore
rules, git's own add/commit/switch) and after each round compares
`git status` answered with fsmonitor and the untracked cache against one
that looks at every file. Also checks that git asked pavod (no daemon of
its own) and that its answers were not all trivial.

Needs root and git 2.55 or later (GIT, default /opt/git-2.55/bin/git).
PAVO_FSM_OPTS: mount options (default integrity=serve, for passthrough).
Usage: fsmonitor-check.py [--rounds N] [--seed S]
"""

import argparse
import os
import random
import shutil
import subprocess
import sys
import time

GIT = os.environ.get("GIT", "/opt/git-2.55/bin/git")
PAVO = os.environ.get("PAVO_BIN", "pavo")
BASE = os.environ.get("PAVO_FSM_BASE", "/var/tmp/fsm")
LOWER = f"{BASE}/lower"
MNT = f"{BASE}/mnt"
LOG = f"{BASE}/log"
SOCKDIR = f"{BASE}/run"
# integrity=serve: passthrough, which `full` (the default without ECC) never
# uses, so held writers go around pavod.
OPTS = os.environ.get("PAVO_FSM_OPTS", "integrity=serve")


def sh(*args, check=True, **kw):
    return subprocess.run(args, check=check, capture_output=True, text=True, **kw)


def git(*args, env=None, check=True):
    e = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", HOME=BASE, **(env or {}))
    r = subprocess.run([GIT, "-C", MNT, *args], capture_output=True, text=True, env=e)
    if check and r.returncode != 0:
        sys.exit(f"git {' '.join(args)}: {r.stderr.strip()}")
    return r


def status(fsmonitor):
    if fsmonitor:
        args = ["status", "--porcelain=v2", "-uall", "--ignored=matching"]
    else:
        args = ["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false",
                "status", "--porcelain=v2", "-uall", "--ignored=matching"]
    return git(*args).stdout


def files(under=MNT):
    out = []
    for d, dirs, fs in os.walk(under):
        if ".git" in dirs:
            dirs.remove(".git")
        out += [os.path.join(d, f) for f in fs]
    return out


def dirs():
    out = []
    for d, ds, _ in os.walk(MNT):
        if ".git" in ds:
            ds.remove(".git")
        out += [os.path.join(d, x) for x in ds]
    return out


# Ignored files held open for writing across rounds: served by passthrough,
# so the kernel writes them without pavod; some get added to git meanwhile.
HELD = {}


def name(rng):
    return rng.choice(["a", "b", "c", "x", "y", "data", "notes"]) + str(rng.randrange(30)) + rng.choice(["", ".c", ".o", ".log", ".txt"])


def random_op(rng):
    fs = [f for f in files() if not os.path.islink(f)]
    ds = [MNT] + dirs()
    op = rng.choice(["append", "rewrite", "touch", "create", "create", "unlink", "rename", "rename_dir",
                     "chmod", "symlink", "mkdir", "gitignore", "hardlink", "mmap", "truncate", "add",
                     "commit", "switch", "hold", "held_write", "held_write", "held_add", "held_close"])
    try:
        if op == "append" and fs:
            with open(rng.choice(fs), "a") as f:
                f.write("more\n")
        elif op == "rewrite" and fs:
            p = rng.choice(fs)
            data = open(p, "rb").read()
            with open(p, "wb") as f:
                f.write(data if rng.random() < 0.3 else data + b"!")
        elif op == "touch" and fs:
            os.utime(rng.choice(fs))
        elif op == "create":
            with open(os.path.join(rng.choice(ds), name(rng)), "w") as f:
                f.write(f"{rng.random()}\n")
        elif op == "unlink" and fs:
            os.unlink(rng.choice(fs))
        elif op == "rename" and fs:
            os.rename(rng.choice(fs), os.path.join(rng.choice(ds), name(rng)))
        elif op == "rename_dir" and len(ds) > 1:
            d = rng.choice(ds[1:])
            to = os.path.join(rng.choice(ds), "d" + str(rng.randrange(20)))
            if not to.startswith(d + "/") and to != d:
                os.rename(d, to)
        elif op == "chmod" and fs:
            p = rng.choice(fs)
            os.chmod(p, os.stat(p).st_mode ^ 0o111)
        elif op == "symlink":
            os.symlink(rng.choice(["a1", "../x", "data3.c"]), os.path.join(rng.choice(ds), "l" + str(rng.randrange(20))))
        elif op == "mkdir":
            d = os.path.join(rng.choice(ds), "d" + str(rng.randrange(20)))
            os.mkdir(d)
            with open(os.path.join(d, name(rng)), "w") as f:
                f.write("new\n")
        elif op == "gitignore":
            p = os.path.join(rng.choice(ds), ".gitignore")
            pat = rng.choice(["*.log\n", "*.txt\n", "d1/\n", "!keep.o\n", "x*\n"])
            mode = "a" if rng.random() < 0.7 else "w"
            with open(p, mode) as f:
                f.write(pat)
        elif op == "hardlink" and fs:
            os.link(rng.choice(fs), os.path.join(rng.choice(ds), name(rng)))
        elif op == "mmap" and fs:
            import mmap
            p = rng.choice(fs)
            if os.path.getsize(p) > 0:
                with open(p, "r+b") as f:
                    m = mmap.mmap(f.fileno(), 0)
                    m[0] = (m[0] + 1) % 256
                    m.flush()
                    m.close()
        elif op == "truncate" and fs:
            os.truncate(rng.choice(fs), rng.randrange(4))
        elif op == "add":
            git("add", "-A", check=False)
        elif op == "commit":
            git("add", "-A", check=False)
            git("commit", "-qm", "round", "--allow-empty", check=False)
        elif op == "hold" and len(HELD) < 3:
            p = os.path.join(rng.choice(ds), f"held{rng.randrange(10)}.o")
            if p not in HELD:
                # A create is served by pavod; a later open of the ignored
                # file is the one that goes by passthrough.
                os.close(os.open(p, os.O_RDWR | os.O_CREAT, 0o644))
                HELD[p] = os.open(p, os.O_RDWR)
        elif op == "held_write" and HELD:
            fd = HELD[rng.choice(sorted(HELD))]
            os.pwrite(fd, f"{rng.random()}\n".encode(), rng.randrange(64))
        elif op == "held_add" and HELD:
            git("add", "-f", "--", rng.choice(sorted(HELD)), check=False)
        elif op == "held_close" and HELD:
            os.close(HELD.pop(rng.choice(sorted(HELD))))
        elif op == "switch":
            b = rng.choice(["main", "side"])
            if git("switch", "-q", b, check=False).returncode != 0:
                git("switch", "-q", "-c", b, check=False)
    except (FileNotFoundError, FileExistsError, IsADirectoryError, NotADirectoryError, OSError):
        pass
    return op


def ask(token):
    """One fsmonitor query on pavod's socket: (new token, paths or None)."""
    import socket
    (name,) = os.listdir(SOCKDIR)
    c = socket.socket(socket.AF_UNIX)
    c.connect(os.path.join(SOCKDIR, name))
    c.sendall(b"%04x" % (len(token) + 4) + token + b"0000")
    data = b""
    f = c.makefile("rb")
    while True:
        n = int(f.read(4), 16)
        if n == 0:
            break
        data += f.read(n - 4)
    c.close()
    tok, rest = data.split(b"\0", 1)
    paths = [p for p in rest.split(b"\0") if p]
    return tok, (None if paths == [b"/"] else paths)


def held_scenario():
    """A file open by passthrough for writing becomes tracked; the kernel
    then writes it without pavod. The next answer must name it. (Asked on
    the socket: through git, its own closes of the file get it noted too,
    and the random rounds can't tell.)"""
    p = os.path.join(MNT, "held-scenario.o")
    os.close(os.open(p, os.O_RDWR | os.O_CREAT, 0o644))
    fd = os.open(p, os.O_RDWR)
    try:
        os.pwrite(fd, b"one\n", 0)
        git("add", "-f", "held-scenario.o")
        tok, _ = ask(b"builtin:fake")
        tok, _ = ask(tok)
        os.pwrite(fd, b"two, longer\n", 0)
        _, paths = ask(tok)
    finally:
        os.close(fd)
    git("rm", "-q", "--cached", "-f", "held-scenario.o")
    os.unlink(p)
    if paths is not None and b"held-scenario.o" not in paths:
        print(f"held scenario: the answer after a passthrough write was {paths}")
        return False
    return True


def setup():
    if os.path.ismount(MNT):
        sh("umount", MNT, check=False)
    shutil.rmtree(BASE, ignore_errors=True)
    os.makedirs(LOWER)
    os.makedirs(MNT)
    e = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", HOME=BASE)
    sh(GIT, "init", "-q", "-b", "main", LOWER, env=e)
    for d in ["", "src", "src/deep", "doc"]:
        os.makedirs(os.path.join(LOWER, d), exist_ok=True)
        for i in range(5):
            with open(os.path.join(LOWER, d, f"a{i}.c"), "w") as f:
                f.write(f"file {d}/{i}\n")
    with open(os.path.join(LOWER, ".gitignore"), "w") as f:
        f.write("*.o\nbuild/\n")
    sh(GIT, "-C", LOWER, "add", "-A", env=e)
    sh(GIT, "-C", LOWER, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init", env=e)
    sh(PAVO, "format-log", LOG, "--size", "256M")


def mount():
    logf = open(f"{BASE}/pavod.log", "a")
    p = subprocess.Popen([PAVO, "mount", "--lower", LOWER, "--log", LOG, "-o", f"fsmonitor_dir={SOCKDIR},{OPTS}", MNT],
                         stdout=logf, stderr=logf, env=dict(os.environ, RUST_LOG=os.environ.get("RUST_LOG", "info")))
    for _ in range(100):
        if os.path.ismount(MNT):
            return p
        time.sleep(0.1)
    sys.exit("mount did not appear")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rounds", type=int, default=300)
    ap.add_argument("--ops", type=int, default=4)
    ap.add_argument("--seed", type=int, default=None)
    a = ap.parse_args()
    seed = a.seed if a.seed is not None else random.randrange(1 << 30)
    rng = random.Random(seed)
    print(f"fsmonitor-check seed {seed}", flush=True)
    setup()
    daemon = mount()
    for k, v in [("core.fsmonitor", "true"), ("fsmonitor.allowRemote", "true"), ("fsmonitor.socketDir", SOCKDIR),
                 ("core.untrackedCache", "true"), ("user.name", "t"), ("user.email", "t@t")]:
        git("config", k, v)
    if not held_scenario():
        print(f"FAIL held scenario")
        return 1
    trace = f"{BASE}/trace2.json"
    nontrivial = 0
    try:
        for r in range(a.rounds):
            ops = [random_op(rng) for _ in range(rng.randrange(1, a.ops + 1))]
            if os.path.exists(trace):
                os.unlink(trace)
            got = git("status", "--porcelain=v2", "-uall", "--ignored=matching",
                      env={"GIT_TRACE2_EVENT": trace}).stdout
            want = status(False)
            if got != want:
                print(f"round {r}: ops {ops}: fsmonitor status differs", flush=True)
                import difflib
                for l in list(difflib.unified_diff(want.splitlines(), got.splitlines(), "full scan", "fsmonitor", lineterm=""))[:40]:
                    print("   ", l)
                print(f"FAIL seed {seed} round {r}")
                return 1
            t = open(trace).read() if os.path.exists(trace) else ""
            if '"query/trivial-response"' not in t and '"fsm_client"' in t:
                nontrivial += 1
        # git asked pavod, never started a daemon of its own.
        own = sh("pgrep", "-f", "fsmonitor--daemon", check=False).stdout.split()
        if own:
            print(f"FAIL: git started its own fsmonitor daemon: {own}")
            return 1
        if nontrivial < a.rounds // 2:
            print(f"FAIL: only {nontrivial} of {a.rounds} answers were not trivial")
            return 1
        print(f"fsmonitor-check seed {seed}: {a.rounds} rounds agree, {nontrivial} non-trivial answers", flush=True)
        return 0
    finally:
        for fd in HELD.values():
            os.close(fd)
        HELD.clear()
        sh("umount", MNT, check=False)
        daemon.wait(timeout=120)


if __name__ == "__main__":
    sys.exit(main())
