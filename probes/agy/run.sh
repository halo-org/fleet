#!/usr/bin/env bash
set -euo pipefail
lab=$(mktemp -d /tmp/agy.XXXXXXXX)
trap 'rm -rf "$lab"' EXIT
cp "${1:?path to official Linux x64 agy 1.6.1}" "$lab/antigravity"
shift
cd "$(dirname "$0")"
cargo build --locked --target-dir ../../target/agy
cp *.py ../../target/agy/debug/agy-probe "$lab"
cd "$lab"
echo 'd39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5  antigravity' | sha512sum -c -
env -i PATH=/usr/bin:/usr/sbin:/bin unshare -rn --pid --fork -m --kill-child bash -eu -c '
    ip link set lo up
    for dir in /home /root /run; do mount -t tmpfs tmpfs "$dir"; done
    mkdir /run/probe
    mount --bind "$PWD" /run/probe
    cd /run/probe
    mount -t tmpfs tmpfs /tmp
    exec python3 -Bu test.py "$@"
' bash "$@"
