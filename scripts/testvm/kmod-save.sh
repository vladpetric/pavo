#!/bin/bash
# What's in the kernel module's RAM layer made safe before an unmount, which
# can't fail, by one that can: a remount read-only, and umount.pavofs, which
# does that (kernel/tools, installed here for as long as this runs). In a test
# VM as root. Each with RAM for all the files, and for few.
#   kmod-save.sh UMOUNT.PAVOFS
set -euo pipefail
helper=$1
D=$(mktemp -d ${KMOD_TMP:-/var/tmp}/kmod-save.XXXX)
L=$D/l M=$D/m
had=$(readlink /sbin/umount.pavofs || true)
trap 'cd /; umount -i -q "$M" 2> /dev/null || true; umount -q "$L" 2> /dev/null || true; rm -rf --one-file-system "$D" /sbin/umount.pavofs; [ -z "$had" ] || ln -sf "$had" /sbin/umount.pavofs' EXIT
trap 'echo "FAILED at line $LINENO: $BASH_COMMAND" >&2' ERR
mkdir "$L" "$M"; printf '%s\n' '*.o' 'out/' > "$D/rules"
state() { (cd "$1"; find . -path ./.pavo -prune -o -path ./lost+found -prune -o -name 'ballast*' -prune -o -path . -o -type d -printf '%p d %m %T@\n' -o -printf '%p %y %m %U %s %n %l %T@\n' | sort
           find . -path ./.pavo -prune -o -path ./lost+found -prune -o -name 'ballast*' -prune -o -type f -print0 | sort -z | xargs -0 sha256sum | sha256sum); }
same() { diff <(echo "$want") <(state "$1") > "$D/diff" || { echo "$2: not the same" >&2; head "$D/diff" >&2; exit 1; }; }
start() { mount -t pavofs -o "rules=$D/rules,size=$size" "$L" "$M"; }
refused() { # WHAT COMMAND...: it has to fail, and say WHAT
    if "${@:2}" > "$D/said" 2>&1; then echo "$*: didn't fail" >&2; exit 1; fi
    grep -qi "$1" "$D/said" || { echo "$*: said $(< "$D/said")" >&2; exit 1; }
}
for size in 2G 4M; do
    truncate -s 0 "$D/img"; truncate -s 600M "$D/img"; mkfs.ext4 -q -F -m 0 "$D/img"; mount -o loop "$D/img" "$L"
    mkdir -p "$L/src/deep"; echo t > "$L/src/a.c"; start
    mkdir -p "$M/out/x/y"; for i in {1..60}; do head -c $((i * 9000)) /dev/urandom | tee "$M/src/$i.o" "$M/out/x/$i" > "$M/out/x/y/$i"; done
    ln "$M/out/x/1" "$M/out/x/y/link"; ln "$M/out/x/60" "$M/src/deep/link.o"; ln -s t "$M/out/sym"; want=$(state "$M")

    # read-only: all is there to be read, nothing can change, and it's below
    mount -o remount,ro "$M"; same "$M" "read-only"; refused read-only touch "$M/out/new"; [[ ! -e $L/out ]]
    umount "$M"; same "$L" "unmounted after it"; [[ ! -e $L/.pavo ]]

    # and back, and changed: twice, the last time from what the first one left
    start; for i in {1..60}; do head -c $((i * 9000)) /dev/urandom | tee "$M/src/new$i.o" > "$M/out/new$i"; done; want=$(state "$M")
    for i in 1 2; do
        mount -o remount,ro "$M"; [[ -e $L/.pavo/spill ]]; mount -o remount,rw "$M"; [[ ! -e $L/.pavo ]]; same "$M" "writable again"
        echo "$i" > "$M/src/new$i.o"; echo "$i" >> "$M/out/new60"; rm "$M/out/new5$i"; want=$(state "$M")
    done
    umount "$M"; same "$L" "changed after a remount"

    # the disk full: it says so, and everything is as it was
    install -D "$helper" "$D/umount.pavofs"; rm -f /sbin/umount.pavofs; mv "$D/umount.pavofs" /sbin/
    start; for i in {1..60}; do head -c 500000 /dev/urandom > "$M/out/last$i"; done; want=$(state "$M")
    fallocate -l $(($(df --output=avail -B1 "$L" | tail -1) - (1 << 20))) "$L/ballast" || true
    refused 'no room\|no space' mount -o remount,ro "$M"; same "$M" "refused, with room for some"; [[ ! -e $L/.pavo ]]
    dd if=/dev/zero of="$L/ballast2" bs=4k status=none 2> /dev/null || true
    refused 'no room\|no space' mount -o remount,ro "$M"; same "$M" "refused"; [[ ! -e $L/.pavo ]]; echo w > "$M/out/last1"; want=$(state "$M")
    refused 'would be lost' umount "$M"; mountpoint -q "$M"; same "$M" "umount refused"
    rm "$L"/ballast*; umount "$M"; same "$L" "with room again"

    # somebody in it: it's busy, and still writable; and with -l it goes when they do
    start; echo x > "$M/out/b"; want=$(state "$M")
    (cd "$M/out"; exec sleep 1000) & s=$!; until [[ $(readlink /proc/$s/cwd) == */out ]]; do sleep 0.1; done
    refused busy umount "$M"; echo y > "$M/out/b"; want=$(state "$M")
    exec 7> "$M/out/open"; refused busy umount "$M"; echo z >&7; exec 7>&-; want=$(state "$M")
    umount -l "$M"; kill $s; wait $s 2> /dev/null || true; same "$L" "after umount -l"
    rm /sbin/umount.pavofs

    # killed while it saves many: nothing has changed, and it can again
    start; python3 - "$M/out/many" <<'PY'
