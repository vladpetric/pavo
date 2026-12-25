# Names below, later

Status: a prototype is being made, for a measurement. Off unless a mount asks for it, with
`-o async`. It comes before the log (LOG.md), and may be instead of it.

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
- **All else empties the queue first**, and goes below directly: directories removed or moved,
  links, a rename that replaces a file. Few of a checkout's changes are any of these.
- **Order.** The queue is applied in the order of the changes. A new directory isn't in
  it, and is there before what came earlier: a crash may show it.

## Before it can be more than a prototype

- **Inode numbers.** git remembers a file's, and looks at the file again if it's another. One
  made in RAM has a number that ext4 doesn't. It has to keep it: in an xattr.
- **ctime**, for the same reason: set below as it was.
- **Room.** What's been written has to have room below: counted, and with too little left
  each change goes below at once.
- **Errors below** otherwise: the mount is read-only then, and what's in RAM stays readable.
- **How far behind**: a second at most, and no more than a part of RAM.
- The crash tests: after a cut, a prefix of the changes, with all that was fsynced.

## The measurement

By LOG.md's: cycles of git's process, 6 checkouts. ext4 17,263 million, PAVO 19,300. It
goes on if that's under 15,500: 10% less than ext4.
