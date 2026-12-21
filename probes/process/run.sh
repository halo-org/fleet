set -m
d=/tmp/fleet-exec-$1
shift
mkdir -m 700 -- "$d" || exit 125
trap 'rm -rf -- "$d"' EXIT
mkfifo -m 600 "$d/stop" && exec 9<>"$d/stop" && flock -n 9 || exit 125
[ ! -d "$d.stop" ] || exit 125
"$@" <&0 9>&- & p=$!
(IFS= read -r -t 15 <&9; kill -KILL -- -"$p") >/dev/null 2>&1 & w=$!
wait "$p" 2>/dev/null; status=$?
kill -KILL -- -"$p" -"$w" 2>/dev/null
wait 2>/dev/null
exit "$status"
