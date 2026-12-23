#!/usr/bin/env python3
"""A command's I/O, in the test VM as root, in the broad sense: all that has to do
with files, from an open() that finds it in memory to a disk's flush.
    io-metrics.py [--trace] [--disk DEV] --out FILE.json -- COMMAND...
    io-metrics.py --report FILE.json...

Always: seconds, CPU time, the time in which some or all of its tasks were stalled
on I/O (PSI), and what the disk did meanwhile and in a sync after. These are the
kernel's own counts, and cost nothing. What the command prints is dropped.

With --trace, for each kind of call: how many, their total time, how much of that
the caller was waiting (off the CPU, not for want of one), and percentiles; and
the same of page faults on files and of the disk's requests. Tracing slows it all
down: compare traced runs with each other, and take seconds from the others.
Reads and writes are those of regular files. A call's time is summed over tasks,
so with 20 of them it can be 20 times the clock's."""
import argparse
import json
import os
import subprocess
import sys
import tempfile
import time

CG = "/sys/fs/cgroup/io-metrics"
# x86-64's numbers
CALLS = {
    "open": [2, 85, 257, 437], "close": [3, 436], "stat": [4, 5, 6, 262, 332, 21, 269, 439, 89, 267],
    "list": [78, 217], "unlink": [87, 263, 84], "rename": [82, 264, 316], "make name": [83, 258, 86, 88, 265, 266, 133, 259],
    "fsync": [74, 75, 26, 306, 277], "truncate, fallocate": [76, 77, 285], "copy, clone": [326, 40],
    "change attributes": [90, 91, 268, 92, 93, 94, 260, 132, 235, 261, 280], "exec": [59, 322], "mmap": [9],
    "xattr": list(range(188, 200)),
}
PROGRAM = """
tracepoint:raw_syscalls:sys_enter /cgroup == CGID && @class[args.id]/ { @t[tid] = nsecs; @c[tid] = @class[args.id]; @off[tid] = 0; }
tracepoint:raw_syscalls:sys_exit /@t[tid]/ {
    $c = @c[tid]; $d = nsecs - @t[tid];
    @call[$c] = hist($d, 3); @sum[$c] = sum($d); @wait[$c] = sum(@off[tid]);
    delete(@t[tid]); delete(@c[tid]); delete(@off[tid]);
}
fentry:vfs_read /cgroup == CGID && (args.file->f_inode->i_mode & 0170000) == 0100000/ { @t[tid] = nsecs; @c[tid] = 101; @off[tid] = 0; }
fentry:vfs_readv /cgroup == CGID && (args.file->f_inode->i_mode & 0170000) == 0100000/ { @t[tid] = nsecs; @c[tid] = 101; @off[tid] = 0; }
fentry:vfs_write /cgroup == CGID && (args.file->f_inode->i_mode & 0170000) == 0100000/ { @t[tid] = nsecs; @c[tid] = 102; @off[tid] = 0; }
fentry:vfs_writev /cgroup == CGID && (args.file->f_inode->i_mode & 0170000) == 0100000/ { @t[tid] = nsecs; @c[tid] = 102; @off[tid] = 0; }
fexit:vfs_read, fexit:vfs_readv, fexit:vfs_write, fexit:vfs_writev /@c[tid] > 100/ {
    $c = @c[tid]; $d = nsecs - @t[tid];
    @call[$c] = hist($d, 3); @sum[$c] = sum($d); @wait[$c] = sum(@off[tid]);
    delete(@t[tid]); delete(@c[tid]); delete(@off[tid]);
}
fentry:handle_mm_fault /cgroup == CGID && args.vma->vm_file != 0 && !@t[tid]/ { @ft[tid] = nsecs; @off[tid] = 0; }
fexit:handle_mm_fault /@ft[tid]/ {
    $d = nsecs - @ft[tid];
    @call[103] = hist($d, 3); @sum[103] = sum($d); @wait[103] = sum(@off[tid]);
    delete(@ft[tid]); delete(@off[tid]);
}
tracepoint:sched:sched_switch {
    if (args.prev_state != 0 && (@t[args.prev_pid] || @ft[args.prev_pid])) { @o[args.prev_pid] = nsecs; }
    if (@o[args.next_pid]) { @off[args.next_pid] += nsecs - @o[args.next_pid]; delete(@o[args.next_pid]); }
}
tracepoint:sched:sched_process_exit { delete(@t[tid]); delete(@c[tid]); delete(@off[tid]); delete(@ft[tid]); delete(@o[tid]); }
tracepoint:block:block_rq_issue /args.dev == DISK/ { @rq[args.sector, args.nr_sector] = nsecs; }
tracepoint:block:block_rq_complete /args.dev == DISK && @rq[args.sector, args.nr_sector]/ {
    $w = strncmp(args.rwbs, "R", 1) == 0 ? 201 : strncmp(args.rwbs, "W", 1) == 0 ? 202 : 203;
    $d = nsecs - @rq[args.sector, args.nr_sector];
    @call[$w] = hist($d, 3); @sum[$w] = sum($d);
    delete(@rq[args.sector, args.nr_sector]);
}
END { clear(@class); clear(@t); clear(@c); clear(@off); clear(@ft); clear(@o); clear(@rq); }
"""
NAMES = {101: "read", 102: "write", 103: "page fault", 201: "disk read", 202: "disk write", 203: "disk flush, discard"}


