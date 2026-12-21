#!/usr/bin/env bash
set -euo pipefail
agy=$(realpath "${1:?expected path to agy 1.6.1}")
shift
cd "$(dirname "$0")"
sha=d39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5
[[ $(sha512sum < "$agy") == "$sha  -" ]] || { echo 'Wrong agy binary' >&2; exit 1; }

cases=(default empty forced guarded dirty inherited slash expand bang at
       permissions unknown tasks attack broken schema retry no-retry limit compact zero ceiling guarded-compact)
if (($# == 0)); then
    set -- "${cases[@]}"
fi

for test in "$@"; do
    [[ " ${cases[*]} " == *" $test "* && $test != *' '* ]] || { echo 'Unknown case' >&2; exit 1; }
    env -i PATH=/usr/bin:/usr/sbin:/bin unshare -rn --pid --fork --kill-child --ipc --uts -m bash -euc '
        hostname probe
        ip link set lo up
        # No host /proc, users, sockets, project or writable bind mounts.
        mount -t tmpfs -o size=256m tmpfs /mnt
        cd /mnt
        mkdir -p usr/{bin,lib,lib64} dev etc tmp run home work
        ln -s usr/{bin,lib,lib64} .
        for dir in /usr/bin /usr/lib /usr/lib64; do
            mount --bind "$dir" ".$dir"
            mount -o remount,bind,ro ".$dir"
        done
        touch dev/null dev/urandom agy
        mount --bind /dev/null dev/null
        mount --bind /dev/urandom dev/urandom
        mount --bind "$1" agy
        mount -o remount,bind,ro agy
        echo "root:x:0:0:root:/home:/bin/bash" >etc/passwd
        cp "$OLDPWD"/constrain.py .
        exec chroot . /usr/bin/setpriv --bounding-set=-all --no-new-privs \
            /usr/bin/python3 -IB /constrain.py "$2"
    ' bash "$agy" "$test" </dev/null
done
