#!/usr/bin/python3 -I
"""`pavo switch` against `git switch`: the same case on two copies of a work tree, and
what's left has to be the same, files, index, HEAD and exit status. In a test VM, as
a user, in a directory of its own, on PAVO or not:
    switch.py PAVO-SWITCH DIRECTORY [ROUNDS-OF-RANDOM-CASES] [SEED]"""
import os
import random
import shutil
import signal
import stat
import subprocess
import sys
import time

tool, top = os.path.realpath(sys.argv[1]), os.path.realpath(sys.argv[2])
rounds, seed = int((sys.argv[3:4] or ["20"])[0]), int((sys.argv[4:5] or ["1"])[0])
real = shutil.which("git")
bad, N = [], 2400
env = {**os.environ, "PAVO_SWITCH_TMP": f"{top}/tmp",
       "HOME": top, "GIT_CONFIG_NOSYSTEM": "1", "GIT_AUTHOR_DATE": "1700000000 +0000", "GIT_COMMITTER_DATE": "1700000000 +0000", "LC_ALL": "C", "PATH": f"{top}/bin:{os.environ['PATH']}"}


def sh(where, *cmd, check=True, **kw):
    r = subprocess.run(cmd, cwd=where, env={**env, **kw.pop("more", {})}, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False, **kw)
    if check and r.returncode:
        raise SystemExit(f"{cmd}: {r.stderr.decode()}")
    return r


def write(path, text, mode=None):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    if mode:
        os.chmod(path, mode)


def make(name, odd):
    """Branches a and b; ODD ones have what git switch has to do by itself."""
    r = f"{top}/{name}"
    sh(top, real, "init", "-q", "-b", "a", r)
    for k, v in (("user.name", "t"), ("user.email", "t@t"), ("advice.detachedHead", "false"), ("gc.auto", "0")):
        sh(top, real, "config", "--global", k, v)
    for i in range(N):
        write(f"{r}/d{i % 40}/e{i % 7}/f{i}", f"a {i}\n" * (i % 50 + 1))
    write(f"{r}/.gitignore", "*.o\n")
    write(f"{r}/.gitattributes", "*.crlf text eol=crlf\n" + "*.up filter=up\n" * odd)
    write(f"{r}/x.crlf", "one\ntwo\n")
    write(f"{r}/x.up", "first\n")
    write(f"{r}/same", "same\n")
    write(f"{r}/run", "#!/bin/sh\n")
    if odd:
        write(f"{r}/to-dir", "file\n")
        write(f"{r}/to-file/in/it", "file\n")
    write(f"{r}/with space\tand tab/ü", "file\n")
    os.symlink("same", f"{r}/link")
    os.symlink("same", f"{r}/to-real")
    sh(top, real, "config", "--global", "filter.up.smudge", "tr a-z A-Z")
    sh(top, real, "config", "--global", "filter.up.clean", "tr A-Z a-z")
    sh(r, real, "add", "-A")
    sh(r, real, "commit", "-qm", "a")
    sh(r, real, "switch", "-qc", "b")
    for i in range(N):
        p = f"{r}/d{i % 40}/e{i % 7}/f{i}"
        if i % 40 == 3 or i % 11 == 0:
            os.unlink(p)
        elif i % 13:
            write(p, f"b {i}\n" * (i % 50 + 1))
    for i in range(300):
        write(f"{r}/new{i % 9}/g{i}", f"new {i}\n")
    write(f"{r}/x.crlf", "one\ntwo\nthree\n")
    write(f"{r}/x.up", "second\n")
    os.chmod(f"{r}/run", 0o755)
    if odd:
        os.unlink(f"{r}/to-dir")
        write(f"{r}/to-dir/in/it", "file\n")
        shutil.rmtree(f"{r}/to-file")
        write(f"{r}/to-file", "file\n")
    write(f"{r}/with space\tand tab/ü", "other\n")
    os.unlink(f"{r}/link")
    os.symlink("run", f"{r}/link")
    os.unlink(f"{r}/to-real")
    write(f"{r}/to-real", "file\n")
    write(f"{r}/made.o", "tracked there\n")
    sh(r, real, "add", "-Af")
    sh(r, real, "commit", "-qm", "b")
    sh(r, real, "switch", "-qc", "few")
    write(f"{r}/same", "few\n")
    sh(r, real, "commit", "-qam", "few")
    sh(r, real, "switch", "-q", "a")
    sh(r, real, "update-ref", "refs/remotes/origin/far", "b")
    sh(r, real, "config", "remote.origin.url", "nowhere")
    sh(r, real, "config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")
    return r


