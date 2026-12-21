# bash run.sh ID TIMEOUT_MS fixed|open PROGRAM [ARG...]
set -m
[[ $1 =~ ^[a-z0-9-]+$ && $2 =~ ^[1-9][0-9]*$ ]] || exit 125
d=${TMPDIR:-/tmp}/post-$1
ms=$2 mode=$3
shift 3
umask 077
mkdir -- "$d" || exit 125
trap 'rm -rf -- "$d"' EXIT
mkfifo "$d/control" && exec 9<>"$d/control" || exit 125

case $mode in
    fixed) exec 7<&0 ;;
    open)
        exec 6<"$d" && flock 6 && mkfifo "$d/in" || exit 125
        # Bootstrap separate reader and writer without blocking either open.
        exec 5<>"$d/in" 7<"$d/in" 8>"$d/in" 5>&- || exit 125
        ;;
    *) exit 125 ;;
esac

(exec -- "$@") <&7 6<&- 7<&- 8>&- 9>&- & p=$!
exec 7<&-
(
    LC_ALL=C
    now=${EPOCHREALTIME/./}
    deadline=$((now + ms * 1000))
    while (( (left = deadline - ${EPOCHREALTIME/./}) > 0 )); do
        printf -v seconds '%d.%06d' "$((left / 1000000))" "$((left % 1000000))"
        IFS= read -r -t "$seconds" op <&9 || break
        if [[ $op == eof ]]; then exec 8>&-; fi
    done
    : >"$d/expired"
    kill -KILL -- -"$p"
    kill -0 "$$" || rm -rf -- "$d"
) 6<&- 7<&- </dev/null >/dev/null 2>&1 & w=$!
exec 9>&-
copy=()
if [[ $mode == open ]]; then
    # The initial copier inherits the directory lock. Only the watchdog keeps stdin open.
    cat <&0 >&8 8>&- & copy=(-"$!")
    exec 6<&- 8>&-
fi
wait -f "$p" 2>/dev/null; status=$?
# Descendants can otherwise pin the response or the initial copier after leader exit.
kill -KILL -- -"$p" -"$w" "${copy[@]}" 2>/dev/null
wait 2>/dev/null
[[ ! -e $d/expired ]] || exit 124
exit "$status"
