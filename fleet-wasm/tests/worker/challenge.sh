printf 'challenge:%s\n' "$$"
IFS= read -r reply || exit 1
[ "$reply" = "reply:$$" ] || exit 2
printf 'accepted:%s\n' "$$"
