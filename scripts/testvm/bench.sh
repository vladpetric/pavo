#!/usr/bin/env bash
# Benchmarks (DESIGN.md §13), in the test VM as root, on the crash test's
# lower disk: a Linux tree committed to git at its root (PAVO's lower root
# is the work tree), then per arm
#   git status (cold caches, then warm), make defconfig + make -jN vmlinux,
#   git status after the build, and the unmount (PAVO spills build outputs).
# Arms run interleaved, REPS rounds, so drift hits every arm alike.
#   bench.sh setup            download and commit the tree (once)
#   bench.sh run [REPS]       results to /var/tmp/bench/results.tsv
#   bench.sh cached [REPS]    the same with every compile's result in a compiler
#   cache, vcache (its docs/linux-kernel.md), to results-cached.tsv: a build that
#   is mostly files. The cache is on the arm's filesystem, beside the tree, and
#   is copied there from the one that a first build, unmeasured, has filled.
# Checkouts: a second tree (KVER2) committed on a branch, then per arm
#   git checkout between the two and back.
#   bench.sh checkout-setup   add the second commit (after setup)
#   bench.sh checkout [REPS]  results to /var/tmp/bench/checkout.tsv
# File work, where a build spends little time: per arm, on 80,000 files,
#   bench.sh ops [REPS]       results to /var/tmp/bench/ops.tsv
#   copy the tree in a git-ignored directory, stat it all, read it all, append
#   to every file, delete it; 5,000 files each written and fsynced, 1 and 16 at
#   a time. "sync" is the one after the copy: what the copy left to write.
#   There is one after every step, which isn't in its time.
# ARMS picks the arms, CK_WORKERS git's checkout.workers. What is compared is
# PAVO, the kernel module over ext4, with a work tree on ext4, XFS and ZFS, each
# with its defaults. Every arm gets a new filesystem on the scratch disk and the
# same copy of the tree, so none has an older disk layout than another. pavo@512M
# is PAVO with that much RAM for files, and no more: what doesn't fit is below. The
# pavo-* arms are the FUSE PAVO, over the tree itself: for its own regressions.
# Each step's I/O is in /var/tmp/bench/metrics/BENCH-ARM-REP-STEP.json, from
# io-metrics.py, which also prints them. TRACE=1 adds the latencies of every kind
# of call, and slows the steps down: a run of its own.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
C=$here/pavo-ctl.sh
L=${LOWER:-/mnt/lower}
M=${MNT:-/mnt/pavo}
B=/var/tmp/bench
VER=${KVER:-6.6.60}
VER2=${KVER2:-6.12.6}
JOBS=${JOBS:-$(nproc)}
mkdir -p "$B"

now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }
drop() {
    sync
    # ZFS's own cache outlives drop_caches
    if [[ ${arm:-} == zfs ]]; then zpool export pavobench; zpool import pavobench; fi
    echo 3 > /proc/sys/vm/drop_caches
}
S=${SCRATCH_DEV:-/dev/disk/by-id/virtio-pavoscratch}
W=/mnt/bench
# A new filesystem of type $1 at $W, with a copy of the tree in it.
fresh() {
    # The crash tests use this disk for their reference tree.
    if findmnt -S "$S" > /dev/null; then echo "bench: $S is mounted (a crash test?)" >&2; exit 1; fi
    mkdir -p "$W"
    wipefs -qa "$S"
    case $1 in
        # all of it made now, not by a thread while the arm is timed
        ext4) mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$S"; mount "$S" "$W" ;;
        xfs) mkfs.xfs -q -f "$S"; mount "$S" "$W" ;;
        zfs) zpool create -f -m "$W" pavobench "$S" ;;
    esac
    mkdir "$W/tree"
    cp -a "$L/." "$W/tree/"
    (cd "$W/tree" && git status --short > /dev/null) # the index has the copies' inodes
}
# Arm $arm mounted, its tree in $dir; and unmounted, timed in $um.
arm_mount() {
    case $arm in
        ext4 | xfs | zfs) fresh "$arm"; dir=$W/tree ;;
        pavo | pavo@*)
            fresh ext4
            "$here/ignore-rules.py" "$W/tree" > "$B/rules"
            mkdir -p "$M"
            mount -t pavofs -o "rules=$B/rules$([[ $arm == pavo ]] || echo ",size=${arm#*@}")" "$W/tree" "$M"
            dir=$M ;;
        pavo-serve) "$C" mount -o integrity=serve; dir=$M ;;
        pavo-serve-nopt) "$C" mount -o integrity=serve,passthrough=off; dir=$M ;;
        pavo-serve-classic) "$C" mount -o integrity=serve,uring=off; dir=$M ;;
        pavo-full) "$C" mount -o integrity=full; dir=$M ;;
        *) echo "bench: no arm $arm" >&2; exit 2 ;;
    esac
}
arm_umount() {
    local t
    um=0
    case $arm in
        pavo | pavo@*) t=$(now); umount "$M"; um=$(since "$t"); umount "$W" ;;
        ext4 | xfs) umount "$W" ;;
        zfs) zpool destroy pavobench ;;
        *) t=$(now); "$C" umount; um=$(since "$t") ;;
    esac
}
# Runs a command, timed; its seconds are added to $row. In $dir.
step() { # NAME COMMAND...
    local name=$1; shift
    local out=$B/metrics/$bench-$arm-$rep-$name${TRACE:+-traced}.json
    (cd "$dir" && "$here/io-metrics.py" ${TRACE:+--trace} --disk "$S" --out "$out" -- "$@" > "$B/step.out" 2> "$B/step.err") ||
        { echo "bench: $name failed on $arm" >&2; tail -5 "$B/step.err" >&2; exit 1; }
    local seconds synced
    read -r seconds synced < "$B/step.out"
    row+="\t$seconds"
    [[ $name != copy ]] || row+="\t$synced"
}

