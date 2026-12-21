set -eu
[ "$PWD" = "$HOME" ]
printf '%s\n' "$$" >> starts
printf 'https://fixture.invalid/' >&2
printf 'authorize\nPaste code: ' >&2
IFS= read -r answer
[ "$answer" = "demo-$$" ] || exit 1
printf 'private output, not a response\n'
printf '%s\n' "$$" > signed-in
