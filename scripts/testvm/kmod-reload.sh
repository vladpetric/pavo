#!/bin/bash
# The kernel module unloaded and loaded again while pavo-rules waits for it, in a
# test VM as root, with the helpers installed: a waiter must be on nothing of the
# module's. And pavo-rules has to be there for the next one. On a kernel with
# kmemleak, nothing the module had is left when it's gone.
#   kmod-reload.sh MODULE [ROUNDS]
set -euo pipefail
ko=$1
D=$(mktemp -d ${KMOD_TMP:-/var/tmp}/kmod-reload.XXXX)
trap 'cd /; umount -q "$D/m" 2> /dev/null || true; rm -rf --one-file-system "$D"' EXIT
mkdir "$D/w" "$D/m"; git init -q "$D/w"; echo '*.o' > "$D/w/.gitignore"
leaks=/sys/kernel/debug/kmemleak
# kmemleak may find what an earlier module left only now: not this one's
[[ ! -e $leaks ]] || began=$(awk '/^jiffies:/ { print $2; exit }' /proc/timer_list)
[[ -d /sys/module/pavofs ]] || insmod "$ko"
for i in $(seq "${2:-20}"); do
    mount -t pavofs -o size=64M "$D/w" "$D/m"; echo "$i" > "$D/m/$i.o"
    for j in {1..200}; do echo "$i $j" > "$D/m/f$j.o"; done; sleep 1.5
    [[ ! -e $D/w/$i.o ]] || { echo "$i.o isn't in RAM"; exit 1; }
    if ((i % 2)); then echo "# $i" > "$D/m/.gitignore"; for _ in {1..300}; do [[ ! -e $D/w/$i.o ]] || break; sleep .02; done; [[ -e $D/w/$i.o ]]; echo '*.o' > "$D/m/.gitignore"; fi
    umount "$D/m"; [[ $(< "$D/w/$i.o") == "$i" ]]
    rmmod pavofs; sleep "0.$((RANDOM % 9))"; insmod "$ko"
done
systemctl is-active pavo-rules
[[ $(systemctl show -P NRestarts pavo-rules) == 0 ]]
if [[ -e $leaks ]]; then
    # what's new is only told of once it's 5 s old, and not at the first look
    rmmod pavofs; sleep 6; for _ in 1 2 3; do echo scan > $leaks; done
    # the module's functions have no names any more, once it's gone: 0x and a number
    n=$(awk -v began="$began" '/^unreferenced/ { new = 0 } / jiffies / { new = $NF >= began } new && /^    0x[0-9a-f]+$/ { n++; new = 0 } END { print n + 0 }' $leaks); insmod "$ko"
    ((n == 0)) || { echo "leaked: $n objects"; exit 1; }
fi
echo ok