# a git that says whether `git switch` was needed, and does what a case asks for when it's at some point
GIT = """#!/bin/bash
w=; for a in "$@"; do case $a in switch|checkout-index|diff-files|":(glob)"*) [ -n "$w" ] || w=$a;; esac; done
case $w in
    switch) echo plain > "$TOP/plain";;
    checkout-index) n=$(flock "$TOP/first" sh -c 'cat "$TOP/wrote" 2> /dev/null | wc -l; echo >> "$TOP/wrote"'); if [ -n "$WRITING" ]; then eval "$WRITING"; fi;;
    ":(glob)"*) if [ -n "$KNOWN" ]; then eval "$KNOWN"; fi;;
esac
if [ "$w" = checkout-index ] && [ -n "$WRITTEN" ]; then "$REAL" "$@"; r=$?; eval "$WRITTEN"; exit $r; fi
exec "$REAL" "$@"
"""


def state(r):
    """All of the work tree, and what git says about it."""
    files = {}
    for d, ds, fs in os.walk(r):
        if d == r:
            ds.remove(".git")
        for n in fs + [x for x in ds if os.path.islink(f"{d}/{x}")]:
            p = f"{d}/{n}"
            s = os.lstat(p)
            if stat.S_ISLNK(s.st_mode):
                files[p[len(r):]] = ("link", os.readlink(p))
            else:
                with open(p, "rb") as f:
                    files[p[len(r):]] = (oct(s.st_mode), f.read())
        if not ds and not fs:
            files[d[len(r):]] = ("empty",)
    what = {"files": files}
    for name, cmd in {"status": ("status", "--porcelain=v2", "-b", "--ignored"), "index": ("ls-files", "-s", "-v"), "head": ("log", "-1", "--format=%H"),
                      "branches": ("for-each-ref",), "reflog": ("reflog", "--format=%H %gs"), "upstream": ("config", "--get-regexp", "branch")}.items():
        what[name] = sh(r, real, *cmd, check=False).stdout
    return what


def both(name, args, before="", fast=None, where=".", more=None, compare=True, first=None):
    """ARGS by each, after BEFORE, a shell script; FAST: whether it has to be done here,
    or by git switch."""
    got = []
    for who in ("git", "pavo"):
        r = f"{top}/{who}"
        if os.path.exists(r):
            shutil.rmtree(r)
        sh(top, "cp", "-a", first or f"{top}/first", r)
        sh(r, real, "status")
        if before:
            sh(r, "bash", "-ec", before)
        time.sleep(.05)
        m = {"REAL": real, "TOP": top, **(more or {})} if who == "pavo" else {}
        for f in ("plain", "wrote"):
            if os.path.exists(f"{top}/{f}"):
                os.unlink(f"{top}/{f}")
        cmd = [tool] if who == "pavo" else [real, "switch"]
        x = sh(f"{r}/{where}", *cmd, *args, check=False, more={"PATH": env["PATH"] if who == "pavo" else os.environ["PATH"], **m})
        got.append((x, state(r)))
    (g, gs), (p, ps) = got
    was_fast = not os.path.exists(f"{top}/plain")
    why = []
    if compare:
        if g.returncode != p.returncode:
            why.append(f"exit {p.returncode}, git's {g.returncode}: {p.stderr.decode()[-300:]}")
        if g.stdout + g.stderr != (p.stdout + p.stderr).replace(f"{top}/pavo".encode(), f"{top}/git".encode()):
            why.append(f"says {(p.stdout + p.stderr)[-200:]}, git {(g.stdout + g.stderr)[-200:]}")
        for k in gs:
            if gs[k] != ps[k]:
                d = sorted(x for x in gs[k].keys() | ps[k].keys() if gs[k].get(x) != ps[k].get(x)) if k == "files" else [ps[k][-300:], gs[k][-300:]]
                why.append(f"{k} differ: {len(d)}, {d[:3]}")
    if fast is not None and fast != was_fast:
        why.append("it was " + ("fast" if was_fast else "git switch"))
    print(f"{'ok  ' if not why else 'BAD '} {name} ({'fast' if was_fast else 'git'})", *why, sep="\n      " if why else "", flush=True)
    if why:
        bad.append(name)
    return p, ps


