#!/usr/bin/env bash
# What's in RAM is saved when the test VM shuts down, however long that takes: on a
# disk so slow that it's longer than systemd waits (10 s here, not 90), and with a
# program of a user's that has a file in the mount open. Reboots the VM.
#
# usage: kmod-shutdown.sh MODULE [DELAY]     MODULE: its path in the VM; DELAY: of each
#   write and flush, in ms. With 500, about ten minutes; what an unmount that was
#   stopped had left to the end of the shutdown was lost then, all of it.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); vm() { "$here/vm.sh" ssh "$@"; }
ko=$1 delay=${2:-500} files=120000

tar -C "$here/../.." -c --exclude=vm.local kernel/tools scripts/testvm | vm 'rm -rf /tmp/inst; mkdir -p /tmp/inst; tar -x -C /tmp/inst'
vm 'cat > /tmp/shutdown.sh' <<'S'
set -e
ko=$1 delay=$2 files=$3
systemctl stop pavo-rules 2> /dev/null || true
if grep -q '^bcachefs ' /proc/modules; then rmmod bcachefs; fi
mkdir -p /etc/systemd/system.conf.d /srv/l /srv/m
printf '[Manager]\nDefaultTimeoutStartSec=10s\nDefaultTimeoutStopSec=10s\n' > /etc/systemd/system.conf.d/pavo-test.conf
systemctl daemon-reload
sh /tmp/inst/kernel/tools/install.sh
rm -f /var/tmp/shut.img; truncate -s 30G /var/tmp/shut.img; mkfs.ext4 -q /var/tmp/shut.img
modprobe dm-delay; d=$(losetup -f --show /var/tmp/shut.img)
echo "0 $(blockdev --getsz "$d") delay $d 0 0 $d 0 $delay" | dmsetup create slow
mount /dev/mapper/slow /srv/l; git init -q /srv/l; echo '*.o' > /srv/l/.gitignore
insmod "$ko"; mount -t pavofs /srv/l /srv/m -o size=20G; chmod 777 /srv/m
python3 - "$files" <<'P'
import os, sys
b = os.urandom(1 << 16)
for i in range(int(sys.argv[1])):
    d = f"/srv/m/d{i % 200}"
    if i < 200: os.mkdir(d)
    with open(f"{d}/{i}.o", "wb") as f: f.write(i.to_bytes(8, "little") + b[8:])
P
sync
S
vm "sudo systemd-run --quiet --wait --pipe bash /tmp/shutdown.sh $ko $delay $files"
# shellcheck disable=SC2016
vm 'nohup python3 -c "import time; f = open(\"/srv/m/held.o\", \"w\"); f.write(\"x\"); f.flush(); time.sleep(10**6)" > /dev/null 2>&1 & sleep 1'
boot=$(vm cat /proc/sys/kernel/random/boot_id) t=$SECONDS
vm sudo systemctl reboot || true
until now=$(timeout 8 "$here/vm.sh" ssh cat /proc/sys/kernel/random/boot_id 2> /dev/null) && [ "$now" != "$boot" ]; do
    ((SECONDS - t < 3600)) || { echo "no boot in an hour"; exit 1; }
    sleep 3
done
echo "down and up in $((SECONDS - t)) s"
# shellcheck disable=SC2016
got=$(vm 'sudo rm /etc/systemd/system.conf.d/pavo-test.conf; sudo mount -o loop /var/tmp/shut.img /srv/l; cat /srv/l/held.o; ls /srv/l/d* | grep -c "\.o$"; sudo ls /srv/l/.pavo 2> /dev/null; sudo umount /srv/l; sudo rm /var/tmp/shut.img')
[ "$got" = "x$files" ] || { echo "not all saved: $got"; exit 1; }
echo ok
