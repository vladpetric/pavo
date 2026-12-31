#!/bin/bash
# Crashes during the unmount that writes ignored files below, for the kernel
# module, in a test VM as root. The disk is stopped at a random moment of the
# unmount and copied as it is, without telling the filesystem; the copy is
# mounted, as after a crash. An ignored file there is whole or missing, a
# tracked one is there, and the next mount clears up.
#   kmod-spill-crash.sh [ROUNDS] [SEED]
set -euo pipefail
D=$(mktemp -d ${KMOD_TMP:-/var/tmp}/kmod-crash.XXXX) N=pavo-crash-$$
cleanup() {
    cd /; dmsetup resume "$N" 2> /dev/null || true; wait
    for m in m2 l2 m l; do umount -q "$D/$m" 2> /dev/null || true; done
    dmsetup remove --retry "$N" 2> /dev/null || true; [[ -z ${dev:-} ]] || losetup -d "$dev"
    rm -rf --one-file-system "$D"
}
trap cleanup EXIT
mkdir "$D"/{l,m,l2,m2}; printf '%s\n' '*.o' 'out/' > "$D/rules"; RANDOM=${2:-1}
declare -A took
whole=0 none=0 some=0
for round in $(seq "${1:-40}"); do
    rm -f "$D/img"; truncate -s 1G "$D/img"; mkfs.ext4 -q "$D/img"; dev=$(losetup -f --show "$D/img")
    dmsetup create "$N" --table "0 $(blockdev --getsz "$dev") linear $dev 0"
    mount "/dev/mapper/$N" "$D/l"; mkdir -p "$D/l/src"
    for i in $(seq 50); do echo "tracked $i" > "$D/l/src/$i.c"; done; sync -f "$D/l"
    # half with room for all in RAM, half with little
    size=$((RANDOM % 2 ? 512 : 4))M
    mount -t pavofs -o "rules=$D/rules,size=$size" "$D/l" "$D/m"
    python3 - "$D/m" "$round" "$D/want" <<'PY'
import hashlib, os, random, sys
r = random.Random(int(sys.argv[2])); os.chdir(sys.argv[1]); want = open(sys.argv[3], "w")
names = [f"src/{i}.o" for i in range(300)] + [f"out/{i % 7}/{i}" for i in range(1500)]
for n in names:
    os.makedirs(os.path.dirname(n), exist_ok=True)
    data = r.randbytes(r.choice((10, 3000, 20000, 90000)))
    open(n, "wb").write(data); print(hashlib.sha256(data).hexdigest(), n, file=want)
PY
    # the first of each size isn't cut, but timed
    began=$(date +%s%N)
    if [[ -z ${took[$size]:-} ]]; then
        umount -i "$D/m"; took[$size]=$(($(date +%s%N) - began))
        u=
    else
        umount -i "$D/m" & u=$!
        sleep "$(awk -v r=$RANDOM -v t="${took[$size]}" 'BEGIN { print r / 32768 * t / 1e9 }')"
    fi
    dmsetup suspend --noflush --nolockfs "$N"; cp --sparse=always "$D/img" "$D/crash"; dmsetup resume "$N"
    [[ -z $u ]] || wait "$u"
    umount "$D/l"
    mount -o loop "$D/crash" "$D/l2"
    mount -t pavofs -o "rules=$D/rules" "$D/l2" "$D/m2"
    python3 - "$D/m2" "$D/want" <<'PY' && r=0 || r=$?
import hashlib, os, sys
os.chdir(sys.argv[1]); there = missing = 0; bad = []
for l in open(sys.argv[2]):
    h, n = l.split()
    try: d = open(n, "rb").read()
    except FileNotFoundError: missing += 1; continue
    there += 1
    if hashlib.sha256(d).hexdigest() != h: bad.append((n, len(d)))
for i in range(1, 51):
    if open(f"src/{i}.c").read() != f"tracked {i}\n": bad.append(f"src/{i}.c")
if os.path.exists(".pavo"): bad.append("what the spill left")
if bad: print(f"{len(bad)} wrong, {there} there: {bad[:4]}"); sys.exit(9)
sys.exit(0 if not missing else 1 if not there else 2)
PY
    umount "$D/m2" "$D/l2"; dmsetup remove --retry "$N"; losetup -d "$dev"; dev=
    case $r in
        0) whole=$((whole + 1)) ;; 1) none=$((none + 1)) ;; 2) some=$((some + 1)) ;;
        *) echo "round $round, size=$size: FAILED"; exit 1 ;;
    esac
done
echo "crashed $((whole + none + some)) times: $none before any file was in place, $some with some, $whole with all; none damaged"
((none && whole)) # or it never hit the unmount
