#!/usr/bin/env bash
# Copies the release binary and the VM-side scripts into the test VM.
# Usage: push.sh [NAME]: installs the binary as /usr/local/bin/NAME (default
# pavo), so a build can sit next to the one a running campaign uses.
set -euo pipefail
name=${1:-pavo}
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
cargo build --release --manifest-path "$repo/Cargo.toml" -p pavo >&2
tar -C "$repo" -cz target/release/pavo scripts/testvm | "$here/vm.sh" ssh "name=$name; "'rm -rf /tmp/pavo-push && mkdir /tmp/pavo-push && tar -C /tmp/pavo-push -xz && sudo install -m 755 /tmp/pavo-push/target/release/pavo /usr/local/bin/.$name.new && sudo mv -f /usr/local/bin/.$name.new /usr/local/bin/$name && sudo rm -rf /opt/pavo-scripts.new && sudo cp -r /tmp/pavo-push/scripts/testvm /opt/pavo-scripts.new && sudo rm -rf /opt/pavo-scripts && sudo mv /opt/pavo-scripts.new /opt/pavo-scripts'
echo "pushed $(sha256sum "$repo/target/release/pavo" | cut -c1-12)"
