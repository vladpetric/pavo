#!/bin/bash
# What the kernel module's RAM layer writes below at unmount, in a test VM as
# root: ignored files of every kind are the same in the next mount, and below
# without one. With RAM for all of them, and for few, so that most have their
# contents below already. And a spill that a crash cut short is cleaned up.
#   kmod-spill.sh
set -euo pipefail
D=$(mktemp -d ${KMOD_TMP:-/var/tmp}/kmod-spill.XXXX)
L=$D/lower M=$D/m
trap 'cd /; umount -q "$M" 2> /dev/null || true; umount -q "$L" 2> /dev/null || true; rm -rf --one-file-system "$D"' EXIT
later=$(cat /sys/module/pavofs/parameters/pavo_later 2> /dev/null || true)
trap 'echo "FAILED at line $LINENO: $BASH_COMMAND" >&2' ERR
mkdir "$L" "$M"; truncate -s 4G "$D/img"
printf '%s\n' '*.o' 'out/' > "$D/rules"
# all of a tree but ctimes, blocks, inode numbers and directories' sizes, and
# the root, where the spill has its directory for a while
state() {
    (cd "$1" && find . -path ./.pavo -prune -o -path ./lost+found -prune -o \( -name '*.o' -o -path '*/out*' \) -print0 | sort -z |
        tar --null --no-recursion -T - --numeric-owner --xattrs --xattrs-include='*' --xattrs-exclude=security.selinux --acls --format=posix \
            --pax-option=delete=atime,delete=ctime -c 2> /dev/null | sha256sum
     find . -path ./.pavo -prune -o -path ./lost+found -prune -o -path . -o -type d -printf '%p d %m %U:%G %T@\n' \
        -o -printf '%p %y %m %U:%G %s %n %l %T@\n' | sort)
}
for size in 2G 4M; do
    mkfs.ext4 -q -F "$D/img"; mount -o loop "$D/img" "$L"
    mkdir -p "$L/src/deep/er" "$L/lib"; echo tracked > "$L/src/a.c"
    mount -t pavofs -o "rules=$D/rules,size=$size" "$L" "$M"
    python3 - "$M" <<'PY'
import os, random, socket, sys
os.chdir(sys.argv[1]); r = random.Random(1)
def put(p, n):
    with open(p, "wb") as f: f.write(r.randbytes(n))
for d in ("src", "src/deep", "src/deep/er", "lib"):
    for i in range(150): put(f"{d}/{i}.o", r.choice((0, 1, 100, 5000, 70000)))
os.makedirs("out/x/y/z"); os.mkdir("out/empty"); os.mkdir("lib/dir.o")
for i in range(300): put(f"out/x/y/{i}", r.randrange(20000))
os.link("out/x/y/1", "out/x/y/z/link"); os.link("out/x/y/1", "lib/link.o"); os.link("lib/3.o", "src/3l.o")
os.symlink("../../a target", "out/x/sym"); os.symlink("t" * 3000, "lib/long.o"); os.mkfifo("out/fifo", 0o604)
os.mknod("out/dev", 0o20640, os.makedev(1, 3)); s = socket.socket(socket.AF_UNIX); s.bind("out/sock")
fd = os.open("out/sparse", os.O_CREAT | os.O_RDWR); os.pwrite(fd, b"end", 1 << 32); os.close(fd)
put("out/suid", 10); os.chown("out/suid", 7, 8); os.chmod("out/suid", 0o6711)
os.chmod("out/empty", 0o1770); os.chown("out/empty", 5, 6); os.chown("out/x/sym", 5, 6, follow_symlinks=False)
os.setxattr("out/suid", "user.x", b"\0y"); os.setxattr("out/x", "trusted.z", b"1" * 500)
put("out/new\nline *[", 5); put("lib/" + "n" * 253 + ".o", 5)
for p in ("out/x/y/5", "out/x/y", "out/x"): os.utime(p, ns=(10**18 + 1, 10**18 + 123456789))
PY
    setfacl -m u:4000:r "$M/out/x/y/7"; setfacl -d -m u:4000:rwx "$M/out/x"
    want=$(state "$M")
    [[ $(ls "$L") == $'lib\nlost+found\nsrc' && ! -e $L/src/1.o ]]
    df -h "$M" > /dev/null; umount "$M"
    got=$(state "$L")
    [[ $got == "$want" ]] || { echo "size=$size: not the same below" >&2; diff <(echo "$want") <(echo "$got") | head -20; exit 1; }
    [[ ! -e $L/.pavo ]]
    # the label that SELinux, if it's there, gives what's made in that place
    if [[ -e /sys/fs/selinux/enforce ]]; then
        touch -r "$L/src" "$D/when"; touch "$L/src/made"; label=$(stat -c %C "$L/src/1.o")
        [[ $label == "$(stat -c %C "$L/src/made")" ]] || { echo "size=$size: labelled $label"; exit 1; }
        rm "$L/src/made"; touch -r "$D/when" "$L/src"
    fi
    [[ $(du -k "$L/out/sparse" | cut -f1) -lt 100 ]]
    mount -t pavofs -o "rules=$D/rules,size=$size" "$L" "$M"
    [[ $(state "$M") == "$want" ]]
    sleep 0.1
    # and once more, with some of each replaced, over what's below now
    rm "$M/lib/5.o" "$M/out/x/y/6"; echo new > "$M/lib/5.o"; echo new > "$M/out/x/y/6"; [[ $later != Y ]] || sync -f "$M"; [[ ! -e $L/lib/5.o ]]
    want=$(state "$M"); umount "$M"; got=$(state "$L")
    [[ $got == "$want" ]] || { echo "size=$size: not the same the second time" >&2; diff <(echo "$want") <(echo "$got") | head -20; exit 1; }
    # one that a crash cut short, and an unmount that spills nothing
    mkdir -p "$L/.pavo/spill/1/2"; echo half > "$L/.pavo/spill/1/2/f"
    mount -t pavofs -o "rules=$D/rules,size=$size,nospill" "$L" "$M"; [[ ! -e $L/.pavo/spill ]]
    echo x > "$M/lib/gone.o"; umount "$M"; [[ ! -e $L/lib/gone.o && $(state "$L") == "$want" ]]
    # unmounted by its last user's end: one that's killed, in its directory
    mount -t pavofs -o "rules=$D/rules,size=$size" "$L" "$M"
    mkdir -p "$M/last.o/deep"; for i in {1..50}; do head -c 200000 /dev/urandom > "$M/last.o/deep/$i"; done
    want=$(state "$M"); (cd "$M/last.o/deep"; exec sleep 1000) & last=$!
    until [[ $(readlink "/proc/$last/cwd") == */deep ]]; do sleep 0.1; done
    umount -l "$M"; [[ ! -e $L/last.o ]]; kill -9 $last; wait $last || true
    [[ $(state "$L") == "$want" ]] || { echo "size=$size: not the same after its last user was killed" >&2; exit 1; }
    umount "$L"; e2fsck -fn "$D/img" > "$D/fsck" 2>&1 || { cat "$D/fsck"; exit 1; }
    echo "size=$size ok"
done
