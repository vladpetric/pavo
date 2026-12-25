#!/usr/bin/env bash
# Runs inside the VM as root: configures xfstests to test PAVO; with
# PAVO_KMOD=1, its kernel module, and then with PAVO_RULES=FILE, a table of
# names it keeps in RAM. The images grow to 20 GiB and more: PAVO_XFS_IMAGES is
# the directory they're in, if /var/lib hasn't the room.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
install -m 755 "$here/mount.fuse.pavo" /sbin/mount.fuse.pavo
# The lowers and logs live on their own ext4, apart from the crash test's disks.
images=${PAVO_XFS_IMAGES:-/var/lib}
img=$images/pavo-xfs.img
if ! mountpoint -q /mnt/xfsbase; then
    # ea_inode: xattr values up to 64 KiB, which xfstests expects of FUSE;
    # PAVO takes its limits from the lower filesystem.
    [[ -f $img ]] || { truncate -s 60G "$img"; mkfs.ext4 -q -F -O ea_inode "$img"; }
    mkdir -p /mnt/xfsbase
    mount -o loop "$img" /mnt/xfsbase
fi
# SCRATCH's lower is a filesystem of its own, as a scratch device would be:
# tests that fill it (generic/103) must not leave TEST full.
simg=$images/pavo-xfs-scratch.img
if ! mountpoint -q /mnt/xfsbase/pavo-scratch; then
    [[ -f $simg ]] || { truncate -s 20G "$simg"; mkfs.ext4 -q -F -O ea_inode "$simg"; }
    rm -rf /mnt/xfsbase/pavo-scratch /mnt/xfsbase/pavo-scratch.log
    mkdir -p /mnt/xfsbase/pavo-scratch
    mount -o loop "$simg" /mnt/xfsbase/pavo-scratch
fi
mkdir -p /mnt/xt-test /mnt/xt-scratch
cat > /var/lib/xfstests/local.config <<CFG
export FSTYP=fuse
export PAVO_XFS_BASE=/mnt/xfsbase
export FUSE_SUBTYP=.pavo
export TEST_DEV=pavo-test
export TEST_DIR=/mnt/xt-test
export SCRATCH_DEV=pavo-scratch
export SCRATCH_MNT=/mnt/xt-scratch
CFG
if [[ -n ${PAVO_KMOD:-} ]]; then
    # FSTYP stays fuse: what xfstests asks of a filesystem with no device.
    echo 'export PAVO_KMOD=1' >> /var/lib/xfstests/local.config
    [[ -z ${PAVO_RULES:-} ]] || echo "export PAVO_RULES=$PAVO_RULES" >> /var/lib/xfstests/local.config
    sed -i "s|-e 's/fuse.ceph-fuse/ceph-fuse/'|-e 's/fuse.ceph-fuse/ceph-fuse/' -e 's/^pavofs\$/fuse/'|" /var/lib/xfstests/common/rc
    grep -n "pavofs" /var/lib/xfstests/common/rc
    exit
fi
# xfstests compares df's type ("fuse.pavo") with \$FSTYP ("fuse").
sed -i "s|-e 's/fuse.ceph-fuse/ceph-fuse/'|-e 's/fuse.ceph-fuse/ceph-fuse/' -e 's/^fuse\\\\.pavo\$/fuse/'|" /var/lib/xfstests/common/rc
grep -n "fuse..pavo" /var/lib/xfstests/common/rc
