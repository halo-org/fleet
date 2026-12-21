#!/bin/sh
set -eu
# Run the prebuilt, ignored test directly. No cargo, inherited HOME or network.
[ "$#" = 2 ] || { echo 'usage: sh isolated-prompt.sh TEST_BINARY CLAUDE' >&2; exit 2; }
test_binary=$(realpath "$1")
claude=$(realpath "$2")
fixture=$(realpath target/worker-fixture/wasm32-unknown-unknown/debug)
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
cd "$home"
env -i HOME="$home" PATH=/usr/sbin:/usr/bin:/bin \
    FLEET_TEST_WASM="$fixture" FLEET_TEST_CLAUDE="$claude" \
    unshare -rn sh -ec '
        ip link set lo up
        exec "$1" --ignored --exact wasm_workers::tests::login::isolated_claude_prompt
    ' sh "$test_binary"
