# PAVO

Persistent Asynchronous Versioned Overlay: a git-aware filesystem for Linux, in Rust.
(Also Latin for "peacock".)

Mount it on top of a git clone, or a directory full of them, and work there:

- **What git ignores stays in RAM**, as on tmpfs. It's saved to the clone at a clean
  unmount, and the coldest files move to disk earlier if RAM runs short.
- **All else goes straight to your clone**, on ext4, XFS, btrfs or ZFS, and is as safe there
  as without PAVO.
- **It follows your `.gitignore` files** as they change, and finds repositories as they're
  cloned, moved or deleted: nested ones, submodules and linked work trees too.
- **Identical files are kept in RAM once**, across all mounts.

Builds take as long as on ext4, and write far less: GCC 16 wrote 0.1 GB instead of 2.7,
until the unmount. [kernel/DESIGN.md](kernel/DESIGN.md) has the measurements.

## Status: 0.9.0, a first release

**This is a kernel module that has only run in virtual machines so far.** A bug in it can
take the machine down. Try it in a VM first, and on nothing that you have no copy of.

- It's built and tested on **Linux 7.3**, x86-64. Others haven't been tried.
- **After a crash, ignored files are as they were at the last clean unmount**, even those
  that were fsynced. Keep a copy elsewhere of any that can't be made again, such as a `.env`.
- Hard links between an ignored file and one that isn't are refused, and so are some renames
  of directories; `mv` copies instead.
- While it's mounted, nothing else should change the directory underneath.

## Building and installing

It takes the kernel's headers, gcc, make, git, Python 3, libclang (`libclang-dev`), and Rust with
cargo: 1.95 is what it's built with here. In a clone of this repository:

```sh
cd kernel/src
cargo vendor --locked cargo-vendor > cargo-vendor.toml     # its crates, downloaded once
cd bcachefs
make -j"$(nproc)" -C /lib/modules/"$(uname -r)"/build M="$PWD" modules
sudo make -C /lib/modules/"$(uname -r)"/build M="$PWD" modules_install
sudo depmod
sudo ../../tools/install.sh                                # mount and umount helpers
```

With Secure Boot, the module has to be signed with a key that the machine trusts.

## Using it

```sh
sudo mount -t pavofs ~/src ~/work      # ~/src holds your clones; work in ~/work
sudo umount ~/work                     # saves what's in RAM to ~/src
```

What's mounted may be one repository, or have any number in it. What's in none of them is all on
disk. `-o size=8G` limits the RAM that it takes for files; the default is tmpfs's, half of all.

A shutdown waits for the save, however long that takes. An unmount for which there's no room
on the disk fails, and all stays mounted.

`sudo kernel/tools/install.sh --remove` removes the helpers.

## What's where

- `kernel/`: the module, its helpers, and its design: [DESIGN.md](kernel/DESIGN.md).
- `scripts/testvm/`: the module's tests, `kmod-*`. They need a VM of their own, and root there.
- `crates/`: the first PAVO, a FUSE filesystem with its own log, and the reference that the
  module was compared with. [DESIGN.md](DESIGN.md) is about that one. `formal/` and `fuzz/` are its too.

## Licence

`kernel/` is GPL-2.0 ([COPYING](kernel/COPYING)). It's built on the Rust that Kent Overstreet and the
bcachefs contributors wrote for the kernel: [UPSTREAM](kernel/UPSTREAM) says what is theirs.

All else is under either of Apache-2.0 or MIT, at your option.
