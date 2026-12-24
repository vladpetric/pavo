#!/bin/bash
# openbench.c on ext4 and tmpfs, and on the kernel module over that ext4: of a
# tracked directory, and of an ignored one. In a test VM as root; the mean of the
# medians of REPS interleaved runs, ns.
#   openbench.sh [REPS] [THREADS]       CPUS=LIST: where it runs, 4
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
D=$(mktemp -d /dev/shm/openbench.XXXX)
trap 'cd /; umount -q "$D"/{pavo,tmpfs,ext4} 2> /dev/null || true; rm -rf --one-file-system "$D"' EXIT
mkdir "$D"/{ext4,tmpfs,pavo}; gcc -O2 -pthread -o "$D/openbench" "$here/openbench.c"
truncate -s 2G "$D/img"; mkfs.ext4 -q -F "$D/img"; mount -o loop "$D/img" "$D/ext4"; mount -t tmpfs t "$D/tmpfs"
mkdir "$D"/ext4/{tracked,plain}; echo 'ignored/' > "$D/rules"
mount -t pavofs -o "rules=$D/rules" "$D/ext4" "$D/pavo"; mkdir "$D/pavo/ignored"
for _ in $(seq "${1:-5}"); do
    for a in ext4/plain tmpfs pavo/tracked pavo/ignored; do
        taskset -c "${CPUS:-4}" "$D/openbench" "$(mktemp -d "$D/$a/r.XXXX")" 51 "${2:-1}" | sed "s|^|$a |"
    done
done | awk '
    { s[$1, $2] += $4; n[$1, $2]++; if (!($2 in seen)) { seen[$2] = 1; kinds[++m] = $2 } }
    END {
        k = split("ext4/plain tmpfs pavo/tracked pavo/ignored", arms, " ")
        printf "%-9s", "ns"; for (j = 1; j <= k; j++) printf " %12s", arms[j]; print ""
        for (i = 1; i <= m; i++) {
            printf "%-9s", kinds[i]
            for (j = 1; j <= k; j++) printf " %12.0f", s[arms[j], kinds[i]] / n[arms[j], kinds[i]]
            print ""
        }
    }'
