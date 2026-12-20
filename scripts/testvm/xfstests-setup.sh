#!/usr/bin/env bash
# Runs inside the VM as root: configures xfstests to test PAVO.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
install -m 755 "$here/mount.fuse.pavo" /sbin/mount.fuse.pavo
mkdir -p /mnt/xt-test /mnt/xt-scratch
cat > /var/lib/xfstests/local.config <<CFG
export FSTYP=fuse
export FUSE_SUBTYP=.pavo
export TEST_DEV=pavo-test
export TEST_DIR=/mnt/xt-test
export SCRATCH_DEV=pavo-scratch
export SCRATCH_MNT=/mnt/xt-scratch
CFG
# xfstests compares df's type ("fuse.pavo") with \$FSTYP ("fuse").
sed -i "s|-e 's/fuse.ceph-fuse/ceph-fuse/'|-e 's/fuse.ceph-fuse/ceph-fuse/' -e 's/^fuse\\\\.pavo\$/fuse/'|" /var/lib/xfstests/common/rc
grep -n "fuse..pavo" /var/lib/xfstests/common/rc
