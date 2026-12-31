# PAVO: Persistent Asynchronous Versioned Overlay

PAVO is a git-aware FUSE filesystem, written in Rust, that sits on top of an
ordinary git clone. The working set lives in RAM like tmpfs. Every change to
data git cares about is made durable in a log on persistent storage, and is
copied into the clone underneath later, off the critical path. Files that git
ignores never touch the log.

License: Apache-2.0 OR MIT. Nothing GPL is linked into PAVO. The git-side
changes (§11) are GPLv2 like the rest of git, and the two talk only over a
socket protocol.

Status: this is the design of the first PAVO, in `crates/`. The one that's released is a
kernel module that came of it, and works differently: [kernel/DESIGN.md](kernel/DESIGN.md).

## 1. Goals

1. Hot files and every modified file are served from RAM, as far as memory
   allows.
2. Every change to persistent data goes to a log on persistent storage.
   Applying those changes to the underlying filesystem happens in the
   background, never on the critical path.
3. The underlying filesystem is a standard Linux one (ext4, XFS, btrfs or
   ZFS), and it holds a normal git clone.
4. Files ignored by git are not persisted through the log. Losing them in a
   hard reboot is acceptable.
5. git itself is changed, on its `master` branch, to cooperate with PAVO.
6. Every block of file data in PAVO's RAM tier carries a crc32c, on machines
   with and without ECC memory. Corrupt data is repaired or reported, and is
   never persisted without being detected.

Non-goals: network or distributed operation, sharing one clone between
machines, and access to the lower filesystem by anything other than PAVO
while it is mounted.

## 2. Decisions

| Question | Decision |
|---|---|
| Name | PAVO; binary `pavo`, daemon `pavod`, mount type `fuse.pavo` |
| Default durability | `standard`: POSIX, durable at `fsync` (§5) |
| Log device | A dedicated NVMe partition in production. A preallocated file opened with O_DIRECT is acceptable for development |
| Ignored files after a crash | Revert to the last completed spill; a torn spill is deleted (§7) |
| Checksums on RAM data | crc32c per 4 KiB block on every host. Level `serve` where the host has ECC, `full` plus a warning where it does not (§10.2) |
| CRC library | `crc-fast` (MIT/Apache), which uses VPCLMULQDQ where available (§10.5) |
| Privilege | `pavod` runs as root, or with CAP_SYS_ADMIN, because FUSE passthrough requires it |
| FUSE layer | Our own `/dev/fuse` protocol code, not libfuse |
| git library inside `pavod` | gitoxide crates (MIT/Apache), not libgit2 |
| Kernel caching | Long entry and attr timeouts with explicit invalidation. **No `writeback_cache`**, because the kernel refuses passthrough when it is on (§14) |

## 3. Architecture

```
 apps / git / build tools
          | VFS
 +--------v---------------- kernel ----------------------------+
 | fuse.ko ----- FOPEN_PASSTHROUGH -----> backing file          |
 +--------+-----------------------------------------------------+
          | /dev/fuse: one cloned fd per core (later io_uring)
 +--------v---------------- pavod -----------------------------+
 | op layer -> classifier (tracked / untracked / ignored)       |
 | inode + dentry table (RAM, sharded, stable 64-bit ids)       |
 | RAM tier: one memfd per resident inode + extent maps         |
 | log writer (group commit) ------> log device (O_DIRECT)      |
 | writeback workers (async) ------> lower fs = the real clone  |
 | git service: fsmonitor IPC, lazy-checkout materializer       |
 +--------------------------------------------------------------+
```

### 3.1 Mount model

- **Mounted in place.** `pavo mount ~/src/project` opens the clone directory with
  `O_PATH`, then mounts FUSE on top of it. Every lower-filesystem access goes
  through `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` relative to that
  saved fd.
- **Exclusive.** Nothing else may change the lower filesystem while it is
  mounted. The lower root holds `.pavo/state`, which records the log's UUID and
  whether the last unmount was clean. `pavod` refuses to mount a lower
  filesystem whose log has not been replayed, and refuses a log that belongs to
  a different lower filesystem.
- **Core invariant.** After a clean unmount, the lower filesystem is a plain,
  valid git clone that works without PAVO. After a crash, it becomes one again
  once `pavo recover` has run.

## 4. Storage classes

| Class | Members | RAM | Log | Lower filesystem |
|---|---|---|---|---|
| Persistent | Tracked files, untracked files that are not ignored, and everything under `.git/` | Dirty data stays pinned until written back | Every change | Asynchronous writeback |
| Ephemeral | Ignored files that are not in the index | memfd, with reads and writes by passthrough | Never, except a metadata-only "dirtied" marker (§7) | Spilled at clean unmount, not journaled; under memory pressure, staged in `.pavo/staging` (§6.4) |
| Clean | Files no one has modified | No daemon copy, unless in the warm set | Nothing | Authoritative; reads by passthrough to the lower file |

- **Clean data is cached once.** It lives only in the lower filesystem's page
  cache. Copying it into the daemon as well would cache it three times: FUSE
  page cache, daemon memory, lower page cache.
- **Warm set.** The hot tracked files can be copied into the RAM tier and
  served by passthrough from there. This keeps the source tree resident while a
  large build streams gigabytes through the page cache. Hotness is tracked per
  inode and saved at unmount, so the next mount can pre-warm.
- **How passthrough is chosen when a file is opened:**
  - Ephemeral file: passthrough for both reads and writes, to its memfd, or to
    the lower file once it has been spilled. This is tmpfs speed for build
    outputs. The daemon checksums the file when its last writer closes (§10.3).
    At integrity level `full`, ephemeral writes go through `pavod` instead.
  - Clean file opened read-only: passthrough to the lower file.
  - Fully resident file opened read-only: passthrough to its memfd only at
    integrity level `persist`. At `serve` and `full`, `pavod` serves
    these reads so it can verify them (§10.2).
  - Persistent file opened for writing: served by `pavod`, because the daemon
    must see the bytes to log them.
  - Partly resident large file: served by `pavod`, because its memfd has holes.

## 5. Write path and durability

- **Critical path.** A `WRITE` computes the CRCs of the 4 KiB blocks it covers
  in one pass over the request buffer, copies the data into the inode's memfd,
  appends a record (data plus those CRCs) to the calling worker's log buffer,
  and replies. No I/O happens before the reply.
- **No `writeback_cache`.** Each `write(2)` on a persistent file reaches the
  daemon as its own request. That is the price of keeping passthrough, and it
  also means the log sees the order of writes exactly.
- **Group commit.** A log thread flushes after N µs or M KiB, whichever comes
  first, using O_DIRECT writes through io_uring with FUA or a flush. `fsync` and
  `fdatasync` wait until their LSN is durable. On drives with power-loss
  protection, such as Micron 7450s, a flush is cheap.
- **Durability modes.**
  - `standard` (default): POSIX semantics. Data that was never fsynced can be
    lost within a window of a few milliseconds, far smaller than ext4's 5 s.
  - `strict`: every operation is durable before its reply.
  - `relaxed`: a larger window, for throwaway clones.
- **Where writers can block.** Only in `fsync`, and in backpressure when the log
  is nearly full (§6.3).

## 6. Log

### 6.1 Format

- A circular log with two copies of the superblock. The superblock holds the
  UUID, the lower filesystem's identity, and the checkpoint LSN.