import os, sys
for d in range(20):
    os.makedirs(f"{sys.argv[1]}/{d}")
    for i in range(1000):
        with open(f"{sys.argv[1]}/{d}/{i}", "wb") as f: f.write(b"%d %d " % (d, i) * (i % 700))
PY
    want=$(state "$M")
    mount -i -o remount,ro "$M" & s=$! # the helper would go on without its parent
    until [[ -e $L/.pavo/spill ]] || ! kill -0 $s 2> /dev/null; do :; done
    kill -9 $s 2> /dev/null || true; rc=0; wait $s 2> /dev/null || rc=$?
    [[ $rc = 137 ]] || { echo "killed too late: $rc" >&2; exit 1; }
    [[ ! -e $L/.pavo ]]; echo w > "$M/out/many/w"; rm "$M/out/many/w"; touch -d @1 "$M/out/many"; want=$(state "$M")
    umount "$M"; same "$L" "saved after one that was killed"; rm -r "$L/out"

    # the disk full in the middle of files, in an unmount that can't be refused:
    # some are lost, and those there are whole. Without delayed allocation, with
    # which ext4 itself leaves zeros in files then
    umount "$L"; mount -o loop,nodelalloc "$D/img" "$L"; start
    mkdir -p "$M/out/deep"; for i in {1..40}; do head -c $((3000000 + i)) /dev/urandom | tee "$M/src/part$i.o" > "$M/out/deep/$i"; done
    sums=$(cd "$M"; sha256sum src/part*.o out/deep/*)
    fallocate -l $(($(df --output=avail -B1 "$L" | tail -1) - (50 << 20))) "$L/ballast"
    umount -i "$M"; [[ ! -e $L/.pavo ]]; there=0
    while read -r sum file; do
        [[ -e $L/$file ]] || continue
        there=$((there + 1)); [[ $(sha256sum < "$L/$file") == "$sum "* ]] || { echo "$file: part of it, on a full disk" >&2; exit 1; }
    done <<< "$sums"
    # with little RAM they're below already, but for their names
    [[ $there -gt 0 && ( $there -lt 80 || $size = 4M ) ]] || { echo "$there of 80 there, on a full disk" >&2; exit 1; }
    umount "$L"; e2fsck -fn "$D/img" > "$D/fsck" 2>&1 || { cat "$D/fsck"; exit 1; }
    echo "size=$size ok"
done
