#!/usr/bin/env bash
set -euo pipefail
lab=$(mktemp -d /tmp/agy.XXXXXXXX)
trap 'rm -rf "$lab"' EXIT
cp "${1:?provide directory with antigravity, deps/ and catalog.json}"/{antigravity,catalog.json} "$lab"
cp -r "$1/deps" "$lab"
shift
cp "$(dirname "$0")"/*.py "$lab"
cd "$lab"
echo 'd39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5  antigravity' | sha512sum -c - >&2

env -i PATH=/usr/bin:/usr/sbin:/bin unshare -rn --pid --fork --mount --kill-child bash -eu -c '
    ip link set lo up
    mkdir -p usr/{bin,lib,lib64} dev tmp etc
    ln -s usr/{bin,lib,lib64} .
    for dir in usr/bin usr/lib usr/lib64; do
        mount --bind "/$dir" "$dir"
        mount -o remount,bind,ro "$dir"
    done
    for file in dev/null dev/urandom dev/random; do
        touch "$file"
        mount --bind "/$file" "$file"
    done
    echo "127.0.0.1 localhost" >etc/hosts
    echo "root:x:0:0::/tmp:/bin/sh" >etc/passwd
    exec chroot . /usr/bin/setpriv --no-new-privs --bounding-set=-all /usr/bin/python3 -IB /probe.py "$@"
' bash "$@"
