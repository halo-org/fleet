#!/bin/sh
set -eu
cli=$(realpath "$1")
probe=$(realpath "$(dirname "$0")/probe.py")
shift
home=$(mktemp -d /tmp/fleet-claude.XXXXXXXX)
trap 'rm -rf "$home"' EXIT
trap 'exit 130' INT TERM
cd "$home"
env -i HOME="$home" PATH=/usr/bin:/bin unshare -rn sh -ec '
    ip link set lo up
    exec python3 -I "$@"
' sh "$probe" "$cli" "$@"
