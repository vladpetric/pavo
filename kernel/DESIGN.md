# PAVO in the kernel

Status: 0.9.0 is a filesystem (`pavofs`) that passes all through to the one below but what
git ignores, which it keeps in RAM, with content sharing. It has no log of its own: LOG.md
is about a prototype of one. The module is GPL-2.0-only and lives in this directory; the rest of the repository keeps its own licence. Neither links the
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

**Other kernels.** 7.0 to 7.4 differ little for us. 6.12, which Debian 13 and RHEL 10
have, is further away: `lower_old.rs` has what we call of the VFS, by its later names, on
the calls of then. RHEL's 6.12 has parts of later ones, so what it lacks is told by its
headers (`PAVO_*` in `Makefile.rust`) and not by its number. Before `fc_mount_longterm()`,
the tmpfs is made with a type of our own that sets its options, or each close would take a
lock of the whole system's. Tested on Ubuntu 24.04 and 26.04, Debian 12 and 13, and
AlmaLinux 10, each in a VM of its own, as a user installs it.

pavo-core's log and record code is ours to relicense, so the module can share
it once it builds without `std`.

## Steps

Each step ends with the build benchmark against native, overlayfs and FUSE
PAVO, and with the suites that apply to it.

1. **Pass-through.** (Done, 2026-12-23.) Mounts over a lower directory; every operation goes to
   the lower filesystem. Goal: overlayfs's cost. pjdfstest, xfstests quick.
2. **Ignored files in RAM.** (Done, 2026-12-23.) Rule table, a tmpfs layer, spill at a clean
   unmount (below).
3. **Persistent changes** (LOG.md). RAM copy, log, fsync, writeback, checkpoints,
   recovery rules 1-4. The crash and power-cut tests, with their mutants, on
   ext4 and ZFS; the class checker.
4. **The rest.** Eviction (done, 2026-12-24), integrity levels, fsmonitor feed, scrubbing.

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

- **Which layer** is decided when a name is made, by the table of ignored names
  (`rules.rs`; `rules=FILE` until pavod hands it over). A wholly ignored
  directory is made in the tmpfs, and so is all in it, with no further matching.
- **An ignored name in a directory below** goes to that directory's own one in
  the tmpfs: made at its first such name, flat under the tmpfs's root, and held
  by our inode, which it keeps in memory. So renaming a directory below moves
  nothing in RAM.
- **Lookup** asks that one, then below. A name is never in both: making it in one
  has found it in neither. So there are no whiteouts, and readdir is one listing
  after the other, the second's positions with the top bit set.
  One that has something in RAM is read at once, though, and what the reader has no
  room for is kept for it: a file may move below between two reads, and would be
  said twice or not at all. Up to some 800 names that costs nothing, and half a
  microsecond each if there are more.
- **A directory's rename** that would leave files in RAM under a name that isn't
  ignored, or a directory's from one layer to the other, is EXDEV: mv copies.
- **Rename** within a layer is that layer's. From the lower layer to an ignored
  name, the file stays where it is: durable is always allowed. From the tmpfs to
  a tracked name, its contents are copied below and synced before it gets the
  name, in one step. It has a new inode number then, but who had it open goes on
  writing to the same file.
- **What is below already** stays below, and is written there. Replacing it
  (compilers unlink, or rename over) removes it below before the new one
  exists in RAM, so a crash leaves no output rather than an old one.