- Each record header is `{magic, crc32c, lsn, epoch, len, kind, flags,
  instance}` (32 bytes). The epoch is bumped at every mount, after recovery;
  the instance comes from the superblock UUID, so records from an earlier
  format of the same device never validate (the power-cut harness found that
  without it, a reformatted log could replay the previous format's records).
  Replay stops at the first record that fails any check.
- Records that must survive together (a create with its inherited ACLs, a
  chmod with its ACL update) form an atomic group: every record but the last
  carries a CONTINUES flag, and recovery drops an incomplete trailing group.
- Every flush is padded to a 4 KiB boundary, so a durable block is never
  rewritten.
- A data record carries the CRC of each 4 KiB block it covers. The record's own
  CRC covers the header and that CRC array, not the data, so the data is
  checksummed only once, on arrival. Recovery checks data by recomputing the
  block CRCs and comparing them with the array.
- Records are logical, not block images, because the layer below is a
  filesystem rather than a block device:
  - namespace operations keyed by stable inode id: create, mkdir, symlink,
    link, unlink, rmdir, rename (all flags), tmpfile;
  - data extents: `{ino, offset, bytes, block CRCs}`;
  - truncate, fallocate, setattr, setxattr, removexattr;
  - class transitions, writeback progress, checkpoints.

### 6.2 Ways to avoid writing data twice

- **Ordered-data mode for large new files** such as packfiles and big
  binaries. The data goes directly to a staging file on the lower filesystem.
  The log records only metadata plus a CRC, and `fsync` makes the staging file
  durable before the metadata is committed. This is ext4's `data=ordered`
  applied per file.
- **Delta records for rename-over** (`index.lock` -> `index`, an editor's
  atomic save). The log stores only the 4K blocks that differ from the file
  being replaced. This matters because git rewrites the whole index on most
  commands.
- **Blob records for lazy checkout** (§11.2). The content is
  `{blob OID, mode}`, about 100 bytes per file.
- **Blob references for writes git can supply** (not built; needs no git
  patch). git checks out a small file as one `write()` at offset 0 into a
  new, empty file, and those bytes are a blob already in `.git/objects`.
  For such a write (at most 1 MiB, FUSE's largest write), pavod computes
  the git object id of the data (SHA-1 or SHA-256, the repository's
  format) and looks it up in the repository's own object database, as the
  overlay sees it, without alternates. On a hit it logs `{offset 0, len,
  oid, CRC}` instead of the bytes; on a miss, or when a smudge or CRLF
  filter changed the content, it logs the bytes as usual. Applying the
  record reads the object from the lower filesystem's `.git` and checks
  its id and CRC; a missing or different object is a divergence (§8),
  never silent loss.
  - *Why the object is there.* Writeback applies records in LSN order, so
    when it reaches the record, the pack or loose object that held the
    blob is in the lower filesystem: it was in the overlay at the write,
    so the records that made it come earlier.
  - *Rule 5: sources outlive their references.* Recovery replays data
    records from the checkpoint, but namespace records below the applied
    marker stay applied. A `git gc` that deletes the pack after the
    write, applied before a power cut that loses the file's data, would
    leave the record with no source. So before applying a record that
    removes the last name of, or replaces, an object that a blob reference
    since the last checkpoint reads from, writeback checkpoints. After a
    checkpoint no such reference is replayed. The power-cut test runs `git
    gc` and pack deletion among its operations to cover this.
  - *What it saves.* The log copy of what checkout, switch, rebase and
    stash write; pavod still receives the bytes and writeback still writes
    the file. In two real repositories, files of at most 1 MiB hold 95–100%
    of the bytes a checkout writes (git v2.45 to v2.55: 3,339 files, 97%;
    a month of a 5,000-file project: 100%). Log space and replay length,
    not time: a Linux 6.6 to 6.12 checkout logs 1.1–1.3 GiB, but runs no
    faster with the log on a RAM disk (§13, Benchmarks), so this waits
    behind the per-request costs.

### 6.3 Space

The tail advances only at checkpoints (§8); when the log is full, writers wait
for one. The size is configurable, with 8–16 GiB as the starting point.

Lower-filesystem space is reserved too: each queued record has a space cost
(the data it writes, the length it allocates, a block per create), and a
write or fallocate fails with ENOSPC when the lower filesystem's free space,
minus the queued cost and a margin of 1% (at least 64 MiB), cannot take it.
`statfs` reports free space net of the queued cost and the margin, so a
writer filling exactly the reported space succeeds. (xfstests found the
need: a 117 GB fallocate the RAM tier accepted could never be applied.)
Fallocated blocks cost no RAM: the RAM tier records them as ranges that
count in `st_blocks` until written.

### 6.4 Eviction

The RAM tier has a budget, `-o ram=SIZE` (default: half the memory). Once a
second an evictor compares the bytes held with it, and with the host's
`MemAvailable`. Over the budget, it evicts down to 90% of it. If the host
falls below 5% available, it evicts until 10% is available, whatever the
budget. It takes the files least recently read or written first, if they are
idle for at least 2 s (`-o evict_idle=`); below 2.5% available, any file.
Open files, ignore files and the index stay in RAM. Eviction frees a file's
data blocks but keeps its CRCs (0.1% of the data) and its metadata.

- **Ignored files** are copied to `.pavo/staging`. Nothing else touches
  that directory, and recovery empties it, so after a crash ignored files
  still revert to the last spill (§7). The spill renames a staged file into
  place, so the copy is not made twice.
- **Persistent files** are dropped from RAM; reads then go to the lower
  copy. For that copy to be the file's current content:
  1. Under the node's lock (every change is logged before that lock is
     released): note the content's version, a count of records logged
     for its object (bumped after each append), and the log head.
  2. Wait until writeback has applied everything before that head.
  3. Check the lower object at the file's path. Its `trusted.pavo.id`
     must be the file's, or for an unstamped object, its file handle must
     be the one the node was loaded from. Every block must match the CRCs.
  4. Commit holding the rule lock and the namespace lock, so no operation
     is half done. Nothing may have been logged for the object since step
     1, and the content's version must be unchanged.
  Files with several names, or with lower names not loaded yet, are not
  evicted; they would need more than one path checked.
- **Reads back** of an evicted file are checked against the kept CRCs, so
  `serve` and `full` still verify every byte `pavod` serves (§10.2). A
  mismatch returns EIO and counts as corruption. A write, a truncate or a
  move that needs the content copies it back into RAM, again checked. A
  staged copy is at no path, so moves do not need to copy it back.
- **An open file losing its last name** keeps a descriptor to its lower
  content before the removal is logged, since writeback then deletes the
  lower object. This held for unchanged files before eviction existed. The
  eviction test found it: a file that was open, never read, then unlinked
  returned EIO.

## 7. Classifier

- **Library.** Ignore rules and the index are read with gitoxide (`gix-ignore`,
  `gix-index`): `.gitignore` in every directory, `.git/info/exclude`, and
  `core.excludesFile`.
- **Rules, in order:**
  1. Everything under `.git/` is persistent.
  2. A path in the index is persistent, even if it matches an ignore rule.
  3. Otherwise, an ignored path is ephemeral.
  4. Everything else is persistent, so new source files survive a crash.
- **Caching.** Verdicts are cached per directory. An ignored directory such as
  `target/` makes its whole subtree ephemeral in O(1).
- **A file with several names** is persistent if any name is kept. Records
  name it by a kept name (kept names are ordered first), and its ignored
  names are made as links to the kept copy at the spill. When a rule change
  makes other names kept, they are linked from the name records used
  before, which the lower filesystem has, even if that name is now ignored.
  Before a name of such a file is removed, its content moves into RAM: the
  name may be the last one the lower filesystem has. A file loaded from the
  lower filesystem may have names in directories not loaded yet (its link
  count says how many): until they are all seen, it counts as persistent,
  since one of them may be kept. When the last one loads, the next use of
  the file recomputes its class (not the load itself, which may run inside
  the classifier).
- **Invalidation needs no polling.** `pavod` is the filesystem, so it sees
  every write to a `.gitignore`, to `info/exclude`, and to the index (git
  renames `index.lock` over it). A rule file's change drops the cached
  rules and reclassifies the subtree it governs (`info/exclude`: all of
  it). An index change reloads the tracked set and reclassifies only the
  loaded nodes at paths that entered or left it, and directories that
  became or stopped being parents of tracked files (each with its subtree):
  a path's class depends on its own tracked state and the rules, and no
  directory's rules depend on the index. git rewrites the index on most
  commands, usually with the same paths; walking the whole loaded tree
  took 65 ms of every index write on the Linux tree. The differential test in
  `classify.rs` checks the classifier against `git check-ignore` on random
  rules and paths.
- **Not yet:** `core.excludesFile`, linked worktrees, submodules.
- **Transitions,** by rename or by a rule change:
  - *Ephemeral to persistent (adopt).* Unchanged and in place, the lower
    filesystem already has the object and nothing is logged. Otherwise it is
    logged in full (create, content, xattrs, links) under a fresh identity.
    The create replaces whatever stale copy sits at its path, and the old copy
    under the file's other names is removed first.
  - *Persistent to ephemeral by rename (forsake).* The subtree's content moves
    into RAM, and removals take it out of the lower filesystem.
  - *Persistent to ephemeral by a rule change.* Nothing is logged: the lower
    copy is current once writeback drains.
  - *Ordering.* A change to an ignore file or the index is logged after the
    transitions it causes. A crash that keeps the new rules then keeps the
    files they newly protect; one that loses the change leaves those files
    ignored. (The power-cut harness found a truncated `.gitignore` durable
    while the adoption it caused was not, exposing a stale lower copy as a
    kept file.) A directory rename's transitions go in one atomic group with
    the rename.
- **Deleting or moving an ignored object** that may have a copy in the
  lower filesystem (loaded from there, or spilled) logs the removal of that
  copy; the removal matches by identity, so it is a no-op where the copy is
  not there. Ignored *content* never goes through the log, but ignored names never
  come back from the dead: without this, a crash after `git mv`-ing an
  ignored file and then un-ignoring its old name resurrected it.
- **Spill.** At a clean unmount, after writeback drains, the lower filesystem
  is brought to exactly the mount's state: lower entries the overlay lacks are
  leftover ignored objects and are deleted; new, changed or moved ignored
  objects are written whole. Their paths go to `.pavo/spilling` first. An
  ignored directory whose attributes changed stays in place, and gets the
  mount's owner, mode, times and xattrs, including the removal of xattrs
  the mount no longer has (the crash test found one kept).
- **Ignored files after a crash** revert to their state at the last completed
  spill. A spill interrupted by the crash is deleted by recovery
  (`.pavo/spilling`) rather than trusted. This replaces the logged
  "dirtied" records of the original `discard-dirty` design: ignored content
  only ever reaches the lower filesystem through a spill, so a completed
  spill is a consistent snapshot and only a torn one needs discarding.

## 8. Writeback

As built (v0.1), writeback is a replay: one thread applies durable records to
the lower filesystem in LSN order, through the same code recovery uses
(`apply.rs`). Records name their targets by path, as the path was when the
change was made, so applied in order each one finds the right object.

- **Identity.** Every lower object PAVO creates carries `trusted.pavo.id` from
  birth: it is built in `.pavo/staging` and renamed into place. An object that
  predates PAVO is stamped before any operation moves, links or exchanges it.
  Each record carries its target's identity, and a record applies only when
  the lower state matches what the overlay saw (create needs the name free;
  remove, link and rename need the source to be the record's object; a rename
  over another object needs the target to be that object).
- **Exact replay: four rules** (each shown necessary by the crash harnesses or
  the model checker, see §13):
  1. *Applied marker.* After each namespace record, writeback renames the
     empty file `.pavo/applied.<LSN>` to that record's LSN + 1. PAVO assumes
     the lower filesystem makes namespace changes durable in order (ext4,
     XFS and ZFS do: ZFS's intent log commits every one of them, in order,
     at any fsync on the dataset). After a crash the lower namespace is then
     exactly at the marker, or one namespace record past it, and recovery
     skips namespace records below the marker. Without this, recovery
     re-created a file that writeback had already applied and renamed away.
     The marker was first the xattr `trusted.pavo.applied` on `.pavo`
     (still read; the larger wins): ZFS commits an xattr only with its own
     object, when that object is renamed, or at the next txg, so the
     power-cut test on ZFS found the namespace well past an xattr marker
     (§13, Lower filesystems).
  2. *Data is durable before its file moves.* Data records are replayed by
     path from the checkpoint on, so before a file with unsynced data moves
     or loses a name, writeback fdatasyncs it.
  3. *Directory moves are checkpoints.* Before applying a rename that moves a
     directory, writeback syncs the lower filesystem and checkpoints, so no
     record from before it is ever replayed against the moved paths.
  4. *Objects that move are marked.* Before a file moves, or loses a name
     while keeping another, writeback makes its data durable and then sets
     `trusted.pavo.lsn` (the log's uuid and the record's LSN; data first, so
     the mark is never durable ahead of what it vouches for). Recovery skips
     the object's data, attribute and xattr records below its mark. Without
     this, a file written through hard link `a`, then through `b`, then with
     `b` unlinked, got `a`'s old write back on replay: the newer write named a
     path that no longer exists. The mark carries the uuid so a lower
     filesystem rebound to a fresh log ignores marks from the old one. Found
     by the model checker (`formal/`); the crash harness had not hit it.
     The mark (and an id stamp on a base object) has to be durable no later
     than the namespace change it comes before. A rename commits its own
     object's xattrs with it on ZFS (`zil_itx_assign`), and journaling
     filesystems keep all metadata in order; before a remove, a link, an
     exchange, or a rename over a marked object, writeback on ZFS also
     calls syncfs, which commits the whole intent log. Only the exchange is
     shown to need it: of the two base objects it stamps, a clean one gets
     no fdatasync, and an unstamped lower object matches any base object's
     records, so the other file's older write replayed onto it (§13, Lower
     filesystems). For a remove or a link a stale record can only replay
     after the same file changes names again, and by then writeback has
     fdatasynced or renamed that file, which commits its earlier xattrs; the
     syncfs stays there as defence, at the cost of one syncfs per such
     operation on ZFS.
     A create that takes over a directory in place (one that was ignored
     and is kept again) needs it as well: no rename carries the new id, and
     without it recovery took the directory for another object and dropped
     its later mode and xattr changes. The id is set last, so a takeover cut
     short is done again (`pcut.py --scenario retrack-dir`).
