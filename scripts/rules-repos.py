#!/usr/bin/env python3
"""Tables of ignored names of directories with git repositories in them, side by
side and in each other, against git: random ones, with every path in them put to
`git check-ignore` in the repository that it's in. And then changed at random:
what's made by the changes alone has to be what's made anew.
    rules-repos.py [ROUNDS] [SEED]          kernel/tests/rules has to be built"""
import importlib.util, os, random, shutil, subprocess, sys, tempfile

here = os.path.dirname(os.path.abspath(__file__)); rounds, seed = [int(a) for a in sys.argv[1:] + ["40", "1"][len(sys.argv) - 1:]]
spec = importlib.util.spec_from_file_location("ignore_rules", here + "/testvm/ignore-rules.py"); ir = importlib.util.module_from_spec(spec); spec.loader.exec_module(ir)
check = os.environ.get("RULES_CHECK", here + "/../kernel/tests/rules/target/release/rules-check")
home = tempfile.mkdtemp(prefix="rules-repos."); os.environ.update(HOME=home, GIT_CONFIG_NOSYSTEM="1"); os.environ.pop("XDG_CONFIG_HOME", None); T = home + "/t"
os.makedirs(home + "/.config/git"); open(home + "/.config/git/ignore", "w").write("*.user\n")
open(home + "/.gitconfig", "w").write("[user]\nname=x\nemail=x@x\n[protocol \"file\"]\nallow=always\n")
r = random.Random(seed); names = ["a", "b", "out", "we[ird", "x y", "@at", "=eq", "v*", "a-b", "é"]; exts = [".o", ".c", ".user", ".t"]
patterns = ["*.o", "out/", "/a", "!*.o", "b/*.c", "**/a/*.t", "/x y/", "*.c", "!keep*", "=eq", "@at", "/a/b", "a/b/", "*", "!*/", "\\@at/", "# c", "v\\*"]

def git(at, *a, **k): return subprocess.run(["git", "-C", at, *a], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **k).stdout
def put(p, text=""): open(p, "w").write(text)
def rules(): return "".join(r.choice(patterns) + "\n" for _ in range(r.randrange(1, 5)))
def dirs(): return [d for d, ds, _ in os.walk(T) if ".git" not in d.split("/")]
def files(): return [f"{d}/{f}" for d in dirs() for f in os.listdir(d) if os.path.isfile(f"{d}/{f}") and f not in (".git", ".gitignore")]
def is_repo(d):
    p = subprocess.run(["git", "-C", d, "rev-parse", "--show-prefix"], capture_output=True, text=True); return p.returncode == 0 and p.stdout == "\n"
def own(d):
    """The directory of the repository D is in, by .git alone; None if in none."""
    while d.startswith(T):
        if os.path.lexists(d + "/.git"): return d
        d = os.path.dirname(d)
    return None

def step():
    """One change; the paths the module would tell of."""
    what = r.random(); d = r.choice(dirs()); rel = lambda p: os.path.relpath(p, T); fs = files(); R = own(d)
    if what < .2: p = f"{d}/{r.choice(names)}"; os.makedirs(p, exist_ok=True) if not os.path.isfile(p) else None; return []
    if what < .45: put(f"{d}/{r.choice(['', 'keep'])}{r.choice(names)}{r.choice(exts)}"); return []
    if what < .6: put(d + "/.gitignore", rules()); return [rel(d + "/.gitignore")]
    if what < .63 and os.path.exists(d + "/.gitignore"): os.unlink(d + "/.gitignore"); return [rel(d + "/.gitignore")]
    if what < .7 and not os.path.lexists(d + "/.git"): git(d, "init", "-q"); return [rel(d + "/.git"), rel(d + "/.git/config")]
    if what < .72 and not os.path.lexists(d + "/.git"): r.choice([lambda: os.mkdir(d + "/.git"), lambda: put(d + "/.git", "gitdir: nowhere\n")])(); return [rel(d + "/.git")]
    if what < .75 and R: shutil.rmtree(R + "/.git") if os.path.isdir(R + "/.git") else os.unlink(R + "/.git"); return [rel(R + "/.git")]
    if what < .85 and R and fs and is_repo(R):
        mine = [f for f in fs if own(os.path.dirname(f)) == R]
        if mine: git(R, "add", "-f", r.choice(mine)); return [rel(R + "/.git/index")]
    if what < .88 and R and os.path.isdir(R + "/.git/info"): put(R + "/.git/info/exclude", rules()); return [rel(R + "/.git/info/exclude")]
    if what < .91 and R and is_repo(R) and os.path.isdir(R + "/.git"):
        to = f"{r.choice(dirs())}/w{r.randrange(10**6)}"; git(R, "commit", "-q", "--allow-empty", "-m", "x"); git(R, "worktree", "add", "-q", "-f", "--detach", to)
        # what's checked out may be a .gitignore, or more
        return [rel(R + "/.git/index"), rel(to + "/.git"), rel(to)]
    if d != T:
        to = f"{r.choice(dirs())}/{r.choice(names)}{r.randrange(100)}"
        if not to.startswith(d + "/") and not os.path.lexists(to): os.rename(d, to); return [rel(d), rel(to)]
    return []

