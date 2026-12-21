#!/bin/sh
set -eu
cd "$(dirname "$0")"
bin=$(dirname "$(node -p process.execPath)")
cache=${1:-$HOME/.npm}
exec env -i PATH="$bin:/usr/bin:/bin" unshare -rn --pid --fork sh -ec '
    ip link set lo up
    exec python3 -B check.py "$1"
' sh "$cache"
