#!/usr/bin/env python3
"""The kernel module, in a test VM as root: files made in a directory while it's
renamed between a path where they are ignored and one where they aren't. One made
at the second has to be below, whichever path it was made by.
    kmod-race.py [SECONDS]"""
import os, random, shutil, subprocess, sys, tempfile, threading, time

top = tempfile.mkdtemp(prefix="kmod-race.", dir=os.environ.get("KMOD_TMP", "/var/tmp"))
L, M = top + "/l", top + "/m"
os.mkdir(L); os.mkdir(M); os.makedirs(L + "/a/sub")
open(top + "/rules", "w").write("/a/**/*.t\n")
subprocess.run(["mount", "-t", "pavofs", "-o", f"rules={top}/rules", L, M], check=True)
end = time.time() + float(sys.argv[1] if len(sys.argv) > 1 else 20)
# a slow kernel has more time, for some rounds to end at each
last = end + 60 * (float(os.environ.get("KMOD_SLOW", 1)) - 1)
seen = {"a": 0, "b": 0}
wrong = []
try:
    d = os.open(M + "/a/sub", os.O_RDONLY)
    while not wrong and time.time() < (end if min(seen.values()) >= 5 else last):
        go, left = threading.Barrier(3), []

        def make(n):
            go.wait()
            # one that's in RAM keeps the directory where it is, so they go
            # at once, but for each thread's last
            for i in range(40):
                os.close(os.open(f"{n}.t", os.O_CREAT | os.O_WRONLY, dir_fd=d))
                if i < 39:
                    os.unlink(f"{n}.t", dir_fd=d)
                time.sleep(0.0001) # for it to be empty at times
            left.append(n)

        def move():
            go.wait()
            while len(left) < 2:
                for x, y in random.sample((("a", "b"), ("b", "a")), 1):
                    try:
                        os.rename(f"{M}/{x}", f"{M}/{y}")
                    except FileNotFoundError:
                        pass
                    except OSError as e:
                        assert e.errno == 18, e  # EXDEV: some are in RAM
        ts = [threading.Thread(target=make, args=(n,)) for n in range(2)] + [threading.Thread(target=move)]
        [t.start() for t in ts]; [t.join() for t in ts]
        at = "a" if os.path.exists(M + "/a") else "b"
        # and one more, made when nothing moves
        os.close(os.open("last.t", os.O_CREAT | os.O_WRONLY, dir_fd=d))
        os.fsync(d) # below after this, with -o later
        names = os.listdir(f"{M}/{at}/sub")
        seen[at] += 1
        below = set(os.listdir(f"{L}/{at}/sub"))
        if at == "b":
            wrong = [n for n in names if n not in below]
        elif "last.t" in below:
            wrong = ["last.t, ignored, is below"]
        assert len(names) == 3, names
        for n in names:
            os.unlink(n, dir_fd=d)
    os.close(d)
finally:
    subprocess.run(["umount", M], check=False)
    shutil.rmtree(top)
print(f"{seen['a']} rounds ended ignored, {seen['b']} not; wrong: {wrong[:5]}")
sys.exit(bool(wrong) or min(seen.values()) < 5)
