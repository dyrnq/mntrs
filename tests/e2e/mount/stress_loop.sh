#!/usr/bin/env bash
#
# N-iteration wrapper around memory_stress.sh.
#
# Used for flake detection — the memory backend has no
# remote state, so a flake here is purely an mntrs-side
# bug. CI runs this on PR (default 50 iterations) to surface
# races that single-run tests miss.
#
# Run locally:
#   ./tests/e2e/mount/stress_loop.sh
#   ./tests/e2e/mount/stress_loop.sh 100                # 100 iters
#   ./tests/e2e/mount/stress_loop.sh 100 /custom/binary/path
#
# Args (all optional):
#   $1  iterations                default: 50
#   $2  binary path               default: target/release/mntrs
#   $3  mountpoint                default: /tmp/mntrs-test
#   $4  cache dir                 default: /tmp/mntrs-cache
#
# Exit code: 0 if all iterations passed, 1 if any failed.

set -u

ITERATIONS="${1:-50}"
BIN="${2:-target/release/mntrs}"
MP="${3:-/tmp/mntrs-test}"
CACHE_DIR="${4:-/tmp/mntrs-cache}"

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

echo "=== stress_loop ==="
echo "iterations: $ITERATIONS"
echo "binary:     $BIN"
echo "mountpoint: $MP"
echo "cache dir:  $CACHE_DIR"
echo

# Invoke the single-run script with ITERATIONS=N. It does its
# own per-iter setup/teardown, accumulates pass/fail counts,
# and prints a summary.
#
# The summary is captured to a temp file so the verdict can be
# derived from THIS run's output. Pre-fix the harness threw the
# N-iteration output away and re-ran a *single* extra iteration
# to get a "Result:" line — a ~2% detection rate for a failure
# the loop had already found (the CI memory-stress-loop job went
# green on a run where 3/50 iterations failed).
OUT="$(mktemp "${TMPDIR:-/tmp}/mntrs-stress-loop.XXXXXX")"
trap 'rm -f "$OUT"' EXIT

"$SCRIPT_DIR/memory_stress.sh" "$BIN" "$MP" "$CACHE_DIR" "$ITERATIONS" | tee "$OUT"
RC=${PIPESTATUS[0]}

# The verdict comes from the summary line of the run that
# actually executed the N iterations.
last=$(grep "^Result:" "$OUT" 2>/dev/null | tail -1)
if [ -z "$last" ]; then
    echo
    echo "stress_loop: no 'Result:' summary line in the output — treating as failure"
    exit 1
fi
if [ "$RC" -ne 0 ]; then
    echo
    echo "stress_loop: memory_stress.sh exited $RC"
    exit "$RC"
fi
if echo "$last" | grep -q "/ 0 fail"; then
    echo
    echo "stress_loop: all $ITERATIONS iterations passed"
    exit 0
else
    echo
    echo "stress_loop: at least one iteration failed — see summary above"
    exit 1
fi
