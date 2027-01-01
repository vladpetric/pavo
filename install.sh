#!/bin/bash
# PAVO installed: the kernel module by DKMS, which makes it again for each new
# kernel; mount's helpers; and the group pavo, whose members may mount what's theirs.
#   sudo ./install.sh            as the user who has Rust, by sudo
#   sudo ./install.sh --remove
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
lib=/usr/local/lib/pavofs
name=pavofs
version=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"/\1/p' "$here/kernel/dkms.conf")
die() { echo "install.sh: $*" >&2; exit 1; }
[ "$(id -u)" = 0 ] || die "as root: sudo ./install.sh"

others() { dkms status $name 2> /dev/null | sed -n 's,^pavofs[/,] *\([^,:]*\)[,:].*,\1,p' | sort -u; }

if [ "${1:-}" = --remove ]; then
    ! grep -q ' pavofs ' /proc/self/mounts || die "PAVO is mounted: unmount it first"
    for v in $(others); do dkms remove "$name/$v" --all; rm -rf "/usr/src/$name-$v"; done
    if [ -d /sys/module/pavofs ]; then rmmod pavofs; fi
    rm -f /etc/sudoers.d/pavo /usr/local/bin/pavo
    "$here/kernel/tools/install.sh" --remove
    echo "PAVO is gone. The group pavo is still there: groupdel pavo"
    exit
fi

kernel=$(uname -r)
for_kernel() { case $1 in 7.[0-4].* | 6.12.*) ;; *) false ;; esac; }
for_kernel "$kernel" || die "this is Linux $kernel, and PAVO $version is for 6.12, and 7.0 to 7.4"
need=()
for c in dkms make gcc git python3 sudo findmnt; do command -v $c > /dev/null || need+=("$c"); done
[ -e "/lib/modules/$kernel/build/Makefile" ] || need+=("the headers of Linux $kernel")
[ -n "$(find /usr/lib /usr/lib64 -name 'libclang*.so*' -print -quit 2> /dev/null)" ] || need+=("libclang (libclang-dev)")
[ ${#need[@]} = 0 ] || die "missing: $(printf '%s; ' "${need[@]}")"

# Rust: of whoever runs this, copied, for root to run no program that they can change
user=${SUDO_USER:-root}
home=$(getent passwd "$user" | cut -d: -f6)
rustc=$(sudo -u "$user" -H env PATH="$home/.cargo/bin:/usr/local/bin:/usr/bin:/bin" sh -c 'cd / && rustc --print sysroot && rustc --version' 2> /dev/null) ||
    die "$user has no Rust: see https://rustup.rs"
sysroot=$(echo "$rustc" | head -1) rust=$(echo "$rustc" | sed -n 2p)
[ "$(printf '%s\n' 1.91.0 "$(echo "$rust" | cut -d' ' -f2)" | sort -V | head -1)" = 1.91.0 ] || die "$rust: it takes 1.91 or later"
[ -d "$sysroot/lib/rustlib/src/rust/library" ] || die "no Rust sources: rustup component add rust-src"
[ -x "$sysroot/bin/cargo" ] || die "no cargo in $sysroot"
if [ "$(cat $lib/rust/version 2> /dev/null)" != "$rust" ]; then
    echo "== $rust, copied to $lib/rust"
    rm -rf $lib/rust; mkdir -p $lib/rust
    tar -C "$sysroot" --exclude=./share --exclude=./etc --owner=0 --group=0 -cf - . | tar -C $lib/rust --no-same-owner -xf -
    chmod -R go-w $lib/rust; echo "$rust" > $lib/rust/version
fi

echo "== the module's sources, and the crates that it uses"
for v in $(others); do dkms remove "$name/$v" --all > /dev/null; rm -rf "/usr/src/$name-$v"; done
src=/usr/src/$name-$version
rm -rf "$src"; mkdir -p "$src"
tar -C "$here/kernel" --exclude=cargo-vendor --exclude='cargo-vendor.toml' --exclude='*.o' --exclude='*.ko' --exclude=target --exclude=cargo-target \
    --exclude=cargo-home --owner=0 --group=0 -cf - dkms.conf COPYING src | tar -C "$src" --no-same-owner -xf -
(cd "$src/src" && CARGO_HOME=$(mktemp -d) && export CARGO_HOME && trap 'rm -rf "$CARGO_HOME"' EXIT &&
    PATH=$lib/rust/bin:$PATH cargo vendor --locked cargo-vendor > cargo-vendor.toml 2> cargo-vendor.log) || { tail -5 "$src/src/cargo-vendor.log" >&2; die "the crates can't be downloaded"; }

echo "== built for Linux $kernel: a few minutes"
dkms add "$name/$version" > /dev/null
dkms install "$name/$version" -k "$kernel" || { tail -20 "/var/lib/dkms/$name/$version/build/make.log" >&2; die "it didn't build"; }
# and for those that may be booted next: DKMS does it by itself only for one installed later
for k in /lib/modules/*/build/Makefile; do
    k=${k#/lib/modules/} k=${k%/build/Makefile}
    if [ "$k" = "$kernel" ] || ! for_kernel "$k"; then continue; fi
    echo "== and for Linux $k"
    dkms install "$name/$version" -k "$k" > /dev/null 2>&1 || echo "install.sh: it didn't build for Linux $k, and won't be there when that is booted" >&2
done

"$here/kernel/tools/install.sh"
install -m 755 "$here/kernel/tools/pavo" "$here/kernel/tools/pavo-switch" $lib/
ln -sf $lib/pavo /usr/local/bin/pavo
getent group pavo > /dev/null || groupadd --system pavo
new=$(mktemp)
cat > "$new" <<S
# PAVO's install.sh made this: the group mounts by this command, and no other. What it
# lets them do is up to it: only what's theirs
%pavo ALL=(root) NOPASSWD: $lib/pavo mount *, $lib/pavo umount *
S
visudo -cqf "$new" || die "sudo doesn't take the rule"
install -m 440 "$new" /etc/sudoers.d/pavo; rm -f "$new"
if [ "$user" != root ]; then gpasswd -a "$user" pavo > /dev/null; echo "== $user is in the group pavo"; fi
# an older one may still run: the next mount loads what's installed, once it's gone
if [ -d /sys/module/pavofs ] && [ "$(cat /sys/module/pavofs/srcversion)" != "$(modinfo -F srcversion pavofs)" ]; then
    if grep -q ' pavofs ' /proc/self/mounts; then
        echo "== PAVO is mounted, by the version from before: unmount it, and run this again"
    else
        systemctl stop pavo-rules 2> /dev/null || true
        rmmod pavofs
    fi
fi
echo "== PAVO $version is installed:  pavo mount ~/src ~/work"