def disk_counts(dev):
    for line in open("/proc/diskstats"):
        f = line.split()
        if f[2] == dev:
            # requests, MiB; and the time in which it had any
            return {"reads": int(f[3]), "read_mib": int(f[5]) / 2048, "writes": int(f[7]), "written_mib": int(f[9]) / 2048,
                    "busy_s": int(f[12]) / 1000}
    sys.exit(f"no disk {dev}")


def cgroup_counts():
    cpu = dict(l.split() for l in open(f"{CG}/cpu.stat"))
    psi = {}
    for l in open(f"{CG}/io.pressure"):
        kind, *rest = l.split()
        psi[kind] = int(rest[-1].split("=")[1]) / 1e6
    return {"user_s": int(cpu["user_usec"]) / 1e6, "system_s": int(cpu["system_usec"]) / 1e6,
            "io_stalled_some_s": psi["some"], "io_stalled_all_s": psi["full"]}


def percentile(buckets, total, p):
    """The upper end of the bucket that has it: at most 1/8 too high."""
    left = total * p
    for b in buckets:
        left -= b["count"]
        if left <= 0:
            return b.get("max", b["min"])
    return buckets[-1].get("max", buckets[-1]["min"])


def traced(lines):
    maps = {}
    for line in lines:
        d = json.loads(line)
        if d.get("type") in ("map", "hist", "stats"):
            for name, v in d["data"].items():
                maps[name] = v
        elif d.get("type") == "lost_events":
            sys.exit(f"events were lost: {d}")
    ids = dict(enumerate(CALLS, 1)) | NAMES
    out = {}
    for key, buckets in maps.get("@call", {}).items():
        n = sum(b["count"] for b in buckets)
        ps = {f"p{str(p * 100).rstrip('0').rstrip('.')}_us": percentile(buckets, n, p) / 1000 for p in (0.5, 0.9, 0.99, 0.999)}
        out[ids[int(key)]] = {
            "count": n, "total_s": maps["@sum"][key] / 1e9,
            **({} if int(key) > 200 else {"waiting_s": maps.get("@wait", {}).get(key, 0) / 1e9}),
            **ps, "max_us": buckets[-1].get("max", buckets[-1]["min"]) / 1000, "histogram_ns": buckets,
        }
    return out


