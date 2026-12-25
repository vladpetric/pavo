# The log, in the kernel

Status: the writer (step 1) is there, by itself: nothing in the filesystem uses it. Step 3 of DESIGN.md: changes to what git cares
about go to RAM and to a log, and to the clone below later. It's the first part of PAVO
that a bug of can cost somebody their work, so it's off unless a mount asks for it, and
what it has to pass first is part of the design.

## What it can bring

A checkout between Linux 6.6 and 6.12 takes 4.0 s on ext4, 4.5 on PAVO. By the traced
round, of ext4's: opens that create 0.38 s, unlinks 0.48, writes 0.51; git's own
time is 2.4 s, and stays. If making, removing and writing files cost what they do in
the RAM layer, with ext4's part on another CPU, that is some 0.6 s less than ext4's
own: **15% at best**. An fsync of a small file is one write to the log, that many share,
and no journal commit: 5,000 one after another take ext4 2.1 s.

So there's a decision to take after step 2 below: if a checkout isn't 10% faster
than ext4's by then, this stops there. It isn't worth its risk for less.

**Measured since, before step 2** (2026-12-25; VM 2, CPU cycles of git's process, which
differ by a few percent between runs where times differ by half; 6 checkouts each, of
32,857 files written, 719 MB, and 2,230 removed):

| | millions of cycles | |
|---|---|---|
| ext4 | 17,263 | |
| PAVO now | 19,596 | +14% |
| all in the RAM layer, nothing logged | 14,640 to 14,981 | -13 to -15% |
| ... and what's written copied and checksummed, 370 | 15,000 to 15,350 | -11 to -13% |
| tmpfs | 14,373 | -17% |

That's the most a log can bring, with nothing for names removed, order or waiting, and
with all of ext4's work, and more, on another CPU. It's no more than was asked for above, so
step 2 waits for a decision; what PAVO costs over ext4 is as much, and is the first to go.

## Decisions

1. **Off by default.** `-o log`: without it all is as now, and that stays tested. A
   clone whose log isn't empty can't be mounted without its log.
2. **The FUSE PAVO's log format**, its recovery (`pavo recover`, in user space) and the
   rules for exact replay (../DESIGN.md §6, §8, §9). They have a model (`formal/`), and
   harnesses that found what was wrong with them. The module writes what that
   recovery reads. The encoder is `record.rs`'s, ours, built without `std`.
3. **The log is a file below**, `.pavo/log`, preallocated and written once, so that a
   write to it changes no metadata: direct I/O, and a flush. No partition is needed. A
   device can be given, for a second disk.
4. **Few kinds of change are fast**: making and removing files and directories, writing,
   truncating, renaming a file, and its mode and times. All else (hard links,
   moving a directory, xattrs, fallocate) waits until the log is applied, checkpoints, and
   goes below directly. That's slow, and rare in a work tree; and each kind that's fast
   is one more that recovery has to get right.
5. **A new file is in the RAM layer as an ignored one is**, and settles below as one that
   isn't ignored any more does (`content.rs`, `reclass.rs`). What's removed below but not
   yet there is a name kept in its directory's RamDir: the first whiteouts PAVO has.
6. **Order.** After a crash the clone is as it was at some moment: all changes up to
   it, and none after. That's more than ext4 promises. What was fsynced is in it.
7. **Room.** What's in RAM and not applied can't be evicted. Writers wait when the log is
   three quarters full, or when that's a quarter of the RAM layer.
8. **The clone isn't up to date while it's mounted, or after a crash.** A file at its top,
   `PAVO-LOG-PENDING`, says so and how to recover; it isn't seen through PAVO, and goes at
   a clean unmount. `mount.pavofs` recovers before it mounts.
9. **An error below** that isn't for want of room makes the mount read-only, with all
   that's readable still so, and the log kept. It never skips a record.

## Steps, and what each has to pass

1. **The writer.** Encoder, group commit, the superblocks, checkpoints. Records of made-up
   operations, written by the module, are decoded by user space bit for bit; the
   writer's killed at any write (dm-log-writes), and what's left is a prefix.
   Done: `record.rs`, `log.rs` and shim.c's thread; `tests/log`, and `kmod-log.py`, which
   copies the disk at some moment while threads append (a module built with
   `BCACHEFS_TESTS=1`). To do: dm-log-writes. A copy has all that was written, flushed or
   not, so a flush left out isn't seen yet.
   Whoever applies the log must not append to it: a test whose appenders had to free
   the log's room themselves stopped with it full.
2. **Changes in RAM, applied behind.** All the suites there are, with the log on:
   pjdfstest, xfstests, `kmod-overflow.py --tracked`, races, the debug kernel. And the
   measurement above, for going on or not.
3. **Recovery.** `crashtest.py` and `pcut.py`, made to drive the module: after a cut at
   any write, the clone is what the operations up to some moment give, with all that was
   fsynced. Its scenarios, each of which failed once; the exhaustive checker, at length 2; and
   each of the four replay rules left out in turn has to be caught.
4. **Before it holds work:** 8,000 power cuts and 4,000 crashes without a loss, ext4
   first, then XFS and ZFS, each counted for itself; a day of it on the debug
   kernel. The counts of the FUSE PAVO are not this one's.
