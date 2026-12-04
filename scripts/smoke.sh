#!/usr/bin/env bash
# Smoke test of the release binaries (build them first: cargo build --release). Uses a
# throwaway journal; starts no daemon and binds no port.
#
#   TICK_CORPUS  crontab corpus directory for the tick-crontab corpus test
#                (default planning/corpus/crontab; skipped if missing)
set -euo pipefail
cd "$(dirname "$0")/.."

bin=target/release
tick=$bin/tick
for b in tick tickd; do
	[[ -x $bin/$b ]] || { echo "smoke: $bin/$b missing; run cargo build --release" >&2; exit 1; }
done
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

step() { printf '\n== %s\n' "$*"; }

step "tick validate testdata/crontab/*.crontab"
set +e
$tick validate testdata/crontab/*.crontab
rc=$?
set -e
# invalid.crontab is invalid on purpose: exit 1, and only because of it.
[[ $rc == 1 ]] || { echo "smoke: validate exited $rc, want 1 (invalid.crontab)" >&2; exit 1; }
valid=()
for f in testdata/crontab/*.crontab; do [[ $f == */invalid.crontab ]] || valid+=("$f"); done
$tick validate -q "${valid[@]}" >/dev/null

step 'tick next "*/15 9-17 * * mon-fri" -n 3'
out=$($tick next "*/15 9-17 * * mon-fri" -n 3)
echo "$out"
[[ $(wc -l <<<"$out") -eq 3 ]] || { echo "smoke: want 3 fire times" >&2; exit 1; }

step "tick exec --job demo -- sh -c 'echo hi'; tick logs"
export TICK_JOURNAL=$tmp/journal.db
$tick exec --job demo -- sh -c 'echo hi'
$tick logs
$tick logs demo | grep -q succeeded || { echo "smoke: no succeeded run of demo in the journal" >&2; exit 1; }
unset TICK_JOURNAL

step "tickd --help"
$bin/tickd --help 2>&1 | head -3 || true

corpus=${TICK_CORPUS:-planning/corpus/crontab}
step "tick-crontab corpus test (TICK_CORPUS=$corpus)"
if [[ -d $corpus ]]; then
	TICK_CORPUS=$corpus cargo test -q --release -p tick-crontab --test corpus -- --nocapture
else
	echo "skipped: $corpus not found"
fi

step "binary sizes"
for b in tick tickd; do
	printf '%-6s %8d bytes (%s)\n' "$b" "$(wc -c <"$bin/$b" | tr -d ' ')" "$(du -h "$bin/$b" | cut -f1)"
done
echo
echo "smoke: ok"
