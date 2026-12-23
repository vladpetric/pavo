#!/bin/bash
# The kernel module's RAM layer (kernel/DESIGN.md step 2), in a test VM as root:
# which names go to RAM, and that a directory with names in both places acts as
# one. Stops at the first failure.
#   kmod-ram.sh
set -euo pipefail
D=$(mktemp -d /var/tmp/kmod-ram.XXXX)
L=$D/lower M=$D/m
cleanup() { cd /; umount -q "$M" 2> /dev/null || true; rm -rf --one-file-system "$D"; }
trap cleanup EXIT
trap 'echo "FAILED at line $LINENO: $BASH_COMMAND" >&2' ERR
mkdir "$L" "$M"
printf '%s\n' '*.o' 'out/' '/top/build/' '!keep.o' '=out/kept/tracked' > "$D/rules"
mkdir -p "$L/src/sub" "$L/out/kept" "$L/top"; echo old > "$L/src/below.o"
mount -t pavofs -o "rules=$D/rules" "$L" "$M"
cd "$M"
ram() { [[ -e $M/$1 && ! -e $L/$1 ]]; }
below() { [[ -e $M/$1 && -e $L/$1 ]]; }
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
rm src/below.o; echo y > src/below.o; ram src/below.o; [[ ! -e $L/src/below.o ]]
mkdir top/build; ram top/build; echo b > top/build/x.c; ram top/build/x.c
echo t > out/kept/tracked; below out/kept/tracked
echo t > out/kept/other; ram out/kept/other
ln -s a.c src/l.o; ram_link() { [[ -L $M/src/l.o && ! -L $L/src/l.o ]]; }; ram_link
mkdir src/dir.o; ram src/dir.o; mkfifo src/p.o; ram src/p.o

# one directory
[[ $(ls src | tr '\n' ' ') == "a.c a.o below.o dir.o keep.o l.o p.o sub " ]]
[[ $(ls -f src | sort | uniq -d) == "" ]]
[[ $(stat -c %h src) == 4 ]] # sub and dir.o
[[ $(find . -name '*.o' | wc -l) == 6 ]]
[[ $(find . -printf '%i\n' | sort | uniq -d) == "" ]] # no inode number twice
[[ $(stat -c %d src/a.o) == $(stat -c %d src/a.c) ]]
python3 - src/dir.o src <<'PY'
import os, sys
# readdir's inode numbers are stat's, ".." too; and a listing can go on from
# any place it was at
import ctypes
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
        assert ino == os.lstat(f"{d}/{name}").st_ino, (d, name, ino)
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
[[ -d d && -e d/x.o ]]; rm d/x.o; rmdir d; [[ ! -e $L/d ]]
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

# a full tmpfs: new files go below
cd /; umount "$M"; mount -t pavofs -o "rules=$D/rules,size=1M" "$L" "$M"; cd "$M"
head -c 1M /dev/zero > full.o 2> /dev/null || true; ram full.o
mkdir more; for i in $(seq 1000); do echo $i > more/$i.o; done
[[ $(ls more | wc -l) == 1000 && $(cat more/*.o | sort -n | tail -1) == 1000 ]]

# new rules
echo '*.c' > "$D/rules"; mount -o "remount,rules=$D/rules" "$M"
echo 1 > n.c; ram n.c; echo 1 > n.o; below n.o
echo ok
