#!/bin/bash
# The kernel module's RAM layer (kernel/DESIGN.md step 2), in a test VM as root:
# which names go to RAM, and that a directory with names in both places acts as
# one. Stops at the first failure.
#   kmod-ram.sh
set -euo pipefail
D=$(mktemp -d ${KMOD_TMP:-/var/tmp}/kmod-ram.XXXX)
L=$D/lower M=$D/m
cleanup() { cd /; umount -q "$M" 2> /dev/null || true; umount -q "$L" 2> /dev/null || true; rm -rf --one-file-system "$D"; }
trap cleanup EXIT
trap 'echo "FAILED at line $LINENO: $BASH_COMMAND" >&2' ERR
mkdir "$L" "$M"
truncate -s 2G "$D/img"; mkfs.ext4 -q -E lazy_itable_init=0,lazy_journal_init=0 "$D/img"; mount -o loop "$D/img" "$L"
printf '%s\n' '*.o' 'out/' '/top/build/' '!keep.o' '=out/kept/tracked' > "$D/rules"
mkdir -p "$L/src/sub" "$L/out/kept" "$L/top"; echo old > "$L/src/below.o"
mount -t pavofs -o "rules=$D/rules" "$L" "$M"
cd "$M"
# with -o later (or pavo_later=1), what's below is what it is after a sync
export later; later=$(cat /sys/module/pavofs/parameters/pavo_later 2> /dev/null || true)
settled() { [[ $later != Y ]] || sync -f "$M"; }
ram() { settled; [[ -e $M/$1 && ! -e $L/$1 ]]; }
below() { settled; [[ -e $M/$1 && -e $L/$1 ]]; }
xdev() { # rename(2) itself: mv would copy
    python3 -c 'import errno, os, sys
try: os.rename(*sys.argv[1:])
except OSError as e: sys.exit(e.errno != errno.EXDEV)
sys.exit(1)' "$1" "$2"
}

# where names go
echo c > src/a.c; below src/a.c
echo o > src/a.o; ram src/a.o
echo k > src/keep.o; below src/keep.o
echo x > src/below.o; below src/below.o; [[ $(< "$L/src/below.o") == x ]]
rm src/below.o; echo y > src/below.o; ram src/below.o; settled; [[ ! -e $L/src/below.o ]]
mkdir top/build; ram top/build; echo b > top/build/x.c; ram top/build/x.c
echo t > out/kept/tracked; below out/kept/tracked
echo t > out/kept/other; ram out/kept/other
ln -s a.c src/l.o; ram_link() { settled; [[ -L $M/src/l.o && ! -L $L/src/l.o ]]; }; ram_link
mkdir src/dir.o; ram src/dir.o; mkfifo src/p.o; ram src/p.o

# a whiteout can't be left by a file that leaves RAM: it has to say so
echo w > src/w.o; python3 -c 'import ctypes, errno, sys
c = ctypes.CDLL(None, use_errno=True); r = c.renameat2(-100, b"src/w.o", -100, b"src/w.c", 4)
sys.exit(r == 0 or ctypes.get_errno() != errno.EXDEV)'
[[ $(< src/w.o) == w && ! -e src/w.c ]]; rm src/w.o

# one directory
[[ $(ls src | tr '\n' ' ') == "a.c a.o below.o dir.o keep.o l.o p.o sub " ]]
[[ $(ls -f src | sort | uniq -d) == "" ]]
[[ $(stat -c %h src) == 4 ]] # sub and dir.o
[[ $(find . -name '*.o' | wc -l) == 6 ]]
[[ $(find . -printf '%i\n' | sort | uniq -d) == "" ]] # no inode number twice
[[ $(stat -c %d src/a.o) == $(stat -c %d src/a.c) ]]
head -c 9000 /dev/zero > src/9k.o; [[ $(stat -c %o src/9k.o) == $(stat -c %o src/a.c) ]]; rm src/9k.o # what programs make their buffers of
python3 - src/dir.o src <<'PY'
import os, sys
# readdir's inode numbers are stat's, ".." too; and a listing can go on from
# any place it was at
import ctypes, stat
later = os.environ["later"] == "Y"
libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
def entries(fd, size):
    buf = ctypes.create_string_buffer(size)
    n = libc.syscall(217, fd, buf, size)
    if n < 0: raise OSError(ctypes.get_errno(), "getdents64")
    at, out = 0, []
    while at < n:
        ino = int.from_bytes(buf[at:at + 8], "little")
        off = int.from_bytes(buf[at + 8:at + 16], "little", signed=True)
        ln = int.from_bytes(buf[at + 16:at + 18], "little")
        out.append((buf[at + 19:at + ln].split(b"\0")[0].decode(), ino, off))
        at += ln
    return out
