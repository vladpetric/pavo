#!/usr/bin/env bash
# Benchmarks (DESIGN.md §13), in the test VM as root, on the crash test's
# lower disk: a Linux tree committed to git at its root (PAVO's lower root
# is the work tree), then per arm
#   git status (cold caches, then warm), make defconfig + make -jN vmlinux,
#   git status after the build, and the unmount (PAVO spills build outputs).
# Arms run interleaved, REPS rounds, so drift hits every arm alike.
#   bench.sh setup            download and commit the tree (once)
#   bench.sh run [REPS]       results to /var/tmp/bench/results.tsv
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
C=$here/pavo-ctl.sh
L=${LOWER:-/mnt/lower}
M=${MNT:-/mnt/pavo}
B=/var/tmp/bench
VER=${KVER:-6.6.60}
JOBS=${JOBS:-$(nproc)}
mkdir -p "$B"

now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }
drop() { sync; echo 3 > /proc/sys/vm/drop_caches; }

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
        arms=(native pavo-serve pavo-serve-nopt pavo-full)
        for rep in $(seq 1 "$reps"); do
            for arm in "${arms[@]}"; do
                # A clean tree and cold caches for every arm.
                (cd "$L" && git clean -xdfq -e /.pavo/ -e /lost+found/ && git checkout -q .)
                case $arm in
                    native) dir=$L ;;
                    pavo-serve) "$C" mount -o integrity=serve; dir=$M ;;
                    pavo-serve-nopt) "$C" mount -o integrity=serve,passthrough=off; dir=$M ;;
                    pavo-full) "$C" mount -o integrity=full; dir=$M ;;
                esac
                drop
                t=$(now); (cd "$dir" && git status --short > /dev/null); s_cold=$(since "$t")
                t=$(now); (cd "$dir" && git status --short > /dev/null); s_warm=$(since "$t")
                t=$(now)
                (cd "$dir" && make -s defconfig > /dev/null && make -s -j"$JOBS" vmlinux > "$B/build-$arm-$rep.log" 2>&1)
                build=$(since "$t")
                t=$(now); (cd "$dir" && git status --short > /dev/null); s_after=$(since "$t")
                um=0
                if [[ $arm != native ]]; then
                    t=$(now); "$C" umount; um=$(since "$t")
                fi
                echo -e "$rep\t$arm\t$s_cold\t$s_warm\t$build\t$s_after\t$um" | tee -a "$out"
            done
        done
        ;;
    *)
        echo "usage: $0 setup|run [REPS]" >&2
        exit 2
        ;;
esac
