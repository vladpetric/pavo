#!/usr/bin/env bash
# Benchmarks (DESIGN.md §13), in the test VM as root, on the crash test's
# lower disk: a Linux tree committed to git at its root (PAVO's lower root
# is the work tree), then per arm
#   git status (cold caches, then warm), make defconfig + make -jN vmlinux,
#   git status after the build, and the unmount (PAVO spills build outputs).
# Arms run interleaved, REPS rounds, so drift hits every arm alike.
#   bench.sh setup            download and commit the tree (once)
#   bench.sh run [REPS]       results to /var/tmp/bench/results.tsv
# Checkouts: a second tree (KVER2) committed on a branch, then per arm
#   git checkout between the two and back, timed, with the bytes written to
#   the log device (from /proc/diskstats).
#   bench.sh checkout-setup   add the second commit (after setup)
#   bench.sh checkout [REPS]  results to /var/tmp/bench/checkout.tsv
# File work, where a build spends little time: per arm, on 80,000 files,
#   bench.sh ops [REPS]       results to /var/tmp/bench/ops.tsv
#   copy the tree in a git-ignored directory, stat it all, read it all, append
#   to every file, delete it; 5,000 files each written and fsynced, 1 and 16 at
#   a time. "sync" is a syncfs after the copy: what the copy left to write.
# ARMS picks the arms (as named below), CK_WORKERS git's checkout.workers.
# The ovl arm is the kernel's overlayfs over the same tree (no PAVO): what an
# in-kernel stacking filesystem costs. Its upper layer is a fresh ext4 on the
# scratch disk, the same kind of disk as the lower one. The kmod arm is PAVO's
# kernel module (kmod.sh load), over the same tree. The tmpfs arm builds a copy
# of the tree in RAM: the most that keeping files in RAM could gain.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
C=$here/pavo-ctl.sh
L=${LOWER:-/mnt/lower}
M=${MNT:-/mnt/pavo}
B=/var/tmp/bench
VER=${KVER:-6.6.60}
VER2=${KVER2:-6.12.6}
LOG_DEV=${LOG_DEV:-/dev/disk/by-id/virtio-pavolog}
JOBS=${JOBS:-$(nproc)}
mkdir -p "$B"

