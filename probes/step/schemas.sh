#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/../.."
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
export CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked --target-dir target/schema --target wasm32-unknown-unknown \
  -p fleet-plugin-tools -p fleet-plugin-agents -p fleet-plugin-tasks --config profile.dev.opt-level=1
cargo run --locked -p fleet-wasm --example list_schemas -- \
  target/schema/wasm32-unknown-unknown/debug > "$home/tools.json"
script=$PWD/probes/step/schemas.mjs
node=$(node -p process.execPath)
cd "$home"
env -i HOME="$home" TMPDIR="$home" PATH="${node%/*}:/usr/sbin:/usr/bin:/bin" \
  unshare -rn sh -ec 'ip link set lo up; exec timeout 90 node "$1"' sh "$script"
