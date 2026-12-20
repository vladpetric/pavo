# PAVO

Persistent Asynchronous Versioned Overlay: a git-aware FUSE filesystem in Rust.
Hot and modified files live in RAM, changes are logged to persistent storage
and written back to the underlying git clone off the critical path, and
git-ignored files skip the log entirely.

- [DESIGN.md](DESIGN.md): architecture and decisions.
- `crates/pavo-probe`: checks a host's kernel for FUSE passthrough and
  measures the FUSE tax. Run `scripts/probe.sh` (needs passwordless sudo).

Licensed under either of Apache-2.0 or MIT, at your option.