case ${1:-} in
    setup)
        tarball=$B/linux-$VER.tar.xz
        [[ -f $tarball ]] || curl -sfL -o "$tarball" "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$VER.tar.xz"
        sha256sum "$tarball" | tee "$B/tarball.sha256"
        "$C" fresh > /dev/null
        tar -C "$L" --strip-components=1 -xf "$tarball"
        cd "$L"
        git init -q
        printf '/.pavo/\n/lost+found/\n' >> .git/info/exclude
        git -c user.email=bench@pavo -c user.name=bench add -A
        # No background auto-gc: it would go on changing .git under PAVO's
        # feet after the mount (it did once, and tore a spill). Pack now.
        git -c gc.auto=0 -c user.email=bench@pavo -c user.name=bench commit -qm "linux $VER"
        git config gc.auto 0
        git gc -q
        git status --short | wc -l
        echo "setup: $(git ls-files | wc -l) tracked files"
        ;;
    run | cached)
        reps=${2:-3}
        bench=$1
        out=$B/results$([[ $1 == run ]] || echo -cached).tsv
        echo -e "rep\tarm\tstatus_cold\tstatus_warm\tconfig\tbuild\tstatus_after\tunmount" > "$out"
        read -r -a arms <<< "${ARMS:-ext4 xfs zfs pavo}"
        if [[ $bench == cached ]]; then
            command -v vcache > /dev/null || { echo "bench: no vcache" >&2; exit 1; }
            # kbuild sees gcc, as without: vcache by that name, first in PATH
            mkdir -p "$B/masq"
            for c in gcc g++ cc; do ln -sf "$(command -v vcache)" "$B/masq/$c"; done
            # a hit goes by the files that the compile read, and doesn't run
            # the preprocessor: off by default (its docs/configuration.md)
            export PATH=$B/masq:$PATH VCACHE_CONFIG=/dev/null VCACHE_CXX_MANIFEST=1
            # what would differ from one build to the next
            export KBUILD_BUILD_TIMESTAMP=2026-01-01 KBUILD_BUILD_USER=bench KBUILD_BUILD_HOST=bench
            if [[ ! -d $B/vcache ]]; then
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q . &&
                    export VCACHE_DIR=$B/vcache.new VCACHE_ROOTS=$L=/usr/src/linux &&
                    make -s defconfig > /dev/null && make -s -j"$JOBS" vmlinux > "$B/build-fill.log" 2>&1 && vcache --show-stats)
                mv "$B/vcache.new" "$B/vcache"
            fi
        fi
        for rep in $(seq 1 "$reps"); do
            for arm in "${arms[@]}"; do
                # A clean tree and cold caches for every arm.
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q .)
                arm_mount
                if [[ $bench == cached ]]; then
                    cp -a "$B/vcache" "$W/vcache"
                    export VCACHE_DIR=$W/vcache VCACHE_ROOTS=$dir=/usr/src/linux
                    vcache --zero-stats > /dev/null
                fi
                drop
                row="$rep\t$arm"
                step status-cold git status --short
                step status-warm git status --short
                step config make -s defconfig
                step build make -s -j"$JOBS" vmlinux
                step status-after git status --short
                [[ $bench == run ]] || vcache --show-stats > "$B/metrics/$bench-$arm-$rep-vcache${TRACE:+-traced}.txt"
                arm_umount
                echo -e "$row\t$um" | tee -a "$out"
            done
        done
        ;;
    ops)
        reps=${2:-3}
        out=$B/ops.tsv
        echo -e "rep\tarm\tcopy\tsync\tstat\tread\tappend\tdelete\tfsync1\tfsync16\tunmount" > "$out"
        read -r -a arms <<< "${ARMS:-ext4 xfs zfs pavo}"
        src=/var/tmp/bench/src
        [[ -d $src ]] || { mkdir "$src"; git -C "$L" archive HEAD | tar -x -C "$src"; }
        bench=ops
        cat > "$B/fsyncs.py" <<'PY' # DIR JOBS
