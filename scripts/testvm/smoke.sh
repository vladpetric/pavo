#!/usr/bin/env bash
# Runs inside the VM against a mounted PAVO at $1: a little of everything.
set -euo pipefail
m=$1
cd "$m"
mkdir -p s/a/b s/c
echo hello > s/a/f1
printf 'x%.0s' $(seq 1 10000) > s/a/big
dd if=/dev/urandom of=s/rand bs=1M count=8 status=none
cp s/rand s/rand2
dd if=/dev/zero of=s/rand2 bs=4096 seek=3 count=2 conv=notrunc status=none
ln s/a/f1 s/c/hard
ln -s ../a/f1 s/c/sym
mkfifo s/c/fifo
mv s/a/b s/c/b2
mv s/a/big s/c/big
echo replaced > s/new && mv s/new s/c/big
truncate -s 100000 s/a/f1
truncate -s 3 s/a/f1
chmod 4751 s/a/f1
setfattr -n user.k -v v1 s/a/f1
setfattr -n user.gone -v x s/a/f1 && setfattr -x user.gone s/a/f1
fallocate -p -o 4096 -l 8192 s/rand
touch -d '2001-02-03 04:05:06.123456789' s/c/big
# Rename a whole tree, then delete part of it.
mv s/c s/d
rm -rf s/d/b2
# Edit tracked files in the checkout, the way git and editors do.
x=$(ls -d xfstests* | head -1)
echo '// pavo' >> $x/README
sed -i 's/the/THE/' $x/Makefile
git -C $x mv LICENSES LICENSES-moved
rm -f $x/MAINTAINERS
echo done
