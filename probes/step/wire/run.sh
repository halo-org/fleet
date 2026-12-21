#!/bin/sh
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
node=$(node -p process.execPath)
home=$(mktemp -d /tmp/fleet-wire.XXXXXXXX)
trap 'rm -rf -- "$home"' EXIT
cd "$home"
env -i HOME="$home" TMPDIR="$home" PATH="/usr/sbin:/usr/bin:/bin" \
  timeout 120 unshare -rn sh -ec '
    ip link set lo up
    exec "$1" "$2/probe.mjs" "${3-}"
  ' sh "$node" "$here" "${1-}"
