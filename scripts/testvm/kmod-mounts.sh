#!/bin/bash
# Two mounts of one directory are one filesystem (the kernel module; in the
# test VM, as root): what one changes the other shows, also when mounts come
# and go at once. Fails on the first difference.
#   kmod-mounts.sh [SECONDS]
set -euo pipefail
D=$(mktemp -d /var/tmp/kmod-mounts.XXXX)
trap 'umount -q "$D"/m* 2>/dev/null || true; rm -rf --one-file-system "$D"' EXIT
mkdir "$D"/{lower,other,m1,m2,m3,m4,m5,m6}

mount -t pavofs "$D/lower" "$D/m1"
mount -t pavofs "$D/lower" "$D/m2"
mount -t pavofs "$D/other" "$D/m3"
dev() { stat -c %d "$1"; }
[[ $(dev "$D/m1") == $(dev "$D/m2") ]] || { echo "two filesystems for one directory"; exit 1; }
[[ $(dev "$D/m1") != $(dev "$D/m3") ]] || { echo "one filesystem for two directories"; exit 1; }
mkdir "$D/m1/a" "$D/m1/b"; echo x > "$D/m1/a/f"
cat "$D/m2/a/f" > /dev/null; mv "$D/m2/a/f" "$D/m2/b/f"
[[ ! -e $D/m1/a/f && $(< "$D/m1/b/f") == x ]] || { echo "a rename the other mount doesn't show"; exit 1; }
if mount -t pavofs -o ro "$D/lower" "$D/m4" 2> /dev/null; then echo "read-only and not, both"; exit 1; fi
umount "$D"/m1 "$D"/m2 "$D"/m3

# Mounts racing each other's unmount: found, made, or dying when looked for.
end=$((SECONDS + ${1:-20}))
one() {
    local n=0
    while ((SECONDS < end)); do
        mount -t pavofs "$D/lower" "$1" && [[ $(< "$1/b/f") == x ]] && umount "$1" || return 1
        n=$((n + 1))
    done
    echo "$n mounts"
}
pids=()
for i in 1 2 3 4 5 6; do one "$D/m$i" & pids+=($!); done
for p in "${pids[@]}"; do wait "$p"; done
[[ -z $(findmnt -n -t pavofs -o TARGET | grep "^$D" || true) ]]
echo ok
