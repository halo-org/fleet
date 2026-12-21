#!/usr/bin/env bash
set -euo pipefail
lab=$(mktemp -d /tmp/agy.XXXXXXXX)
trap 'rm -rf "$lab"' EXIT
cp "${1:?expected path to agy 1.6.1}" "$lab/antigravity"
shift
src=$(dirname "$0")
cp "$src"/{probe,server,mcp}.py "$lab"
if [[ ${1:-} == steering ]]; then
    cargo build --locked --manifest-path "$src/Cargo.toml" --target-dir "$src/target" --features fleet-store --bin inbox
    cp "$src"/{steering.py,hook.py,target/debug/inbox} "$lab"
elif [[ ${1:-} == history ]]; then
    cargo build --locked --manifest-path "$src/Cargo.toml" --target-dir "$src/target"
    cp "$src"/{history.py,target/debug/agy-history} "$lab"
fi
cd "$lab"
# SHA-512 of the executable extracted from the verified Linux x64 archive.
echo 'd39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5  antigravity' | sha512sum -c -

env -i PATH=/usr/bin:/usr/sbin:/bin unshare -rn --mount --pid --fork --kill-child bash -eu -c '
    ip link set lo up
    test "$(ip -o link show | cut -d: -f2)" = " lo"
    for dir in /home /root /run /opt /var/tmp /dev/shm; do mount -t tmpfs tmpfs "$dir"; done
    mkdir /run/probe
    mount --bind "$PWD" /run/probe
    cd /run/probe
    mount -o remount,bind,ro /run/probe
    mount -t tmpfs tmpfs /tmp
    if [[ ${1:-} == steering ]]; then
        shift
        exec python3 -B steering.py "$@"
    fi
    if [[ ${1:-} == history ]]; then
        shift
        exec python3 -B history.py "$@"
    fi
    exec python3 -B probe.py "$@"
' bash "$@"
