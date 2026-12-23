#!/usr/bin/env bash
# scripts/nightly-flakes.sh — the nightly flake search on a GitHub runner
# (docs/testing.md#the-nightly-search).
#
#   nightly-flakes.sh busy   exit 0 when a PR or main run is queued or running,
#                            1 when none is, 2 when GitHub does not say
#   nightly-flakes.sh hunt   repeat the suite under the flake gate's load until
#                            HUNT_SECONDS are up or a PR or main run wants a runner
#
# hunt exits 0 when tests failed: STRESS_JUNIT_DIR holds what they said and, in
# `stopped`, why the search ended, for report-flakes.py. It fails only when it
# could not search.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# A run older than a day is stuck, not waiting for a runner.
busy() {
    local state runs
    for state in queued pending requested in_progress; do
        runs="$(gh api "repos/$GITHUB_REPOSITORY/actions/runs?status=$state&per_page=100" --jq '
            .workflow_runs[]
            | select(.event == "pull_request" or (.event == "push" and .head_branch == "main"))
            | select(.created_at > (now - 86400 | todate))
            | "\(.name) on \(.head_branch): \(.html_url)"')" || return 2
        if [[ -n "$runs" ]]; then
            printf '%s\n' "$runs"
            return 0
        fi
    done
    return 1
}

hunt() {
    local seconds="${HUNT_SECONDS:?}" cores pid why="" status=0
    mkdir -p "${STRESS_JUNIT_DIR:?}"
    cores="$(getconf _NPROCESSORS_ONLN)"
    # Its own process group, so ending it ends the tests too.
    set -m
    STRESS_COUNT=1000 STRESS_LOAD=$((2 * cores)) make -C "$root" test-stress &
    pid=$!
    set +m
    while kill -0 "$pid" 2>/dev/null; do
        sleep "${HUNT_POLL:-30}"
        if ((SECONDS >= seconds)); then
            why="time is up"
        elif busy; then
            why="a PR or main run wants the runner"
        fi
        if [[ -n "$why" ]]; then
            echo "▶ stopping: $why"
            echo "$why" >"$STRESS_JUNIT_DIR/stopped"
            kill -TERM -- "-$pid" 2>/dev/null || true  # mask-failure: it may have just ended
            wait "$pid" || true  # mask-failure: it was told to stop
            return 0
        fi
    done
    wait "$pid" || status=$?
    # make reports a failed recipe as 2, whatever it exited with.
    echo "test-stress ended by itself, before HUNT_SECONDS: exit $status" >&2
    return 1
}

case "${1:-}" in
busy) busy ;;
hunt) hunt ;;
*)
    echo "usage: nightly-flakes.sh busy|hunt" >&2
    exit 2
    ;;
esac