def measure(a):
    dev = os.path.basename(os.path.realpath(a.disk)) if a.disk else None
    if os.path.isdir(CG):
        os.rmdir(CG)
    os.mkdir(CG)
    tracer = None
    if a.trace:
        major, minor = map(int, open(f"/sys/class/block/{dev}/dev").read().split(":"))
        classes = "".join(f"@class[{nr}] = {i}; " for i, nrs in enumerate(CALLS.values(), 1) for nr in nrs)
        program = f"BEGIN {{ {classes} }}\n" + PROGRAM.replace("CGID", str(os.stat(CG).st_ino)).replace("DISK", str(major << 20 | minor))
        result, errors = tempfile.TemporaryFile("w+"), tempfile.TemporaryFile("w+")
        tracer = subprocess.Popen(["bpftrace", "-f", "json", "-e", program], stdout=result, stderr=errors,
                                  env=os.environ | {"BPFTRACE_MAX_MAP_KEYS": "100000"})
        while '"attached_probes"' not in (result.seek(0), result.read())[1]:
            if tracer.poll() is not None:
                errors.seek(0)
                sys.exit(f"bpftrace: {errors.read()}")
            time.sleep(0.1)
        result.seek(0, 2)
        time.sleep(0.5)

    before = disk_counts(dev) if dev else {}
    # into the group before it is anything
    enter = lambda: open(f"{CG}/cgroup.procs", "w").write("0")
    t = time.monotonic()
    rc = subprocess.run(a.command, preexec_fn=enter, stdout=subprocess.DEVNULL).returncode
    m = {"seconds": time.monotonic() - t, "command": a.command, "exit": rc, "traced": bool(a.trace), **cgroup_counts()}
    if dev:
        m["disk"] = {k: v - before[k] for k, v in disk_counts(dev).items()}
    if tracer:
        tracer.send_signal(2)
        if tracer.wait() != 0:
            errors.seek(0)
            sys.exit(f"bpftrace: {errors.read()}")
        result.seek(0)
        m["calls"] = traced(l for l in result if l.strip())
    if dev:
        t = time.monotonic()
        os.sync()
        m["sync_after_s"] = time.monotonic() - t
        m["disk_with_sync"] = {k: v - before[k] for k, v in disk_counts(dev).items()}
    for _ in range(50):
        try:
            os.rmdir(CG)
            break
        except OSError: # something it left is running
            time.sleep(0.1)
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    json.dump(m, open(a.out, "w"), indent=1)
    print(f"{m['seconds']:.3f}\t{m.get('sync_after_s', 0):.3f}")
    sys.exit(rc)


def report(files):
    for f in files:
        m = json.load(open(f))
        d = m.get("disk_with_sync", {})
        print(f"\n{os.path.basename(f)}: {m['seconds']:.2f} s{' (traced)' if m['traced'] else ''}, CPU {m['user_s']:.1f} user + "
              f"{m['system_s']:.1f} system; I/O stalled some task {m['io_stalled_some_s']:.2f} s, all {m['io_stalled_all_s']:.2f} s")
        if d:
            print(f"  disk, with the sync after: {d['written_mib']:.0f} MiB written in {d['writes']} requests, {d['read_mib']:.0f} read in {d['reads']}")
        if "calls" not in m:
            continue
        calls = {k: v for k, v in m["calls"].items() if not k.startswith("disk")}
        print(f"  file calls and faults: {sum(c['total_s'] for c in calls.values()):.1f} s, of it waiting {sum(c['waiting_s'] for c in calls.values()):.1f} s")
        print(f"  {'':22}{'count':>10}{'total s':>9}{'waiting':>9}{'p50 us':>9}{'p90':>9}{'p99':>9}{'p99.9':>10}{'max':>11}")
        for name, c in sorted(m["calls"].items(), key=lambda x: (x[0].startswith("disk"), -x[1]["total_s"])):
            print(f"  {name:22}{c['count']:>10}{c['total_s']:>9.2f}{c.get('waiting_s', 0):>9.2f}{c['p50_us']:>9.1f}{c['p90_us']:>9.1f}"
                  f"{c['p99_us']:>9.1f}{c['p99.9_us']:>10.1f}{c['max_us']:>11.1f}")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--trace", action="store_true")
    p.add_argument("--disk")
    p.add_argument("--out")
    p.add_argument("--report", nargs="+")
    p.add_argument("command", nargs="*")
    a = p.parse_args()
    if a.report:
        return report(a.report)
    if not a.out or not a.command or a.trace and not a.disk:
        p.error("--out and a command are needed, and with --trace a --disk")
    measure(a)


main()
