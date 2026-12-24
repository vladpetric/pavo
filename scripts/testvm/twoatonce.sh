#!/bin/bash
# One tree built in two work trees at the same time, on one RAM store of each
# size, with sharing and without: how long, the most RAM there was, and what went
# below. As twotrees.sh.
#   twoatonce.sh REPS SIZE...
set -e
here=$(cd "$(dirname "$0")" && pwd)
S=/dev/disk/by-id/virtio-pavoscratch; W=/mnt/bench; mkdir -p $W /mnt/pa /mnt/pb
export PATH=/var/tmp/bench/masq:$PATH VCACHE_CONFIG=/dev/null VCACHE_CXX_MANIFEST=1 KBUILD_BUILD_TIMESTAMP=2026-01-01 KBUILD_BUILD_USER=bench KBUILD_BUILD_HOST=bench
now() { date +%s.%N; }; shm() { awk '/^Shmem:/ {printf "%d", $2/1024}' /proc/meminfo; }
below() { sync -f $W; df --output=used -BM $W | tail -1 | tr -dc 0-9; }
reps=$1; shift
echo "rep size mode seconds most_RAM RAM_after below_after(MiB)"
for r in $(seq "$reps"); do for size in "$@"; do for o in share noshare; do
  wipefs -qa $S; mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 $S; mount $S $W
  (cd /mnt/lower; git clean -xdfq -e /lost+found/)
  for t in a b; do mkdir $W/$t; cp -a /mnt/lower/. $W/$t/; (cd $W/$t; git status --short >/dev/null); done
  cp -a /var/tmp/bench/vcache $W/vcache; export VCACHE_DIR=$W/vcache; sync; echo 3 > /proc/sys/vm/drop_caches
  "$here/ignore-rules.py" $W/a > /tmp/rules.a; x=; [ $o = share ] || x=,noshare
  for t in a b; do mount -t pavofs -o rules=/tmp/rules.a,size=$size$x $W/$t /mnt/p$t; done
  b0=$(shm); d0=$(below); rm -f /tmp/most
  (m=0; while :; do s=$(shm); [ "$s" -le $m ] || { m=$s; echo $m > /tmp/most; }; sleep 0.1; done) & watch=$!
  t0=$(now); jobs=()
  for t in a b; do (cd /mnt/p$t; export VCACHE_ROOTS=/mnt/p$t=/usr/src/linux; make -s defconfig >/dev/null; make -s -j20 vmlinux > /tmp/build.$t 2>&1) & jobs+=($!); done
  for j in "${jobs[@]}"; do wait $j; done
  s=$(echo "$(now) - $t0" | bc); sleep 8; kill $watch; wait $watch 2>/dev/null || true
  cmp /mnt/pa/vmlinux /mnt/pb/vmlinux
  echo "$r $size $o $s $(($(< /tmp/most) - b0)) $(($(shm) - b0)) $(($(below) - d0))"
  umount /mnt/pa; umount /mnt/pb; cmp $W/a/vmlinux $W/b/vmlinux; umount $W
done; done; done
dmesg | grep -iE "bug|oops|warn|not written" | grep -v "report a bug" | tail -5