now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }
drop() { sync; echo 3 > /proc/sys/vm/drop_caches; }
# Sectors written to the log device so far.
logw() { awk -v d="$(basename "$(readlink -f "$LOG_DEV")")" '$3 == d { print $10 }' /proc/diskstats; }
S=${SCRATCH_DEV:-/dev/disk/by-id/virtio-pavoscratch}
ovl_mount() {
    # The crash tests use this disk for their reference tree.
    if findmnt -S "$S" > /dev/null; then echo "bench: $S is mounted (a crash test?)" >&2; exit 1; fi
    mkfs.ext4 -q -F "$S"
    mkdir -p /mnt/ovl-up "$M"
    mount "$S" /mnt/ovl-up
    mkdir /mnt/ovl-up/u /mnt/ovl-up/w
    mount -t overlay overlay -o "lowerdir=$L,upperdir=/mnt/ovl-up/u,workdir=/mnt/ovl-up/w" "$M"
}
ovl_umount() { umount "$M"; umount /mnt/ovl-up; }
# Arm $arm mounted, its tree in $dir; and unmounted, timed in $um.
arm_mount() {
    case $arm in
        native) dir=$L ;;
        pavo-serve) "$C" mount -o integrity=serve; dir=$M ;;
        pavo-serve-nopt) "$C" mount -o integrity=serve,passthrough=off; dir=$M ;;
        pavo-serve-classic) "$C" mount -o integrity=serve,uring=off; dir=$M ;;
        pavo-full) "$C" mount -o integrity=full; dir=$M ;;
        ovl) ovl_mount; dir=$M ;;
        tmpfs)
            mount -t tmpfs -o size=20G tmpfs "$M"
            cp -a "$L/." "$M/"
            dir=$M ;;
        kmod) mount -t pavofs "$L" "$M"; dir=$M ;;
    esac
}
arm_umount() {
    local t
    um=0
    if [[ $arm == ovl ]]; then
        t=$(now); ovl_umount; um=$(since "$t")
    elif [[ $arm == kmod || $arm == tmpfs ]]; then
        t=$(now); umount "$M"; um=$(since "$t")
    elif [[ $arm != native ]]; then
        t=$(now); "$C" umount; um=$(since "$t")
    fi
}
mib() { awk -v a="$1" -v b="$(logw)" 'BEGIN { printf "%.1f", (b - a) * 512 / 1048576 }'; }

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
    run)
        reps=${2:-3}
        out=$B/results.tsv
        echo -e "rep\tarm\tstatus_cold\tstatus_warm\tbuild\tstatus_after\tunmount" > "$out"
        read -r -a arms <<< "${ARMS:-native pavo-serve pavo-serve-nopt pavo-full}"
        for rep in $(seq 1 "$reps"); do
            for arm in "${arms[@]}"; do
                # A clean tree and cold caches for every arm.
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q .)
                arm_mount
                drop
                t=$(now); (cd "$dir" && git status --short > /dev/null); s_cold=$(since "$t")
                t=$(now); (cd "$dir" && git status --short > /dev/null); s_warm=$(since "$t")
                t=$(now)
                (cd "$dir" && make -s defconfig > /dev/null && make -s -j"$JOBS" vmlinux > "$B/build-$arm-$rep.log" 2>&1)
                build=$(since "$t")
                t=$(now); (cd "$dir" && git status --short > /dev/null); s_after=$(since "$t")
                arm_umount
                echo -e "$rep\t$arm\t$s_cold\t$s_warm\t$build\t$s_after\t$um" | tee -a "$out"
            done
        done
        ;;
    ops)
        reps=${2:-3}
        out=$B/ops.tsv
        echo -e "rep\tarm\tcopy\tsync\tstat\tread\tappend\tdelete\tfsync1\tfsync16\tunmount" > "$out"
        read -r -a arms <<< "${ARMS:-native kmod pavo-serve tmpfs}"
        src=/var/tmp/bench/src
        [[ -d $src ]] || { mkdir "$src"; git -C "$L" archive HEAD | tar -x -C "$src"; }
        timed() { local t; t=$(now); "$@" > /dev/null; row+="\t$(since "$t")"; }
        fsyncs() { # DIR JOBS
            python3 - "$1" "$2" <<'PY'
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
        }
        for rep in $(seq 1 "$reps"); do
            for arm in "${arms[@]}"; do
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q .)
                grep -qx /ops/ "$L/.git/info/exclude" || echo /ops/ >> "$L/.git/info/exclude"
                arm_mount
                drop; tar -c -C "$src" . | cat > /dev/null # the source cached: tar reads nothing for /dev/null
                mkdir "$dir/ops"; row="$rep\t$arm"
                timed cp -r "$src" "$dir/ops/t"
                timed sync -f "$dir/ops"
                timed find "$dir/ops/t" -printf '%s'
                timed bash -c 'find "$0" -type f -print0 | xargs -0 -P "$1" -n 500 cat' "$dir/ops/t" "$JOBS"
                timed bash -c 'find "$0" -type f -print0 | xargs -0 -n 500 sh -c "echo x | tee -a \"\$@\"" sh' "$dir/ops/t"
                [[ $(tail -qc 2 "$dir/ops/t/Makefile" "$dir/ops/t/mm/slub.c" | tr -d '\n') == xx ]] || { echo "ops: nothing appended" >&2; exit 1; }
                timed rm -rf "$dir/ops/t"
                timed fsyncs "$dir/ops/f1" 1
                timed fsyncs "$dir/ops/f16" 16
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
        echo -e "rep\tarm\tto_new\tlog_mib_new\tto_old\tlog_mib_old\tunmount" > "$out"
        read -r -a arms <<< "${ARMS:-native pavo-serve}"
        # git's parallel checkout (checkout.workers; 1 is git's default).
        W=${CK_WORKERS:-1}
        for rep in $(seq 1 "$reps"); do
            for arm in "${arms[@]}"; do
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q -f old)
                arm_mount
                drop
                (cd "$dir" && git status --short > /dev/null)
                w=$(logw); t=$(now); (cd "$dir" && git -c checkout.workers="$W" checkout -q new); to_new=$(since "$t"); m_new=$(mib "$w")
                w=$(logw); t=$(now); (cd "$dir" && git -c checkout.workers="$W" checkout -q old); to_old=$(since "$t"); m_old=$(mib "$w")
                arm_umount
                echo -e "$rep\t$arm\t$to_new\t$m_new\t$to_old\t$m_old\t$um" | tee -a "$out"
            done
        done
        ;;
    *)
        echo "usage: $0 setup|run [REPS]|checkout-setup|checkout [REPS]" >&2
        exit 2
        ;;
esac
