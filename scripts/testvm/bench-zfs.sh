#!/usr/bin/env bash
# Runs inside the test VM, as root: bench.sh's build and checkout benchmarks
# over a ZFS lower, native and with PAVO builds, interleaved.
#   bench-zfs.sh SRC REPS BUILD...
# SRC is a tree bench.sh set up (setup and checkout-setup); its .git is copied
# to a fresh pool on the default lower disk. BUILD names a frozen build under
# /opt/pavo-BUILD-bin. Results: one line per run, as bench.sh prints them,
# after the build's name.
set -euo pipefail
src=$1 reps=$2
shift 2
here=$(cd "$(dirname "$0")" && pwd)
export LOWER=/mnt/lower MNT=/mnt/pavo
pool=pavobz
grep -qx 5 /sys/module/zfs/parameters/zfs_txg_timeout || { echo "zfs_txg_timeout is not its default, 5 s" >&2; exit 1; }
if mountpoint -q "$LOWER"; then echo "$LOWER is in use" >&2; exit 1; fi

mkdir -p "$LOWER" "$MNT"
zpool create -f -o ashift=12 -o cachefile=none -O mountpoint="$LOWER" -O xattr=sa -O acltype=posix -O atime=off \
    -O compression=lz4 -O dnodesize=auto "$pool" /dev/disk/by-id/virtio-pavotest
trap 'cd /; umount "$MNT" 2>/dev/null; sleep 5; zpool destroy -f "$pool"' EXIT
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
cp -a "$src/.git" "$LOWER/.git"
git -C "$LOWER" checkout -q -f old
git -C "$LOWER" reset -q --hard
echo "tree: $(git -C "$LOWER" ls-files | wc -l) files, $(git -C "$LOWER" status --short | wc -l) changed"
PATH=/opt/pavo-$1-bin:$PATH pavo format-log /dev/disk/by-id/virtio-pavolog --size 1G

for rep in $(seq 1 "$reps"); do
    for b in native "$@"; do
        arm=pavo-serve p=$PATH
        if [[ $b == native ]]; then arm=native; else p=/opt/pavo-$b-bin:$PATH; fi
        for what in run checkout; do
            zpool sync "$pool"
            line=$(PATH=$p ARMS=$arm "$here/bench.sh" "$what" 1 | tail -1)
            printf '%s\t%s\t%s\t%s\n' "$rep" "$b" "$what" "$(cut -f3- <<< "$line")"
        done
    done
done
echo done
