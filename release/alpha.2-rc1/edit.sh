set -eu
test "$(id -u)" = 12345
test -z "$(git remote)"
test "$(awk -F: 'NR>2 {gsub(/ /,"",$1); print $1}' /proc/net/dev)" = lo
test "$(cat sample.txt)" = original
printf '%s\n' 'verified offline' > sample.txt
