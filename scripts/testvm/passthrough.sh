#!/usr/bin/env bash
# Passthrough of ignored files (DESIGN.md §12), in the test VM as root:
# coherence with pavod's view, the page cache afterwards, and adoption while
# open, across crashes. Uses pavo-ctl.sh (the crash test's disks).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
C=$here/pavo-ctl.sh
M=${MNT:-/mnt/pavo}
L=${LOWER:-/mnt/lower}
fail() { echo "passthrough: FAIL: $*" >&2; exit 1; }
stat_of() { getfattr --only-values -n trusted.pavo.debug.stats "$M" 2> /dev/null | tr ' ' '\n' | grep "^$1=" | cut -d= -f2; }
mnt() { "$C" mount --debug-hooks -o integrity=serve; }

"$C" fresh > /dev/null
mkdir -p "$L/.git"
printf '*.o\n' > "$L/.gitignore"
mnt

# 1. pavod's view while a passthrough writer is open: size, truncate, lseek,
#    a second open, mmap.
python3 - "$M" <<'PY' || fail "coherence"
import mmap, os, sys
m = sys.argv[1]
p = os.path.join(m, "a.o")
fd = os.open(p, os.O_CREAT | os.O_RDWR, 0o644)
os.write(fd, b"x" * 10000)
assert os.stat(p).st_size == 10000, os.stat(p).st_size
os.ftruncate(fd, 5000)
os.lseek(fd, 0, os.SEEK_END)
os.write(fd, b"y" * 100)
assert os.fstat(fd).st_size == 5100
os.pwrite(fd, b"z", 1 << 20)           # a hole, then data
assert os.lseek(fd, 8192, os.SEEK_DATA) == 1 << 20
fd2 = os.open(p, os.O_RDONLY)
assert os.pread(fd2, 10, 4995) == b"xxxxxyyyyy"
os.close(fd2)
mm = mmap.mmap(fd, 4096)
mm[0:4] = b"MMAP"
mm.flush()
mm.close()
os.close(fd)
with open(p, "rb") as f:
    d = f.read()
assert len(d) == (1 << 20) + 1 and d[:4] == b"MMAP" and d[5000:5100] == b"y" * 100 and d[-1:] == b"z"
PY
[[ $(stat_of pt_sessions) -ge 1 ]] || fail "no passthrough session"

# 2. Unlinked and renamed while open: the open file lives on.
python3 - "$M" <<'PY' || fail "unlink/rename while open"
import os, sys
m = sys.argv[1]
fd = os.open(os.path.join(m, "u.o"), os.O_CREAT | os.O_RDWR, 0o644)
os.write(fd, b"before")
os.unlink(os.path.join(m, "u.o"))
os.write(fd, b"after")
assert os.pread(fd, 100, 0) == b"beforeafter"
os.close(fd)
fd = os.open(os.path.join(m, "r.o"), os.O_CREAT | os.O_RDWR, 0o644)
os.write(fd, b"one")
os.rename(os.path.join(m, "r.o"), os.path.join(m, "r2.o"))
os.write(fd, b"two")
os.close(fd)
assert open(os.path.join(m, "r2.o"), "rb").read() == b"onetwo"
PY

# 3. The page cache after passthrough: an ignored file read through pavod
#    (unchanged, from the lower copy) fills it; passthrough then rewrites the
#    file; once evicted to staging it is read through pavod again, and must
#    not come from the stale cache (the passthrough open dropped it).
"$C" umount
printf "old-old-old\n" > "$L/c.o"
mnt
cat "$M/c.o" > /dev/null
# In place, not O_TRUNC: truncating would drop the cached pages anyway.
python3 -c "import os; fd = os.open('$M/c.o', os.O_WRONLY); os.pwrite(fd, b'new-new-new', 0); os.close(fd)"
# The writer's release reaches pavod asynchronously; until it does, the
# file is open and stays in RAM.
before=$(stat_of evicted)
for _ in $(seq 1 100); do
    setfattr -n trusted.pavo.debug.evict -v 1 "$M"
    [[ $(stat_of evicted) -gt $before ]] && break
    sleep 0.05
done
[[ $(stat_of evicted) -gt $before ]] || fail "c.o was never evicted"
[[ $(cat "$M/c.o") == new-new-new ]] || fail "stale page cache: $(cat "$M/c.o")"

# 4. Adopted while open: the rule stops ignoring the file while a writer has
#    it open by passthrough. What was fsynced survives a crash; after the
#    last close, so does the rest.
python3 - "$M" <<'PY' || fail "adoption while open"
import os, sys
m = sys.argv[1]
fd = os.open(os.path.join(m, "k.o"), os.O_CREAT | os.O_RDWR, 0o644)
os.write(fd, b"ignored-")
with open(os.path.join(m, ".gitignore"), "w") as f:
    f.write("")                          # *.o no longer ignored
os.write(fd, b"kept-")
os.fsync(fd)
open("/var/tmp/pt-k-fsynced", "wb").write(b"ignored-kept-")
os.write(fd, b"later")
os.fsync(fd)
os.close(fd)
PY
"$C" kill
mnt
[[ $(cat "$M/k.o") == ignored-kept-later ]] || fail "adopted file after a crash: '$(cat "$M/k.o" 2>&1)'"

python3 - "$M" <<'PY' || fail "adoption, close without fsync"
import os, sys
m = sys.argv[1]
with open(os.path.join(m, ".gitignore"), "w") as f:
    f.write("*.o\n")
fd = os.open(os.path.join(m, "j.o"), os.O_CREAT | os.O_RDWR, 0o644)
os.write(fd, b"j1-")
with open(os.path.join(m, ".gitignore"), "w") as f:
    f.write("")
os.write(fd, b"j2")
os.close(fd)                              # relogged at the last close
os.sync()
PY
sync -f "$M"
"$C" kill
mnt
[[ $(cat "$M/j.o") == j1-j2 ]] || fail "adopted file closed, then a crash: '$(cat "$M/j.o" 2>&1)'"

# 5. Clean unmount: the lower copies are exact.
"$C" check > /dev/null || fail "lower differs from the mount after a clean unmount"
echo "passthrough: all checks passed"
