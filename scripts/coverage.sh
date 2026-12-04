#!/usr/bin/env bash
# Line coverage per crate with cargo llvm-cov. Each crate is measured with its own tests only
# (cargo llvm-cov -p <crate>), counting the lines of its own src/ minus test-only modules, and
# the script fails if a library crate is below MIN_COVER or a binary crate (tick-cli, tickd)
# below MIN_COVER_BIN.
#
#   MIN_COVER      threshold for library crates (default 85)
#   MIN_COVER_BIN  threshold for tick-cli and tickd (default 75)
#   CRATES         space-separated subset to measure (default: every crate in crates/)
#   LLVM_COV, LLVM_PROFDATA  llvm tools matching rustc's LLVM (e.g. Homebrew llvm)
#
# Needs cargo-llvm-cov and jq.
set -euo pipefail
cd "$(dirname "$0")/.."

min_lib=${MIN_COVER:-85}
min_bin=${MIN_COVER_BIN:-75}
# Test-only code inside src/ (cargo llvm-cov already skips tests/ and src/tests.rs).
ignore='(^|/)(tests|e2e_tests|[a-z_]+_tests|testsupport|testutil)\.rs$|/tests/'

# Homebrew's llvm when the tools are not configured (rustup's llvm-tools-preview also works).
if [[ -z "${LLVM_COV:-}" ]]; then
	for prefix in /opt/homebrew/opt/llvm@23 /opt/homebrew/opt/llvm /usr/local/opt/llvm; do
		if [[ -x $prefix/bin/llvm-cov ]]; then
			export LLVM_COV=$prefix/bin/llvm-cov LLVM_PROFDATA=$prefix/bin/llvm-profdata
			break
		fi
	done
fi

crates=${CRATES:-$(for d in crates/*/; do basename "$d"; done)}
log=$(mktemp)
trap 'rm -f "$log"' EXIT

fail=0
total_lines=0
total_covered=0
printf '%-20s %7s %7s %8s %5s\n' CRATE LINES COVERED COVERAGE MIN
for c in $crates; do
	min=$min_lib
	[[ "$c" == tick-cli || "$c" == tickd ]] && min=$min_bin
	if ! json=$(cargo llvm-cov -p "$c" --json --summary-only --ignore-filename-regex "$ignore" 2>"$log"); then
		cat "$log" >&2
		echo "coverage: tests of $c failed" >&2
		exit 1
	fi
	read -r lines covered < <(jq -r --arg dir "/crates/$c/src/" '
		[.data[0].files[] | select(.filename | contains($dir)) | .summary.lines]
		| "\(map(.count) | add // 0) \(map(.covered) | add // 0)"' <<<"$json")
	if [[ "$lines" == 0 ]]; then
		pct=100.0
	else
		pct=$(awk -v c="$covered" -v l="$lines" 'BEGIN { printf "%.1f", 100 * c / l }')
	fi
	status=ok
	if awk -v p="$pct" -v m="$min" 'BEGIN { exit !(p < m) }'; then
		status=LOW
		fail=1
	fi
	printf '%-20s %7d %7d %7s%% %4s%%  %s\n' "$c" "$lines" "$covered" "$pct" "$min" "$status"
	total_lines=$((total_lines + lines))
	total_covered=$((total_covered + covered))
done
awk -v c="$total_covered" -v l="$total_lines" 'BEGIN { printf "total: %d/%d lines, %.1f%%\n", c, l, (l ? 100 * c / l : 100) }'
if [[ $fail != 0 ]]; then
	echo "coverage: some crates are below their threshold" >&2
	exit 1
fi
