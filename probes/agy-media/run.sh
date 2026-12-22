#!/usr/bin/env bash
set -euo pipefail
lab=$(mktemp -d /tmp/agy-media.XXXXXXXX)
trap 'rm -rf "$lab"' EXIT
cp "${1:?pass the official Linux x64 antigravity 1.6.1 executable}" "$lab/antigravity"
shift
cp "$(dirname "$0")/probe.py" "$lab"
cd "$lab"
echo 'd39b7e9a7f31e1c8f7cee3ad4774dce578a9a377c413c6fd31c95fe104908ac00a8e8a28b5f981ad6ca5cbceab91ebdd74efd2fc43aad92fa42c828c6dd7a2b5  antigravity' | sha512sum -c - >&2

# Generate the inputs outside the agent root. No media paths from the caller.
ff() {
    "${FFMPEG:-ffmpeg}" -nostdin -v error -xerror "$@"
}
mkdir inputs
ff -f lavfi -i 'testsrc=size=32x32:rate=2:duration=1' -c:v libx264 -pix_fmt yuv420p inputs/test.mp4
ff -f lavfi -i 'sine=frequency=440:sample_rate=16000:duration=0.25' -c:a aac inputs/test.m4a
ff -i inputs/test.mp4 inputs/test.gif
ff -i inputs/test.mp4 inputs/frame%d.jpg
ff -i inputs/test.m4a inputs/clip.wav
for file in inputs/*; do ff -i "$file" -f null -; done

cases=({blob,named,link,file,local,t3,read}-{mp4,m4a,gif} audio-m4a image-gif mixed only samples
       {missing,fetch,keep,deny,untyped,octet,video,empty,broken}-mp4)
if (($# == 0)); then set -- "${cases[@]}"; fi
for test in "$@"; do
    [[ " ${cases[*]} " == *" $test "* && $test != *' '* ]] || { echo 'Unknown case' >&2; exit 1; }
    env -i PATH=/usr/bin:/usr/sbin:/bin unshare -Urnmpf --ipc --uts --kill-child bash -euc '
        hostname probe
        ip link set lo up
        mount -t tmpfs -o size=256m tmpfs /run
        mkdir -p /run/{usr/{bin,lib,lib64},dev,tmp,probe,home,work,attachment}
        for dir in /usr/{bin,lib,lib64}; do
            mount --bind "$dir" "/run$dir"
            mount -o remount,bind,ro "/run$dir"
            ln -s "$dir" "/run/${dir##*/}"
        done
        for dev in /dev/{null,random,urandom,zero}; do
            touch "/run$dev"
            mount --bind "$dev" "/run$dev"
        done
        for file in antigravity probe.py; do
            touch "/run/probe/$file"
            mount --bind "$PWD/$file" "/run/probe/$file"
            mount -o remount,bind,ro "/run/probe/$file"
        done
        cp -r inputs /run/
        exec chroot /run /usr/bin/setpriv --bounding-set=-all --no-new-privs \
            /usr/bin/timeout 25 /usr/bin/python3 -IBu /probe/probe.py "$1"
    ' bash "$test" </dev/null 2>stderr || { cat stderr >&2; exit 1; }
    cat stderr >&2
done
