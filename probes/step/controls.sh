#!/bin/sh
set -eu
cd "$(dirname "$0")"
bin=$(dirname "$(node -p process.execPath)")
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
env -i HOME="$home" TMPDIR="$home" PATH="$bin:/usr/bin:/bin" \
    unshare -rn --pid --fork --kill-child sh -ec '
        ip link set lo up
        exec python3 -B controls.py
    '
