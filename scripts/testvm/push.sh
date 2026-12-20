#!/usr/bin/env bash
# Copies the release binary and the VM-side scripts into the test VM.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
cargo build --release --manifest-path "$repo/Cargo.toml" -p pavo >&2
tar -C "$repo" -cz target/release/pavo scripts/testvm | "$here/vm.sh" ssh 'rm -rf /tmp/pavo-push && mkdir /tmp/pavo-push && tar -C /tmp/pavo-push -xz && sudo install -m 755 /tmp/pavo-push/target/release/pavo /usr/local/bin/pavo && sudo rm -rf /opt/pavo-scripts && sudo cp -r /tmp/pavo-push/scripts/testvm /opt/pavo-scripts'
echo "pushed $(sha256sum "$repo/target/release/pavo" | cut -c1-12)"
