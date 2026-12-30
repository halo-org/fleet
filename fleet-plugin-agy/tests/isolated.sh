#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
lab=$(mktemp -d)
trap 'rm -rf "$lab"' EXIT
mkdir "$lab/bin"
cp "$(node -p process.execPath)" "$lab/bin/node"
ln -s /usr/bin/python3 "$lab/bin/python3"
cp "${1:?pass a stock Linux x64 antigravity test executable}" "$lab/bin/agy"
case $(sha512sum < "$lab/bin/agy" | cut -d' ' -f1) in
    d39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5) echo 'Testing agy 1.6.1' ;;
    9095e19e56ad546006120de00a2d76ea5e1175f34d26ad0a7a42fe543e6e466db8357922132097047f0326f4c70632fd48194aee306ccd4691d9aaec0e892fe2) echo 'Testing agy 1.6.3'; touch "$lab/neon" ;;
    063c2a2209ea0ed54c117a7747232d36dd9c06753ca859abd42df1793d2ee241ccc98369517fd962ef9aeea7901c6266740726fa6ae64f0a54f6e924e2f3d9d5) echo 'Testing agy 1.6.4'; touch "$lab/neon" "$lab/native" ;;
    *) echo 'Unknown agy test executable' >&2; exit 1 ;;
esac
if [[ ${2:-} == --benchmark ]]; then touch "$lab/benchmark"; fi
if [[ ${2:-} == --long-wait ]]; then touch "$lab/long-wait"; fi
cargo build --locked --release --target wasm32-unknown-unknown -p fleet-plugin-agy -p fleet-plugin-host
binary=$(cargo test --locked -p fleet-wasm --no-run --lib --message-format=json | python3 -c '
import json, sys
for item in map(json.loads, sys.stdin):
    if item.get("executable") and item["target"]["name"] == "fleet_wasm":
        print(item["executable"])
    if item["reason"] == "compiler-message":
        print(item["message"]["rendered"], file=sys.stderr)
')
cp "$binary" "$lab/test"
cp target/wasm32-unknown-unknown/release/fleet_plugin_{host,agy}.wasm "$lab/"
cp fleet-store/tests/fixtures/{image.png,audio.wav,video.mp4} fleet-plugin-agy/tests/{gemini.py,offline.mjs} "$lab/"
mkdir "$lab/runtime" "$lab/tests"
cp fleet-plugin-agy/runtime/* "$lab/runtime/"
cp fleet-plugin-agy/tests/{login,completed}.mjs "$lab/tests/"
cd "$lab"
env -i PATH=/usr/bin:/usr/sbin:/bin unshare -Urnmpf --kill-child bash -eu -c '
    ip link set lo up
    for dir in /home /root /run /opt /var/tmp; do mount -t tmpfs tmpfs "$dir"; done
    mkdir /run/lab
    mount --bind "$PWD" /run/lab
    cd /run/lab
    mount -o remount,bind,ro /run/lab
    mount -t tmpfs tmpfs /tmp
    export HOME=$(mktemp -d)
    setpriv --bounding-set=-all --no-new-privs timeout 30 bin/node tests/login.mjs
    # Leave Bash as PID 1 to reap orphaned grandchildren.
    setpriv --bounding-set=-all --no-new-privs timeout 360 python3 -I -B -u gemini.py
    exit $?
' </dev/null