def cases():
    both("to b", ["b"], fast=True)
    both("and back, by -", ["-"], f"{real} switch -q b", fast=True)
    both("quietly", ["-q", "b"], fast=True)
    both("filters, and files and directories that change places", ["b"], fast=False, first=f"{top}/odd")
    both("a filter", ["b"], "echo '*.up filter=up' > .git/info/attributes", fast=False)
    both("a branch that follows another", ["b"], f"{real} branch -q -u origin/far b", fast=True)
    both("one that's behind", ["b"], f"{real} update-ref refs/remotes/origin/far $({real} commit-tree -p b -m x b^{{tree}}); {real} branch -q -u origin/far b", fast=True)
    for how in (["--detach", "b"], ["-c", "n", "b"], ["-c", "n"], ["far"], ["b~0"], ["nowhere"], ["-f", "b"], ["-m", "b"], ["--", "b"], [], ["--help-me"]):
        both(" ".join(how) or "nothing", how, fast=False)
    both("few changes", ["few"], f"{real} switch -q b", fast=False)
    both("from a commit", ["b"], f"{real} checkout -q a~0", fast=False)
    both("a branch that another work tree has", ["b"], f"{real} worktree add -q .git/other b", fast=False)
    both("from a directory that stays", ["b"], where="d1/e1", fast=True)
    both("from a directory that goes", ["-"], f"{real} switch -q b", where="new1", fast=True)
    both("a changed file", ["b"], f"echo mine > d1/e1/f1", fast=False)
    both("a changed file, the same elsewhere", ["b"], f"echo mine > same", fast=True)
    both("all files touched", ["b"], f"find d* -type f | xargs touch; sleep 1.1", fast=True)
    both("files gone", ["b"], f"rm d1/e1/f1 d2/e2/f2; rm -r d5", fast=False)
    both("a staged change", ["b"], f"echo mine > d1/e1/f1; {real} add d1", fast=False)
    both("a staged change, the same elsewhere", ["b"], f"echo mine > same; {real} add same; echo more >> same; echo n > n; {real} add n", fast=True)
    both("to be added", ["b"], f"echo n > n; {real} add -N n", fast=None)
    both("staged as there, and then changed", ["b"], f"{real} checkout b -- d1/e1/f1 d2/e2/f2; echo mine > d1/e1/f1", fast=False)
    both("staged as gone", ["b"], f"{real} rm -q --cached d3/e3/f3 d3/e5/f243", fast=False)
    both("a new file in the way", ["b"], f"mkdir new1; echo mine > new1/g1", fast=False)
    both("a new directory in the way", ["b"], f"mkdir -p new1/g1; echo mine > new1/g1/x", fast=False)
    both("a link on the way", ["b"], f"mkdir .git/away; ln -s .git/away new1", fast=False)
    both("an ignored file in the way", ["b"], f"echo mine > made.o", fast=False)
    both("new files beside", ["b"], f"echo mine > d3/mine; echo mine > d3/e3/mine.o; mkdir new1; echo mine > new1/mine", fast=True)
    both("assumed unchanged, and changed", ["b"], f"{real} update-index --assume-unchanged d1/e1/f1; echo mine > d1/e1/f1", fast=False)
    both("assumed unchanged, the same elsewhere", ["b"], f"{real} update-index --assume-unchanged same; echo mine > same", fast=True)
    both("outside of a sparse checkout, and there", ["b"], f"{real} sparse-checkout set d1 d2 d4 $(seq -f d%g 6 39); {real} config sparse.expectFilesOutsideOfPatterns true; "
         f"mkdir -p d5/e5; {real} show a:d5/e5/f5 > d5/e5/f5; {real} ls-files -v d5/e5/f5 | grep -q ^S", fast=False)
    both("sparse index", ["b"], f"{real} sparse-checkout set --sparse-index d1 d2 d4 $(seq -f d%g 6 39)", fast=False)
    both("a file instead of a directory", ["b"], f"rm -r d1; echo mine > d1", fast=False)
    both("a link instead of a directory", ["b"], f"mv d1 .git/moved; ln -s .git/moved d1", fast=False)
    both("in a merge", ["b"], f"{real} merge -q --no-commit --no-ff -s ours b", fast=False)
    both("index version 4", ["b"], f"{real} update-index --index-version 4", fast=False)
    both("untracked cache", ["b"], f"{real} update-index --force-untracked-cache; {real} status; echo mine > d3/mine; {real} status", fast=True)
    both("split index", ["b"], f"{real} update-index --split-index; {real} status", fast=False)
    both("crlf everywhere", ["b"], f"{real} config core.autocrlf true; rm -r d*; {real} checkout -q .", fast=True)
    both("other attributes there", ["b"], f"{real} switch -q b; echo 'f* text eol=crlf' >> .gitattributes; {real} commit -qam x; {real} switch -q a", fast=False)
    both("a hook", ["b"], f"printf '#!/bin/sh\\necho $*; pwd | tail -c 1; exit 3\\n' > .git/hooks/post-checkout; chmod +x .git/hooks/post-checkout", fast=True)
    both("a locked index", ["b"], f"touch .git/index.lock", fast=False)
    both("a directory that can't be written", ["b"], f"chmod 555 d1/e1", fast=False)
    for who in ("git", "pavo"):
        os.chmod(f"{top}/{who}/d1/e1", 0o755)
    for name, m in {"a writer fails": {"WRITING": "[ $n = 3 ] && exit 9"}, "a writer dies": {"WRITING": "[ $n = 0 ] && kill -9 $$"},
                    "the last fails": {"WRITTEN": "[ $n = $(($(nproc) * 2 - 1)) ] && exit 9"}}.items():
        p, s = both(name, ["b"], more=m, fast=True, compare=False)
        if p.returncode != 1:
            bad.append(f"{name}: exit {p.returncode}")
        untouched(name, s)
    # changed when git had just said that it isn't
    _, s = both("changed at the last moment", ["b"], more={"KNOWN": "echo mine > d1/e1/f1; echo mine > d2/e2/f2"}, compare=False, fast=False)
    for f in ("/d1/e1/f1", "/d2/e2/f2"):
        if s["files"].get(f, ("", b""))[1] != b"mine\n":
            bad.append("a change is lost")
            print("BAD  a change is lost:", f, s["files"].get(f))
    # changed in the same second as it was written, and no longer, with an index of the next: git has to see it
    for f, when in {"same": "0", "d1/e1/f1": "$(($(nproc) * 2 - 1))"}.items():
        for i in range(8):
            edit = f"[ $n = {when} ] && {{ sleep .02; printf X | dd of={f} conv=notrunc 2>/dev/null; sleep 1.05; }}"
            _, s = both(f"{f} changed while it's written, {i}", ["b"], "touch same", more={"WRITTEN": edit}, compare=False, fast=True)
            if f" {f}\n".encode() not in s["status"]:
                bad.append("a change isn't seen")
                print("BAD  a change isn't seen:", f, s["status"][:200])


