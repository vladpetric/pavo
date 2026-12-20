# PAVO: Persistent Asynchronous Versioned Overlay

PAVO is a git-aware FUSE filesystem, written in Rust, that sits on top of an
ordinary git clone. The working set lives in RAM like tmpfs. Every change to
data git cares about is made durable in a log on persistent storage, and is
copied into the clone underneath later, off the critical path. Files that git
ignores never touch the log.

License: Apache-2.0 OR MIT. Nothing GPL is linked into PAVO. The git-side
changes (§11) are GPLv2 like the rest of git, and the two talk only over a
socket protocol.

Status: design, plus `pavo-probe` (§14), which shows that the kernel features
the design depends on work on the development host.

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
| Ignored files after a crash | `discard-dirty` (§7) |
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
| Ephemeral | Ignored files that are not in the index | memfd, with reads and writes by passthrough | Never, except a metadata-only "dirtied" marker (§7) | Spilled under memory pressure and at clean unmount, not journaled |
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
- Each record header is `{lsn, epoch, type, len, crc32c}`. The epoch counts
  wraps of the log, and replay stops at the first record whose CRC or epoch does
  not match.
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

### 6.3 Space

The tail advances only at checkpoints (§8). At 75% full, writeback becomes
urgent; at 95%, new writers block until a checkpoint frees space. The size is
configurable, with 8–16 GiB as the starting point.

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
- **Invalidation needs no polling.** `pavod` is the filesystem, so it sees
  every write to a `.gitignore`, to `info/exclude`, and to the index. Each of
  these invalidates the affected subtree's verdicts.
- **Linked worktrees.** Each one uses its own index for rule 2.
- **Transitions.**
  - Ephemeral to persistent (`git add -f`, or an edit to `.gitignore`): the
    file's full current content is journaled, or written by ordered-data mode,
    before the transition record. From then on it is persistent.
  - Persistent to ephemeral: journaling stops. Writeback still flushes changes
    made before the transition.
- **Ignored files after a crash.** A spilled ignored file can be stale. The
  first time an ignored file goes from clean to dirty, the log gets a tiny
  metadata-only record, with no data. Recovery then applies the crash policy:
  - `discard-dirty` (default): delete the stale copies, so the build tool
    rebuilds them instead of trusting a torn mix;
  - `keep`: leave them;
  - `discard-all`: delete every ignored file.

## 8. Writeback

- **Flushes current state, not the log.** Workers write the current in-memory
  state of each dirty inode. A thousand writes to a file become one, and a
  temporary file that is created and then deleted never reaches the lower
  filesystem.
- **Ordering.** Namespace operations are applied in LSN order. File data can be
  written in any order once its directory entry exists.
- **Verification.** Every block is checked against its CRC before it is written
  to the lower filesystem, and so is every ephemeral block before it is
  spilled (§10.3).
- **Atomic replacement.** New content is written with stage + `rename` from
  `.pavo/stage/`. For a large file with a small edit, writeback reflinks the
  file (FICLONE on XFS or btrfs, block cloning on ZFS), patches the changed
  ranges, and renames. Writeback also restores the file's mtime.
- **Checkpoint.** After each batch: `syncfs(lower)`, then a checkpoint record,
  then the superblock's tail LSN advances.
- **Idempotent replay.** Every lower object PAVO writes carries two xattrs:
  `user.pavo.id` (stable inode id) and `user.pavo.lsn` (last LSN applied). This
  is ARIES's pageLSN idea applied per file:
  - Replay skips an operation whose target already carries an LSN at least as
    new.
  - Create, unlink and rename can each be checked by identity. For example, a
    rename has been applied if the destination holds that id and the source
    does not.
  - Data writes and truncates are blind writes, so replaying them in LSN order
    gives the right result from any intermediate state.
- **Throttles.** A limit on dirty RAM, and the log thresholds in §6.3.

## 9. Recovery

1. Read both superblocks and use the newer valid one.
2. Scan from the checkpoint until the CRC or epoch breaks.
3. Rebuild the dirty state in RAM, with block CRCs taken from the records.
   Recovery does not write to the lower filesystem directly.
4. Apply the crash policy for ignored files (§7).
5. Mount. Writeback drains as usual.

