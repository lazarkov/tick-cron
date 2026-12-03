#!/usr/bin/env bash
# Runs the tests with the race detector and statement coverage, prints per-package coverage,
# and fails if any package with code is below its threshold.
#
#   MIN_COVER      threshold for library packages (default 85)
#   MIN_COVER_CMD  threshold for cmd/* packages   (default 75)
#   COVER_OUT      combined profile (default coverage.out; view with go tool cover -html)
#   RACE           set to 0 to skip -race
set -euo pipefail
cd "$(dirname "$0")/.."

min_lib=${MIN_COVER:-85}
min_cmd=${MIN_COVER_CMD:-75}
out=${COVER_OUT:-coverage.out}
log="${out%.out}.log" # full go test output, kept for inspection
race=-race
[[ "${RACE:-1}" == 0 ]] && race=

if ! go test $race -covermode=atomic -coverprofile="$out" ./... >"$log" 2>&1; then
	cat "$log"
	echo "coverage: tests failed" >&2
	exit 1
fi

module=$(go list -m)
fail=0
printf '%-36s %8s %6s\n' PACKAGE COVERAGE MIN
while IFS= read -r line; do
	# "ok  	tick/x	0.5s	coverage: 91.2% of statements" or "	tick/x		coverage: 0.0% of statements"
	pkg=$(awk -v mod="$module" '{for (i = 1; i <= NF; i++) if ($i == mod || index($i, mod "/") == 1) { print $i; exit }}' <<<"$line")
	pct=$(sed -nE 's/.*coverage: ([0-9.]+)% of statements.*/\1/p' <<<"$line")
	[[ -z "$pkg" || -z "$pct" ]] && continue
	min=$min_lib
	[[ "$pkg" == "$module"/cmd/* ]] && min=$min_cmd
	status=ok
	if awk -v p="$pct" -v m="$min" 'BEGIN { exit !(p < m) }'; then
		status=LOW
		fail=1
	fi
	printf '%-36s %7s%% %5s%%  %s\n' "$pkg" "$pct" "$min" "$status"
done < <(grep 'coverage: ' "$log")
# Packages without statements (tick/api: types and constants only) print no coverage line;
# packages with code but no tests print "coverage: 0.0%" and fail above.
total=$(go tool cover -func="$out" | awk '/^total:/ { print $3 }')
echo "total: $total (profile: $out)"
if [[ $fail != 0 ]]; then
	echo "coverage: some packages are below their threshold" >&2
	exit 1
fi
