# PAVO in the kernel

Status: an empty module in Rust loads and unloads; no filesystem yet. The module is GPL-2.0-only and lives in this
directory; the rest of the repository keeps its own licence. Neither links the
other: they share the log format (DESIGN.md §8) and a small control device.

## Why

A FUSE PAVO is slow because of round trips, not because of what it does with
them. Linux build, test VM, ext4 below (DESIGN.md §13; the profile of
2026-12-23):

- One open costs 15 µs, 1.7 µs on ext4, 2.7 µs on overlayfs. pavod's own
  work is 11% of it; most of the rest is waking pavod and then the caller.
- The parallel compile loses 7 s of 72, the single-threaded link 11 s of 12.
  `ld -r` alone goes from 0.8 s to 3.6 s: small writes, seeks and stats of
  files that are already in RAM.

Overlayfs, +1% on the same build, is the floor for a stacking filesystem that
does none of PAVO's work.

## What goes where

Everything a system call can wait for is in the kernel.

| Part | Where |
|---|---|
| Names, inodes, permissions, attributes, xattrs | module |
| Ignored (ephemeral) files | module: page cache, like tmpfs; no log |
| Clean tracked files | module: opens and reads go to the lower file, as overlayfs does |
| Changed persistent files | module: page cache with a crc32c per 4 KiB block |
| Log: append, group commit, fsync | module, one kernel thread |
| Writeback, checkpoints | module, one kernel thread |
| Eviction, spill at unmount | module, from the shrinker and a worker |
| Is this path ignored? | module, from compiled rules (below) |
| Parsing `.gitignore`, `.git/index`, excludes | `pavod`, in user space |
| Recovery | `pavo recover`, before the mount, unchanged |
| git's fsmonitor socket | `pavod`, from a change feed the module keeps |

Two parts stay out on purpose:

- **Parsing git's files.** Their contents come from whoever wrote the
  repository; a parser bug there should crash a process, not the machine.
  pavod compiles them into a flat table of rules and tracked paths and hands
  it over. The module matches names against the table, so no lookup waits for
  pavod. A changed `.gitignore` or index is the one event that needs a new
  table; until it arrives, new names count as persistent: they are logged,
  which costs time and never loses data.
- **Recovery.** The log format does not change, so the existing recovery, its
  model and its power-cut tests keep their value, and a log written by either
  PAVO can be recovered by the same tool.

If pavod dies, the mount keeps working with the last table.

## Language

Rust, on the wrappers bcachefs uses. Mainline has no Rust abstractions for
superblocks, inodes, dentries or address spaces, but bcachefs (GPL-2.0,
github.com/koverstreet/bcachefs-tools) is all Rust, module included, and its
`os/linux_kernel` is what is missing: some 14,000 lines, with the VFS's tables
as traits (`InodeOps`, `SuperOps`), folios, kiocbs, kthreads, shrinkers, and
the differences between kernel versions handled.

It also brings a patched copy of the kernel's own Rust (`vendor/`), linked
into the module, so the module needs neither CONFIG_RUST nor the kernel's
rustc. Tried on 2026-12-23: bcachefs at 8e19aa4, built with rustc 1.95.0 in
the test VM, loads into 7.3.10 built without Rust.

`src/` is a copy at that commit, not a dependency: its interfaces change by
the day. `UPSTREAM` says what was taken and changed. The wrappers and the
helpers they use came out whole: 187 files, 44,000 lines, with a dozen small
couplings to the rest of bcachefs replaced. The result builds alone (4
minutes from clean, 20 threads; 10 s after a small change) and loads and
unloads in 7.3.10 without CONFIG_RUST: 193 KB of code against bcachefs's
5 MB. Cargo's own dependencies are not in the tree; `cargo vendor` fetches
them (Makefile.rust looks for `cargo-vendor` beside `src/bcachefs`).

pavo-core's log and record code is ours to relicense, so the module can share
it once it builds without `std`.

## Steps

Each step ends with the build benchmark against native, overlayfs and FUSE
PAVO, and with the suites that apply to it.

1. **Pass-through.** Mounts over a lower directory; every operation goes to
   the lower filesystem. Goal: overlayfs's cost. pjdfstest, xfstests quick.
2. **Ignored files in RAM.** Rule table, ephemeral inodes, spill at a clean
   unmount. This is where build time is won: `ld -r` near 0.8 s.
3. **Persistent changes.** RAM copy, log, fsync, writeback, checkpoints,
   recovery rules 1-4. The crash and power-cut tests, with their mutants, on
   ext4 and ZFS; the class checker.
4. **The rest.** Eviction, integrity levels, fsmonitor feed, scrubbing.

A bug here takes the machine down, so the module runs only in the test VM,
with KASAN, lockdep and hung-task detection in a debug kernel beside the
normal one. FUSE PAVO stays: it is the reference the module is compared with,
and what runs where the module does not.
