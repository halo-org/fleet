#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/../.."
probe=$PWD/probes/claude
export CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked --target wasm32-unknown-unknown --release -p fleet-plugin-host
cargo build --locked --target wasm32-unknown-unknown --release \
    --manifest-path "$probe/guest/Cargo.toml" --target-dir target
binary=$(cargo test --locked --no-run -p fleet-wasm --lib --message-format=json | \
    /usr/bin/python3 -c '
import json, sys
for item in map(json.loads, sys.stdin):
    if item.get("executable") and item["target"]["name"] == "fleet_wasm":
        print(item["executable"])
    if item["reason"] == "compiler-message":
        print(item["message"]["rendered"], file=sys.stderr)
')
node=$(node -p process.execPath)
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
mkdir "$home/private" "$home/state"
cp "$probe/step.mjs" "$home/private/"
ln -s "$probe/node_modules" "$home/private/"
env -i HOME="$home" PATH="${node%/*}:/usr/sbin:/usr/bin:/bin" \
    PROBE_WASM="$PWD/target/wasm32-unknown-unknown/release" \
    unshare -rn --pid --fork sh -ec 'ip link set lo up; cd "$HOME"; exec /usr/bin/python3 "$1" "$2"' \
    sh "$probe/check.py" "$binary"