- **Sizes.** Write and fallocate records carry the file's size after them,
  and applying one (in writeback or replay) puts the lower file at that
  size if it is not. It always is, unless the lower filesystem grew it
  behind PAVO's back: ZFS's intent-log replay does, after a power cut (§13,
  Lower filesystems). A rule-4 mark carries the file's size when it was
  set, which, with every record before it applied, is the size as of the
  mark; a data or size record skipped below the mark puts the file back
  at that size, never at its own. A record's own size is right only as of
  that record, and one `write(2)` can be several records (the kernel's
  page-cache path ends the first request at a page boundary), so restoring
  a skipped record's size truncated what the next skipped piece had
  written, and the next grew the file back zero-filled. The crash test
  found that three times in some 340 rounds: a write crossing a page
  boundary, then a hard link renamed or removed (which sets the mark).
  None of this reaches a file that has left the path its records name, so
  before a changed file moves or loses a name, writeback on ZFS sets it to
  the size it has (`Lower::log_size`, which puts the mtime and file
  capabilities back). The size change follows the writes in the intent
  log, whose replay then ends at the right size (`pcut.py --scenario
  eof-moved`).
- **Checkpoint.** Every 4096 records or 500 ms: `syncfs(lower)`, then the
  superblock's checkpoint advances, freeing log space. On ZFS, syncfs only
  commits the intent log, so the checkpoint also waits until the pool has
  synced the transaction group that was open (from the pool's txg history
  kstat; `zpool sync` if there is none). Then no ZFS intent-log replay can
  touch writes from before the checkpoint, whose records recovery no
  longer has. The wait is up to `zfs_txg_timeout` (5 s) when the pool is
  quiet, and short under load, when txgs close sooner. Writeback does not
  stop for it: the checkpoint is recorded once the txg has synced, at the
  LSN applied before the syncfs, while later records are applied (only what
  rule 2 calls dirty since that syncfs stays dirty). The checkpoints before
  a directory move (rule 3) and at unmount do wait.
- **Errors.** A transient lower error (a full disk) is retried forever; the log
  fills and writers wait. A permanent one (EFBIG, an oversized xattr) should
  not happen, because the overlay enforces the lower filesystem's limits
  (probed at mount: maximum file size, maximum xattr value) and reserves
  space (§6.3). If one does, the record is reported in `.pavo/divergence`
  and skipped, rather than wedging every writer behind it.
- **Not yet built:** coalescing (writing current state instead of every
  record), reflink-patched replacement, ordered-data mode, delta records.

## 9. Recovery

1. Delete what a torn spill was writing (`.pavo/spilling`, §7).
2. Read both superblocks and use the newer valid one.
3. Scan from the checkpoint while records validate: magic, CRC, LSN, epoch and
   the format's instance id (records from an earlier format of the device
   never validate). An atomic group whose last record is missing is dropped
   whole.
4. Apply the records with the writeback engine, skipping namespace records
   below the applied marker, checkpointing at directory moves.
5. Clean `.pavo/staging`, `syncfs`, and start a new epoch at the end.

The lower filesystem is then a plain, complete clone; the mount loads it
lazily. `pavo recover` does the same without mounting.

## 10. Integrity of RAM-resident data

PAVO keeps data in RAM longer than a disk filesystem does, and some of it (the
ephemeral class) has no other copy. It also runs on laptops and desktops
without ECC memory. So every 4 KiB block of file data in the RAM tier carries a
crc32c from the moment it enters until it leaves.

### 10.1 What is covered

