#!/usr/bin/env bash
set -euo pipefail
lab=$(mktemp -d /tmp/agy-acp.XXXXXXXX)
trap 'rm -rf "$lab"' EXIT
cp "${1:?pass the Linux x64 antigravity 1.6.1 executable}" "$lab/antigravity"
shift
cp "$(node -p process.execPath)" "$lab/node"
cp "$(dirname "$0")"/*.mjs "$lab"
cd "$lab"
echo 'd39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5  antigravity' | sha512sum -c -

env -i PATH=/usr/bin:/usr/sbin:/bin unshare -Urnmpf --kill-child bash -eu -c '
    ip link set lo up
    test "$(ip -o link show | cut -d: -f2)" = " lo"
    mount -t tmpfs tmpfs /run
    mkdir -p /run/{usr/{bin,lib,lib64},dev,tmp,probe,empty}
    mount -t tmpfs -o ro tmpfs /run/empty
    for dir in /usr/{bin,lib,lib64}; do
        mount --bind "$dir" "/run$dir"
        mount -o remount,bind,ro "/run$dir"
        ln -s "$dir" "/run/${dir##*/}"
    done
    for dev in /dev/{null,random,urandom,zero}; do
        touch "/run$dev"
        mount --bind "$dev" "/run$dev"
    done
    mount --bind "$PWD" /run/probe
    mount -o remount,bind,ro /run/probe
    entry=probe
    if [[ ${1:-} == eager ]]; then entry=eager; shift; fi
    exec chroot /run /usr/bin/setpriv --bounding-set=-all --no-new-privs /probe/node "/probe/$entry.mjs" "$@"
' bash "$@" </dev/null