libc.lseek.restype = ctypes.c_long
libc.lseek.argtypes = [ctypes.c_int, ctypes.c_long, ctypes.c_int]
for d in sys.argv[1:]:
    fd = os.open(d, os.O_RDONLY)
    whole = []
    while got := entries(fd, 64): whole += got # one or two at a time
    for name, ino, off in whole:
        st = os.lstat(f"{d}/{name}")
        # with -o later, a file has the number it had in RAM, and its name ext4's
        if later and stat.S_ISREG(st.st_mode) and ino < 1 << 62 <= st.st_ino: continue
        assert ino == st.st_ino, (d, name, ino)
    for i, (name, ino, off) in enumerate(whole):
        assert libc.lseek(fd, off, 0) == off, (d, name, off)
        rest = []
        while got := entries(fd, 4096): rest += got
        assert [e[0] for e in rest] == [e[0] for e in whole[i + 1:]], (d, name, rest)
PY
touch -d 2001-01-01 src; [[ $(stat -c %Y src) == $(date -d 2001-01-01 +%s) ]]
echo n > src/new.o; [[ $(stat -c %Y src) -gt 1700000000 ]] # as ext4's would be

# removal
if rmdir top/build 2> /dev/null; then false; fi
rm top/build/x.c; rmdir top/build; [[ ! -e top/build ]]
mkdir d; echo 1 > d/x.o
if rmdir d 2> /dev/null; then false; fi # its only file is in RAM
[[ -d d && -e d/x.o ]]; rm d/x.o; rmdir d; settled; [[ ! -e $L/d ]]
mkdir d; echo 1 > d/x.o; rm -r d

