# PAVO in the kernel

Status: step 1 is done, a pass-through filesystem (`pavofs`); step 2 is next. The module is GPL-2.0-only and lives in this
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

1. **Pass-through.** (Done, 2026-12-23.) Mounts over a lower directory; every operation goes to
   the lower filesystem. Goal: overlayfs's cost. pjdfstest, xfstests quick.
2. **Ignored files in RAM.** Rule table, a tmpfs layer, spill at a clean
   unmount (below).
3. **Persistent changes.** RAM copy, log, fsync, writeback, checkpoints,
   recovery rules 1-4. The crash and power-cut tests, with their mutants, on
   ext4 and ZFS; the class checker.
4. **The rest.** Eviction, integrity levels, fsmonitor feed, scrubbing.

## Step 1, measured

pjdfstest 8798/8798; xfstests quick 651/652 (generic/020 wants 1000 xattrs on a
file, more than ext4 below can hold); `kmod-mounts.sh`. Two test VMs, 20 CPUs
each, ext4 on NVMe, 3 interleaved rounds, mean seconds; `bench.sh`:

| VM 1 | ext4 | overlayfs | module | FUSE PAVO | tmpfs |
|---|---|---|---|---|---|
| Linux build | 98.4 | 100.0 | 98.9 | 116.8 | 98.8 |
| copy the tree (82,000 files) | 4.0 | | 3.8 | 18.3 | 2.5 |
| stat it | 0.29 | | 0.32 | 1.07 | 0.26 |
| read it | 0.22 | | 0.24 | 0.46 | 0.23 |
| append to each file | 1.9 | | 2.2 | 18.4 | 1.4 |
| delete it | 1.7 | | 2.0 | 3.7 | 0.9 |
| 5,000 files, each fsynced | 2.0 | | 2.1 | 0.7 | 0.13 |
| git checkout, there | 4.0 | | 4.4 | 19.9 | |
| git checkout, back | 4.2 | | 4.3 | 15.2 | |

The other VM agrees (build: 126.0, 127.3, 128.3, 139.8, 125.0; rounds differ by
up to 4 s there), but for the checkout back, which now and then takes up to
twice as long on ext4 and on the module alike.

So the build has nothing left to win: tmpfs is no faster than ext4. What RAM can
win is deleting, fsyncs that need not be durable, and disk writes that never
happen; what the log can win is durable fsyncs, where even FUSE PAVO beats ext4.

## Step 2: how

The RAM layer is a private tmpfs, mounted by the module like the directory
below, and reached by the same code: an inode of ours is over one in the tmpfs
or one below, and data, attributes, xattrs and mmap already work for both.
tmpfs brings the page cache, swap, and a size limit.

- **Which layer** is decided when a name is made, by the rule table. A wholly
  ignored directory is made in the tmpfs, and so is all in it, with no further
  matching. An ignored file in a tracked directory needs that directory in the
  tmpfs too: made there, with its parents, the first time.
- **Lookup** asks below, then the tmpfs if the directory has a counterpart
  there. A name is never in both: making it in one has found it in neither.
  So there are no whiteouts, and readdir is one listing after the other.
- **Rename** within a layer is that layer's. From the lower layer to an ignored
  name, the file stays where it is: durable is always allowed. From the tmpfs
  to a tracked name, it is copied below first, as it must now survive.
- **What is below already** stays below, and is written there. Replacing it
  (compilers unlink, or rename over) removes it below before the new one
  exists in RAM, so a crash leaves no output rather than an old one.
- **Unmount** copies the tmpfs below. A crash loses it: build outputs, by
  definition.
- **Until pavod exists**, the table comes as a mount option, for tests.

Open: an ignored file growing past the tmpfs's limit has to move below while it
is open. That is step 4's eviction; until then the write fails with ENOSPC.

## What is compared

PAVO, from here on, is this module: ignored files in RAM, with NVMe behind it.
The baselines are work trees on ext4, XFS and ZFS. What makes PAVO worth having
is that ignored files need no storage in most cases; so a full RAM layer has to
overflow to the disk, not fail, before its numbers count as PAVO's. That part of
step 4 moves to step 2.

## Sharing files by content (to be tried)

Many copies of a file, one stored: clones and work trees of one repository, the
same outputs built in each, a branch checked out again. Two ways, not exclusive:

- **Reflinks**, where the filesystem below has them (XFS, ZFS, btrfs; not ext4).
  They share disk blocks, but not page cache, which is per inode; and each file
  still costs an inode and a transaction.
- **One object below, many inodes of ours over it.** Clean files with the same
  contents are opened on the same object, so they share its page cache too, on
  any filesystem. The first write gives the file its own copy, by reflink where
  there are any. An inode of ours then has to be able to change what is below
  it, which step 2's rename out of RAM needs as well.

First to know (`scripts/testvm/reflink.sh`): whether reflinking many small files
beats writing them.

A bug here takes the machine down, so the module runs only in the test VM,
with KASAN, lockdep and hung-task detection in a debug kernel beside the
normal one. FUSE PAVO stays: it is the reference the module is compared with,
and what runs where the module does not.