asked = ignored = tables = nested = moves = differ = 0
try:
    for n in range(rounds):
        os.mkdir(T)
        if r.random() < .5: git(T, "init", "-q")
        for _ in range(60): step()
        tree = ir.Tree(T)
        for k in range(25):
            ps = [p for _ in range(r.randrange(1, 4)) for p in step()]; tree.changed({os.fsencode("" if p == "." else p) for p in ps})
            got, want = tree.table(), ir.Tree(T).table(); tables += 1
            assert got == want, (n, k, ps, got.decode(), want.decode())
            # a directory's rename in one repository: the module does with the table it has
            d = r.choice(dirs()); to = f"{r.choice(dirs())}/{r.choice(names)}{r.randrange(100)}"; R = own(os.path.dirname(d))
            if d == T or not R or not is_repo(R) or own(os.path.dirname(to)) != R or to.startswith(d + "/") or os.path.lexists(to) or any(os.path.lexists(p + "/.git") for p, _, _ in os.walk(d)): continue
            a, b = os.path.relpath(d, T), os.path.relpath(to, T); open(home + "/was", "wb").write(got); open(home + "/moved", "wb").write(subprocess.run([check, "--moved", home + "/was", a, b], capture_output=True, check=True).stdout)
            os.rename(d, to); tree.changed({os.fsencode(a), os.fsencode(b)}); open(home + "/now", "wb").write(tree.table())
            asks = "".join(f"{b}/{p}{e}\0" for p in ("", *(os.path.relpath(p, to) + "/" for p, _, _ in os.walk(to))) for e in ("a", "a/", "out/", "x y/", "b/x.c", *(n + e for n in ("keep", "a") for e in exts))).encode()
            says = [subprocess.run([check, "--table", f"{home}/{t}"], input=asks, capture_output=True, check=True).stdout for t in ("moved", "now", "was")]
            assert says[0] == says[1], (n, k, a, b, open(home + "/was").read(), open(home + "/moved").read(), open(home + "/now").read()); moves += 1; differ += says[1] != says[2]
        # by git, in each file's own repository; one that isn't yet has nothing ignored
        fs, table = files(), T + ".table"; ds = [d for d in dirs() if d != T]; open(table, "wb").write(tree.table()); wants = {}; tracked = set()
        for R in {own(d) for d in dirs()} - {None}:
            nested += own(os.path.dirname(R)) is not None
            if not is_repo(R): continue
            mine = [p for p in fs + ds if own(os.path.dirname(p)) == R]
            tracked |= {f"{R}/{p}" for p in git(R, "ls-files", "-z").decode().split("\0") if p}
            if mine:
                out = subprocess.run(["git", "-C", R, "check-ignore", "-z", "--stdin", "--no-index"], input="\0".join(os.path.relpath(p, R) for p in mine).encode(), capture_output=True).stdout.decode()
                wants.update({f"{R}/{p}": 1 for p in out.split("\0") if p})
        repos = {os.path.normpath(f"{T}/{os.fsdecode(a)}") for a in tree.repos}
        # tracked, a repository, or a directory with one of those in it: isn't
        kept = tracked | repos; kept |= {p[:i] for p in kept for i, c in enumerate(p) if c == "/"}
        asks = "".join(os.path.relpath(p, T) + ("/" if os.path.isdir(p) else "") + "\0" for p in fs + ds).encode()
        ours = {f"{T}/{p.rstrip('/')}" for p in subprocess.run([check, "--table", table], input=asks, capture_output=True, check=True).stdout.decode().split("\0") if p}
        want = {p for p in wants if p not in kept}
        assert ours == want, (n, "only ours", sorted(ours - want), "only git's", sorted(want - ours), open(table).read())
        asked += len(fs + ds); ignored += len(want); shutil.rmtree(T)
    print(f"{asked} paths, {ignored} ignored; {nested} repositories in others; {tables} tables by changes; {moves} renames, {differ} with rules that went along: ok")
finally: shutil.rmtree(home, ignore_errors=True)
