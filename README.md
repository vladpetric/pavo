# PAVO

Persistent Asynchronous Versioned Overlay: a git-aware FUSE filesystem in Rust.
Hot and modified files live in RAM, changes are logged to persistent storage
and written back to the underlying git clone off the critical path, and
git-ignored files skip the log entirely.

- [DESIGN.md](DESIGN.md): architecture and decisions.
- `crates/pavo-probe`: checks a host's kernel for FUSE passthrough and
  measures the FUSE tax. Run `scripts/probe.sh` (needs passwordless sudo).

**Ignored files that can't be made again**, such as a `.env`: PAVO keeps ignored files
in RAM until it's unmounted, or memory runs short. After a crash they are as they
were at the last unmount, even those that were fsynced. Keep a copy elsewhere.

**What to mount:** a git repository, or a directory with any number of them in it. Each has
its own rules for what's ignored, and what's in none of them is all on disk.

Licensed under either of Apache-2.0 or MIT, at your option.
