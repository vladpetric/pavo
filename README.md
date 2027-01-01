# PAVO

Persistent Asynchronous Versioned Overlay: a git-aware filesystem for Linux, in Rust.
(Also Latin for "peacock".)

**[The slides](docs/slides.pdf)** are the short, cheeky version: 14 pages, one peacock, traces of Clippy.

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

**0.9 is a first release of a kernel module that has only run in virtual machines so far.**
A bug in it can take the machine down. Try it in a VM first, and on nothing that you have
no copy of. [What to know](#what-to-know) is short: do read it.

## Compatibility

PAVO is a kernel module, so what counts is the **kernel**: Linux **6.12**, or **7.0 to 7.4**, on **x86-64**.
`uname -r` says which one you run. Where the table has "yes" or "with", the module's tests pass on that kernel:

| Distribution | Its own kernel | Works? |
|---|---|---|
| Ubuntu 26.04 | 7.0 | yes |
| Ubuntu 24.04 | 6.8, or 7.0 (HWE) | with the HWE kernel, [see below](#a-newer-kernel) |
| Debian 13 | 6.12 | yes |
| Debian 12 | 6.1, or 6.12 (backports) | with the one from backports, [see below](#a-newer-kernel) |
| AlmaLinux 10 | 6.12 | yes |
| RHEL 10 | 6.12 | should: AlmaLinux 10 has the same kernel, but RHEL itself wasn't tried |
| RHEL 9, AlmaLinux 9 | 5.14 | no |

- **Other distributions** may work if their kernel is in the range, but weren't tried.
- **Within the range**, kernel.org's 7.3 is tested the most, with xfstests as well. 7.4 was tested with
  PAVO 0.9.1, and 7.1 and 7.2 weren't.
- **Any other kernel is refused** by `install.sh`: older ones, 6.13 to 6.19, and those after 7.4. If an update
  brings one that's too new, PAVO isn't there when it's booted. Your clones are, as ever: boot the
  older kernel, or wait for a PAVO that knows the new one.
- **Your clones** have to be on ext4, XFS, btrfs or ZFS.
- **To build it**: Rust 1.91 or later, from rustup, and the distribution's own GCC (12 to 15 were tried).

### A newer kernel

Ubuntu 24.04, if `uname -r` says 6.8:

```sh
sudo apt install linux-generic-hwe-24.04
sudo reboot
```

Debian 12:

```sh
echo 'deb http://deb.debian.org/debian bookworm-backports main' | sudo tee /etc/apt/sources.list.d/backports.list
sudo apt update
sudo apt install -t bookworm-backports linux-image-amd64 linux-headers-amd64
sudo reboot
```

## Quick start

With your clones in `~/src`, on a system from the table above:

**1. What it's built with.** On Ubuntu or Debian:

```sh
sudo apt install dkms build-essential git python3 curl libclang-dev linux-headers-$(uname -r)
```

On Debian 13, `linux-headers-amd64` too: it brings the headers of each new kernel, without which DKMS can't
build PAVO for it.

On AlmaLinux (on RHEL, [EPEL](https://docs.fedoraproject.org/en-US/epel/getting-started/) is added in another way):

```sh
sudo dnf install epel-release
sudo dnf install dkms gcc make git python3 curl clang-devel kernel-devel kernel-devel-$(uname -r)
```

And Rust, on each:

```sh
curl https://sh.rustup.rs -sSf | sh        # if you don't have it: 1.91 or later
. ~/.cargo/env
rustup component add rust-src
```

**2. PAVO.** A minute or two for each kernel you have in that range; DKMS builds it by itself for new ones:

```sh
git clone https://github.com/vladpetric/pavo
cd pavo
sudo ./install.sh
```

**3. Mount, and work there:**

```sh
mkdir -p ~/work
pavo mount ~/src ~/work
cd ~/work/some-project && make             # what git ignores stays in RAM
```

When you're done, `pavo umount ~/work` saves that to `~/src`. A shutdown does so too.

**To update**, unmount, and in PAVO's clone: `git pull && sudo ./install.sh`.

**4. vcache, for builds that are the same in each clone.** PAVO keeps identical files in RAM
once, but compilers write the clone's path into what they make. [vcache](https://github.com/Unto-Labs/vcache)
is a compiler cache that takes the path out: a second clone's build comes from the cache, and
takes next to no more RAM.

```sh
v=vcache-v2.1.0-linux-x86_64
curl -fsSLO https://github.com/Unto-Labs/vcache/releases/download/v2.1.0/$v.tar.gz
curl -fsSL https://github.com/Unto-Labs/vcache/releases/download/v2.1.0/$v.tar.gz.sha256 | sha256sum -c
tar xzf $v.tar.gz
mkdir -p ~/.local/bin ~/.local/libexec/vcache
install $v/vcache ~/.local/bin/
for c in gcc g++ cc c++ rustc; do ln -sf ~/.local/bin/vcache ~/.local/libexec/vcache/$c; done
export PATH=~/.local/libexec/vcache:~/.local/bin:$PATH      # in your shell's startup file, too
mkdir -p ~/.config/git && echo '.vcache-tmp-*' >> ~/.config/git/ignore
```

The last line has git, and so PAVO, ignore the files that vcache writes before it gives them their
names. Without it, what it makes is in RAM only in directories that are ignored as a whole.

Then say in each clone that it's the same project, whatever its directory is called:

```sh
cd ~/work/some-project   && export VCACHE_ROOTS=$PWD=some-project && make
cd ~/work/some-project-2 && export VCACHE_ROOTS=$PWD=some-project && make
```

**5. Faster switches between branches:**

```sh
pavo switch some-branch         # instead of git switch some-branch
```

git removes a checkout's old files one by one, and writes the new ones one by one too, unless it's
told otherwise. This does both on all cores. git still says what changes and writes each file, and
the result is the same. From Linux 6.6 to 6.12, 40,000 files, on 20 CPUs, in seconds:

| | in PAVO | on ext4 |
|---|---|---|
| `git switch` | 4.8 | 4.2 |
| with `checkout.workers` 0 | 2.1 | 1.8 |
| `pavo switch` | 1.4 | 1.3 |

It works outside of PAVO's mounts as well, and for anybody. It's for going to a branch that you have,
where at least 1,000 files change. All else goes to `git switch` itself, with the same arguments:
changed files in the way, `-c`, Git LFS and other filters, sparse checkouts, submodules that change.

For `git checkout`, `git switch`, and what else runs them, there's git's own setting:

```sh
git config --global checkout.workers 0      # git 2.32 or later
```

## Who may mount

`install.sh` makes a group, `pavo`, and puts you in it. For anybody else:

```sh
sudo gpasswd -a alice pavo
```

Members can `pavo mount` a directory that they own, at an empty one that they own, and
`pavo umount` what they mounted. No password is asked for. It goes by a sudo rule for that
command alone (`/etc/sudoers.d/pavo`), which takes no options:

- Such a mount is `nosuid` and `nodev`, and the directory has to be on ext4, XFS, btrfs or ZFS.
- git, and what reads a user's `.gitignore` files, runs as that user, never as root.
- What it doesn't limit: members can use up to half of the machine's memory, all mounts
  together, and what's written by a mount isn't held to a disk quota. It's for people who share a
  machine and trust each other that far.

Root mounts by `mount -t pavofs ~/src ~/work`, with `-o size=8G` for another limit on memory.

## What to know

- **After a crash, ignored files are as they were at the last clean unmount**, even those
  that were fsynced. Keep a copy elsewhere of any that can't be made again, such as a `.env`.
- What's mounted may be one repository, or have any number in it. What's in none of them is all
  on disk.
- A file stays where it's made: one that's written under a name that isn't ignored, and then
  renamed to one that is, stays on disk.
- While it's mounted, nothing else should change the directory underneath.
- Hard links between an ignored file and one that isn't are refused, and so are some renames
  of directories; `mv` copies instead.
- If there's no room on the disk for what's in RAM, an unmount fails, and all stays mounted.
- A program that writes to an ignored file by `mmap()` can be killed (SIGBUS) if RAM is full, and
  nothing else in it can go to disk.
- With SELinux, all that's mounted is `unlabeled_t`. That's no matter to users' own programs, but
  confined ones, such as a web server, may be refused.
- With Secure Boot, the machine has to trust the key that DKMS signs modules with:
  `sudo mokutil --import /var/lib/dkms/mok.pub`, and a reboot.
- `sudo ./install.sh --remove` removes all of it but the group.

## What's where

- `kernel/`: the module, its helpers, and its design: [DESIGN.md](kernel/DESIGN.md). To build it by hand:
  `cargo vendor --locked cargo-vendor > cargo-vendor.toml` in `kernel/src`, and then in `kernel/src/bcachefs`,
  `make -C /lib/modules/$(uname -r)/build M=$PWD modules`.
- `docs/slides.pdf`: what PAVO is, for people with little time.
- `scripts/testvm/`: the module's tests, `kmod-*`. They need a VM of their own, and root there.
- `crates/`: the first PAVO, a FUSE filesystem with its own log, and the reference that the
  module was compared with. [DESIGN.md](DESIGN.md) is about that one. `formal/` and `fuzz/` are its too.

## Licence

`kernel/` is GPL-2.0 ([COPYING](kernel/COPYING)). It's built on the Rust that Kent Overstreet and the
bcachefs contributors wrote for the kernel: [UPSTREAM](kernel/UPSTREAM) says what is theirs.

All else is under either of Apache-2.0 or MIT, at your option.
