# bash send.sh ID write|eof SIZE
# Bound lock acquisition, FIFO open and the whole transfer, not just cat.
exec timeout -k .25 1 bash -c '
    set -o pipefail
    [[ $1 =~ ^[a-z0-9-]+$ && $3 =~ ^[0-9]+$ ]] || exit 2
    cd -- "${TMPDIR:-/tmp}/post-$1" || exit 3
    exec 6<. && flock 6 || exit 3
    [[ -p in && ! -e closed ]] || exit 3
    [[ $2 == write || $2 == eof ]] || exit 2
    size=$(tee in | wc -c) || exit 4
    [[ $size == "$3" ]] || exit 4
    if [[ $2 == eof ]]; then
        : >closed && echo eof >control || exit 5
    fi
' bash "$@"
