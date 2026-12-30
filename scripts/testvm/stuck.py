#!/usr/bin/env python3
"""Watch a test job that runs as a systemd unit, and say so when it's stuck.

usage: stuck.py UNIT OUT [--idle S] [--silent S] [--every S] [--ignore RE] [--disks RE]

UNIT is a system unit's name, or the path of a cgroup; OUT the file it prints to.
The job is stuck when OUT hasn't grown, and
  - for --idle seconds its processes used next to no CPU time and the disks did
    next to nothing (a deadlock, or a script waiting for what never comes), or
  - for --silent seconds, whatever it was doing (a loop that gets nowhere).
Processes whose command line matches --ignore (tracers) don't count as work.
Disks count as a whole, as a kernel thread's writes aren't the unit's.

When it's stuck: prints STUCK, why, and what each process waits for, has the kernel
log the blocked tasks and the locks held, and exits 3. The job is left as it is, to
be looked at. Exits 0 once the job has ended.
"""
import argparse, collections, ctypes, os, re, sys, time

HZ = os.sysconf("SC_CLK_TCK")
CPU = 0.02          # of one CPU, on average: less is next to none
DISK = 64 << 10     # bytes a second, on average


def read(path):
    try:
        with open(path, "rb") as f: return f.read().decode(errors="replace")
    except OSError: return ""


def procs(cg):
    """The cgroup's processes, or None once it's gone."""
    pids = []
    if not os.path.isdir(cg): return None
    for d, _, _ in os.walk(cg): pids += [int(p) for p in read(f"{d}/cgroup.procs").split()]
    return pids


names = {}         # pid: (when it was first seen, its command line)


def cmdline(pid):
    """Kept once it's a minute old: reading it waits for the process's mmap lock,
    which a stuck one may hold. (It's read anew till then, for exec.)"""
    now = time.monotonic(); first, name = names.get(pid, (now, ""))
    if not name or now - first < 60: name = _cmdline(pid)
    names[pid] = first, name
    return name


def _cmdline(pid):
    return read(f"/proc/{pid}/cmdline").replace("\0", " ").strip() or read(f"/proc/{pid}/comm").strip()


def cpu(pid):
    """Seconds used by the process and the children it has waited for."""
    s = read(f"/proc/{pid}/stat").rpartition(")")[2].split()
    return sum(map(int, s[11:15])) / HZ if s else 0


def disk(want):
    n = 0
    for l in read("/proc/diskstats").splitlines():
        f = l.split()
        if want.fullmatch(f[2]): n += (int(f[5]) + int(f[9])) * 512
    return n


def size(path):
    try: return os.stat(path).st_size
    except OSError: return 0


def report(pids):
    for p in pids:
        st = read(f"/proc/{p}/stat").rpartition(")")[2].split()
        if not st: continue
        print(f"-- {p} (parent {st[1]}) {st[0]} {cmdline(p)[:160]}")
        for t in sorted(os.listdir(f"/proc/{p}/task"), key=int) if os.path.isdir(f"/proc/{p}/task") else []:
            stack = read(f"/proc/{p}/task/{t}/stack").split("\n")
            where = [l.split(" ")[-1] for l in stack if l][:12]
            print(f"   {t} {read(f'/proc/{p}/task/{t}/wchan') or '?'}: {' < '.join(where) or 'no stack'}")
    for key in "wd":   # blocked tasks, locks held (the latter only on a debug kernel)
        try:
            with open("/proc/sysrq-trigger", "w") as f: f.write(key)
        except OSError as e: print(f"sysrq {key}: {e}")


def main():
    a = argparse.ArgumentParser(usage=__doc__)
    a.add_argument("unit"); a.add_argument("out")
    a.add_argument("--idle", type=float, default=600)
    a.add_argument("--silent", type=float, default=5400)
    a.add_argument("--every", type=float, default=10)
    a.add_argument("--ignore", default="svtrace|journalctl")
    a.add_argument("--disks", default="[sv]d[a-z]+|nvme[0-9]+n[0-9]+")
    a = a.parse_args()
    cg = a.unit if a.unit.startswith("/") else f"/sys/fs/cgroup/system.slice/{a.unit}.service"
    ignore, disks = re.compile(a.ignore or "(?!)"), re.compile(a.disks or "(?!)")
    if procs(cg) is None: sys.exit(f"no {cg}")
    if os.geteuid() == 0:   # to keep going when memory is short
        with open("/proc/self/oom_score_adj", "w") as f: f.write("-1000")
        ctypes.CDLL(None).mlockall(3)

    used, last, grew = 0.0, {}, time.monotonic()
    out = size(a.out)
    seen = collections.deque()     # (when, CPU seconds, disk bytes), --idle seconds of it
    while True:
        pids = procs(cg)
        if not pids: return 0
        now = time.monotonic()
        # A process that's new since the last look did all its work since then.
        for p in set(names) - set(pids): del names[p]
        new = {p: cpu(p) for p in pids if not ignore.search(cmdline(p))}
        used += sum(max(0, c - last.get(p, 0)) for p, c in new.items()) if last else 0
        last = new or {0: 0}
        if size(a.out) != out: out, grew = size(a.out), now; seen.clear()
        seen.append((now, used, disk(disks)))
        while len(seen) > 1 and now - seen[1][0] >= a.idle: seen.popleft()
        t, c, d = (y - x for x, y in zip(seen[0], seen[-1]))
        why = None
        if t >= a.idle and c < CPU * t and d < DISK * t:
            why = f"idle: {c:.1f} s of CPU time and {d >> 10} KiB of disk traffic in {t:.0f} s"
        elif now - grew >= a.silent:
            why = f"nothing printed for {now - grew:.0f} s, though it's busy"
        if why:
            print(f"STUCK {a.unit}: {why}; last line: {(read(a.out).splitlines() or [''])[-1][:200]}")
            report(pids); sys.stdout.flush()
            return 3
        time.sleep(a.every)


sys.exit(main())
