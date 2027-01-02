#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export FLEET_TEST_WASM="$PWD/target/lab/wasm32-unknown-unknown/debug"
lab=$(mktemp -d)
trap 'rm -rf "$lab"' EXIT
git archive f542972 | tar -x -C "$lab"
cargo build --manifest-path "$lab/Cargo.toml" --locked --target wasm32-unknown-unknown --target-dir target/lab \
  --config profile.dev.opt-level=1 -pfleet-plugin-{agents,codemode,inspect,registry,roles,sandbox,skills,sql,tasks,tools} \
  -p fleet-wasm-test-worker
# Borrow private sandbox fixture helpers in a disposable source tree.
cp scratch/harness/{*.js,*.rs} "$lab/fleet/src/sandbox/tests/"
echo 'mod baseline;' >> "$lab/fleet/src/sandbox/tests.rs"
cargo test --locked --manifest-path "$lab/Cargo.toml" --target-dir "$PWD/target" -p fleet --bin fleet sandbox::tests::baseline -- --nocapture
