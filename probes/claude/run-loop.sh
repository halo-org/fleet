#!/bin/sh
set -eu
cd "$(dirname "$0")"
node=$(node -p process.execPath)
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
mkdir "$home/tmp"
env -i HOME="$home" TMPDIR="$home/tmp" PATH=/usr/sbin:/usr/bin:/bin \
  unshare -Urn sh -ec 'ip link set lo up; exec "$@"' sh "$node" loop.mjs "$@"