# rename
mv src/a.o src/b.o; ram src/b.o
mv src/b.o top/b.o; ram top/b.o; [[ $(< top/b.o) == o ]]
mv src/a.c src/a2.o; below src/a2.o                    # below stays there
mv top/b.o src/a2.o; ram src/a2.o; [[ $(< src/a2.o) == o ]] # over one below
mv src/keep.o src/a2.o; below src/a2.o; [[ $(< src/a2.o) == k ]] # over one in RAM
[[ $(ls src | grep -c '^a2.o$') == 1 ]]
mv src moved; ram moved/new.o; [[ $(< moved/new.o) == n ]] # with what's in RAM
mkdir e; mkdir f; echo 1 > f/x.o
xdev() { python3 -c 'import errno, os, sys
try: os.rename(*sys.argv[1:])
except OSError as e: sys.exit(e.errno != errno.'"${3:-EXDEV}"')
sys.exit(1)' "$1" "$2"; }
xdev e f ENOTEMPTY                                     # not empty, in RAM
rm f/x.o; mv -T e f; [[ ! -e e ]]
mkdir out/kept/new; ram out/kept/new; xdev out/kept/new plain
echo 1 > out/kept/other; xdev out plain                # other would be tracked
mv out/kept/tracked moved/t; below moved/t

# out of RAM, by a rename to a name that is tracked
python3 - moved <<'PY'
import os, sys
os.chdir(sys.argv[1])
def check(what, ok):
    if not ok: sys.exit(f"settle: {what}")
for over in (None, "below", "ram"):
    if over: open("final.c" if over == "below" else "final2.c", "w").write("old")
    name = "final2.c" if over == "ram" else "final.c"
    fd = os.open("t.o", os.O_CREAT | os.O_RDWR, 0o640); os.write(fd, b"one"); os.setxattr("t.o", "user.k", b"v")
    r = os.open("t.o", os.O_RDONLY)
    old = os.open(name, os.O_RDONLY) if over else None
    os.rename("t.o", name)
    check("old name", not os.path.exists("t.o"))
    os.write(fd, b"two") # goes on being written, by who had it open
    check("contents", open(name).read() == "onetwo" and os.pread(r, 9, 0) == b"onetwo")
    a, b = os.fstat(fd), os.stat(name)
    check("one file", (a.st_ino, a.st_nlink, a.st_mode, a.st_size) == (b.st_ino, 1, 0o100640, 6))
    check("xattr", os.getxattr(name, "user.k") == b"v")
    if old: check("what it replaced", os.pread(old, 9, 0) == b"old")
    os.link(name, "l.c"); check("a link", os.fstat(fd).st_nlink == 2 and os.stat("l.c").st_ino == b.st_ino)
    os.write(fd, b"3"); check("through it", open("l.c").read() == "onetwo3"); os.unlink("l.c")
    check("listed once", os.listdir().count(name) == 1)
    os.unlink(name); check("deleted", os.fstat(fd).st_nlink == 0)
open("a.o", "w").write("1"); os.link("a.o", "b.o")
try: os.rename("a.o", "a.c"); check("one of two names moved", False)
except OSError as e: check("EXDEV", e.errno == 18)
os.unlink("a.o"); os.rename("b.o", "stay.c")
PY
below moved/stay.c; [[ $(< "$L/moved/stay.c") == 1 ]]
echo 3 > 'moved/z.o'; mv moved/z.o moved/stay.c; settled; [[ $(< "$L/moved/stay.c") == 3 ]]; ! ls -A "$L/moved" | grep pavo

# links, owners
ln moved/new.o moved/new2.o; ram moved/new2.o; [[ $(stat -c %h moved/new.o) == 2 ]]
if ln moved/new.o moved/new.c 2> /dev/null; then false; fi
ln moved/t moved/t.o; below moved/t.o
mkdir -m 777 g; chgrp 1234 g; chmod g+s g
setpriv --reuid 4000 --regid 4000 --clear-groups sh -c 'echo 1 > g/x.o; echo 1 > g/x.c'
[[ $(stat -c %u:%g:%a g/x.o) == $(stat -c %u:%g:%a g/x.c) && $(stat -c %g g/x.o) == 1234 ]]
chgrp 1235 g; setpriv --reuid 4000 --regid 4000 --clear-groups sh -c 'echo 1 > g/y.o'; [[ $(stat -c %g g/y.o) == 1235 ]]
setfacl -d -m u:4001:rwx g; echo 1 > g/z.o; echo 1 > g/z.c
[[ $(getfacl -cE g/z.o) == $(getfacl -cE g/z.c) ]]
mkdir -m 755 h; echo 1 > h/x.o
if setpriv --reuid 4000 --regid 4000 --clear-groups sh -c 'echo 1 > h/y.o' 2> /dev/null; then false; fi

# a full tmpfs: contents go below, names stay
cd /; umount "$M"; mount -t pavofs -o "rules=$D/rules,size=1M" "$L" "$M"; cd "$M"
below_used() { sync -f "$L"; df --output=used -B1K "$L" | tail -1; }
before=$(below_used)
mkdir more; for i in $(seq 1000); do echo $i > more/$i.o; done
[[ $(ls more | wc -l) == 1000 && $(cat more/*.o | sort -n | tail -1) == 1000 ]]; ram more/1000.o
python3 - out/big <<'PY'
import ctypes, mmap, os, sys, threading
p = sys.argv[1]
def check(what, ok):
    if not ok: sys.exit(f"overflow: {what}")
# a file that grows out of RAM while it's read, mapped, and has all a file can
fd = os.open(p, os.O_CREAT | os.O_RDWR, 0o600)
os.write(fd, b"start"); os.fchmod(fd, 0o4751); os.fchown(fd, 4000, 4001)
os.setxattr(p, "user.a", b"1"); os.setxattr(p, "trusted.b", b"2")
ino = os.fstat(fd).st_ino
early = os.open(p, os.O_RDONLY)
view = mmap.mmap(early, 5, prot=mmap.PROT_READ)
block = bytes(range(256)) * 256
bad, stop = [], threading.Event()
def reader():
    while not stop.is_set():
        got = os.pread(early, 5, 0)
        if got != b"start": bad.append(got)
        end = os.fstat(early).st_size
        # a write can be seen half done; before the first is, there's the hole
        if end >= 131072:
            got = os.pread(early, 65536, end - 65536)
            if got != block: bad.append((end, len(got), got[:4], got[-4:]))
ts = [threading.Thread(target=reader) for _ in range(4)]
for t in ts: t.start()
os.lseek(fd, 65536, 0) # a hole first
for i in range(320): check("short write", os.write(fd, block) == len(block)) # 20 MiB
stop.set()
for t in ts: t.join()
check(f"a reader saw {bad[:3]}", not bad)
st = os.fstat(fd)
check("size", st.st_size == 65536 * 321); check("inode number", st.st_ino == ino == os.stat(p).st_ino)
check("links", st.st_nlink == 1); check("owner", (st.st_uid, st.st_gid) == (4000, 4001))
check("xattrs", os.getxattr(p, "user.a") == b"1" and os.getxattr(p, "trusted.b") == b"2")
check("mapping", view[:] == b"start")
check("hole", os.pread(fd, 65536, 0) == b"start" + bytes(65531))
check("hole stays one", st.st_blocks * 512 < st.st_size - 32768)
for i in range(1, 321): check(f"block {i}", os.pread(early, 65536, i * 65536) == block)
os.fsync(fd); os.link(p, p + "2"); check("a link", os.stat(p + "2").st_nlink == 2); os.unlink(p + "2")
os.rename(p, p + "3"); check("renamed", open(p + "3", "rb").read(5) == b"start"); os.rename(p + "3", p)
os.truncate(p, 7); check("truncated", os.fstat(early).st_size == 7)
# our inodes dropped from memory don't take the contents with them
os.lseek(fd, 0, 0); os.write(fd, block * 40); os.close(fd); os.close(early); view.close()
for i in range(3): open("/proc/sys/vm/drop_caches", "w").write("3")
check("contents after memory was reclaimed", open(p, "rb").read() == block * 40 and os.stat(p).st_ino == ino)
# one write bigger than all of it, a fallocate, a copy, and a shared mapping
fd2 = os.open(p + ".one", os.O_CREAT | os.O_RDWR | os.O_APPEND)
check("one write", os.write(fd2, block * 64) == 4 << 20 and os.pread(fd2, 65536, 4128768) == block)
fd3 = os.open(p + ".fa", os.O_CREAT | os.O_RDWR); os.posix_fallocate(fd3, 0, 4 << 20)
fd4 = os.open(p + ".cp", os.O_CREAT | os.O_RDWR); n = 0
while n < 4 << 20: n += os.copy_file_range(fd2, fd4, (4 << 20) - n, n, n)
check("copy", os.pread(fd4, 4 << 20, 0) == block * 64)
fd5 = os.open(p + ".mm", os.O_CREAT | os.O_RDWR); os.ftruncate(fd5, 4 << 20)
m = mmap.mmap(fd5, 4 << 20); m[:] = block * 64; m.flush()
check("mapped", os.pread(fd5, 4 << 20, 0) == block * 64)
PY
! ls -A "$L" | grep -v '^\(src\|moved\|top\|out\|f\|g\|h\|more\|lost+found\)$' # nothing with a name
python3 - <<'PY'
import os
os.system("truncate -s 0 out/big*") # what's deleted or cut is freed below too
PY
rm more/*.o
[[ $(($(below_used) - before)) -lt 2048 ]]
echo again > more/a.o; ram more/a.o

# one limit for all mounts; one that goes takes its own files only
cd /; umount "$M"; mkdir "$D/l2" "$D/m2"
mount -t pavofs -o "rules=$D/rules,size=64M" "$L" "$M"; mount -t pavofs -o "rules=$D/rules,nospill" "$D/l2" "$D/m2"
if mount -t pavofs -o "rules=$D/rules,size=65M" "$D" "$D/m2" 2> /dev/null; then echo "two limits"; false; fi
shmem() { awk '/^Shmem:/ { print int($2 / 1024) }' /proc/meminfo; }
was=$(shmem); mkdir -p "$M/out" "$D/m2/out/deep/er"
head -c 40M /dev/urandom > "$D/m2/out/deep/er/a"; echo mine > "$M/out/mine"
[[ $(($(shmem) - was)) -ge 38 ]]
used=$(below_used); head -c 40M /dev/urandom > "$M/out/b" # no room for both in 64
[[ $(($(below_used) - used)) -gt 38000 && $(($(shmem) - was)) -lt 66 ]]
umount "$D/m2"; [[ $(($(shmem) - was)) -lt 4 ]] # freed, though the store stays
[[ $(< "$M/out/mine") == mine ]]; head -c 50M /dev/zero > "$M/out/c"; [[ $(($(shmem) - was)) -ge 48 ]]
rm -r "$M/out"; cd "$M"

# new rules
echo '*.c' > "$D/rules"; mount -o "remount,rules=$D/rules" "$M"
echo 1 > n.c; ram n.c; echo 1 > n.o; below n.o
echo ok