def untouched(name, s):
    want = state(f"{top}/first")
    if s["files"] != want["files"] or b"\n1 " in s["status"]:
        lost = [f for f in want["files"] if s["files"].get(f) != want["files"][f]]
        print(f"BAD  {name}: {len(lost)} files aren't as they were, {lost[:3]}", s["status"][-200:])
        bad.append(name)


def interrupted(rng, cmd):
    """Ctrl-C at any time. What git itself leaves when it's interrupted is some of the
    new files, which are in the way of some old ones, and of the next switch; but
    nothing else may be missing, and by force it has to go on."""
    r, missing, there = f"{top}/pavo", 0, 0
    for i in range(rounds):
        shutil.rmtree(r)
        sh(top, "cp", "-a", f"{top}/first", r)
        sh(r, real, "status")
        time.sleep(.05)
        p = subprocess.Popen([*cmd, "-q", "b"], cwd=r, env={**env, "REAL": real, "TOP": top}, stderr=subprocess.DEVNULL, start_new_session=True)
        time.sleep(rng.random() * .35)
        how = rng.choice((signal.SIGINT, signal.SIGTERM, signal.SIGHUP))
        os.killpg(p.pid, how) if cmd[0] == real or rng.random() < .6 else p.send_signal(how)
        why = []
        try:
            code = p.wait(60)
        except subprocess.TimeoutExpired:
            p.kill()
            code = p.wait()
            why.append("it never ended")
        if cmd[0] != real and (left := [f for f in os.listdir(f"{top}/tmp") if f.startswith("pavo-switch.")]):
            why.append(f"{left} left")
            os.rename(f"{top}/tmp", f"{top}/tmp{i}")
            os.mkdir(f"{top}/tmp")
        gone = sh(r, real, "ls-files", "-d", "-z").stdout.decode().split("\0")[:-1]
        missing += len(gone)
        on_b = sh(r, real, "rev-parse", "HEAD").stdout == sh(r, real, "rev-parse", "b").stdout
        there += on_b
        if gone and cmd[0] != real:
            why.append(f"{len(gone)} files missing, {gone[:3]}")
        if code == 0 and not on_b:
            why.append("exit 0, and not on b")
        for again in (("switch", "-qf", "a"), ("clean", "-fdqx"), ("switch", "-q", "b")):
            x = sh(r, real, *again, check=False)
            if x.returncode:
                why.append(f"then git {again[0]}: {x.stderr.decode()[:200]}")
        if sh(r, real, "status", "--porcelain").stdout:
            why.append("not clean in the end")
        if why:
            print(f"BAD  interrupted, round {i}, {how.name}, exit {code}:", *why, flush=True)
            if cmd[0] != real:
                bad.append("interrupted")
    print(f"     {os.path.basename(cmd[0])} interrupted {rounds} times: {there} times on b, {missing} files missing")


