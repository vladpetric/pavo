#!/bin/bash
# One tree built in two work trees, on one RAM store, with sharing (share.rs) and
# without: how long, and how much RAM after each. In the test VM as root, after
# `bench.sh cached` has filled its compiler cache; for the module that is loaded.
#   twotrees.sh REPS
set -e
here=$(cd "$(dirname "$0")" && pwd)
S=/dev/disk/by-id/virtio-pavoscratch; W=/mnt/bench; mkdir -p $W /mnt/pa /mnt/pb
export PATH=/var/tmp/bench/masq:$PATH VCACHE_CONFIG=/dev/null VCACHE_CXX_MANIFEST=1 KBUILD_BUILD_TIMESTAMP=2026-01-01 KBUILD_BUILD_USER=bench KBUILD_BUILD_HOST=bench
now() { date +%s.%N; }; shm() { awk '/^Shmem:/ {printf "%d", $2/1024}' /proc/meminfo; }
kw() { awk '{s+=$1} END {printf "%.2f", s/100}' <(for p in $(pgrep kworker/u); do awk '{print $14+$15}' /proc/$p/stat 2>/dev/null; done); }
echo "rep mode build_a build_b RAM_after_a RAM_after_b(MiB) kworkers_cpu_s umount_b umount_a"
for r in $(seq $1); do for o in share noshare; do
  wipefs -qa $S; mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 $S; mount $S $W
  for t in a b; do mkdir $W/$t; (cd /mnt/lower; git clean -xdfq -e /lost+found/); cp -a /mnt/lower/. $W/$t/; (cd $W/$t; git status --short >/dev/null); done
  cp -a /var/tmp/bench/vcache $W/vcache; export VCACHE_DIR=$W/vcache; sync; echo 3 > /proc/sys/vm/drop_caches
  python3 "$here/ignore-rules.py" $W/a > /tmp/rules.a; x=; [ $o = share ] || x=,noshare
  mount -t pavofs -o rules=/tmp/rules.a$x $W/a /mnt/pa; mount -t pavofs -o rules=/tmp/rules.a$x $W/b /mnt/pb
  b0=$(shm); k0=$(kw); line="$r $o"
  for t in a b; do export VCACHE_ROOTS=/mnt/p$t=/usr/src/linux; cd /mnt/p$t; make -s defconfig >/dev/null; t0=$(now); make -s -j20 vmlinux > /tmp/build.$t 2>&1; line="$line $(echo "$(now) - $t0" | bc)"; sleep 6; eval m$t=$(($(shm) - b0)); done
  cmp /mnt/pa/vmlinux /mnt/pb/vmlinux; line="$line $ma $mb $(echo "$(kw) - $k0" | bc)"; cd /
  for t in b a; do t0=$(now); umount /mnt/p$t; line="$line $(echo "$(now) - $t0" | bc)"; done
  cmp $W/a/vmlinux $W/b/vmlinux; umount $W; echo $line
done; done
dmesg | grep -iE "bug|oops|warn|pavofs:" | tail -5
