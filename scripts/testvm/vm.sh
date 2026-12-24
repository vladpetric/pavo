#!/usr/bin/env bash
# The PAVO test VM: create, start, stop, ssh, kill (power cut).
#
# The VM runs as a transient system unit, `pavo-testvm`, on the CPUs and memory
# given below (PAVO_VM_*; a host's own values can live in vm.local, next to
# this script, which git ignores). Disks live in $PAVO_VM_DIR. Guest disks,
# by serial: pavolog (log device), pavotest (xfstests TEST_DEV / lower fs),
# pavoscratch (xfstests SCRATCH_DEV), and pavowork, if there is a work.raw (big
# builds: workloads.sh).
#
# PAVO_VM_JUMP=HOST reaches a VM that runs on another host, through ssh to it:
# only ssh and scp-in then work here; the rest runs on that host.
#
# Usage: vm.sh create|start|stop|kill|pin|prealloc|status|
#   ssh [cmd...]|scp-in SRC DEST
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
[[ -f $here/vm.local ]] && . "$here/vm.local"

VM_DIR=${PAVO_VM_DIR:-/var/lib/pavo-vm}
IMAGE=${PAVO_VM_IMAGE:-$VM_DIR/noble-server-cloudimg-amd64.img}
QEMU=${PAVO_QEMU:-/usr/bin}
UNIT=pavo-testvm
SSH_PORT=${PAVO_VM_SSH_PORT:-22990}
SSH_KEY=${PAVO_VM_SSH_KEY:-$HOME/.ssh/pavo_testvm}
VCPU_CPUS=${PAVO_VM_CPUS:-0-7}
EMU_CPUS=${PAVO_VM_EMU_CPUS:-8}
MEM=${PAVO_VM_MEM:-16G}
MEM_MAX=${PAVO_VM_MEM_MAX:-20G}
SMP=${PAVO_VM_SMP:-8,sockets=1,cores=4,threads=2}
ROOT_SIZE=${PAVO_VM_ROOT_SIZE:-120G}
LOG_SIZE=${PAVO_VM_LOG_SIZE:-16G}
TEST_SIZE=${PAVO_VM_TEST_SIZE:-200G}
SCRATCH_SIZE=${PAVO_VM_SCRATCH_SIZE:-200G}
JUMP=${PAVO_VM_JUMP:-}

ssh_opts=(-i "$SSH_KEY" -p "$SSH_PORT" -o BatchMode=yes -o StrictHostKeyChecking=accept-new
          -o UserKnownHostsFile="$VM_DIR/known_hosts" -o ConnectTimeout=5 -o ServerAliveInterval=15)
[[ -n $JUMP ]] && ssh_opts+=(-J "$JUMP" -o HostKeyAlias="pavo-testvm-$JUMP")

create() {
    mkdir -p "$VM_DIR"
    if [[ -e $VM_DIR/root.qcow2 || -e $VM_DIR/root.raw ]]; then
        echo "$VM_DIR has a root disk; refusing to overwrite" >&2
        exit 1
    fi
    "$QEMU/qemu-img" convert -O qcow2 "$IMAGE" "$VM_DIR/root.qcow2"
    "$QEMU/qemu-img" resize "$VM_DIR/root.qcow2" "$ROOT_SIZE"
    truncate -s "$LOG_SIZE" "$VM_DIR/log.raw"
    truncate -s "$TEST_SIZE" "$VM_DIR/test.raw"
    truncate -s "$SCRATCH_SIZE" "$VM_DIR/scratch.raw"
    sed "s|@SSH_PUBKEY@|$(cat "$SSH_KEY.pub")|" "$here/user-data.in" > "$VM_DIR/user-data"
    printf 'instance-id: pavo-test-1\nlocal-hostname: pavo-test\n' > "$VM_DIR/meta-data"
    cloud-localds "$VM_DIR/seed.img" "$VM_DIR/user-data" "$VM_DIR/meta-data"
    echo "created $VM_DIR"
}

start() {
    if systemctl is-active --quiet "$UNIT"; then
        echo "$UNIT already running"
        return
    fi
    local root=$VM_DIR/root.raw fmt=raw disks
    [[ -e $root ]] || { root=$VM_DIR/root.qcow2 fmt=qcow2; }
    read -r -a disks <<< "$(disk root "$root" "$fmt" bootindex=0) $(disk log "$VM_DIR/log.raw" raw serial=pavolog)\
        $(disk test "$VM_DIR/test.raw" raw serial=pavotest) $(disk scratch "$VM_DIR/scratch.raw" raw serial=pavoscratch)\
        $([[ ! -e $VM_DIR/work.raw ]] || disk work "$VM_DIR/work.raw" raw serial=pavowork)"
    # cache=none: guest flushes reach the host device, and the host page cache
    # does not hide a power cut (see `kill`).
    sudo systemd-run --unit="$UNIT" --collect \
        -p User="$(id -un)" -p SupplementaryGroups=kvm \
        -p AllowedCPUs="$VCPU_CPUS,$EMU_CPUS" -p MemoryMax="$MEM_MAX" \
        "$QEMU/qemu-system-x86_64" -enable-kvm -machine q35 -cpu host,topoext=on \
        -smp "$SMP" -m "$MEM" \
        -display none -serial "file:$VM_DIR/serial.log" \
        -qmp "unix:$VM_DIR/qmp.sock,server=on,wait=off" \
        "${disks[@]}" \
        -drive "file=$VM_DIR/seed.img,format=raw,if=virtio,readonly=on" \
        -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:$SSH_PORT-:22" \
        -device virtio-net-pci,netdev=net0
    sleep 2 # QEMU's threads
    pin
    echo "started $UNIT; waiting for ssh"
    for _ in $(seq 1 120); do
        if ssh "${ssh_opts[@]}" pavo@127.0.0.1 true 2>/dev/null; then
            echo "ssh up"
            return
        fi
        sleep 5
    done
    echo "ssh did not come up; see $VM_DIR/serial.log" >&2
    exit 1
}

