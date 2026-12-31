#!/bin/bash
# pjdfstest on the kernel module, in a test VM as root, over a new ext4, with a
# table of ignored names: everything in RAM, or a half of the names picked by
# their first random digit, so that most tests have files in both places.
#   kmod-pjd.sh ram|mixed|none [TEST...]
# In "mixed", a link from one to the other, or a move of what isn't a file with
# one name, is EXDEV, and what a test does after that fails too
# (and what is moved has a new inode number: in RAM they're from 2^62 on).
# So there a test file fails only if the first thing in it to go wrong is something else.
set -euo pipefail
D=$(mktemp -d ${KMOD_TMP:-/var/tmp}/kmod-pjd.XXXX)
trap 'cd /; umount -q "$D/m" 2> /dev/null || true; umount -q "$D/l" 2> /dev/null || true; rm -rf --one-file-system "$D"' EXIT
mkdir "$D/l" "$D/m"; truncate -s 4G "$D/img"; mkfs.ext4 -q "$D/img"; mount -o loop "$D/img" "$D/l"
mode=$1
case $mode in
    ram) echo '*' ;;
    mixed) echo 'pjdfstest_[0-7]*' ;;
    none) echo '# nothing' ;;
    *) sed -n '2,/^set/s/^# \{0,1\}//p' "$0"; exit 2 ;;
esac > "$D/rules"
shift
mount -t pavofs -o "rules=$D/rules" "$D/l" "$D/m"
cd "$D/m"
tests=${*:-/opt/pjdfstest/tests}
if [[ $mode != mixed ]]; then
    prove -r -j 8 $tests 2>&1 | grep -v '\.\. ok$' | tail -60
    exit "${PIPESTATUS[0]}"
fi
mkdir "$D/out"
find $tests -name '*.t' | xargs -P 8 -I{} sh -c 'mkdir "d$$"; cd "d$$"; sh "$1" > "$2/$(echo "$1" | tr / _)" 2>&1' sh {} "$D/out"
python3 - "$D/out" <<'PY'
import os, re, sys
clean = crossed = 0
bad = []
for f in sorted(os.listdir(sys.argv[1])):
    lines = open(os.path.join(sys.argv[1], f), errors="replace").read().splitlines()
    first = next((l for l in lines if l.startswith("not ok") and "# TODO" not in l), None)
    if not any(re.match("(not )?ok|1\\.\\.0", l) for l in lines): bad.append((f, "it said nothing"))
    elif first is None: clean += 1
    elif re.search(r"tried '(-\S+ \S+ )*(link|rename) .*got EXDEV|tried 'lstat .*expected (\S*,)?[4-9]\d{18}\b.*got", first):
        crossed += 1
        if os.environ.get("SHOW"): print(f"  {f}: {first}")
    else: bad.append((f, first))
print(f"{clean} test files clean, {crossed} up to a link or a move between RAM and below, {len(bad)} wrong")
for f, why in bad: print(f"  {f}: {why}")
sys.exit(bool(bad) or clean < 100)
PY
