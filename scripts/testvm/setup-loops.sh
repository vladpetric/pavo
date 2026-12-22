#!/usr/bin/env bash
# Runs inside the test VM, as root, after a reboot: the loop devices and
# mounts the harnesses expect besides the virtio disks (crash sets ctc and
# ctd, the bench tree b2, the exhaustive checker's /mnt/exh, xfstests' base),
# and FUSE over io_uring, which the module turns off at boot. The images are
# made once, by hand; /mnt/exh is in RAM and made anew.
set -euo pipefail
echo Y > /sys/module/fuse/parameters/enable_uring
attach() { losetup "/dev/loop$1" > /dev/null 2>&1 || losetup "/dev/loop$1" "$2"; }
mnt() { mkdir -p "$2"; mountpoint -q "$2" || mount "$1" "$2"; }
attach 6 /var/tmp/ctc/lower.img; attach 7 /var/tmp/ctc/ref.img; attach 8 /var/tmp/ctc/log.img
attach 10 /var/tmp/ctd/lower.img; attach 11 /var/tmp/ctd/ref.img; attach 12 /var/tmp/ctd/log.img
attach 4 /var/tmp/b2/lower.img; attach 5 /var/tmp/b2/log.img
mnt /dev/loop4 /mnt/lower2
if ! mountpoint -q /mnt/exh; then
    truncate -s 4G /dev/shm/exh.img
    mkfs.ext4 -q -F /dev/shm/exh.img
    mkdir -p /mnt/exh
    mount -o loop /dev/shm/exh.img /mnt/exh
fi
mnt /var/lib/pavo-xfs.img /mnt/xfsbase
mnt /var/lib/pavo-xfs-scratch.img /mnt/xfsbase/pavo-scratch
losetup -l -n -O NAME,BACK-FILE
