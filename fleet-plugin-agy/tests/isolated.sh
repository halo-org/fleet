#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
lab=$(mktemp -d)
trap 'rm -rf "$lab"' EXIT
mkdir "$lab/bin"
cp "${1:?pass the stock Linux x64 antigravity 1.6.1 executable}" "$lab/bin/agy"
shift
cargo build --locked --release --target wasm32-unknown-unknown -p fleet-plugin-agy -p fleet-plugin-host -p fleet-plugin-tools
binary=$(cargo test --locked -p fleet-wasm --no-run --lib --message-format=json | python3 -c '
import json, sys
for item in map(json.loads, sys.stdin):
    if item.get("executable") and item["target"]["name"] == "fleet_wasm":
        print(item["executable"])
    if item["reason"] == "compiler-message":
        print(item["message"]["rendered"], file=sys.stderr)
')
cp "$binary" "$lab/test"
cp target/wasm32-unknown-unknown/release/fleet_plugin_{host,agy,tools}.wasm "$lab/"
cp fleet-plugin-agy/{tests/{gemini,images},runtime/relay}.py "$lab/"
if [[ ${1:-} == baseline ]]; then
    cp "${2:?pass the fc4cb75 model component}" "$lab/fleet_plugin_agy.wasm"
    set -- baseline
fi
cd "$lab"
echo 'd39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5  bin/agy' | sha512sum -c -
env -i PATH=/usr/bin:/usr/sbin:/bin unshare -Urnmpf --kill-child bash -eu -c '
    ip link set lo up
    for dir in /home /root /run /opt /var/tmp /dev/shm; do mount -t tmpfs tmpfs "$dir"; done
    mkdir /run/lab
    mount --bind "$PWD" /run/lab
    cd /run/lab
    mount -o remount,bind,ro /run/lab
    mount -t tmpfs tmpfs /tmp
    export HOME=$(mktemp -d)
    if (( $# )); then
        exec setpriv --bounding-set=-all --no-new-privs timeout 120 python3 -I -B -u images.py "$@"
    fi
    exec setpriv --bounding-set=-all --no-new-privs timeout 120 python3 -I -B -u gemini.py
' bash "$@" </dev/null