| Where the bytes are | Covered |
|---|---|
| RAM-tier blocks that arrived through `pavod` | Yes, from arrival until they leave |
| A `/dev/fuse` request buffer before its CRC pass | No. The window is one pass, right after `read(2)` returns |
| An ephemeral memfd while a passthrough writer has it open | No, until the last writer closes and the file is checksummed |
| Kernel page cache (FUSE's, the lower filesystem's, passthrough pages) | No. It is kernel memory with the same exposure as under any filesystem; ZFS's ARC is not rechecked either |
| Log records | Yes, by the record CRC and the block-CRC array |
| In-memory metadata: inode records, directory blocks, extent maps | Yes. Each record has a CRC, updated on every change and checked before it is logged or written back |
| The lower filesystem | Its own checksums where it has them (ZFS, btrfs), plus the optional sidecar in §10.6 |

The guarantees:

- Data corrupted in PAVO's RAM never reaches the log or the lower filesystem
  without being detected.
- At `serve` and `full`, every byte that `pavod` hands to an application from
  the RAM tier is verified as it is handed over.

### 10.2 Levels

| Level | Writes to ephemeral files | Reads of resident persistent files | For |
|---|---|---|---|
| `persist` | Passthrough; checksummed at last close | Passthrough to the memfd, not verified at read time | ECC machines that want maximum speed |
| `serve` | Passthrough; checksummed at last close | Served by `pavod` and verified | Default on hosts with ECC |
| `full` | Through `pavod`, checksummed on arrival | Served by `pavod` and verified; the page cache is dropped at every open, so reads go through verification again | Default on hosts without ECC; suspect hardware |

- **Default by ECC detection.** At mount, `pavod` checks whether the host has
  system ECC: a memory-controller driver bound under
  `/sys/devices/system/edac/mc/`. On x86 these drivers (`amd64_edac`,
  `skx_edac`, `i10nm_edac`, `igen6_edac` and others) refuse to load when ECC is
  absent or disabled; P1 confirms this for each driver. With ECC, the default is `serve`. Without it, or when the
  answer is unclear (for example on aarch64 without firmware EDAC reporting),
  the default is `full`, and `pavod` warns at every mount that the machine has
  no ECC. An explicit `integrity=` mount option overrides the detection. On
  the development host, `amd64_edac` is bound (`F19h_M11h`), so the default there is
  `serve`.
- **DDR5 is not ECC.** DDR5 chips correct single-bit errors inside the die, but
  that does not cover the link to the memory controller, and the OS never sees
  it. A DDR5 machine without ECC DIMMs counts as having no ECC.
- **Why no ECC is not a safe default.** A current DRAM cell holds about 6–10 fF,
  and DDR5 must refresh every row within 32 ms, or 16 ms above 85 °C. In
  Google's fleet study ("DRAM Errors in the Wild", SIGMETRICS 2009), over 8% of
  DIMMs and about a third of machines saw at least one correctable error per
  year. Without ECC, each of those would have been silent.
- **Clean files.** At every level, reads of clean files pass through to the
  lower file. Those pages belong to the lower filesystem, exactly as they would
  without PAVO.
- **`serve` and the page cache.** At `serve`, a verified read also fills the
  FUSE page cache, and later hits on that cache are kernel memory.
- **As built (v0.1).** ECC detection, the `integrity=` option (`pavo mount
  -o integrity=...`), the no-ECC warning, and `full` dropping the page cache
  at every open (no FOPEN_KEEP_CACHE). `persist` behaves as `serve` until
  passthrough exists.
- **Why not FOPEN_DIRECT_IO at `full`** (the first design). Direct writes
  and a shared writable mmap of the same pages are not coherent in FUSE: a
  dirty mmap page written back later overwrites a direct write next to it
  (xfstests generic/346 lost writes; SQLite in mmap mode mixes the two).
  Losing data is worse than the gap it closed, so within one open a re-read
  may come from the page cache, as at `serve`. While it was in, it also
  showed that direct writes skip the kernel's setuid/setgid clearing:
  `pavod` now applies the VFS rule to unprivileged writes itself, and drops
  the kernel's cached attributes when it does.
