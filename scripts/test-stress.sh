#!/usr/bin/env bash
# scripts/test-stress.sh — repeat tests, optionally under CPU load, to expose
# timing dependence (docs/testing.md).
#
#   STRESS_COUNT   runs of the selected tests            (default 10)
#   STRESS_FILTER  nextest filterset                      (default all())
#   STRESS_LOAD    CPU hogs to run alongside, via stress-ng (default 0)
#   NEXTEST_JOBS   nextest -j                             (Makefile default)
#   NEXTEST_PROFILE  the nextest profile                  (default "default")
#   STRESS_IGNORE_DEFAULT_FILTER  1: also run tests the profile's default-filter
#                  keeps out of routine runs (the flake gate's edited tests)
#   STRESS_JUNIT_DIR keep each run's JUnit report here, as run-<n>.xml
#
# Every run after the first starts the tests that were slowest in the first:
# a run lasts until its slowest test ends, and one that starts last stretches
# the run by its whole length. The tests and their number are the same. Each
# run uses a profile that inherits the default one and adds only a JUnit report
# (the first) or priorities (the rest). Another NEXTEST_PROFILE runs unordered:
# nextest 0.9.133 drops an intermediate parent's overrides from an inheriting
# profile.

set -euo pipefail

count="${STRESS_COUNT:-10}"
[[ "$count" =~ ^[1-9][0-9]*$ ]] || { echo "test-stress: STRESS_COUNT must be a positive integer, not '$count'" >&2; exit 2; }
filter="${STRESS_FILTER:-all()}"
base_profile="${NEXTEST_PROFILE:-default}"
scope=()
case "${STRESS_IGNORE_DEFAULT_FILTER:-}" in
"") ;;
1) scope=(--ignore-default-filter) ;;
*) echo "test-stress: STRESS_IGNORE_DEFAULT_FILTER must be 1 or unset, not '$STRESS_IGNORE_DEFAULT_FILTER'" >&2; exit 2 ;;
esac
junit_dir="${STRESS_JUNIT_DIR:-}"
if [[ -n "$junit_dir" ]]; then
    [[ "$base_profile" == default ]] || { echo "test-stress: STRESS_JUNIT_DIR needs the default NEXTEST_PROFILE" >&2; exit 2; }
    mkdir -p "$junit_dir"
    junit_dir="$(CDPATH='' cd -- "$junit_dir" && pwd)"
fi
root="$(CDPATH='' cd -- "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=scripts/loaded-run.sh
source "$root/scripts/loaded-run.sh"
export STRESS_LOAD="${STRESS_LOAD:-0}" NEXTEST_JOBS="${NEXTEST_JOBS:-16}"
[[ "$STRESS_LOAD" =~ ^(0|[1-9][0-9]*)$ ]] || { echo "test-stress: STRESS_LOAD must be a nonnegative integer" >&2; exit 2; }
loaded_run --stress --load STRESS_LOAD -- "$@"
load="$STRESS_LOAD"
jobs="$NEXTEST_JOBS"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/shux-test-stress.XXXXXX")"
tmp="$(CDPATH='' cd -- "$tmp" && pwd)"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# toml_str <s>: <s> as a TOML basic string.
toml_str() {
    local s="${1//\\/\\\\}"
    printf '"%s"' "${s//\"/\\\"}"
}
config="$tmp/nextest.toml"
cp "$root/.config/nextest.toml" "$config"
profile="$base_profile"
ordered=0
if [[ "$base_profile" == default ]] && { ((count > 1)) || [[ -n "$junit_dir" ]]; }; then
    ordered=1
    printf '\n[profile.stress-first]\ninherits = "default"\n[profile.stress-first.junit]\npath = %s\n' \
        "$(toml_str "$tmp/first.xml")" >>"$config"
    profile=stress-first
fi

# slowest_first: the repo config, plus a nextest priority (100 down to 1) for
# the 100 slowest tests of the first run. A name a filterset or the JUnit
# escaping could misread (anything but a Rust path) keeps nextest's order.
slowest_first() {
    [[ -s "$tmp/first.xml" ]] || { echo "test-stress: the first run wrote no JUnit report" >&2; exit 1; }
    cp "$root/.config/nextest.toml" "$config"
    printf '\n[profile.stress-rest]\ninherits = "default"\n' >>"$config"
    [[ -z "$junit_dir" ]] || printf '[profile.stress-rest.junit]\npath = %s\n' "$(toml_str "$tmp/rest.xml")" >>"$config"
    awk '/<testcase / {
            n = $0; sub(/.* name="/, "", n); sub(/".*/, "", n)
            b = $0; sub(/.* classname="/, "", b); sub(/".*/, "", b)
            t = $0; sub(/.* time="/, "", t); sub(/".*/, "", t)
            if (n ~ /^[A-Za-z0-9_:]+$/ && b ~ /^[A-Za-z0-9_:\/.-]+$/) print t "\t" b "\t" n
         }' "$tmp/first.xml" | LC_ALL=C sort -t$'\t' -k1,1gr |
        awk -F'\t' 'NR <= 100 { printf "\n[[profile.stress-rest.overrides]]\nfilter = '\''binary_id(=%s) & test(=%s)'\''\npriority = %d\n", $2, $3, 101 - NR }' \
            >>"$config"
    profile=stress-rest
}
# A hog that died leaves the run unloaded, which proves nothing about load.
# A hog that exited but is not reaped yet still answers kill -0: read its state.
hogs_alive() {
    ((load == 0)) && return 0
    local state
    state="$(ps -o stat= -p "$SHUX_STRESS_PID" 2>/dev/null || true)"
    [[ -n "$state" && "$state" != Z* ]]
}

echo "▶ $count run(s) of '$filter' with $load CPU hog(s), -j $jobs"
hogs_alive || { echo "test-stress: stress-ng exited before the run started" >&2; exit 1; }
# One nextest run per iteration: `--stress-count` under this repo's
# `fail-fast = false` exits 0 when only some iterations fail.
failed=0
for ((i = 1; i <= count; i++)); do
    status=0
    (cd "$root" && cargo nextest run --config-file "$config" --profile "$profile" -j "$jobs" --status-level fail --workspace ${scope[@]+"${scope[@]}"} -E "$filter") ||
        status=$?
    # 100 is a test failure; anything else (a build error, no test matched) ends the run.
    case "$status" in
    0) ;;
    100) failed=$((failed + 1)) ;;
    *)
        echo "test-stress: run $i exited $status, not a test failure: stopping" >&2
        exit "$status"
        ;;
    esac
    hogs_alive || { echo "test-stress: stress-ng exited during the run, so it was not loaded throughout" >&2; exit 1; }
    if ((i == 1 && ordered)); then slowest_first; fi
    if [[ -n "$junit_dir" ]]; then
        report="$tmp/rest.xml"
        ((i > 1)) || report="$tmp/first.xml"
        # Moved, so a run that writes none cannot pass off the last one's as its own.
        mv "$report" "$junit_dir/run-$i.xml"
    fi
done
if ((failed > 0)); then
    printf '\033[1;31m✗ %d of %d run(s) failed\033[0m\n' "$failed" "$count"
    exit 100
fi
printf '\033[1;32m✓ %d of %d run(s) passed\033[0m\n' "$count" "$count"