`pavo recover` does steps 1–4 and then a full drain, without mounting.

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
| `full` | Through `pavod`, checksummed on arrival | Served by `pavod` and verified, with FOPEN_DIRECT_IO so that re-reads cannot come from the kernel page cache unverified | Default on hosts without ECC; suspect hardware |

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
- **What `full` still misses.** Apart from the short window before a
  request's CRC pass (§10.1), mmap is the one gap in the RAM tier. An mmap of a
  direct-I/O file (FUSE_DIRECT_IO_ALLOW_MMAP) is served from the page cache, so
  reads through that mapping are not verified.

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
  - before writeback, and before an ephemeral block is spilled;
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

1. **fsmonitor on Linux.** git's built-in fsmonitor client
   (`core.fsmonitor=true`) talks to a daemon over simple-ipc. On Linux it is
   compiled only alongside a native backend. The patch builds the IPC client on
   Linux by itself, so an external daemon can serve it. `pavod` answers with
   its LSN as the token, which makes its answers exact, and `git status` stops
   calling `lstat` on every tracked file. Before the patch lands,
   `core.fsmonitor` can point at a `pavo fsmonitor-hook` program, at the cost of
   one fork per git command.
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

## 12. FUSE layer

- **Protocol code.** `/dev/fuse` is spoken directly, as `pavo-probe` already
  does. libfuse is LGPL and adds nothing we need. `pavod` runs as root, so it
  calls mount(2) itself and never needs `fusermount3`.
- **Queues.** One cloned fd per core (`FUSE_DEV_IOC_CLONE`). FUSE-over-io_uring
  comes later: it is compiled into the development host's kernel but switched off
  (`fuse.enable_uring=N`), so the kernel does not offer it (§14).
- **Passthrough.** Backing files are registered with
  `FUSE_DEV_IOC_BACKING_OPEN` and released at the last close.
- **Caching.** `pavod` is the only writer, so entry and attr timeouts are
  effectively infinite. Every change invalidates explicitly with
  `FUSE_NOTIFY_INVAL_INODE` and `FUSE_NOTIFY_INVAL_ENTRY`. Directory listings
  use readdirplus.
- **Concurrency.** A sharded inode table. Per-core log buffers reserve LSNs
  with an atomic fetch-add, a single group-commit thread drives io_uring, and a
  separate pool of workers does writeback.

## 13. Testing and benchmarks

- **Correctness.** pjdfstest, xfstests' generic group over FUSE, fsx, and
  proptest model checks against an in-memory reference filesystem.
- **Crash consistency.**
  - `kill -9` at injected points.
  - dm-log-writes on the log device, to replay every possible power-cut point.
  - The invariant checked: after recovery, everything that was acknowledged
    durable is present, and the lower filesystem is a valid clone after the
    drain.
- **Integrity.** A debug-only interface flips bits in RAM-tier blocks, in
  CRCs, and in in-memory metadata. The tests check that each flip is detected,
  on read, by the scrubber or at writeback, and repaired or reported as §10.4
  says. No flipped bit may reach the log or the lower filesystem undetected.
- **Benchmarks.** Against native ext4 and ZFS, tmpfs and overlayfs, always with
  a control arm run alongside:
  - `git status` and `git checkout` on Linux-sized and Chromium-sized repos;
  - a large C build and a cargo build.
- **Test host.** the development host. Run with the lower filesystem on both
  an ext4 on md RAID0 over two NVMe drives and a ZFS pool
  (ZFS). During development the log is a preallocated O_DIRECT file on the ext4
  array.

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
- **FUSE-over-io_uring is not offered** while `fuse.enable_uring=N`. Testing it
  needs `/sys/module/fuse/parameters/enable_uring` set to `Y`.

## 15. Phases

| Phase | Scope |
|---|---|
| P0 | A FUSE filesystem that only passes through to the lower filesystem, covering every operation. Measure the FUSE overhead per operation type |
| P1 | RAM tier with block CRCs, log, writeback, recovery and the scrubber, with the crash-test and bit-flip harnesses |
| P2 | Classifier and the ephemeral class |
| P3 | fsmonitor: the hook program first, then the git patch |
| P4 | Ordered-data mode, delta records, lazy checkout |