# A CPU list, 0-2,8, spelled out: 0 1 2 8.
cpus() {
    local r n ranges
    IFS=, read -r -a ranges <<< "$1"
    for r in "${ranges[@]}"; do
        for ((n = ${r%-*}; n <= ${r#*-}; n++)); do echo -n "$n "; done
    done
}

# The disks as a benchmark needs them: raw, and every block written, so that no
# guest write waits for the host's filesystem to allocate. Once, while the VM
# is stopped; what is on them stays.
prealloc() {
    if systemctl is-active --quiet "$UNIT"; then echo "vm.sh: stop the VM first" >&2; exit 1; fi
    if [[ ! -e $VM_DIR/root.raw ]]; then
        "$QEMU/qemu-img" convert -t none -O raw "$VM_DIR/root.qcow2" "$VM_DIR/root.raw"
        rm "$VM_DIR/root.qcow2"
    fi
    local d
    for d in root log test scratch; do
        # over itself: a hole is read as zeros, and written
        dd if="$VM_DIR/$d.raw" of="$VM_DIR/$d.raw" bs=4M conv=notrunc iflag=direct oflag=direct status=none
        sync "$VM_DIR/$d.raw"
    done
    ls -ls --block-size=M "$VM_DIR"/*.raw
}

# QEMU's arguments for disk $1, file $2, of format $3: past the host's page
# cache, on a thread of its own, as an SSD with 4 KiB blocks.
disk() {
    echo "-object iothread,id=io-$1" \
        "-drive file=$2,format=$3,if=none,id=$1,cache=none,aio=native" \
        "-device virtio-blk-pci,drive=$1,iothread=io-$1,physical_block_size=4096${4:+,$4}"
}

# Each vCPU on a CPU of its own. On CPUs the host isolates (isolcpus) nothing
# balances threads: left alone, all of them share the first CPU, and the guest
# sees 95% steal. PAVO_VM_CPUS lists the cores' first threads, then their
# second ones, in the same order; guest vCPUs 2n and 2n+1 are one core's.
pin() {
    local pid t n i=0 e=0 all emu
    read -r -a all <<< "$(cpus "$VCPU_CPUS")"
    read -r -a emu <<< "$(cpus "$EMU_CPUS")"
    pid=$(systemctl show -p MainPID --value "$UNIT")
    for t in /proc/"$pid"/task/*; do
        case $(< "$t/comm") in
            CPU\ *KVM)
                n=$(< "$t/comm"); n=${n#CPU }; n=${n%/KVM}
                i=$((n / 2 + n % 2 * ${#all[@]} / 2))
                taskset -pc "${all[$i]:?PAVO_VM_CPUS has fewer CPUs than vCPUs}" "${t##*/}" > /dev/null ;;
            # QEMU's own: the main thread, and one per disk
            *) taskset -pc "${emu[$((e++ % ${#emu[@]}))]}" "${t##*/}" > /dev/null || true ;;
        esac
    done
}

qmp() {
    printf '{"execute":"qmp_capabilities"}\n{"execute":"%s"}\n' "$1" |
        sudo nc -U -q 2 "$VM_DIR/qmp.sock" > /dev/null
}

if [[ -n $JUMP && ${1:-} != ssh && ${1:-} != scp-in ]]; then
    echo "vm.sh: run '${1:-}' on $JUMP itself" >&2
    exit 2
fi

case ${1:-} in
    create) create ;;
    start) start ;;
    stop)
        ssh "${ssh_opts[@]}" pavo@127.0.0.1 sudo systemctl poweroff || true
        for _ in $(seq 1 60); do systemctl is-active --quiet "$UNIT" || exit 0; sleep 2; done
        echo "guest did not power off; use kill" >&2
        exit 1
        ;;
    kill)
        # A power cut: QEMU dies without flushing. With cache=none every write
        # the guest saw complete is already on the host device, so this models
        # a power cut on a drive with power-loss protection; dm-log-writes
        # inside the guest covers volatile write caches.
        sudo systemctl kill -s KILL "$UNIT" || true
        ;;
    reset) qmp system_reset ;;
    pin) pin ;;
    prealloc) prealloc ;;
    status) systemctl status "$UNIT" --no-pager | head -5 ;;
    ssh) shift; exec ssh "${ssh_opts[@]}" pavo@127.0.0.1 "$@" ;;
    scp-in) shift; exec scp "${ssh_opts[@]/#-p/-P}" "$1" "pavo@127.0.0.1:$2" ;;
    *) echo "usage: $0 create|start|stop|kill|reset|pin|prealloc|status|ssh [cmd...]|scp-in SRC DEST" >&2; exit 2 ;;
esac
