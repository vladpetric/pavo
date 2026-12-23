#!/bin/bash
# What sharing files by content could gain (kernel/DESIGN.md), in the test VM,
# as root, on the scratch disk: the bench tree copied by data and by reflink, on
# XFS and ZFS; seconds for the copy, for the sync after, and MiB of disk used.
# Then a write of 4 KiB to each of 20,000 of the copies: what unsharing costs.
#   reflink.sh [REPS]
set -euo pipefail
S=${SCRATCH_DEV:-/dev/disk/by-id/virtio-pavoscratch}
W=/mnt/bench
src=/var/tmp/bench/src
if findmnt -S "$S" > /dev/null; then echo "reflink: $S is mounted" >&2; exit 1; fi
[[ -d $src ]] || { echo "reflink: bench.sh ops makes $src" >&2; exit 1; }
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.2f", b - a }'; }
used() {
    if [[ $fs == zfs ]]; then zpool sync pavobench; zpool list -Hp -o alloc pavobench | awk '{ printf "%d", $1 / 1048576 }'
    else df --output=used -B1M "$W" | tail -1 | tr -d ' '; fi
}
mkdir -p "$W"
echo "zfs_bclone_enabled: $(cat /sys/module/zfs/parameters/zfs_bclone_enabled 2> /dev/null || echo '?')"
echo -e "rep\tfs\thow\tcopy\tsync\tMiB\twrite\tsync"
for rep in $(seq 1 "${1:-3}"); do
    for fs in xfs zfs; do
        wipefs -qa "$S"
        case $fs in
            xfs) mkfs.xfs -q -f "$S"; mount "$S" "$W" ;;
            zfs) zpool create -f -m "$W" pavobench "$S" ;;
        esac
        cp -r "$src" "$W/src"; sync -f "$W"; used > /dev/null
        for how in never always; do
            sync -f "$W"; before=$(used)
            t=$(now); cp -r --reflink=$how "$W/src" "$W/$how"; c=$(since "$t")
            t=$(now); sync -f "$W"; s=$(since "$t")
            m=$(($(used) - before))
            t=$(now)
            python3 - "$W/$how" <<'PY'
import os, sys
n = 0
for d, dirs, files in os.walk(sys.argv[1]):
    dirs.sort()
    for f in sorted(files):
        p = os.path.join(d, f)
        if os.path.islink(p):
            continue
        fd = os.open(p, os.O_WRONLY); os.pwrite(fd, b"x" * 4096, 0); os.close(fd)
        n += 1
        if n == 20000:
            sys.exit()
PY
            u=$(since "$t"); t=$(now); sync -f "$W"
            echo -e "$rep\t$fs\t$how\t$c\t$s\t$m\t$u\t$(since "$t")"
        done
        case $fs in xfs) umount "$W" ;; zfs) zpool destroy pavobench ;; esac
    done
done