- **When RAM is full** (`size=`, half of the machine's by default), a file that
  has no room to grow goes on below: its contents move to a file there that has
  no name (O_TMPFILE), its name stays in RAM. A crash frees it.
- **Before it's full**, room is made (`evict.rs`): with a sixteenth left, the
  files that nobody has used for longest go below in the same way, until an
  eighth is. The same if less than a sixteenth of the machine's memory is
  available, as nothing else gets a tmpfs's pages back without swap. What's
  mapped, open for writing, or shared by several files stays. It's found by a
  walk through the tmpfs, so that a file costs nothing until then.
- **Unmount** copies what is in RAM to `.pavo/spill`, syncs, and renames each
  name into place, so that a crash meanwhile leaves no half file. `nospill`
  skips it. Four threads copy, a directory's files at a time, while another has
  those before written: with one, and all written in the end, 100,000 files of
  3.2 GB took 6.0 s to save, and now 1.9 (VM 2, 3 rounds; more threads are no
  faster). No thread is waited for that hasn't begun, as without memory it may
  not; and if there's little, the worker is let go on before the writes are
  waited for, as they may need what it frees.
- **An unmount can't fail**, so files that the disk has no room for would be
  lost. A remount read-only can: it does all of that but the renames, or fails
  and changes nothing, and the unmount after it only renames. `umount.pavofs`
  (`kernel/tools`, for `/sbin`) does that whenever umount(8) is run, and refuses
  to unmount if it fails. Without it, or for `umount -l` of a mount that has a
  file open for writing, the loss is only logged. A kernel thread does the
  unmount's part: the mount's last user may be a task that's being killed.

All mounts keep their files in one tmpfs, so one limit is for all of them: the
first mount's `size=`, and another's that differs is refused. It goes with the
last of them; a mount that goes before removes its own files from it.

What a remount read-only has saved isn't shared any more: of a file whose contents had
gone below, the saved copy is those contents, and sharing them punches a hole in it. That
lost files at an unmount by umount.pavofs, if two were the same and one of them below,
and the worker came to them before the unmount: milliseconds, but seconds on a kernel
with KASAN and lockdep, which found it (`kmod-saved.py`: 73 files of 120).

mmap(2) waits for no reader: its lock is the one that a reader's page fault needs. So a
file that's to have its own data for a mapping leaves what has to wait to the worker, and
the next to open it for writing waits (share.rs, own_unwaited()). Lockdep's, too.

A file mapped to be written to can't be moved, and one that's being moved can't be
mapped so till that's done: `content.rs`'s Maps. The kernel's own means for that,
mapping_deny_writable(), doesn't hold for a file mapped by one stacked on it.

That a file isn't mapped is known only once no mmap(2) is on its way: the kernel calls
ours first, which finds the file below, and has the mapping among that one's later, with
nothing of ours called again. A move that came between the two freed the pages in RAM, and
the mapping had zeros; or it let a mapping be made to write to the old file, and what was
written was lost. So mmap() notes the file below with its mm's lock sequence, which is
another once the mapping is made, and who moves contents asks for that too (shim.c's
rust_pavo_mapped()). The debug kernel found it, once; `kmod-mapped.py` does within seconds,
as it stops who maps at any moment with a real-time task on its CPU.

core's sort isn't for the kernel: it recurses, and overflowed the stack with some
thousands of files. `rules.rs` has a heapsort.

Not possible, and EXDEV: a hard link between the two layers; moving a directory
from one to the other, or a file that has several names; moving a file from below
into a directory that is only in RAM. mv and ln -f's users copy then.

A write through a shared mapping can't move the file it is of. So a file goes below as
it grows by a hole that RAM may not have room for, which is before it's mapped; and a
fault that finds no room has others go below, as a write(2) does. mmap(2) moves nothing:
that would write to the filesystem below with the process's mmap lock held, which lockdep
says isn't in order with an fiemap(2) that has a file locked and faults.

Nor may the fault wait with that lock. tmpfs's operations for a mapping are wrapped for
that (shim.c's pavo_ram_fault()): the fault lets go of its lock, has others make way, and
is tried again by the kernel. It's SIGBUS, as on a full disk, only once there are none that
can. A write(2) to a file that a mapping keeps in RAM is ENOSPC then, too. Who faults from
within the kernel in a way that can't be tried again gets the error at once
(kmod-evict.py).

As on tmpfs, and not as on a disk: writing through a mapping doesn't change a
file's mtime. And what is written below at unmount has new ctimes.

xfstests quick, of 652: with every name in RAM, two fail, for these two reasons
(generic/080, generic/003); with half of them, so do moves of symlinks and
directories between the layers, swaps, and those that leave a whiteout (023, 024, 025,
078): each only if the directory it makes, named by its process's number, isn't in RAM
itself. 436
is under Folios. generic/615 fails now and then on any filesystem: it kills its own
loop while stat(1) writes to it, and with plain ext4 stat(1) complains as often.

Tests: `kernel/tests/rules` (the table against `git check-ignore`),
`kmod-ram.sh`, `kmod-spill.sh`, `kmod-pjd.sh none|ram|mixed`, `kmod-race.py`, and
`kmod-spill-crash.sh`: 100 crashes in an unmount, no file damaged, which without
the sync some are within 13; `kmod-open.py` (files opened with none below, and
ACLs), `kmod-mapped.py` (mapped while moved), `kmod-overflow.py`, `kmod-save.sh` (an unmount with
no room below, or for half a file, and a save that's killed).

## Step 2, measured

VM 1, 20 CPUs, NVMe, each filesystem new and with its defaults, PAVO over ext4;
`bench.sh`, mean seconds of 3 interleaved rounds (2026-12-23). The file work is
in an ignored directory. `io-metrics.py` has the rest, for each step.

| | ext4 | XFS | ZFS | PAVO |
|---|---|---|---|---|
| Linux build | 99.1 | 99.1 | 101.9 | 99.2 |
| the same from a warm compiler cache | 16.4 | 16.4 | 18.8 | 16.3 |
| ... MiB written by it, and the sync after | 653 | 709 | 328 | 56 |
| ... unmount, which writes the outputs | | | | 1.3 |
| copy 82,000 files, and sync | 5.3 | 10.9 | 6.3 | 2.9 |
| append to each | 2.1 | 2.0 | 3.5 | 1.8 |
| delete them | 1.7 | 4.9 | 3.2 | 1.3 |
| 5,000 files, each fsynced | 2.1 | 1.8 | 1.9 | 0.14 |
| stat them all | 0.29 | 0.28 | 0.39 | 0.30 |
| read them all | 0.25 | 0.24 | 0.31 | 0.24 |
| git checkout, there | 4.0 | 9.5 | 6.8 | 4.8 |
| git checkout, back | 4.2 | 10.1 | 5.7 | 4.8 |

From one traced round (its own times are longer), microseconds, p50 / p99:

| | ext4 | XFS | ZFS | PAVO |
|---|---|---|---|---|
| cached build: open | 2.8 / 14 | 3.1 / 15 | 3.3 / 16 | 3.6 / 15 |
| cached build: read | 1.3 / 10 | 1.4 / 10 | 5.6 / 23 | 1.3 / 10 |
| cached build: all file calls and faults, s | 52.8 | 55.0 | 87.3 | 56.4 |
| ... of it waiting, s | 4.4 | 4.7 | 6.4 | 4.3 |
| delete: unlink | 16 / 49 | 29 / 295 | 33 / 74 | 8 / 41 |
| fsync | 246 / 721 | 295 / 655 | 360 / 459 | 0.8 / 2.3 |
| checkout: open | 4.6 / 18 | 11 / 98 | 6.7 / 45 | 5.6 / 41 |

So the disk is not what a build waits for, on any of them: what counts is the CPU
time of a call, and PAVO's extra is in open. Its checkout is slower than ext4's in
open (0.89 s against 0.46), unlink and stat, each done in two layers. XFS's
checkout takes twice ext4's CPU time in user space too, in all rounds: not
explained.

### Rules that change

A file in RAM that isn't ignored any more, or that `git add -f` has made a tracked
one, is one that git cares about, and a crash would lose it. So a remount with a new
table (`-o remount,rules=`) moves all such files below, and has them on disk when it
returns (`reclass.rs`). A file moves as a rename to such a name moves it, and who has
it open notices nothing; a directory in RAM gets one below in its place, and becomes
the part of that one that's in RAM. What's ignored only now stays below.

A directory keeps its number then, till the unmount: rm(1), find(1) and Python's
rmtree() look at one twice, before and after they open it, and give up on another.
So listings look numbers up once one was moved. A file gets a new one.

Not moved are a file that's mapped to be written to, one with several names, and what
the disk has no room for: the remount fails then, with EBUSY, though the new table is
in force; another tries again.

`/sys/fs/pavofs/mounts` counts, for each mount, the changes to a .gitignore, or to .git's
index, config or info/exclude, and polls as files in sysfs do. `/sys/fs/pavofs/changes` says
what has changed. `kernel/tools/pavo-rules`
waits for them, one for all mounts, reads again what has, has git run as each repository's
owner, and remounts: a file is below 0.1 s after the change, for a small tree. `mount.pavofs`
(for `/sbin`, with it and `ignore-rules.py` beside) makes the first table, and doesn't
mount without a `pavo-rules` running; `umount.pavofs` waits for one that's at work,
as the mount is busy then. A crash within that 0.1 s, or an fsync(2) of the file in
it, is not covered.

Tests: `kmod-reclass.py`: each kind of file, open and mapped, files and directories
changed at random while tables come, directories' numbers, and them removed meanwhile, and crashes after.

### Repositories in a directory

What's mounted may be a git repository, or have any number in it, side by side and in
each other: submodules, linked work trees, a clone in a directory that another ignores.
What's in none is all on disk. `ignore-rules.py` looks for them, and the table has a part
for each: `@PATH/`, and then its patterns and tracked files, relative to it. What's in a
repository is matched with its own part only, as git does; and neither it nor a directory
it's in is ignored, whatever the ones around it say. Without that, `vendor/` ignored by
one had the work in a clone at `vendor/dep` in RAM only, and a crash lost it.

- Where there's a .git, there's a repository. If git doesn't say what's ignored in it,
  as while it's being made, or if it's owned by another, nothing is.
- What a repository tracks isn't ignored either if it's within another one that would.
- **They come and go.** A .git made, removed or renamed, or a directory's rename, is told
  of as a .gitignore is, with its path, so that only what's there is looked through again. The
  last 256 changes are kept; who has missed some looks through everything. A
  repository made in a directory that's ignored is in RAM till it's known to be one,
  some 0.1 s.
- **A rename** of a directory with repositories in it takes their parts along, in the
  module, under the table's lock: so what they have in RAM goes too, and nothing is
  copied. It was EXDEV, and mv(1) copied all of it.
- **So do a .gitignore's rules** with a directory that it's in, or in one of that, if it
  stays in its repository: a table says whose rules are whose, by a comment before them.
  They're the last ones then, as git goes by the innermost. git mv failed without that,
  as it doesn't copy. If what's in RAM is ignored by a rule further up that has the
  directory's name in it, it's EXDEV still, and so is a new name with a newline.
- `pavo-rules` may be making a table while a directory is renamed. That one has its rules
  where they were, and what's in RAM by them would go below, which costs a write and no
  more. So it looks for renames once more just before it gives a table to the mount.
- A name with a newline in it can't be in a table: a repository with one that matters has
  nothing ignored.

`scripts/rules-repos.py` compares tables of random trees with git, and those made by
changes with those made anew. `kmod-repos.py` has them come, go and move in a mount, and
crashes it.

With `later`, sync(2) didn't wait for what isn't below yet, only syncfs(2) did: found by
that test, as its crash is after one. It does now.

### Who isn't root

`kernel/tools/pavo` mounts for the members of a group, by a sudo rule for it alone. What
that has to hold against is a user who's in it, and `kmod-users.py` is that user:

- **Names change.** A directory is opened as the user, by the user's own rights; and what's
  checked, mounted and unmounted is what was opened. The module's lowerdir and mount(8)'s
  target are descriptors, by /proc/self/fd; a remount is fspick(2)'s, on a mount whose device
  number was looked at, as mount(8) would go by the name again.
- **Files say what to run.** A repository's config may name a program, and any file as one
  of patterns. So `pavo-rules` has a process for each mount that reads its repositories, of
  the mounted directory's owner, and takes a table from it, no more; for root's mounts of a
  user's directory too. It's killed if it takes minutes: it would keep all others waiting.
- **What's in it** is as it was: `nosuid`, `nodev`, and `noexec` if it's so below. And only
  filesystems that the kernel trusts, on a disk: not FUSE, whose server may be the user's.

### Big builds

GCC 16.2 (15,000 files, 2.1 GiB) and KDE Plasma 6.8 with Qt 6.12 and all below it,
278 modules (370,000 files, 9.2 GiB), from a warm compiler cache, on VM 1:
`workbench.sh`, means of 2 interleaved rounds (2026-12-24). PAVO writes most of its files when it's unmounted:
what's written with that is from another round.

| | ext4 | PAVO | with little RAM |
|---|---|---|---|
| GCC, s | 243.0 | 237.6 | 241.0 (1 GiB) |
| ... MiB written, and by a sync after | 2590 | 114 | 1244 |
| ... with the unmount | 2592 | 2337 | 2417 |
| ... most RAM for files, MiB | | 1907 | 1012 |
| ... unmount, s | | 2.4 | 1.6 |
| KDE, s | 898.2 | 900.0 | 897.9 (4 GiB) |
| ... MiB written, and by a sync after | 15034 | 2234 | 7457 |
| ... with the unmount | 15227 | 13127 | 13186 |
| ... most RAM for files, MiB | | 8748 | 3902 |
| ... unmount, s | | 22.5 | 19.0 |

And LLVM 23.1.8 with Clang and its other tools (44,000 files, 7.7 GiB), 2 rounds,
and one with 2 GiB, whose ext4 took 212.2 s:

| | ext4 | PAVO | with 2 GiB |
|---|---|---|---|
| LLVM, s | 209.7 | 212.0 | 208.0 |
| ... MiB written, and by a sync after | 9892 | 720 | 5995 |
| ... with the unmount | 9900 | 8296 | 8943 |
| ... most RAM for files, MiB | | 7350 | 2046 |
| ... unmount, s | | 6.3 | 4.0 |

Its installed files are the same, bit for bit, in all rounds.

What PAVO's KDE build writes before the unmount isn't what's built, by a trace of
every request to the disk: of 2149 MiB, 1229 go to ext4's journal, 378 to other
metadata, and 542 are data, half of it the compiler cache's list of files' hashes. The
cache is outside the mount, and has 144,000 files changed in a build. With noatime
it's no less.

So less is written at all only if what's built isn't there any more at the unmount,
as in a clean build after another, or if a mount with nothing worth keeping could
say so. Rounds of one filesystem differ by up to 2% themselves, so the times are the same.
What was built is too, but for 2 to 6 lines of the list of installed files' hashes, on
ext4 as well: the build isn't reproducible.

With four threads that save (2026-12-30, 3 rounds of GCC, 2 of the others, the times of
the builds as before, ext4's within 1%), the unmount takes 1.6 s, 3.4 for LLVM and 13.5
for KDE. By a profile of KDE's, of 10.6 s to save, about 2.5 are the kernel's, that drops
all cached names of a mount that's made read-only, and 3 are the one thread that finds
the files and makes their directories; and 3.4 more are the unmount's own, to free them.

### Open

An open of a file that's in memory took 0.7 us more than ext4's, and its close
0.6 (`openbench.sh`). Two reasons, by perf:

- Each opened a second file, below: allocated, passed by the security modules,
  and freed again. But most files of a build are only read, from the page cache.
  So one that's opened for reading has none below till something needs it, and
  a read copies from the page cache of the inode below; the first folio that
  isn't there, or is to be read ahead of, opens it. Files encrypted or with
  O_DIRECT are opened at once, for the open to fail if it has to.
- ACLs weren't kept with our inodes, which turns off the VFS's short permission
  check of a directory that's walked through: for each part of each path, of
  names that aren't there too. They are kept now, and forgotten at each change.

And a name made again after it was deleted had ext4 search the directory for it:
the dentry that would have said it isn't there was held by ours. Another is left.

Microseconds, VM 2, 4 directories deep, warm; the mean of 5 medians:

| | ext4 | before | after |
|---|---|---|---|
| open, read-only | 1.98 | 2.71 | 1.94 |
| its close | 0.73 | 1.32 | 0.76 |
| open, read 4 KiB, close | 3.89 | 5.56 | 3.93 |
| open of what isn't there | 1.59 | 1.77 | 1.59 |
| stat | 1.52 | 1.77 | 1.60 |
| open for writing | 2.06 | 2.81 | 2.67 |
| create, tracked | 13.3 | 25.0 | 17.2 |
| create, ignored | | 7.7 | 7.7 |

In the build from a warm compiler cache (VM 1, 3 traced rounds, the same in
each), open takes 2.8 / 14.3 us (p50 / p99) on ext4 and on PAVO, 11.8 s in all on
both; it was 3.6. The build took 17.4 s before, 16.9 after, and 16.6 on ext4. The
checkouts hardly change (4.6 and 4.7 s, to ext4's 3.9 and 4.1): theirs is the
creating and deleting, in two layers.

### Checkout

Between Linux 6.6 and 6.12 (`bench.sh checkout`), a checkout's extra time is in making
files, 6 to 8 us each, and in removing them, 4 us. Half of the first was matching the
name with the rules: 1453 here, and all those of each directory above it tried. Now
the first and last byte of a rule say of most that it can't match. Seconds, VM 1, 4
rounds of each, 8 of ext4:

| | ext4 | before | now |
|---|---|---|---|
| there | 4.02 | 4.59 | 4.52 |
| and back | 4.28 | 4.87 | 4.56 |

Then, by cycles (LOG.md): the rules were still a fifth of what PAVO adds. A pattern that
is any name in a directory, "/DIR/**/NAME", is matched as a name is, and a directory's inode
remembers which rules are for names in it. They went from 490 million cycles to 114, and
all that PAVO adds from 2,628 to 2,328, of ext4's 17,300. The rest is in no one place: an
inode and a dentry of ours for each below, made, looked up, locked and freed.

git makes the files by itself, one after another, or by several processes at once, if
`checkout.workers` says so. Seconds, VM 1 (20 CPUs), medians of 3 or more each way, the modes
taking turns, `git status` before each:

| | 1 worker | 16 | 0: one for each CPU |
|---|---|---|---|
| ext4 | 4.08, 3.95 | 1.69, 1.73 | 1.67, 1.71 |
| PAVO | 4.88, 4.59 | 2.00, 2.01 | 1.96, 2.01 |
| PAVO, later | 3.85, 3.65 | 1.45, 1.33 | 1.42, 1.31 |

Without the `git status`, a checkout that soon after another takes up to twice as long, on ext4
too: git reads the files again that are as old, to the second, as its index.

Where it goes, with 16:

| | ext4 | PAVO | PAVO, later |
|---|---|---|---|
| the index, and the trees compared | 0.15-0.17 | 0.16-0.20 | 0.17-0.18 |
| old files removed, by one process | 0.76-0.87 | 1.01-1.12 | 0.39-0.53 |
| new ones unpacked and written, by all | 0.51-0.65 | 0.59-0.69 | 0.58-0.69 |
| starting those, and the new index | 0.13-0.14 | 0.13-0.14 | 0.13-0.14 |

Tried, and not kept: our inodes looked up without the lock that all filesystems' have in
common (find_inode_rcu()). A twentieth of the CPUs' time went to waiting for it, but without that
nothing got faster, by 1 worker, 16, or 16 processes that make and remove files.

So with `later` most of what's left is git's. Two ways around that were tried, each by a prototype.
It replaced the files itself by 16 threads, wrote git's index itself, and went from 6.6 to 6.12 and
back; medians of 5:

| | git, all workers | all by 16 threads | lazily |
|---|---|---|---|
| ext4 | 1.75, 1.80 | 0.99, 0.92 | 0.55, 0.55 |
| PAVO | 2.06, 2.07 | 0.99, 0.94 | 0.59, 0.57 |
| PAVO, later | 1.44, 1.37 | 0.93, 0.89 | 0.51, 0.52 |
| PAVO, and then all files read | 2.31 | 1.25 | 2.08 |
| PAVO, and then a small build | 26.2 | 25.0 | 24.5 |

Lazily: the new files are made with their sizes only, and filled when they're read (by fanotify's
FAN_PRE_ACCESS, as for storage that keeps files elsewhere), or in the background, which takes another
second. What that wins over the threads is 0.4 s, lost again once most files are read. For that it
takes root, a process that files depend on, and changes in the module. Not kept.

`pavo switch` is the other one, done by git's own commands, so that line endings, links and modes stay
git's. `read-tree` makes the new index; then 2 `checkout-index` for each CPU, one for each CPU at once,
replace a share of the files each, on a copy of that index, and note the files' times in it. The
copies differ in nothing but those, so their parts go together at the same offsets. Before that, git is asked
what's been touched or staged, and each file is looked at once more. Whatever isn't the plain case is `git switch`'s, with
nothing changed yet. In seconds, medians of 3:

| | git, 1 worker | all workers | `pavo switch` |
|---|---|---|---|
| ext4 | 4.26, 4.11 | 1.76, 1.82 | 1.33, 1.30 |
| PAVO | 4.93, 4.71 | 2.09, 2.15 | 1.37, 1.34 |
| PAVO, later | 3.93, 3.76 | 1.46, 1.35 | 1.51, 1.32 |

About 0.65 of it is writing the files, 0.35 asking git. What git would see has to be seen here too: a file
that's edited in the second that it was written in, to the same size, has the times and size that the
index has, to the second. git compares contents then, if the index is of that second as well. Here the
index may be of the next, so the files are compared with it to the nanosecond at the end, and git is told to
read those that differ.

`scripts/testvm/switch.py` has it and `git switch` do the same on two copies, in some 60 cases and
others at random, and compares files, index, status, reflog, output and exit status. It also has writers fail,
files change at the worst moments, and signals at any: git leaves files missing then, and this doesn't.
13 versions of it, each without one of the checks, all failed there.

Linux 7.3.10 stopped once under the prototype, with 20 CPUs: a CPU looked for ever for a free ID in
mm_get_cid(), in clone(), when a process had more threads than there are CPUs. None of ours is in that
trace. Hence processes here, and not threads.

### Folios

The tmpfs is mounted with huge=within_size: its folios are as large as the file
has room for, as those of the disk filesystems are. With tmpfs's default, 4 KiB,
microseconds, VM 2:

| | ext4 | 4 KiB | now |
|---|---|---|---|
| write 1 MiB | 168 | 394 | 54 |
| read 1 MiB | 78 | 155 | 76 |
| fault in each page of a map | 0.04 | 0.23 | 0.04 |

stat(2) gives the disk filesystem's block size for them too, not a huge page's:
Python, for one, makes its buffer of that size, and copied everything twice.

So a write to a hole takes up to 2 MiB of zeros, and lseek(2) says that's data
(xfstests generic/436, and 285 in part). It's never more than a file's size, but
one with more than 64 MiB of holes, a disk image say, goes below at once.

### With little RAM

`kmod-overflow.py`: threads that change files four times as big as the RAM layer
in every way there is, while others read them; at 512 MiB, 620,000 changes a
minute, on ext4 and XFS, and with the disk full too. `kmod-evict.py`: with 16 GiB
of files in RAM on a machine of 32, a process gets 22 GiB, and they go to 6; and
files are mapped and written to just as they are moved. It found that a file deleted
while open, and then moved below, was kept until the unmount.

Memory can go faster than that: a process takes 22 GiB in a few seconds, and the
worker looks once a second. `kmod-hog.py` does it, with one process and with eight;
at first the kernel killed one in 3 rounds of 5, with 16 GiB in files that could have
gone below. What it took, each found by a run without it:

- Programs that want memory wait in a shrinker while the worker makes room, or
  they take every page that gets free, and the filesystem below has none to write
  with. Not kernel threads, nor who allocates for a filesystem, nor if the worker
  waits for others itself.
- An OOM notifier puts off a kill while the worker gets on, for 10 s at most
  since it last did. A process that wants more than there is, is still killed.
- The worker makes room first, and hashes files for sharing after: from the time
  there's little memory, not just next to none.
- It writes a file from the pages it's in, by direct I/O, where the filesystem
  can: a copy in the page cache takes memory that there isn't, and ext4's
  writeback of a file's start, waiting for some, has the writer of its end wait.
  So each small file is a write of its own, which ext4 would have merged: with 2 GB
  left, 8 GB of 64 KiB files take 20.7 s to write, and 16.8 on ext4.
- It's a realtime thread while it makes room, which can have half of what the
  kernel keeps back: ext4 takes memory for its maps of free blocks. PF_MEMALLOC,
  for all of it, isn't for filesystems: they ask for some with __GFP_NOFAIL.
- Memory set aside to be contiguous (CMA) doesn't count as there for the kernel:
  a filesystem can't have it. With kexec handover on, it's twice what the kernel
  reserves at boot: with KASAN, two thirds of a machine of 32 GiB.

The last three are from the debug kernel, where one was killed in 5 rounds of 16
without them. With them, and eight processes each round, none was in 54 there, right
after a boot too, nor in 30 on the normal kernel.

On a filesystem in a sparse file, that wasn't all. The loop device's threads write
the file, and the journals' theirs: they want memory, and aren't PAVO's to put first.
Lock dumps showed them waiting for some, with the file's i_data_sem held, while PAVO's
worker waited for its write; and after 10 s one was killed. Programs go on for longer
than they can, as memory set aside to be contiguous counts for those. So 1/128 of
memory, and 256 MiB at most, is kept from when there's enough (`pavo_spare`, a parameter
that says how many pages now), given when the worker has been stuck for half a second, or before
anybody is killed, and kept again from what the worker frees next. On the debug
kernel, 8 boots with 3 rounds after each, eight processes: one was killed in 10 of 24
without it, in 3 when it was kept again only once there was enough, and in none with
it. Without a boot before, none was in 100 even without it. To have programs wait for
2 s and not 0.1 did no good, and made some rounds twice as long.

Who writes files that stay in RAM is another case than who takes memory, and
`kmod-writers.py` is that one: others hold all of what's available but 2 GB for good,
and 8 GiB are written, as files of 64 MiB, one large one, or small ones. One was killed
each time at first. Two things were wrong:

- That there's no room to be made was taken from the worker's last look, up to a
  second ago, or from before the mount. In a second 4 GiB are written. It holds for
  0.1 s now, and then the worker is asked again; and it's said only if nothing at all
  could go below, not if it was less than half of what was wanted.
- A file that's open to write to can't go below, so one large file took all there
  was. Now who writes looks at each MiB: with less than 1/32 of memory left, which
  is when the worker is behind, the file goes below, and is written there from
  then on.

On the debug kernel, where two thirds of memory is set aside to be contiguous, and with
next to none left by the others, one was still killed. The worker waited, with hundreds
of MiB of files in RAM that it alone could have moved:

- For readers. It moved a file, and waited till nobody read any file in RAM before it
  freed what that had; and one who did waited for memory, for its own pages, or to open
  the file below. Now each file counts its readers (`Reading`). What it had is freed at
  once if there are none, as mostly; if there are, the worker goes on with others, and
  looks again after. And who reads a file in RAM has the memory for it before it counts.
  That's also a wait less for each file that's moved.
- For memory itself, to hash a file for sharing. So with little memory it hashes
  nothing, and the files that it would have aren't shared; it has its buffer from the
  start; and what's kept is given at once if it's the worker that wants memory.

- For itself. To find what's been used least it goes through all names in RAM, and it
  said that it got on once for each directory. 131,072 files in one take 10 s and more
  to go through there. Now it says so for each name. And what's kept is no longer given
  meanwhile, as nothing waits for it: programs took it, and wrote more.

`kmod-readstuck.py` has a reader wait, for a page of its own that doesn't come, and RAM
full: without the count nothing went below for as long as it did. And without a look at
the count, it read zeros.

An unmount writes below what's in RAM with the worker locked out, so that all stays as
it was if it fails; and copies free nothing. With little memory, it lets go of what it
has copied, waits for the worker to make room, and copies what's left. From then on
it takes no memory till the worker has been let go on, and what it has copied is
removed only then, as that takes long. Who has the worker's lock never waits for the
worker. At first it did, for the names in each directory that was left, and nothing
went below in four minutes. Its files are closed at once, not when the mount returns: a
copy that was removed had its blocks till then, and copying again filled the disk. And
till an unmounted one's RAM is free, nobody is killed while that gets on, though the
worker has nothing left to move. That's before the files have their names, not after:
they are on disk by then, and giving names takes memory. But what a file of another mount's
has too stays (`share::let_go`): the data of a shared file is one of the files', so it may
be of the mount that goes, even once that one's own file has gone below. It was freed too
at first, and the other tree read zeros; `kmod-share.py` has each case.

The worker goes on with the files it has found while memory is short: it looked for them
again after each 2 GB, for 14 seconds, and what's kept was gone by then. And if the kernel
has no memory for somebody, that's what counts, not how much there seems to be: some of
that is caches that can't go, or set aside.

`kmod-savehog.py` takes 8/10 of memory meanwhile, or 9/10 of what's available. That's
when `umount.pavofs` does it: an unmount without it can't begin again. Nor does one look
in the middle of a file.

**Known limit:** a kernel that sets most of its memory aside to be contiguous. The debug
kernel does so with two thirds of it, for kexec handover, and the process that takes the
memory in `kmod-savehog.py` is killed there: 1.3 GB were free at the time, nearly all of
it set aside, and PAVO's worker couldn't have it. Ext4 alone does with as much taken.
Booted with `kho=off`, so with none set aside, nobody was killed in 3 rounds of 3, and
the build from before these changes still had it killed. The save took 15 to 30 minutes
there, and the kernel logs that its task is blocked meanwhile: it waits while the worker
makes room. That's the debug kernel: on the normal one the same test's unmount, of
12.8 GB, takes 17 to 21 s, and nothing is logged.

A large file that's written through a mapping stays in RAM while it's mapped,
unless it had more than 64 MiB of holes when it got its size, as a linker's has.

VM 1, 3 rounds, seconds:

| | ext4 | PAVO | with 512 MiB |
|---|---|---|---|
| build from a warm compiler cache (0.6 GB of output) | 16.6 | 16.9 | 16.9 |
| copy 82,000 files (1.5 GB) | 4.1 | 3.0 | 3.8 |
| ... and the sync | 1.2 | 0 | 0.8 |

With 128 MiB the build took 16.7, to ext4's 16.2 in the same rounds. The copy took
7.9 s at first: a new file's size was set to 0, which ext4 takes for a file being
replaced, and writes it out when it's closed; and each move waited for readers
of RAM that the file had none of.

### Shutdown

systemd gives an unmount 90 seconds, then stops it, and what it had saved is undone. The
last unmount of a shutdown saves again, but that's given up too if it takes long: with a
slow disk, all 120,000 files that were in RAM were lost. So `mount.pavofs` tells systemd,
of each mount, not to stop its unmount, to have users' programs end before it, and to
unmount what's below after it. A shutdown takes as long as the save does, and systemd
shows what it waits for. A mount made otherwise, or without systemd, has none of that.
`kmod-shutdown.sh` reboots the VM on such a disk.

### What's left when the module goes

Nothing drops a Rust static when a module is unloaded, so what the sharing table had
allocated stayed for good, 8 to 16 MiB each time. The last unmount frees it now.
`kmod-reload.sh` has kmemleak look for what's left, after the module is gone; its
functions have no names then, so any address without one counts.

### Tests that hang

`wait.sh` waits for a test that runs as a systemd unit in the VM, with `stuck.py`
beside it. A test is stuck if it has printed nothing, and either has used next to no
CPU time and disk for 10 minutes (a deadlock, or a script that waits for what never
comes), or for 90 minutes whatever it did (a loop that gets nowhere). It's left as
it is, and what each process waits for is printed; the blocked tasks, and on a debug
kernel the locks held, go to the kernel log. A VM that doesn't answer for 45
minutes is reported too: with memory short it has taken more than ten.

## What is compared

PAVO, from here on, is this module: ignored files in RAM, with NVMe behind it.
The baselines are work trees on ext4, XFS and ZFS. What makes PAVO worth having
is that ignored files need no storage in most cases; so a full RAM layer has to
overflow to the disk, not fail, before its numbers count as PAVO's. That part of
step 4 moves to step 2.

## Sharing files by content

### In RAM: done

`share.rs`. Files in RAM with the same contents have them once, in all mounts:
their data is in an object, a file of the tmpfs with no name that nobody writes
to. Only data is shared: attributes, xattrs and size stay with each file.

- A file is looked at 2 s after its last writer closed it, or 10 ms if less than
  an eighth of RAM is left, by one worker, which names its contents: the SHA-256
  that git gives a blob. Of the first file with some contents only that name is
  kept; the second makes the object.
  Who closes it is a writer still when it's listed, and for a moment after: one
  that's looked at then goes back in the list. It was dropped at first, and its
  contents were in RAM twice: that was the first file after a mount had been full.
- Making an object takes no room: it's one of the two files' own data, its host's,
  and the other gives back its pages. A host that changes copies the data to a
  new one, if others have it still; with no room for that, it goes on below.
- A file whose contents went below for want of room gives them back too, if a file
  in RAM has the same. It can't be a host: that would keep a disk busy that is
  another mount's. So of two that both went below, each keeps its own.
- A file opened for writing, or cut by its path, gets its data back first. So no
  path that writes knows of objects. What's mapped shared, too, even to be read:
  it has to see later writes.
- With no room for its data in RAM, it goes on below, as others do.
- At an unmount each file is written on its own. `noshare` turns all of it off.

The bench kernel built in two work trees from a warm compiler cache
(`twotrees.sh`, VM 1, 3 rounds, the same in each):

| | shared | not |
|---|---|---|
| MiB in RAM after the first build | 575 | 583 |
| ... and after the second | 575 | 1167 |
| second build, s | 16.8 | 16.4 |
| CPU time of the worker, both trees, s | 2.4 | |

The rounds differ by 0.8 s, so the build times say little. How much is the same
depends on the build (`same-files.py`): with the build's time in the outputs, as
is the kernel's default, one copy of each saves 26% of two trees' and not 50. In
one tree there's 1% to save; of tracked files in two trees, 50%.

Sharing comes after the write, so it doesn't bound what a build needs at its
peak. Both trees built at once, before there was a hurry when RAM is short, or
sharing for files that had gone below (`twoatonce.sh`, VM 1, mean of 2; MiB below
include 53 that aren't outputs):

| size= | most in RAM, shared / not | below at the end, shared / not | seconds |
|---|---|---|---|
| 2G | 828 / 1224 | 53 / 53 | 23.8 / 22.9 |
| 900M | 837 / 900 | 53 / 320 | 23.1 / 22.8 |
| 650M | 649 / 650 | 302 / 572 | 23.8 / 23.4 |
| 512M | 511 / 512 | 476 / 711 | 23.7 / 23.5 |

Tests: `kmod-share.py`, which changes a file in every way while three more have
its contents, and writes to and reads files just as they are shared;
`kmod-overflow.py --same`.

### Below, by reflinks: done

`reflink.rs`. The same worker looks at files whose name is below, tracked ones
that is, a while after they were written, or read if they're no larger than
16 MiB; and gives those with the same contents the same blocks, if the
filesystem below can: XFS, btrfs and ZFS; not ext4.

- What it knows is a hint: of some contents' name, the file handle of a file that
  had them. That file may be renamed, changed or gone since, and by others.
- On XFS and btrfs a dedupe (as of FIDEDUPERANGE) compares the two, locked, and
  shares. ZFS has none: what's found is cloned to a file with no name, which
  nobody else can change; if that has the right contents, by its hash, it's
  cloned over the file that was looked at, which is locked, and nobody's writing
  to. Either way no file's contents change at any time, so there's nothing for a
  crash to spoil, and nothing for PAVO to remember across one.
- It saves room, not writes: a new file is written out before it's shared. And
  each file still has its own page cache.

Tests: `kmod-reflink.py xfs|btrfs|zfs|ext4` (272 MiB of files in 138 on XFS and
btrfs, 141 on ZFS); `kmod-reflink-crash.py`, 40 shutdowns of XFS, 20 of them with
some of it shared; `kmod-overflow.py --tracked --same --fs ...`. The last found
that ZFS by itself shows zeros past the old end to who reads a file that grows,
if it's mapped: so ZFS isn't tested with that. Not tested: a crash on ZFS.

### Below, objects: to be tried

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

The RAM layer takes part: an object can be in RAM or below, and several inodes
of ours can be over one in RAM, which shares its memory. For that to reach
across work trees, where most of the copies are, the store has to be one for all
mounts on the machine, not one for each: it is.

An object's name is the SHA-256 that git gives a blob, of `blob SIZE\0` and the
contents: git 3's default. One hash then finds copies, checks an object, and
ties a tracked file to what the index says it is. Its limits:

- It covers a whole file, so it can't check one block that is read, nor follow a
  file being written. Changing files and the log keep a crc32c per block; a file
  gets its hash once it has settled, off the write's path. (fs-verity's hash
  tree could check single blocks of an object, if that is wanted.)
- In a SHA-1 repository the index's ids can't be used as names: PAVO hashes for
  itself. Nor where a filter or a line-ending rule makes the file differ from
  its blob.

Measured (`scripts/testvm/reflink.sh`; the bench tree, 82,000 files, 3 rounds,
mean seconds to copy, then to sync):

| | copy | sync | MiB on disk |
|---|---|---|---|
| XFS, data | 4.2 | 6.6 | 1529 |
| XFS, reflinks | 4.5 | 0.1 | 51 |
| ZFS, data | 6.4 | 0.5 | 685 |
| ZFS, reflinks | 4.2 | 0.1 | 66 |

A reflinked file still costs its inode, some 50 us; one object under many of our
inodes would not. On XFS, unsharing has a price: after 4 KiB written to each of
20,000 files, the sync took 3.2 s for reflinks, 0.2 s for copies.

A bug here takes the machine down, so the module runs only in the test VM,
with KASAN, lockdep and hung-task detection in a debug kernel beside the
normal one. FUSE PAVO stays: it is the reference the module is compared with,
and what runs where the module does not.