import os, sys, threading
d, jobs = sys.argv[1], int(sys.argv[2])
os.mkdir(d)
def work(j):
    for i in range(j, 5000, jobs):
        fd = os.open(f"{d}/{i}", os.O_CREAT | os.O_WRONLY)
        os.write(fd, b"x" * 4096); os.fsync(fd); os.close(fd)
ts = [threading.Thread(target=work, args=(j,)) for j in range(jobs)]
[t.start() for t in ts]; [t.join() for t in ts]
PY
        for rep in $(seq 1 "$reps"); do
            for arm in "${arms[@]}"; do
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q .)
                grep -qx /ops/ "$L/.git/info/exclude" || echo /ops/ >> "$L/.git/info/exclude"
                arm_mount
                drop; tar -c -C "$src" . | cat > /dev/null # the source cached: tar reads nothing for /dev/null
                mkdir "$dir/ops"; row="$rep\t$arm"
                step copy cp -r "$src" "$dir/ops/t"
                step stat find "$dir/ops/t" -printf '%s'
                step read bash -c 'find "$0" -type f -print0 | xargs -0 -P "$1" -n 500 cat' "$dir/ops/t" "$JOBS"
                step append bash -c 'find "$0" -type f -print0 | xargs -0 -n 500 sh -c "echo x | tee -a \"\$@\"" sh' "$dir/ops/t"
                [[ $(tail -qc 2 "$dir/ops/t/Makefile" "$dir/ops/t/mm/slub.c" | tr -d '\n') == xx ]] || { echo "ops: nothing appended" >&2; exit 1; }
                step delete rm -rf "$dir/ops/t"
                step fsync1 python3 "$B/fsyncs.py" "$dir/ops/f1" 1
                step fsync16 python3 "$B/fsyncs.py" "$dir/ops/f16" 16
                rm -rf "$dir/ops"
                arm_umount
                echo -e "$row\t$um" | tee -a "$out"
            done
        done
        ;;
    checkout-setup)
        tarball=$B/linux-$VER2.tar.xz
        [[ -f $tarball ]] || curl -sfL -o "$tarball" "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$VER2.tar.xz"
        sha256sum "$tarball" | tee -a "$B/tarball.sha256"
        cd "$L"
        git branch -f old HEAD
        git checkout -q -B new
        git rm -q -r .
        tar --strip-components=1 -xf "$tarball"
        git -c user.email=bench@pavo -c user.name=bench add -A
        git -c user.email=bench@pavo -c user.name=bench commit -qm "linux $VER2"
        git checkout -q old
        git gc -q
        echo "checkout-setup: $(git diff --name-only old new | wc -l) paths differ"
        ;;
    checkout)
        reps=${2:-3}
        out=$B/checkout.tsv
        echo -e "rep\tarm\tto_new\tto_old\tunmount" > "$out"
        read -r -a arms <<< "${ARMS:-ext4 xfs zfs pavo}"
        # git's parallel checkout (checkout.workers; 1 is git's default).
        workers=${CK_WORKERS:-1}
        for rep in $(seq 1 "$reps"); do
            for arm in "${arms[@]}"; do
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q -f old)
                arm_mount
                drop
                (cd "$dir" && git status --short > /dev/null)
                bench=checkout row="$rep\t$arm"
                step there git -c checkout.workers="$workers" checkout -q new
                step back git -c checkout.workers="$workers" checkout -q old
                arm_umount
                echo -e "$row\t$um" | tee -a "$out"
            done
        done
        ;;
    *)
        echo "usage: $0 setup|run [REPS]|cached [REPS]|ops [REPS]|checkout-setup|checkout [REPS]" >&2
        exit 2
        ;;
esac
