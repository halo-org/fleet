#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/../.."
plugin=$PWD/fleet-plugin-claude-code
cargo build --locked --target wasm32-unknown-unknown --release -p fleet-plugin-claude-code -p fleet-plugin-host
binary=$(cargo test --locked --no-run -p fleet-wasm --lib --message-format=json | python3 -c '
import json, sys
for item in map(json.loads, sys.stdin):
    if item.get("executable") and item["target"]["name"] == "fleet_wasm":
        print(item["executable"])
    if item["reason"] == "compiler-message":
        print(item["message"]["rendered"], file=sys.stderr)
')
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
mkdir "$home/bin" "$home/private" "$home/state"
cp "$plugin"/runtime/package{,-lock}.json "$home/private/"
npm ci --prefix "$home/private" --ignore-scripts --omit=dev --omit=optional --no-audit --no-fund
ln -s "$(node -p process.execPath)" "$home/bin/node"
ln -s "${CLAUDE_BIN:-$(command -v claude)}" "$home/bin/claude"
env -i HOME="$home" PATH=/usr/sbin:/usr/bin:/bin \
    FLEET_TEST_WASM="$PWD/target/wasm32-unknown-unknown/release" \
    unshare -rn --pid --fork sh -ec '
        ip link set lo up
        cd "$HOME"
        export PATH="$HOME/bin"
        exec /usr/bin/timeout 180 node "$1" "$2"
    ' sh "$plugin/tests/messages.mjs" "$binary"
