#!/bin/bash
# Two mounts of one directory are one filesystem (the kernel module; in the
# test VM, as root): what one changes the other shows, also when mounts come
# and go at once. Fails on the first difference.
#   kmod-mounts.sh [SECONDS]
set -euo pipefail
D=$(mktemp -d ${KMOD_TMP:-/var/tmp}/kmod-mounts.XXXX)
trap 'umount -q "$D"/m* 2>/dev/null || true; rm -rf --one-file-system "$D"' EXIT
mkdir "$D"/{lower,other,m1,m2,m3,m4,m5,m6}

mount -i -t pavofs "$D/lower" "$D/m1"
mount -i -t pavofs "$D/lower" "$D/m2"
mount -i -t pavofs "$D/other" "$D/m3"
dev() { stat -c %d "$1"; }
[[ $(dev "$D/m1") == $(dev "$D/m2") ]] || { echo "two filesystems for one directory"; exit 1; }
[[ $(dev "$D/m1") != $(dev "$D/m3") ]] || { echo "one filesystem for two directories"; exit 1; }
mkdir "$D/m1/a" "$D/m1/b"; echo x > "$D/m1/a/f"
cat "$D/m2/a/f" > /dev/null; mv "$D/m2/a/f" "$D/m2/b/f"
[[ ! -e $D/m1/a/f && $(< "$D/m1/b/f") == x ]] || { echo "a rename the other mount doesn't show"; exit 1; }
if mount -i -t pavofs -o ro "$D/lower" "$D/m4" 2> /dev/null; then echo "read-only and not, both"; exit 1; fi
# by umount.pavofs, if it's installed, which makes the last one read-only first
umount "$D"/m1; echo y > "$D/m2/b/g" || { echo "read-only, as the other mount is gone"; exit 1; }
umount "$D"/m2 "$D"/m3

# Mounts racing each other's unmount: found, made, or dying when looked for. Not
# by umount.pavofs, while which a mount can't be another of what's read-only then.
end=$((SECONDS + ${1:-20}))
one() {
    local n=0
    while ((SECONDS < end)); do
        mount -i -t pavofs "$D/lower" "$1" && [[ $(< "$1/b/f") == x ]] && umount -i "$1" || return 1
        n=$((n + 1))
    done
    echo "$n mounts"
}
pids=()
for i in 1 2 3 4 5 6; do one "$D/m$i" & pids+=($!); done
for p in "${pids[@]}"; do wait "$p"; done
[[ -z $(findmnt -n -t pavofs -o TARGET | grep "^$D" || true) ]]

# Mounts of different directories share one RAM store, which comes and goes with
# them: each has its own files in it, whatever the others do.
echo '*.o' > "$D/rules"; end=$((SECONDS + ${1:-20})); shmem() { awk '/^Shmem:/ { print int($2 / 1024) }' /proc/meminfo; }; was=$(shmem)
ram() {
    local n=0 l="$D/r$1" m="$D/m$1"
    mkdir "$l"
    while ((SECONDS < end)); do
        mount -i -t pavofs -o "rules=$D/rules,nospill" "$l" "$m" || return 1
        [[ -z $(ls "$m") ]] || { echo "somebody else's files: $(ls "$m")"; return 1; }
        mkdir "$m/d"; for i in 1 2 3 4 5; do echo "$1 $n $i" > "$m/$i.o"; echo "$1 $n $i" > "$m/d/$i.o"; done
        head -c 1M /dev/zero > "$m/big.o"
        [[ $(cat "$m"/?.o "$m"/d/?.o | sort -u | wc -l) == 5 && $(< "$m/d/3.o") == "$1 $n 3" ]] || return 1
        umount "$m" || return 1
        [[ $(ls "$l") == d ]] || return 1; rmdir "$l/d"
        n=$((n + 1))
    done
    echo "$n mounts with files in RAM"
}
pids=()
for i in 1 2 3 4 5 6; do ram "$i" & pids+=($!); done
for p in "${pids[@]}"; do wait "$p"; done
[[ $(($(shmem) - was)) -lt 4 ]] || { echo "RAM not given back"; exit 1; }
echo ok
