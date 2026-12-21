#!/bin/sh
set -eu
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
node_dir=$(dirname "$(node -p process.execPath)")
env -i HOME="$home" TMPDIR="$home" FLEET_DISPOSABLE=1 PATH="$node_dir:/usr/sbin:/usr/bin:/bin" \
  unshare -rn --pid --fork sh -ec 'ip link set lo up; exec "$@"' sh "$@"
