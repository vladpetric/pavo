#!/usr/bin/env bash
# Runs pavo-probe in all three modes against a fresh random backing file.
# Usage: scripts/probe.sh [WORKDIR] [SIZE_MIB]
# WORKDIR defaults to a new directory under ${TMPDIR:-/tmp}; it is removed at
# the end. Needs passwordless sudo: the probe mounts FUSE itself and uses
# FUSE_DEV_IOC_BACKING_OPEN, which requires CAP_SYS_ADMIN.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$(mktemp -d "${TMPDIR:-/tmp}/pavo-probe.XXXXXX")}
size_mib=${2:-1024}
bin=$repo/target/release/pavo-probe

cargo build --release --manifest-path "$repo/Cargo.toml" -p pavo-probe >&2
mkdir -p "$work/mnt"
head -c $((size_mib << 20)) /dev/urandom > "$work/backing"

echo "host $(hostname)  kernel $(uname -r)  fuse.enable_uring=$(cat /sys/module/fuse/parameters/enable_uring)"
echo "backing file: ${size_mib} MiB on $(findmnt -no SOURCE,FSTYPE --target "$work")"
status=0
for mode in passthrough passthrough+wbc daemon; do
    echo
    sudo timeout 300 "$bin" "$work/mnt" "$work/backing" "$mode" || status=$?
    if findmnt -n "$work/mnt" > /dev/null; then
        echo "probe left $work/mnt mounted; detaching" >&2
        sudo umount -l "$work/mnt"
    fi
done
rm -f "$work/backing"
rmdir "$work/mnt" "$work"
exit $status
