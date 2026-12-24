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
# `stopped`, why the search ended, for report-flakes.py. It fails when it could
# not search: the tests do not build, no run ended in time, or GitHub does not
# say whether to give way.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# A run that started over a day ago is stuck, not waiting for a runner.
busy() {
    local state runs
    for state in queued pending requested in_progress; do
        runs="$(gh api "repos/$GITHUB_REPOSITORY/actions/runs?status=$state&per_page=100" --jq '
            .workflow_runs[]
            | select(.event == "pull_request" or (.event == "push" and .head_branch == "main"))
            | select(.run_started_at > (now - 86400 | todate))
            | "\(.name) on \(.head_branch): \(.html_url)"')" || return 2
        if [[ -n "$runs" ]]; then
            printf '%s\n' "$runs"
            return 0
        fi
    done
    return 1
}

stop_search() {
    trap - EXIT
    kill -TERM -- "-$search" 2>/dev/null || true  # mask-failure: it may have just ended
    wait "$search" || true  # mask-failure: it was told to stop
}

hunt() {
    local cores why="" status unanswered=0
    : "${HUNT_SECONDS:?}"
    mkdir -p "${STRESS_JUNIT_DIR:?}"
    cores="$(getconf _NPROCESSORS_ONLN)"
    # Its own process group, so ending it ends the tests too. The build comes
    # first: beside the load it takes twice as long.
    set -m
    (
        cd "$root"
        cargo test --workspace --no-run
        STRESS_COUNT=1000 STRESS_LOAD=$((2 * cores)) exec make test-stress
    ) &
    search=$!
    set +m
    # GitHub cancels a step with INT, then TERM.
    trap stop_search EXIT
    trap 'exit 143' INT TERM
    while kill -0 "$search" 2>/dev/null; do
        status=0
        busy || status=$?
        case "$status" in
        0) why="a PR or main run wants the runner" ;;
        1) unanswered=0 ;;
        *) unanswered=$((unanswered + 1)) ;;
        esac
        if ((unanswered == 3)); then
            echo "GitHub did not say three times in a row whether a PR is waiting: stopping" >&2
            return 1
        fi
        [[ -n "$why" ]] || ((SECONDS < HUNT_SECONDS)) || why="time is up"
        if [[ -n "$why" ]]; then
            echo "▶ stopping: $why"
            stop_search
            echo "$why" >"$STRESS_JUNIT_DIR/stopped"
            if [[ "$why" == "time is up" && ! -e "$STRESS_JUNIT_DIR/run-1.xml" ]]; then
                echo "no run of the suite ended in ${HUNT_SECONDS}s" >&2
                return 1
            fi
            return 0
        fi
        # Waited for, so a signal is acted on at once.
        sleep "${HUNT_POLL:-30}" &
        wait $!
    done
    echo "test-stress ended by itself: the tests did not build, or it broke" >&2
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
