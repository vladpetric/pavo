#!/bin/sh
# PAVO's helpers installed, for mount(8) and umount(8) to run: as root.
#   install.sh [IGNORE-RULES]     or --remove
set -e
here=$(cd "$(dirname "$0")" && pwd)
to=/usr/local/lib/pavofs
if [ "$1" = --remove ]; then
    systemctl stop pavo-rules 2> /dev/null || true
    rm -f /sbin/mount.pavofs /sbin/umount.pavofs
    rm -rf "$to"
    exit
fi
mkdir -p "$to"
install -m 755 "$here/mount.pavofs" "$here/umount.pavofs" "$here/pavo-rules" "${1:-$here/../../scripts/testvm/ignore-rules.py}" "$to/"
ln -sf "$to/mount.pavofs" "$to/umount.pavofs" /sbin/
# one that's running is the old one
if systemctl -q is-active pavo-rules 2> /dev/null; then systemctl restart pavo-rules; fi
