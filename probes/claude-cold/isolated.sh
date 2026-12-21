#!/bin/sh
set -eu
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
node=$(node -p 'process.execPath')
script=$(realpath "$1")
shift
env -i HOME="$home" TMPDIR="$home" PATH="$(dirname "$node"):/usr/sbin:/usr/bin:/bin" \
  unshare -rn sh -ec 'ip link set lo up; cd "$HOME"; exec timeout 120 node "$@"' sh "$script" "$@"
