#!/usr/bin/env bash
# Use the store tests' private driving-call fixtures in a disposable checkout.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
export CARGO_TARGET_DIR="$PWD/target/exchange-probe"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git archive HEAD | tar -x -C "$work"
tests="$work/fleet-store/tests"
mkdir "$tests/probes"
cp scratch/script-exchanges/{child,sql}.rs "$tests/probes/"
for probe in child sql; do
  printf '\n#[path = "probes/%s.rs"]\nmod %s;\n' "$probe" "$probe" >> "$tests/agent_access.rs"
done
cd "$work"
args=(--locked -p fleet-store --features databases,tool-calls,tool-access --test agent_access --test tool_calls --test tool_access)
cargo test "${args[@]}"
cargo clippy "${args[@]}" -- -D warnings
