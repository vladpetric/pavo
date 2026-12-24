#!/bin/bash
# The kernel module unloaded and loaded again while pavo-rules waits for it, in a
# test VM as root, with the helpers installed: a waiter must be on nothing of the
# module's. And pavo-rules has to be there for the next one.
#   kmod-reload.sh MODULE [ROUNDS]
set -euo pipefail
ko=$1
D=$(mktemp -d /var/tmp/kmod-reload.XXXX)
trap 'cd /; umount -q "$D/m" 2> /dev/null || true; rm -rf --one-file-system "$D"' EXIT
mkdir "$D/w" "$D/m"; git init -q "$D/w"; echo '*.o' > "$D/w/.gitignore"
[[ -d /sys/module/bcachefs ]] || insmod "$ko"
for i in $(seq "${2:-20}"); do
    mount -t pavofs -o size=64M "$D/w" "$D/m"; echo "$i" > "$D/m/$i.o"
    [[ ! -e $D/w/$i.o ]] || { echo "$i.o isn't in RAM"; exit 1; }
    if ((i % 2)); then echo "# $i" > "$D/m/.gitignore"; for _ in {1..300}; do [[ ! -e $D/w/$i.o ]] || break; sleep .02; done; [[ -e $D/w/$i.o ]]; echo '*.o' > "$D/m/.gitignore"; fi
    umount "$D/m"; [[ $(< "$D/w/$i.o") == "$i" ]]
    rmmod bcachefs; sleep "0.$((RANDOM % 9))"; insmod "$ko"
done
systemctl is-active pavo-rules
[[ $(systemctl show -P NRestarts pavo-rules) == 0 ]]
echo ok
