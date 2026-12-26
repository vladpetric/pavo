# Names below, later

Status: done, and being tested. Off unless a mount asks for it, with
`-o later` (mount(8) takes "async" for itself). It comes before the log (LOG.md), and may be instead of it.

What a log would make faster is what the filesystem below does for each file made or
removed: that it's done later, by another CPU. That takes no log. It takes a queue in
memory, applied in order.

**What a crash costs** is what it costs on ext4: what was changed in the last seconds, and
wasn't fsynced. ext4 commits every 5 s, and has a new file's data on disk after some 30. A
queue that's emptied sooner than that adds little. fsync(2) and sync(2) empty it first,
and then go below: what they promise is what they promised.

| | log | queue |
|---|---|---|
| a checkout, at most, of ext4's cycles | -11 to -13% | -13 to -15% |
| fsync | one write, shared | the queue, then ext4's |
| written | twice | once |
| after a crash | the clone is behind until it's recovered | nothing to do |
| what can go wrong | replay: four rules, each found by a failure | an order, and room |

## How

- **A new file** that git cares about is made in RAM, as an ignored one is, in its
  directory's RamDir; and is moved below by the queue, as reclass.rs moves one that isn't
  ignored any more. Whoever has it open notices nothing.
- **A file removed** below is gone for everyone at once: a name in a table, by directory,
  that lookup and readdir ask. The queue removes it below. So for the first time a name can
  be in both: removed below, not yet, and made again in RAM. RAM is asked first.
- **All else** goes below directly: directories, links, renames. What such an op needs done
  first it does by itself, under the locks it has: a removed name out of its way, a directory
  that has to be empty, room on the disk.
- **Nobody waits for the queue who has a lock**, or the table of rules. fsync(2), sync(2), a
  listing that begins and an unmount do wait, and have none. The first design let an op wait
  and lent its locks to the queue; but a third op may have a directory that the queue needs,
  and wait for the one that was lent. xfstests' generic/011 hung so. What was in a removed
  directory is seen to before its name is made again, and before the table is taken: lockdep's.
- **Order.** The queue is applied in the order of the changes. A new directory isn't in
  it, and is there before what came earlier: a crash may show it.

## What had to be right

Each found or shown by a test (scripts/testvm/kmod-queue.py, kmod-later.py):

- **Inode numbers and ctime.** git remembers a file's, and reads the file again if they're
  others. One made in RAM keeps its number, in an xattr below (`trusted.pavo.ino`, which PAVO
  doesn't show, with the number it has there, so that a copy of the file isn't taken for it);
  and its ctime. readdir says that number too: from the inode in memory, or else it looks
  the file up below. At first it said ext4's, and xfstests' generic/637 fails with that,
  though only if the files it lists are below by then. A listing takes longer: of 60,000
  files whose inodes of ours aren't in memory, 92 ms and not 23, and 0.65 s and not 0.08
  with nothing in memory. stat(2) of each, which mostly follows, finds the same work done.
- **Times and links** of a directory and of a removed file are what they'll be at once, and
  aren't changed by the queue.
- **A mapping that's written to** keeps a file where it is, and msync(2) goes to the file below
  alone. So a file opened to read and write is moved below, name and all, at that open.
- **Room.** A file that waits has 256 KiB in RAM at most, and goes on below. None waits if
  there isn't room there for as many of that size; and what finds none has the queue emptied,
  as what's removed gives some. So ENOSPC is said to who writes.
- **Errors below** otherwise: the file stays in RAM, readable, and is tried again; till it's
  there no other waits, and fsync(2) and syncfs(2) say why. An unmount by umount.pavofs is
  refused.
- **Listings.** What moves while a directory is listed could be missed: a listing that begins
  has the queue emptied first, if anything in that directory waits.
- **What a file is given.** ext4 has less room for xattrs than RAM: with the first one, or an
  ACL, its contents go below at once. chattr(1) waits till it's there, and so for all that
  waits in a directory. In a directory that's encrypted or synchronous nothing waits. It's
  made below in its own directory, which gives it the quota and the policy a link needs.
- **How far behind**: half a second, unless somebody waits.

After a power cut (kmod-later.py: a disk with only what was flushed) what was synced is
there, and the rest is as on ext4 alone, which passes the same test: files that weren't
synced may be cut short, or have zeros. Changes that nobody synced may be there in another
order than they were made: a renamed file goes below at once, and what came before it may not
have yet.

## The measurement

By LOG.md's: cycles of git's process, 8 checkouts each (2026-12-25), in millions:

| | git's own | the kernel's | all | |
|---|---|---|---|---|
| ext4 | 8,633 | 8,891 | 17,524 | |
| PAVO | 8,486 | 10,807 | 19,293 | +10% |
| PAVO, later | 8,472 | 6,366 | 14,838 | -15% |

With all below in place, later the same day: ext4 17,893, PAVO 20,145, later 15,602 (-13%).

It was to go on if that was under 15,500. Before a file kept its number and ctime, git read
all of them again at the next checkout: 23,400.

By the clock, on another machine (6 checkouts each; writing to the same disk):

| | to the new tree | and back |
|---|---|---|
| ext4 | 4.20 s | 4.01 s |
| PAVO | 4.61 s | 4.49 s |
| PAVO, later | 3.96 s | 3.89 s |

And `git status` in a clean Linux tree (81,798 files; 4 rounds, taking turns, medians):

| | nothing in memory | again |
|---|---|---|
| ext4 | 1.73 s | 0.51 s |
| PAVO | 1.80 s | 0.53 s |
| PAVO, later | 1.87 s | 0.58 s |

What `later` adds to that is the numbers in listings: 0.05 s, and it takes 0.6 s off a
checkout.