- **What `full` still misses.** Apart from the short window before a
  request's CRC pass (§10.1): re-reads within one open, and mmap, are served
  from the page cache, which is kernel memory (§10.1's table).

### 10.3 When CRCs are computed and checked

- **Computed:**
  - when a WRITE arrives: one pass over the request buffer, whose result also
    goes into the log record (§6.1);
  - when a block is loaded from the lower filesystem or the log;
  - when the last writer of an ephemeral file closes it: one pass over its
    memfd.
- **Partial-block writes.** The old block is verified before the new bytes are
  merged and the CRC is recomputed. Otherwise a write could bless corrupt
  neighbouring bytes.
- **Checked:**
  - on every read that `pavod` serves;
  - before writeback, and before an ephemeral block is spilled or staged;
  - when an evicted file is read back or copied back into RAM (§6.4);
  - continuously by the scrubber.
- **Scrubber.** A background thread walks every resident block under a rate
  limit, 1 GiB/s by default. At the speeds in §10.5 that is about 3% of one
  core, and it covers a 64 GiB RAM tier in about a minute.

### 10.4 Repair

| Block | Second copy | On a mismatch |
|---|---|---|
| Dirty persistent block | Its log record. The log tail never passes data that has not been written back | Re-read it from the log, check the record, replace the block |
| Clean resident block (warm set, copied up) | The lower filesystem | Re-read it from the lower filesystem and check it against the stored CRC |
| Ephemeral block | None | Return EIO for that block, mark the file corrupt and never spill it. The crash-policy machinery deletes it, so the build regenerates it |

- **When the CRC was the flipped bit.** If the re-read data matches the RAM
  copy, the flipped bit was in the CRC, and the CRC is corrected.
- **Finding a dirty block's record.** `pavod` keeps the log location of each
  dirty block, 8 bytes per 4 KiB.
- **Reporting.** Every event is counted and shown by `pavo status`. Repeated
  events produce a warning that the machine's RAM may be failing.

### 10.5 Cost

Measured on the development host (AMD EPYC 9354P), one pinned core, a 64 MiB buffer,
one run per row (indicative only):

| Library | 4 KiB blocks | 64 KiB blocks | 1 MiB blocks |
|---|---|---|---|
| `crc-fast` 1.10 (VPCLMULQDQ) | 34.8 GiB/s, 110 ns/block | 41.0 GiB/s | 39.5 GiB/s |
| `crc32c` 0.6 (SSE4.2) | 19.7 GiB/s, 194 ns/block | 16.3 GiB/s | 16.0 GiB/s |

- **Per write.** One 4 KiB write costs about 110 ns of CRC work. Even with
  128 KiB requests, the daemon path costs about 2 µs per 4 KiB (§14), so
  checksums add about 5% at most, and less for small requests, whose round
  trip costs more.
- **No CRC combining.** Both libraries' CRC-combine functions take about 10 µs
  per call, because they recompute the shift operator on every call. That is
  why log records protect their block-CRC array rather than combining the CRCs
  into one (§6.1). A combine for a fixed length could use a precomputed
  constant and one carry-less multiply, should one ever be needed.
- **Memory.** 4 bytes per 4 KiB block (0.1%), plus 8 bytes per dirty block for
  the repair pointer.

### 10.6 Optional: CRCs in the lower filesystem

ext4 and XFS do not checksum file data. For those, writeback can store each
file's block-CRC array in `.pavo/crc/<id>`. A later load from the lower
filesystem can then be checked end to end, so silent corruption on disk is
caught too. Off by default; planned for P4.

## 11. git integration

The changes are a patch series on git's `master`, written as generic features
so they can go upstream. PAVO runs without any of them, just more slowly.

1. **fsmonitor on Linux: no patch needed from git 2.55.** git's built-in
   fsmonitor client (`core.fsmonitor=true`) talks to a daemon over simple-ipc.
   git 2.55.0 added a Linux backend (inotify), so Linux builds now include
   the IPC client, and `pavod` serves it in place of git's own daemon
   (`changes.rs`, `fsmonitor.rs`; built). Its answers are exact, and
   `git status` stops calling `lstat` on every tracked file. What git
   2.55 expects of a FUSE work tree (`compat/fsmonitor/fsm-*-linux.c`,
   `fsm-ipc-unix.c`, `fsmonitor-settings.c`):
   - FUSE counts as a remote filesystem, so the client ignores fsmonitor
     unless `fsmonitor.allowRemote=true`.
   - For a remote work tree the socket is not `.git/fsmonitor--daemon.ipc`
     but `<fsmonitor.socketDir or ~>/.git-fsmonitor-<SHA-1 of the work-tree
     path>`. `pavod` binds it under `/run/pavo` (`-o fsmonitor_dir=`),
     owned by the clone's owner with mode 0600.
   - When nothing listens, the client starts `git fsmonitor--daemon` itself,
     which would watch the mount with inotify and take the socket. `pavod`
     therefore binds before it mounts.

   A clone uses it with `core.fsmonitor=true`, `fsmonitor.allowRemote=true`
   and `fsmonitor.socketDir=/run/pavo` in its config. `pavod` serves the
   socket by default when the lower root holds `.git` (`-o fsmonitor=off`
   declines). It does not write the clone's config: after an unmount the
   same settings send git to the lower filesystem's own `.git` socket, where
   git starts its daemon.

   **How it is built.**
   - *Journal.* Each operation notes what it changed when it ends, after it
     has taken effect and before its reply (a guard declared before any
     lock, so it is dropped after them): names that appeared, went or moved,
     as paths taken before the operation (removals, a rename's both ends) or
     after it (creations, links, a rename's both ends); and nodes whose data
     or attributes changed (write, truncate, fallocate, setattr, an
     `O_TRUNC` open, the close of a passthrough writer), reported under
     every name the node has when asked. A file open by passthrough for
     writing is in every answer while it stays open: the kernel writes it
     without pavod, and it may have become tracked since it was opened. A
     query either sees a change applied or a later query reports it, with
     no cookie files: every change reaches pavod as a request. A failed
     operation notes too, which only makes git look again.
   - *Cost.* A node is noted once between queries (a mark per node, set
     under the journal's lock with its entry), so a stream of writes costs
     one comparison each. Nothing is noted until the first query arrives
     (its answer is trivial anyway), so a mount nobody asks about keeps no
     journal. The journal holds 256 Ki entries; a client older than what it
     holds gets the trivial answer.
   - *Paths* are relative to the root, without a trailing slash: git takes
     a path that is not a file in its index for a directory and looks at
     everything under it. `.git` and everything under it are left out, as
     git's own daemon does. Directories' own attribute changes are left out;
     their entries' changes are not. A changed file with lower names in
     directories not loaded yet (`lower_unseen`) cannot be named in full,
     and git, trusting the answer, would never look there: such an answer
     is trivial.
   - *Token* `builtin:pavo-<mount id>:<seq>`, the shape of git's V2 tokens.
     One from another mount, from beyond the journal's current end, or
     older than it holds gets the trivial answer ("/"). A "quit" request is
     ignored: the daemon lives as long as the mount.
   - *Checked* by `tests/fsmonitor.rs` (answers for each kind of operation)
     and `scripts/testvm/fsmonitor-check.py` (§13).

   For older git, `core.fsmonitor` can point at a `pavo fsmonitor-hook`
   program, at the cost of one fork per git command (not built).
2. **Lazy checkout.** git tells PAVO "path P is blob OID with mode M" instead
   of writing the bytes. PAVO logs a blob record (§6.2), serves reads from the
   object database (`gix-odb`), and fills in the lower filesystem in the
   background. This is the biggest win for checkout, switch and rebase. Prior
   art: microsoft/git's `core.virtualFilesystem` and VFS for Git.
3. **fsync batching.** `core.fsyncMethod=batch` already becomes one log flush
   per batch.
4. **Index.** Recommend `core.splitIndex` and the sparse index, combined with
   the delta records in §6.2.
5. **Stat data.** The index stores inode numbers and ctimes, and these differ
   between PAVO and the lower filesystem. After an unmount, git re-stats each
   changed file once. `core.checkStat=minimal` avoids this.
6. **Parallel checkout.** Every system call git makes is a FUSE round trip,
   so a single-threaded checkout waits on each in turn; `checkout.workers`
   (8, say) overlaps them, 2.4x faster on a large switch (§13).

## 12. FUSE layer

- **Protocol code.** `/dev/fuse` is spoken directly, as `pavo-probe` already
  does. libfuse is LGPL and adds nothing we need. `pavod` runs as root, so it
  calls mount(2) itself and never needs `fusermount3`.
- **Queues.** Cloned `/dev/fuse` descriptors (`FUSE_DEV_IOC_CLONE`), four
  workers by default; and, when the kernel offers it
  (`fuse.enable_uring=Y`; `-o uring=off` declines), FUSE over io_uring as
  built (`uring.rs`): the kernel keeps a request queue per possible CPU and
  hands a request to an entry of the queue of the CPU it was made on, so
  submitters stop meeting on one lock. Each queue gets two entries, each a
  ring of its own and a thread pinned to that CPU, so the wakeup stays
  local; the rings use `SINGLE_ISSUER | DEFER_TASKRUN`, so completions run
  in the waiting thread instead of through a signal. (Unpinned, io_uring
  was slower than /dev/fuse: checkout 18.6 s against 15.3 s.) A reply
  that does not fit an entry goes out as EIO, so no entry ever leaves its
  queue. FORGET, INTERRUPT and notifications stay on /dev/fuse.
- **Requests the kernel need not send.** Directory opens: `OPENDIR` answers
  ENOSYS (with `FUSE_NO_OPENDIR_SUPPORT`), after which the kernel neither
  sends `OPENDIR` nor `RELEASEDIR` and opens directories with
  `FOPEN_CACHE_DIR | FOPEN_KEEP_CACHE`, as pavod would. The listing's stop
  (`readdir`: a stream ends at the entries that existed when it started)
  is then per directory, not per stream. Closes: `FOPEN_NOFLUSH` on every
  open except a writable passthrough one, whose FLUSH re-verifies the
  memfd. Misses: negative entries (§13, Benchmarks). Per-opcode request
  counts go to the log at unmount.
- **Passthrough.** Backing files are registered with
  `FUSE_DEV_IOC_BACKING_OPEN` and released at the last close. The kernel
  allows an inode to be open either through its page cache or by
  passthrough to one backing file, never both: while one passthrough open
  exists, every other open must name the same backing file, or it fails
  (EIO). So `pavod` picks the mode at the first open of a node and keeps it
  until the last close. As built:
  - **Ignored files** opened for writing, or already in the RAM tier, at
    `persist` and `serve`, pass through to their memfd (not at `full`, and
    not with `-o passthrough=off`). An unchanged ignored file opened
    read-only is served by `pavod` from the lower copy, so as not to copy it
    into RAM just to read it.
  - **While a passthrough writer exists** the kernel changes the memfd's
    bytes behind the RAM tier's back, so the file's CRCs mean nothing:
    its MemFile is in raw mode, where truncate, fallocate, lseek, and any
    read or write that still reaches `pavod`, act on the memfd as it is,
    unchecked. (The first design rescanned before each of those; xfstests
    generic/610's 12,800 punches into a 100 MB file made that quadratic.)
    Each close (FLUSH, synchronous, after the closing process's mappings
    are gone) and the last release rescan it: new CRCs, all-zero blocks
    punched out. So do adoption, relogging and the spill, before they hand
    the content on. The scrubber and eviction leave such files alone.
  - **Size and times** come from the memfd while passthrough lasts, and
    attribute replies carry a zero TTL, since passthrough writes (mmap ones
    above all) never tell the kernel's FUSE inode; the first passthrough
    open drops the attributes the kernel had cached. The memfd's mtime is
    set to the node's at that open, so any write moves it. One does not:
    an mmap write to a page a read fault had already mapped writable
    (tmpfs has no page_mkwrite). The rescan at close compares the CRCs, and
    a change the mtime missed stamps mtime and ctime then (generic/080).
  - **Space.** Nothing is reserved for ignored files, which reach the lower
    filesystem at a spill; a fallocate larger than the lower filesystem's
    free space still fails with ENOSPC (generic/213).
  - **The page cache** needs nothing: a passthrough open has no
    `FOPEN_KEEP_CACHE`, so the kernel drops the inode's cached pages, and
    nothing fills them until the last passthrough close.
  - **Adopted while open.** If a rule change makes the file persistent
    while passthrough opens exist, it is adopted with its content at that
    moment, and its content is logged again at `fsync` and at the last
    close. Writes in between are as durable as those to an ignored file.
  - **Not by passthrough:** persistent files (every write must be logged,
    and at `serve` every read verified), and unchanged tracked files opened
    read-only. A writer could open such a file while a reader passes
    through to the lower copy, and the reader would then see stale data
    until writeback. The page cache (`FOPEN_KEEP_CACHE`) serves their
    repeated reads instead.
- **Caching.** `pavod` is the only writer, so entry and attr timeouts are
  effectively infinite. Every change invalidates explicitly with
  `FUSE_NOTIFY_INVAL_INODE` and `FUSE_NOTIFY_INVAL_ENTRY`. Directory listings
  use readdirplus.
- **Direct I/O and the page cache.** Pages stay cached across opens
  (FOPEN_KEEP_CACHE). The kernel does not invalidate them after an
  asynchronous O_DIRECT write through FUSE, so the session invalidates the
  written range before replying, while at least one worker stays free to
  serve the reads that invalidation waits on (xfstests generic/451).
- **Directory streams** stop at the entries that existed when they started
  or were rewound. Cookies are insertion order, so a renamed entry moves past
  the reader and would otherwise come round again (generic/736).
- **Mount flags.** `noatime` (PAVO keeps no atime), and `nodev,nosuid` unless
  `pavo mount -o dev,suid`. Timestamps are clamped to the lower
  filesystem's range, probed at mount, as the kernel clamps them for a local
  filesystem.
- **Concurrency.** A sharded inode table. Per-core log buffers reserve LSNs
  with an atomic fetch-add, a single group-commit thread drives io_uring, and a
  separate pool of workers does writeback.

## 13. Testing and benchmarks

Everything runs in a dedicated VM (scripts/testvm: `vm.sh` creates and drives
it, `push.sh` installs a build and the harnesses). Every harness below has
found real bugs; their messages in the git log name them.

- **Unit tests** (`cargo test`): record encoding (every single-bit flip is
  rejected), the log (wrap, torn tails, torn groups, a reformatted device, a
  full log), the RAM tier against a byte-array model, ACL arithmetic, and the
  classifier against `git check-ignore` on random rules and paths. As root
  (in the VM), `tests/recovery_rules.rs` replays logs against a real lower
  filesystem.
- **Exhaustive class-logic test** (`pavo-exhaust`, root, in the VM). Every
  sequence of successful operations up to a bound (create, overwrite,
  unlink, rename, link, symlink, xattr, ignore-rule changes) runs on `Pavo` in-process from
  every small start state: three names in a git work tree, each absent or
  one of two pre-PAVO inodes, any rule set (`EXHAUST_RULES=two` adds
  `info/exclude` and negations). Each case crashes after every operation,
  with every amount of writeback progress, checkpointed or not, and recovers
  with recovery's own replay; the kept names must show the reference state
  after that operation exactly. A clean unmount must reproduce the whole
  tree, ignored names included. `EXHAUST_DIRS=1` puts two of the names in
  a directory that can be renamed between `d` and `e`, each with a rule that
  can ignore it whole, and that, while empty, can be replaced by a symlink to
  `.` (which `/d/` does not match, and which no record may resolve through).
  `EXHAUST_INDEX=1` adds the index: an operation toggles a name's path in
  `.git/index`, written as git does (`index.lock`, then a rename over the
  index), start states have any set of names tracked, a tracked name is
  never ignored, and the recovered index must be exact. Clean at length 2
  (1.68M cases, flat and with directories). With the index diff replaced by
  an empty one, length 2 fails at once (an ignored file created, then
  tracked, is lost in a crash); length 1 cannot see it, since tracking
  alone changes no data.
  Clean as of the last run: length 3 with symlinks, single rule source
  (617k cases) and directories (2.1M); length 2, two rule sources (412k). With the ELOOP replay
  fix reverted, length 3 with symlinks fails at once. It found files reading their content through a lower
  inode writeback unlinked, files classified from their loaded names alone
  while others sat in directories not loaded yet, and hard-linked files
  mishandled when their directory moved across the ignore boundary.
- **Model checker** (`formal/`, Lean 4, `lake build && .lake/build/bin/check
  N`). An executable model of writeback, crash and recovery over a flat
  namespace with hard links and pre-PAVO objects. For every operation
  sequence up to N operations, three checkpoint policies, a crash after every
  writeback effect, every durable metadata prefix, every surviving data value
  per inode and every durable log length, recovery must land on a state the
  overlay passed through, no older than the last fsync. It also reruns with
  each rule of §8 switched off and must then find a counterexample, so the
  model is shown strong enough to catch what each rule prevents. Starts
  include pre-PAVO hard links and an ignored file changed in RAM, whose
  adoption needs create-replaces. N = 4 (39k sequences) passes, and every
  rule (marker, fdatasync before moves, stamping, create-replaces, object
  marks) is shown necessary; it found rule 4.
- **POSIX conformance.** pjdfstest: 8798 of 8798 pass.
- **xfstests** through `/sbin/mount.fuse.pavo` (FSTYP=fuse), on an ext4 lower
  made with `ea_inode` (64 KiB xattr values, which xfstests expects of FUSE);
  SCRATCH's lower is a filesystem of its own. Expected failures, all limits
  of FUSE or features PAVO leaves out:
  - generic/003: atime. Without writeback_cache, FUSE marks inodes
    S_NOATIME and leaves atime to the server; PAVO keeps none (the mount is
    `noatime`), since a read that logged a record would cost the hot path.
  - generic/683-685: setuid/setgid after fallocate, punch or zero by an
    unprivileged user. The kernel's FUSE either recomputes the kill with
    the old group-exec rule, or (with HANDLE_KILLPRIV_V2) drops it and
    sends nothing a server could act on.
  - generic/426, 467, 477, 756, 777: open_by_handle_at; PAVO has no NFS
    export support (FUSE_EXPORT_SUPPORT, lookups of `.` and `..` by node).
  - generic/732: the same lower mounted twice; PAVO refuses, by design (one
    daemon owns a lower filesystem and its log).
- **Crash test** (`crashtest.py`). A random workload runs on PAVO and, in
  lockstep, on an ext4 reference inside git repositories with ignore rules;
  it includes renames (also RENAME_EXCHANGE), hard links, ACL-free xattrs,
  punches and edits to a nested `.gitignore`. Any difference in an
  operation's outcome is a bug. Each cycle ends with SIGKILL (between
  operations or in the middle of one) and recovery, or with a clean unmount.
  After a crash, the paths git does not ignore must equal a state the
  workload passed through, no older than the last fsync, or such a state
  with one later write or append partly applied: one `write(2)` is
  several requests and records, and the records of an op that has
  returned may still be in a group commit (the power-cut test once kept
  an append's create and not its write; the oracle had allowed that only
  for the op in flight). After a clean unmount, the lower tree must equal
  the mount's exactly, ignored files included.
- **Power-cut test** (`pcut.py`). The log and the lower ext4 share one
  dm-log-writes device. For dozens of cut points per run, the disk is rebuilt
  as a power cut could leave it: everything up to the last flush, FUA writes,
  and a random subset (in 4 KiB units) of the unflushed writes after it, as a
  volatile write cache may persist. Then recovery and the same oracle.
  (Killing the VM is not a power-cut test: with `cache=none` every completed
  guest write survives it.)
- **Integrity** (`integrity.sh`). Through debug hooks (`pavo mount
  --debug-hooks`: `trusted.pavo.debug.{flip,crc,scrub,stats}`), bits are
  flipped in RAM-tier data and CRCs, the kernel page cache is dropped, and:
  a persistent file reads correctly (repaired from the lower copy, data or
  CRC); an ignored file returns EIO and is left out of the spill; the
  scrubber repairs a flip by itself; a partial write into a corrupt block
  repairs it first; after a clean unmount the lower copies are exact. (Not
  yet: flips in in-memory metadata.)
- **Eviction** (§6.4). `tests/eviction.rs` (root): evicted files read back,
  change, truncate and extend; a byte changed in a lower or staged copy is
  caught on read and on copy back; nothing is evicted while writeback lags;
  the spill moves staged files into place through renames and links; an
  open file keeps its content after losing its last name. Every harness
  also runs with eviction forced: `-o ram=1,evict_idle=0` evicts each idle
  file every second, and `PAVO_CT_EVICT=P` (crashtest, pcut) evicts
  everything after an operation with probability P. pavo-exhaust's
  `EXHAUST_EVICT=1` evicts after every operation and checks that staging is
  empty after the clean unmount; a build that staged no data fails it at
  once. The memfile fuzzer evicts, damages the copy and reads it back.
  Results with eviction forced: pjdfstest 8798/8798 (all files persistent,
  and all ignored); xfstests quick 642/652 (the expected failures above);
  crash test 300 rounds; power cuts 25 runs, 1399 cut points; exhaustive
  length 3 (617k flat, 2.1M directory cases); fuzzer 20 min.
- **fsmonitor** (§11, `fsmonitor-check.py`, git 2.55 at `/opt/git-2.55`
  in the VM, built with `NO_RUST=1`). PAVO over a small clone with
  `core.fsmonitor`, `fsmonitor.allowRemote` and the untracked cache on;
  random rounds of file and directory changes (writes, truncates, chmod,
  mmap, symlinks, hard links, directory renames, `.gitignore` edits,
  `git add`, `commit`, `switch`, ignored files held open by passthrough
  and sometimes added), and after each round `git status` answered by
  pavod must equal one that looks at every file (`--ignored=matching`).
  Also: git never starts a daemon of its own, most answers are not
  trivial, and a direct query on the socket names a tracked file the
  kernel wrote by passthrough. Mounts at `serve` (`PAVO_FSM_OPTS`), since
  `full`, the default without ECC, never uses passthrough. Mutants caught:
  writes not noted (round 9); open passthrough writers left out (the
  socket check, and the random rounds once a held file was renamed onto a
  tracked name). A first harness version held files opened with
  `O_CREAT`, which pavod serves itself, and mounted at `full`: the
  passthrough mutant passed it. `tests/fsmonitor.rs` checks the answer
  for each kind of operation and for hard links in unloaded directories.
  Preliminary timings on the Linux tree, warm, through PAVO (with the
  power-cut campaign running alongside): `git status` 0.09 s with
  fsmonitor and the untracked cache, 0.20 s scanning everything (0.52 s
  and 0.99 s after dropping the kernel's caches); the first status after
  a mount is a full scan (0.63 s). Each index write costs about 0.22 s
  through PAVO against 0.085 s on the lower ext4 (8.9 MB; plain 9 MiB
  sequential writes take 0.03 s through PAVO, so the gap is elsewhere, to
  be profiled). A status pays it whenever it rewrites the index, so a
  benchmark must not switch `core.untrackedCache` between runs.
  Reclassifying only the paths an index change moved (§7) took an index
  write (`git update-index --force-write-index`) from 0.299 s to 0.188 s,
  against 0.054 s natively; warm status went from 0.096 s to 0.082 s, inside
  the spread between rounds (0.072 and 0.092 s). Native, the build before
  and the build after interleaved, 2 rounds of 5 each, means; kernel 7.0,
  no test campaigns running.
- **Passthrough** (§12, `passthrough.sh`, at `serve`). pavod's view while
  a passthrough writer is open (size, truncate, lseek over a hole, a
  second open, mmap); unlink and rename while open; no stale page cache
  after passthrough writes; a file adopted while open keeps what was
  fsynced, and after the last close everything, across a crash. A build
  that does not log adopted files again fails it. `-o test_ignore_all`
  (tests only) takes every file for ignored, so suites written for plain
  filesystems run through passthrough and the spill. That way, at
  `serve`: pjdfstest 8798/8798 (300 passthrough sessions), xfstests quick
  642/652 (the expected failures above; it found generic/080, 213, 215 and
  610). The crash test passes 300 rounds and power cuts 25 runs at `serve`
  with passthrough and eviction.
- **RAM-tier files live on a private tmpfs** (2026-12-23). Linux 7.3 refuses
  files on its internal mounts, where memfds live, as passthrough backing
  files (`FUSE_DEV_IOC_BACKING_OPEN` fails with EINVAL), so ignored files had
  silently gone through `pavod` since the test VM's kernel went to 7.3; only
  a log line per file said so. `sys::ram_file` makes them with `O_TMPFILE` on
  a tmpfs that is mounted nowhere. Run `passthrough.sh`, which catches this,
  after every kernel change. A Linux build: 110.4 s, from 114.0. Validated:
  pjdfstest 8798/8798, xfstests quick 642/652 (the expected failures), the
  root tests, crash 300 rounds on ZFS and on ext4. The first ext4 crash run
  stopped after 120 rounds because an unmount of the lower filesystem was
  refused as busy, once; no data differed, 300 more rounds did not repeat it,
  and the cause is not known. crashtest.py now prints why a command failed.
- **Benchmarks** (`bench.sh`, in the test VM: 20 vCPUs, the lower an
  ext4 on a virtio disk). A Linux 6.6.60 tree (81,798 files) committed at
  the lower root; per arm, interleaved: `git status` with cold caches and
  warm, `make defconfig` and `make -j20 vmlinux`, `git status` after, the
  unmount. The first round (means of 3):

  | | native | `serve` | `serve`, no passthrough | `full` |
  |---|---|---|---|---|
  | git status, cold | 1.4 s | 47.5 s | 50.2 s | 46.6 s |
  | git status, warm | 0.15 s | 1.08 s | 1.12 s | 1.11 s |
  | build | 94.6 s | 146.5 s | 151.9 s | 184.0 s |

  What it found, and the fixes (`serve`, after):
  - stat(2) showed PAVO's own node numbers, new at each mount; git's
    index records st_ino, so every first status after a mount rehashed the
    tree. Now the lower object's inode number: cold status 47 s to 6 s.
  - Directory listings were not cached in the kernel: `FOPEN_CACHE_DIR`
    (§12). Warm status 1.0 s to 0.45 s.
  - Directories loaded holding the namespace lock across their I/O; now
    read first, then installed: cold status 5.1 s to 1.35 s.
  - 16 FUSE workers fought over the kernel's request-queue lock (a third
    of pavod's cycles). Build: 149 s with 16 workers, 130 s with 2-4; the
    default is 4, and warm status is then 0.27 s.
  - Readers' closes skip FLUSH: build 132.8 s to 126.6 s.
  Later, on a second copy of the setup (loop devices; means of 2,
  interleaved):
  - Negative entries (below): build 125.9 s to 117.9 s.
  - FUSE over io_uring (§12), pinned; and `OPENDIR`/`RELEASEDIR`, which
    every status sent for each of the 5,320 directories, no longer sent
    (§12). Over /dev/fuse and over io_uring:

    | | native | /dev/fuse | io_uring |
    |---|---|---|---|
    | git status, cold | 0.47 s | 1.26 s | 1.09 s |
    | git status, warm | 0.15 s | 0.15 s | 0.15 s |
    | build | 95.8 s | 118.5 s | 111.6 s |
    | git status after | 0.17 s | 0.29 s | 0.32 s |

    The build is at +16% over native; warm status matches it (the kernel
    keeps PAVO's entries and attributes for a day).
    What an in-kernel stacking filesystem costs on the same build (the
    `ovl` arm, overlayfs over the same tree; 3 interleaved rounds, on
    7.3.10): native 94.1 s, overlayfs 95.1 s (+1%), PAVO 114.0 s (+21%).
    Overlayfs does none of PAVO's logging, checksums or classifying, so
    this is a floor for a kernel PAVO, not a forecast. How the 21% splits
    between the round trips to user space (some 8.5M, 7.7M of them OPEN
    and RELEASE) and PAVO's own work is not measured.
  ZFS: see Lower filesystems. Not yet measured: tmpfs as a control, bigger
  repositories, other builds.

  Checkouts (`bench.sh checkout`): the tree also committed as Linux
  6.12.6 on a branch, then `git checkout` to it and back (39,557 paths
  differ; 802 MiB of new content one way, 686 MiB the other), means of 2:

  | | native | `serve`, first | after the fix | io_uring, pinned |
  |---|---|---|---|---|
  | checkout, 1 worker | 4.1 s | 31.4 s | 15.4 s | 13.6 s |
  | checkout, `checkout.workers=8` | 2.2 s | | 6.7 s | 6.3 s |

  - Each changed `.gitignore` (77 of them, unlinked and then written)
    reclassified every loaded node, about 80k, holding the namespace lock.
    A `.gitignore` governs only its directory's subtree; now only that is
    walked (`rules_changed`). 31 s to 16 s.
  - Not the log: an 8 GiB log instead of 1 GiB, and a log on a RAM disk,
    change nothing (each checkout logs 1.1–1.3 GiB).
  - What is left is one FUSE round trip per system call, about 330k of
    them (stats, opens, writes, unlinks, closes) from a single-threaded
    git, some 35 µs each. git's parallel checkout overlaps them:
    recommend `checkout.workers` (§11).
  - Negative entries: a name `lookup` does not find is cached by the
    kernel (node id 0, the entry TTL), which the 24 h positive TTL already
    assumes is safe (every change comes through the mount). No effect on
    checkout, whose misses are all first probes; the build, whose include
    searches probe the same missing names again and again, went from
    125.9 s to 117.9 s and warm status from 0.30 s to 0.25 s (means of 2,
    interleaved). That puts the build at +25% over native.
- **Lower filesystems.** Everything above ran over ext4 unless it says
  otherwise. Over ZFS (`PAVO_LOWER_FS=zfs` in the crash and power-cut
  tests, `PAVO_XFS_BASE` on ZFS datasets for xfstests; pools made with
  the development host's home dataset's properties: xattr=sa, acltype=posix, atime=off, lz4,
  dnodesize=auto): pjdfstest 8798/8798, xfstests quick 642/652 (the
  expected failures), the crash test 300 rounds. The power-cut test failed
  once in 13 runs: after recovery a file was zero-padded to its 128 KiB
  block boundary, a size it never had. ZFS (2.4) does that itself: its
  intent-log replay of a whole-block write into a file's last partial block
  grows the file to the block boundary (OpenZFS PR #19274, merged to master
  in October 2026, in no release yet). It is taken on pools without a
  separate log device and with logbias=latency, which is the development host's setup, and
  affects any program, not only PAVO. PAVO now defends against it (§8):
  write records carry the file's size after them, which replay restores,
  and on ZFS a checkpoint waits until the pool has synced the txg that
  held the writes, so ZFS never replays anything older than PAVO does.
  A later power-cut run on ZFS (24 of 25 runs clean) failed on PAVO's own
  assumption that the lower filesystem keeps metadata in order: recovery
  re-created the sources of two renames. ZFS's intent log commits every
  namespace change at any fsync on the dataset, but an object's xattrs only
  with that object (an fsync of it, a rename of it) or at the next txg, and
  writeback's own fdatasyncs had made the renames durable while the
  applied-marker xattr on `.pavo` was not (`zdb -ivv` of the image: 13
  renames in the intent log, no xattr change for `.pavo`). The marker is now
  a file name, renamed per namespace record (§8, rule 1), and on ZFS the
  stamps and marks before a remove, link or exchange are committed first
  (rule 4). `pcut.py --scenario rename-sync` runs a fixed workload and cuts
  at every flush point: with the old marker it fails on ZFS (on 7.0 with
  OpenZFS 2.4.1 and on 7.3.10 with 2.4.5), as it does with the stamps'
  syncfs removed (an exchange of two pre-PAVO files, one of them clean,
  replays the other's write onto it); with both it recovers all 52 cut
  points, and all 16 on ext4, where the old marker passes too. Getting that
  mutant to fail took two harness fixes: the scenario's hard-link part
  removed a name its records did not use (writes are logged by a file's
  first name), and the oracle for a write cut part way left the file's whole
  link group out of the comparison, so a state with one of its names missing
  passed. With the tighter oracle: the crash test 300 rounds, the power-cut
  test 10 runs on ext4 and 25 of 25 on ZFS, pjdfstest 8798/8798, exhaust
  length 2 with the index, flat and with directories, 1.68M cases.
  The syncfs itself is cheap, but on ZFS it slows writeback through the
  checkpoints. `order-bench.py`, 10,000 pre-PAVO files per phase, against
  the build without it, 2 interleaved rounds, ops plus the draining
  unmount: hard-linking each file took 75.2 s against 19.0 s (10,015
  syncfs calls against 4), removing one name of each linked file 66.6 s
  against 17.9 s, 5,000 exchanges 42.5 s against 14.2 s, and removing
  plain files 19.2 s in both (no syncfs). The operations themselves ran as
  fast in both builds (1.1 to 2.3 s). `perf trace` of the writeback thread
  (2,000 links) shows where the time goes: the syncfs calls average
  0.49 ms (a bare xattr-plus-syncfs takes 0.37 ms on that pool, 0.11 ms on
  the development host's), and most of the rest is the checkpoint's wait
  for the open txg to sync, which on an idle pool takes up to
  `zfs_txg_timeout` (5 s) while writeback applies nothing: 26 s of 20 ms
  polls with the syncfs, 18 s without. Slower batches cross the 500 ms
  checkpoint interval more often, so they wait more often.
  Checkpoints no longer stall writeback for that wait (§8), and the same
  test (2 interleaved rounds, means) went from 63.6 s to 7.3 s for the
  links, 71.3 s to 9.9 s and 20.0 s to 4.7 s for the two removals, and
  37.9 s to 4.7 s for the exchanges, all of it in the drain. It shows
  outside such stress too, because a checkout logs more than the 1 GiB log
  holds and then waits for checkpoints to free it. `bench-zfs.sh` (the
  trees above, on a ZFS pool, 3 interleaved rounds, means; one worker):

  | | native | waiting checkpoints | pipelined |
  |---|---|---|---|
  | checkout to 6.12.6 | 6.5 s | 53.4 s | 19.2 s |
  | checkout back | 6.2 s | 153.5 s | 15.7 s |
  | unmount after them | | 150.2 s | 4.9 s |
  | build | 96.5 s | 113.6 s | 114.9 s |
  | unmount after the build | | 22.7 s | 18.9 s |

  The build never waits for the log, so it stays at +19% over native.
  A mutant that records such a checkpoint at the LSN applied when the txg
  has synced, instead of before the syncfs, fails the power-cut test on ext4
  in its first run. On ZFS 18 default runs passed it: they last a second or
  two, and no txg syncs in that time. With `--ops 800 --txg-timeout 1` it
  failed in the fifth run (the lost change is the record just before the
  checkpoint). The same long runs found two older bugs, both only on ZFS
  and both now fixed (§8): the id of a directory taken over in place, and
  the size of a file that moved. The build with all three: 32 of 32 long
  power-cut runs on ZFS, 10 of 10 on ext4, the crash test 300 rounds on
  each, exhaust length 2 with the index, 1.68M cases, and the scenarios
  `rename-sync`, `retrack-dir` and `eof-moved`.
- **Test host.** A VM on the development host (`scripts/testvm/vm.sh`).

## 14. Kernel feature check (`pavo-probe`)

`crates/pavo-probe` mounts a one-file FUSE filesystem straight on `/dev/fuse`
and checks passthrough by counting the READ and WRITE requests that reach the
daemon. `scripts/probe.sh` runs it in three modes against a fresh 1 GiB random
file.

Result on the development host (kernel 7.0.0-43-generic, protocol 7.45), 2026-12-20,
backing file on a ZFS home dataset:

| Mode | Daemon READs during timed reads | Daemon WRITEs | Warm sequential read | Passthrough |
|---|---|---|---|---|
| passthrough | 0 | 0 | 11.2–11.5 GiB/s (direct read: 11.6) | works |
| passthrough + writeback_cache | 24 576 | 2 | 1.8–1.9 GiB/s | `BACKING_OPEN` fails with EPERM |
| daemon (single-threaded) | 24 576 | 2 | 1.9–2.1 GiB/s (direct read: 5.8) | not requested |

Conclusions:

- **Passthrough works as root on the development host.** Reads ran at the speed of reading the
  backing file directly, and fsynced writes reached the backing file without a
  single request to the daemon.
- **Passthrough and `writeback_cache` are mutually exclusive.** The kernel
  negotiates both flags without complaint and then refuses every backing open.
  §2 and §5 reflect this.
- **The daemon path costs about 6x on reads,** single-threaded with 1 MiB
  requests. Each figure comes from one run, and the direct-read control itself
  varied between 5.8 and 11.6 GiB/s across runs, so treat these as indicative.
  P0 measures this properly.
- **FUSE-over-io_uring is not offered** while `fuse.enable_uring=N` (the
  default). The daemon then serves `/dev/fuse` and logs that it did. The test
  VM sets `/sys/module/fuse/parameters/enable_uring` to `Y`; a host gets the
  io_uring figures of §13 only with the same setting (persistently, the
  module option `fuse enable_uring=1`).

## 15. Phases

| Phase | Scope |
|---|---|
| P0 | A FUSE filesystem that only passes through to the lower filesystem, covering every operation. Measure the FUSE overhead per operation type |
| P1 | RAM tier with block CRCs, log, writeback, recovery and the scrubber, with the crash-test and bit-flip harnesses |
| P2 | Classifier and the ephemeral class |
| P3 | fsmonitor: `pavod` serves git 2.55's own client (built); a hook program for older git |
| P4 | Ordered-data mode, delta records, lazy checkout |
