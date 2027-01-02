#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
rev=f542972d2ae9e6a5d8c55d6a55788ecf0ac51bcc
git cat-file -e "$rev" 2>/dev/null || git fetch origin "$rev"
export CARGO_TARGET_DIR="$PWD/target"
mkdir -p target/probe-pr
git archive "$rev" Cargo.toml fleet-js | tar -x -C target/probe-pr
cargo test --manifest-path probe/Cargo.toml "$@"
