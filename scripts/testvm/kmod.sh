#!/bin/bash
# The kernel module, built and loaded in the test VM: kmod.sh build | load.
#
#   build   kernel/src copied over what is there, and made; its errors, or
#           the module's size. ~/kr/src keeps its build output, so a small
#           change takes seconds.
#   load    the old module out, the new one in; what it logged.
#
# The module never runs anywhere but a test VM. cargo's dependencies are
# expected in ~/kr/src/cargo-vendor (kernel/DESIGN.md).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
vm() { "$here/vm.sh" ssh "$@"; }
vm 'test -e ~/.cargo/env -a -d ~/kr/src/cargo-vendor' ||
    { echo "kmod.sh: no Rust toolchain or crates in this VM (PAVO_VM_JUMP picks another)" >&2; exit 2; }

case "${1:-}" in
build)
    tar -c -C "$root/kernel" src | vm 'mkdir -p ~/kr && tar -x -C ~/kr'
    # a failed build must not leave the last one's module to be loaded
    vm '. ~/.cargo/env; cd ~/kr/src/bcachefs && rm -f bcachefs.ko
        make -j"$(nproc)" -C /lib/modules/$(uname -r)/build M=$PWD modules > /tmp/kr.out 2>&1; rc=$?
        # the errors, and the warnings about our own files
        awk "BEGIN { RS = \"\"; ORS = \"\\n\\n\" } /(^|\\n)error|\\*\\*\\*|undefined/ || (/(^|\\n)warning/ && /pavo\\/|lower.rs/)" \
            /tmp/kr.out | head -'${KMOD_LINES:-150}'
        [ $rc = 0 ] && ls -l bcachefs.ko; exit $rc'
    ;;
load)
    vm 'sudo sh -c "dmesg -C; if [ -d /sys/module/bcachefs ]; then rmmod bcachefs; fi
        insmod /home/pavo/kr/src/bcachefs/bcachefs.ko; dmesg"'
    ;;
*)
    sed -n '2,/^set/s/^# \{0,1\}//p' "$0"; exit 2 ;;
esac
