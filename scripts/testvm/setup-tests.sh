#!/usr/bin/env bash
# Runs inside the test VM: builds and installs the filesystem test suites.
#   xfstests -> /opt/xfstests (also provides fsx and fsstress)
#   pjdfstest -> /opt/pjdfstest
set -euo pipefail

sudo install -d -o "$(id -un)" /opt/src
cd /opt/src

if [[ ! -d xfstests-dev ]]; then
    git clone --depth 1 https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git
fi
(cd xfstests-dev && make -j"$(nproc)" && sudo make install)
# xfstests runs tests as these users and groups.
for u in fsgqa fsgqa2 123456-fsgqa; do id "$u" > /dev/null 2>&1 || sudo useradd -m "$u"; done
getent group fsgqa > /dev/null || sudo groupadd fsgqa

if [[ ! -d pjdfstest ]]; then
    git clone --depth 1 https://github.com/pjd/pjdfstest.git
fi
(cd pjdfstest && autoreconf -ifs && ./configure && make -j"$(nproc)" pjdfstest)
sudo rm -rf /opt/pjdfstest
sudo cp -a pjdfstest /opt/pjdfstest

echo "test suites installed"
