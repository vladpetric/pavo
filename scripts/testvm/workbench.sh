#!/usr/bin/env bash
# workloads.sh's builds, GCC, KDE Plasma and LLVM, compared on file systems: in the
# test VM as root, with nothing else running.
#   workbench.sh gcc|kde|llvm [REPS]     results to /var/tmp/bench/SET[-cached].tsv
# Every arm gets a new filesystem on $DEV with a copy of the work tree $TREE (made
# by `workloads.sh tree`; its sources only), cold, and builds it. ARMS: ext4, xfs,
# zfs, pavo (over ext4), pavo@SIZE (with that much RAM for files), pavo-xfs (over
# XFS), pavo-noshare (nothing stored once). TRACE=1: with every call's latency, in
# metrics/SET-ARM-REP-traced.json; slower. CACHE=DIR: with vcache, on a copy of that filled cache, on the arm's
# filesystem but not in PAVO. What's built is checked, before the unmount and, by
# its files' hashes against the first arm's, after it. Each build's I/O is in
# /var/tmp/bench/metrics/SET-ARM-REP.json.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
set_=$1 reps=${2:-1}
DEV=${DEV:-/dev/disk/by-id/virtio-pavoscratch}
TREE=${TREE:-/mnt/work/$set_}
B=/var/tmp/bench W=/mnt/bench M=/mnt/pavo
out=$B/$set_${CACHE:+-cached}.tsv
mkdir -p "$B/metrics" "$W" "$M"
read -r -a arms <<< "${ARMS:-ext4 pavo}"
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.2f", b - a }'; }
# MiB written to the disk since the machine started
written() { awk -v d="$(basename "$(readlink -f "$DEV")")" '$3 == d { printf "%d", $10 / 2048 }' /proc/diskstats; }
shmem() { awk '/^Shmem:/ { printf "%d", $2 / 1024 }' /proc/meminfo; }
echo -e "rep\tarm\tbuild_s\tstatus_s\tunmount_s\twritten_MiB\twritten_all_MiB\twith_unmount_MiB\tmost_RAM_MiB\tbuild_MiB\tfiles" > "$out"
for rep in $(seq "$reps"); do
    for arm in "${arms[@]}"; do
        if findmnt -S "$DEV" > /dev/null; then echo "workbench: $DEV is mounted" >&2; exit 1; fi
        wipefs -qa "$DEV"
        case $arm in
            xfs | pavo-xfs) mkfs.xfs -q -f "$DEV"; mount "$DEV" "$W" ;;
            zfs) zpool create -f -m "$W" pavobench "$DEV" ;;
            *) mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$DEV"; mount "$DEV" "$W" ;;
        esac
        mkdir "$W/tree"
        # ours: cargo reads no index of another's tree
        tar -C "$TREE" --exclude=./build --exclude=./prefix --exclude=./log -c . | tar -C "$W/tree" --no-same-owner -x
        [[ -z ${CACHE:-} ]] || cp -a "$CACHE" "$W/vcache"
        export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0="*" # others own the tree
        (cd "$W/tree" && git status --short > /dev/null)
        dir=$W/tree
        if [[ $arm == pavo* ]]; then
            "$here/ignore-rules.py" "$W/tree" > "$B/rules"
            opts=rules=$B/rules; [[ $arm != pavo@* ]] || opts+=,size=${arm#*@}
            [[ $arm != pavo-noshare ]] || opts+=,noshare
            mount -t pavofs -o "$opts" "$W/tree" "$M"; dir=$M
        fi
        sync
        if [[ $arm == zfs ]]; then zpool export pavobench; zpool import pavobench; fi
        echo 3 > /proc/sys/vm/drop_caches
        ram=$(shmem) most=$B/most; echo 0 > "$most"
        (m=0; while sleep 0.5; do s=$(shmem); if ((s > m)); then m=$s; echo "$m" > "$most"; fi; done) & watch=$!
        before=$(written)
        json=$B/metrics/$set_-$arm-$rep${TRACE:+-traced}.json
        VCACHE_DIR=${CACHE:+$W/vcache} "$here/io-metrics.py" ${TRACE:+--trace} --disk "$DEV" --out "$json" -- \
            "$here/workloads.sh" "$set_" "$dir" > "$B/$set_-$arm-$rep.log" 2>&1 ||
            { echo "workbench: $set_ failed on $arm" >&2; tail -20 "$B/$set_-$arm-$rep.log" >&2; exit 1; }
        kill "$watch"; wait "$watch" 2> /dev/null || true
        build=$(jq -r .seconds "$json")
        t=$(now); (cd "$dir" && git status --short) > "$B/status"; status=$(since "$t")
        [[ ! -s $B/status ]] || { echo "workbench: git sees what was built" >&2; head "$B/status" >&2; exit 1; }
        "$here/workloads.sh" check "$dir" > "$B/$set_-$arm-$rep.check" 2>&1 || { tail "$B/$set_-$arm-$rep.check" >&2; exit 1; }
        size=$(du -sm --apparent-size "$dir/build" "$dir/prefix" | awk '{ s += $1 } END { print s }') files=$(find "$dir/build" "$dir/prefix" | wc -l)
        t=$(now); [[ $dir == "$W/tree" ]] || umount "$M"; um=$(since "$t")
        # PAVO writes most of what it writes then
        sync; all=$(($(written) - before))
        # the installed files are what the first arm's are, below too
        (cd "$W/tree/prefix" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$B/$set_-$arm-$rep.sums"
        [[ -e $B/$set_.sums ]] || cp "$B/$set_-$arm-$rep.sums" "$B/$set_.sums"
        differ=$(diff "$B/$set_.sums" "$B/$set_-$arm-$rep.sums" | grep -c '^[<>]' || true)
        [[ $differ == 0 ]] || echo "workbench: $arm: $differ lines of installed files' hashes differ" >&2
        if [[ $arm == zfs ]]; then zpool destroy pavobench; else umount "$W"; fi
        echo -e "$rep\t$arm\t$build\t$status\t$um\t$(jq -r '[.disk.written_mib, .disk_with_sync.written_mib] | map(floor) | @tsv' "$json")\t$all\t$(($(< "$most") - ram))\t$size\t$files" | tee -a "$out"
    done
done
dmesg | grep -E 'WARNING|BUG|Oops|not written' | tail -5
