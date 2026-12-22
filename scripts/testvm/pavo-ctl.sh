#!/usr/bin/env bash
# Runs inside the test VM, as root. Manages a PAVO mount for tests.
#   pavo-ctl.sh fresh [--seed DIR]  mkfs the lower disk, format the log, seed
#   pavo-ctl.sh mount [args...]     mount PAVO (extra args go to `pavo mount`)
#   pavo-ctl.sh umount              unmount and wait for the daemon to exit
#   pavo-ctl.sh kill                SIGKILL the daemon (a crash) and detach
#   pavo-ctl.sh check               compare the mount's manifest with the lower
#                                   fs after unmount
set -euo pipefail

LOWER_DEV=${LOWER_DEV:-/dev/disk/by-id/virtio-pavotest}
LOG_DEV=${LOG_DEV:-/dev/disk/by-id/virtio-pavolog}
LOWER=${LOWER:-/mnt/lower}
MNT=${MNT:-/mnt/pavo}
LOGFILE=${LOGFILE:-/var/log/pavo.log}
LOG_SIZE=${LOG_SIZE:-1G}
here=$(cd "$(dirname "$0")" && pwd)

daemon_pid() { pgrep -f "pavo mount --lower $LOWER " || true; }

wait_exit() {
    # Writeback drains first: minutes, if its checkpoints wait for ZFS txgs.
    for _ in $(seq 1 6000); do
        [[ -z $(daemon_pid) ]] && return 0
        sleep 0.1
    done
    echo "pavo did not exit" >&2
    return 1
}

case ${1:-} in
    fresh)
        shift
        [[ -n $(daemon_pid) ]] && { echo "pavo is running" >&2; exit 1; }
        mountpoint -q "$LOWER" && umount "$LOWER"
        mkfs.ext4 -q -F "$LOWER_DEV"
        mkdir -p "$LOWER" "$MNT"
        mount "$LOWER_DEV" "$LOWER"
        if [[ ${1:-} == --seed ]]; then
            cp -a "$2" "$LOWER/"
        fi
        pavo format-log "$LOG_DEV" --size "$LOG_SIZE"
        ;;
    mount)
        shift
        mountpoint -q "$LOWER" || mount "$LOWER_DEV" "$LOWER"
        setsid nohup pavo mount --lower "$LOWER" --log "$LOG_DEV" "$@" "$MNT" >> "$LOGFILE" 2>&1 < /dev/null &
        for _ in $(seq 1 100); do
            # This mount point: other tests may have PAVO mounts of their own.
            awk -v m="$MNT" '$2 == m && $3 == "fuse.pavo" { f = 1 } END { exit !f }' /proc/mounts && exit 0
            [[ -z $(daemon_pid) ]] && break
            sleep 0.1
        done
        echo "mount failed:" >&2
        tail -5 "$LOGFILE" >&2
        exit 1
        ;;
    umount)
        umount "$MNT"
        wait_exit
        ;;
    kill)
        pkill -KILL -f "pavo mount --lower $LOWER " || true
        umount -l "$MNT" 2>/dev/null || true
        wait_exit
        ;;
    check)
        "$here/manifest.sh" "$MNT" > /var/tmp/m-pavo.txt
        umount "$MNT"
        wait_exit
        "$here/manifest.sh" "$LOWER" > /var/tmp/m-lower.txt
        if diff /var/tmp/m-pavo.txt /var/tmp/m-lower.txt > /var/tmp/m-diff.txt; then
            echo "check: lower matches the mount ($(wc -l < /var/tmp/m-pavo.txt) entries)"
        else
            echo "check: MISMATCH" >&2
            head -40 /var/tmp/m-diff.txt >&2
            exit 1
        fi
        ;;
    *)
        echo "usage: $0 fresh [--seed DIR]|mount [args]|umount|kill|check" >&2
        exit 2
        ;;
esac