def at_random(rng):
    """Any changes, and then from any to any."""
    for i in range(rounds):
        do = []
        # half of them only in files that are the same everywhere
        ours = [n for n in range(N) if n % 13 == 0 and n % 40 != 3 and n % 11] if rng.random() < .5 else range(N)
        for _ in range(rng.randrange(6)):
            n = rng.choice(ours)
            f = f"d{n % 40}/e{n % 7}/f{n}"
            do.append(rng.choice((f"echo {n} > {f}", f"rm -f {f}", f"touch {f}", f"chmod +x {f}", f"{real} add -A d{n % 40}", f"{real} checkout -q b -- new{n % 9}",
                                  f"mkdir -p new{n % 9}; echo {n} > new{n % 9}/g{n % 300}", f"echo {n} > d{n % 40}/mine{n}", f"rm -rf d{n % 40}", f"{real} rm -qf {f}",
                                  f"rm -f {f}; ln -s x {f}", f"{real} update-index --assume-unchanged {f}", f"{real} stash -q", f"{real} checkout -q b -- {f}")) + " || true")
        start = rng.choice(("a", "b", "few"))
        to = rng.choice([x for x in ("a", "b", "few", "far") if x != start])
        both(f"random {seed}/{i}: {start} to {to}: {'; '.join(do)}", [to], f"{real} switch -q {start}\nmkdir -p d1 new1\n" + "\n".join(do),
             first=f"{top}/{rng.choice(('first', 'first', 'first', 'odd'))}")


if os.listdir(top):
    raise SystemExit("not in a directory that isn't empty")
write(f"{top}/bin/git", GIT, 0o755)
os.mkdir(f"{top}/tmp")
make("first", False)
make("odd", True)
cases()
R = random.Random(seed)
interrupted(R, [real, "switch"])
interrupted(R, [tool])
at_random(R)
print(f"FAILED: {len(bad)}: {bad[:8]}" if bad else "passed")
sys.exit(bool(bad))
