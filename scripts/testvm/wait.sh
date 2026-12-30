#!/usr/bin/env bash
# Wait for a job that runs as a systemd unit in the test VM, and print what it printed.
#
# usage: wait.sh UNIT OUT DONE [stuck.py's options]
#   OUT is the file in the VM it prints to, DONE a line it ends with.
#
# Ends too, and says so, when the job has stopped without DONE (ENDED EARLY), when
# stuck.py finds it stuck (STUCK, with what each process waits for), and when the VM
# hasn't answered for $PAVO_WAIT_ANSWER minutes, or 45 (NO ANSWER): one that's short of
# memory may take many. Exits 0 only for DONE.
set -uo pipefail
vm() { timeout 60 "$(dirname "$0")/vm.sh" ssh "$@"; }
unit=$1 out=$2 fin=$3; shift 3; dir=$(dirname "$0"); w=$unit-stuck

start() {
    vm 'cat > /tmp/stuck.py' < "$dir/stuck.py" &&
    vm "sudo systemctl stop $w 2>/dev/null; sudo rm -f $out.stuck
        sudo systemd-run --quiet --collect --unit $w -p StandardOutput=file:$out.stuck -p StandardError=file:$out.stuck \
            python3 /tmp/stuck.py $unit $out ${*@Q}"
}
# Asked less often while it doesn't answer: each try costs it memory.
answered=$SECONDS
unanswered() {
    if ((SECONDS - answered >= ${PAVO_WAIT_ANSWER:-45} * 60)); then echo "NO ANSWER from the VM"; exit 4; fi
    sleep 120
}
until start "$@"; do unanswered; done

answered=$SECONDS
while :; do
    # shellcheck disable=SC2016
    s=$(vm "if grep -q '^$fin' $out; then echo done; elif grep -q ^STUCK $out.stuck; then echo stuck
            elif ! systemctl is-active -q $unit; then sleep 2; grep -q '^$fin' $out && echo done || echo early
            elif ! systemctl is-active -q $w; then echo unwatched; else echo going; fi" 2>/dev/null)
    case $s in
    going) answered=$SECONDS ;;
    '') unanswered; continue ;;
    *) break ;;
    esac
    sleep 30
done
until vm "cat $out"; do unanswered; done
case $s in
done) echo DONE; vm "sudo systemctl stop $w" 2>/dev/null; exit 0 ;;
early) echo "ENDED EARLY: no $fin"; exit 1 ;;
unwatched) echo "NOT WATCHED: stuck.py stopped"; vm "cat $out.stuck"; exit 2 ;;
stuck) vm "cat $out.stuck; sudo dmesg | tail -150"; exit 3 ;;
esac
