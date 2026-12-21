#!/bin/bash
set -euo pipefail
lab=$(mktemp -d /tmp/agy.XXXXXXXX)
trap 'rm -rf "$lab"' EXIT
cp "${1:?expected path to agy 1.6.1}" "$lab/antigravity"
cd "$(dirname "$0")/../.."
probe=$PWD/probes/agy
echo "d39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5  $lab/antigravity" | sha512sum -c -
tracer=$(command -v strace)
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
cp "$binary" "$lab/test"
cp "$probe/check.py" target/wasm32-unknown-unknown/release/{agy_probe,fleet_plugin_host}.wasm "$lab/"
cd "$lab"
env -i PATH=/usr/sbin:/usr/bin:/bin HOME=/run/probe \
    unshare -rn --pid --fork --kill-child --mount sh -ec '
        ip link set lo up
        for dir in /home /root /run; do mount -t tmpfs tmpfs "$dir"; done
        mkdir "$HOME"
        mount --bind "$PWD" "$HOME"
        cd "$HOME"
        mount -t tmpfs tmpfs /tmp
        if test -e /etc/resolv.conf; then
            echo "nameserver 127.0.0.1" > resolv.conf
            mount --bind resolv.conf "$(readlink -f /etc/resolv.conf)"
        fi
        mkdir state work
        exec python3 -B check.py "$1"
    ' sh "$tracer"
