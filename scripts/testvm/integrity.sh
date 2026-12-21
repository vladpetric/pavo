#!/usr/bin/env bash
# Bit flips in the RAM tier (DESIGN.md §10). Runs inside the VM as root.
#
# Flips go through PAVO's debug hooks (pavo mount --debug-hooks). After each
# flip the kernel page cache is dropped, so reads reach the daemon. Checks:
#   persistent file, data bit flipped  -> read repaired from the lower copy
#   persistent file, CRC flipped       -> CRC fixed, read correct
#   ignored file, data bit flipped     -> EIO (no second copy); not spilled
#   scrubber                           -> finds and repairs a flip by itself
#   partial write into a corrupt block -> repaired, then merged
#   clean unmount                      -> lower copies byte-exact
set -euo pipefail

W=/var/lib/pavo-it
LOWER=/mnt/it-lower
MNT=/mnt/it-pavo
LOG=$W/log
UNIT=pavo-it

fail() { echo "FAIL: $*" >&2; exit 1; }
stats() { getfattr --only-values -n trusted.pavo.debug.stats "$MNT" 2> /dev/null; }
stat_of() { stats | tr ' ' '\n' | sed -n "s/^$1=//p"; }
drop() { sync; echo 3 > /proc/sys/vm/drop_caches; }
flip() { setfattr -n trusted.pavo.debug.flip -v "$2 $3" "$MNT/$1"; }

cleanup() {
    umount "$MNT" 2> /dev/null || true
    for _ in $(seq 1 100); do systemctl is-active --quiet "$UNIT" || break; sleep 0.1; done
    umount "$LOWER" 2> /dev/null || true
}
trap cleanup EXIT

cleanup
rm -rf "$W"
mkdir -p "$W" "$LOWER" "$MNT"
truncate -s 4G "$W/img"
mkfs.ext4 -q -F "$W/img"
mount -o loop "$W/img" "$LOWER"
git init -q "$LOWER"
printf '*.o\n' > "$LOWER/.gitignore"
pavo format-log "$LOG" --size 256M > /dev/null
systemd-run --quiet --collect --unit="$UNIT" -p StandardOutput=append:/var/log/pavo-it.log \
    -p StandardError=append:/var/log/pavo-it.log \
    pavo mount --lower "$LOWER" --log "$LOG" --debug-hooks --scrub-interval 0 "$MNT"
for _ in $(seq 1 100); do mountpoint -q "$MNT" && break; sleep 0.1; done
mountpoint -q "$MNT" || fail "mount"

head -c 65536 /dev/urandom > "$W/ref"

echo "1. persistent file, data bit flipped"
cp "$W/ref" "$MNT/p.dat"
sync "$MNT/p.dat"
flip p.dat 5000 3
drop
cmp -s "$MNT/p.dat" "$W/ref" || fail "p.dat differs after repair"
[[ $(stat_of repaired) == 1 ]] || fail "repaired=$(stat_of repaired), want 1"

echo "2. persistent file, CRC flipped"
setfattr -n trusted.pavo.debug.crc -v 2 "$MNT/p.dat"
drop
cmp -s "$MNT/p.dat" "$W/ref" || fail "p.dat differs after CRC repair"
[[ $(stat_of repaired) == 2 ]] || fail "repaired=$(stat_of repaired), want 2"

echo "3. ignored file, data bit flipped"
cp "$W/ref" "$MNT/x.o"
flip x.o 70 0
drop
if cat "$MNT/x.o" > /dev/null 2>&1; then fail "reading a corrupt ignored file succeeded"; fi
[[ $(stat_of unrepairable) -ge 1 ]] || fail "unrepairable=$(stat_of unrepairable)"

echo "4. scrubber"
cp "$W/ref" "$MNT/q.dat"
sync "$MNT/q.dat"
before=$(stat_of repaired)
flip q.dat 20000 1
setfattr -n trusted.pavo.debug.scrub -v 1 "$MNT"
[[ $(stat_of repaired) == $((before + 1)) ]] || fail "scrub: repaired=$(stat_of repaired), want $((before + 1))"
drop
cmp -s "$MNT/q.dat" "$W/ref" || fail "q.dat differs after scrub"

echo "5. partial write into a corrupt block"
cp "$W/ref" "$MNT/r.dat"
sync "$MNT/r.dat"
flip r.dat 9000 5
drop
printf 'HELLO' | dd of="$MNT/r.dat" bs=1 seek=8300 conv=notrunc status=none
cp "$W/ref" "$W/ref-r"
printf 'HELLO' | dd of="$W/ref-r" bs=1 seek=8300 conv=notrunc status=none
drop
cmp -s "$MNT/r.dat" "$W/ref-r" || fail "r.dat differs after a write into a repaired block"

echo "6. clean unmount: lower copies exact, corrupt ignored file not written"
umount "$MNT"
for _ in $(seq 1 100); do systemctl is-active --quiet "$UNIT" || break; sleep 0.1; done
cmp -s "$LOWER/p.dat" "$W/ref" || fail "lower p.dat"
cmp -s "$LOWER/q.dat" "$W/ref" || fail "lower q.dat"
cmp -s "$LOWER/r.dat" "$W/ref-r" || fail "lower r.dat"
[[ ! -e $LOWER/x.o ]] || fail "the corrupt ignored file reached the lower filesystem"

echo "integrity: all checks passed"
