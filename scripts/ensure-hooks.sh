#!/usr/bin/env bash
# scripts/ensure-hooks.sh — the single source of truth for "does this checkout
# have its git hooks installed".
#
# Usage:
#   ./scripts/ensure-hooks.sh             # install on session start, warn if Lefthook is unavailable
#   ./scripts/ensure-hooks.sh --install   # install and report any failure
#   ./scripts/ensure-hooks.sh --check     # verify only; fail if missing
#
# Exit codes:
#   0 = installed, or deliberately skipped
#   1 = --check and they are not installed
#   2 = lefthook itself is missing, so they cannot be installed
#
# Every entry point routes through here — the Makefile, the Claude SessionStart
# hook, and `scripts/setup-dev.sh` — so the CI guard below exists exactly once
# rather than being restated at each call site.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${REPO_ROOT}"

MODE="${1:---try-install}"

# ── The CI guard. This is the only one; do not add another. ─────────────────
#
# Git hooks are a LOCAL aid: they run the same targets CI runs, so in CI they
# are pure duplication — and worse than duplication in one specific place.
# `release.yml` runs semantic-release, which COMMITS and PUSHES the version bump
# and changelog. With hooks installed that push would drag the whole test suite
# and cargo-deny into the release job.
#
# `CI` is the de-facto standard and GitHub Actions sets it to `true`; every
# other major provider sets it too. One variable, checked once.
if [[ -n "${CI:-}" ]]; then
    echo "✓ git hooks: skipped (CI=${CI}); CI runs the same targets directly"
    exit 0
fi

if ! lefthook_bin="$(make -s --no-print-directory lefthook-path)"; then
    echo "! could not install pinned Lefthook. Run: make hooks" >&2
    [[ "${MODE}" == "--try-install" ]] && exit 0
    exit 2
fi

if [[ "${MODE}" == "--check" ]]; then
    if "$lefthook_bin" check-install >/dev/null; then
        hooks_dir="$(git rev-parse --git-path hooks)"
        for hook in pre-commit commit-msg pre-push; do
            if ! grep -Fq 'scripts/lefthook-env.sh' "$hooks_dir/$hook"; then
                echo "✗ git hook $hook does not load the checkout's Lefthook pin. Run: make hooks" >&2
                exit 1
            fi
        done
        echo "✓ git hooks installed"
        exit 0
    fi
    echo "✗ git hooks are not installed in this checkout, so pre-commit and" >&2
    echo "  pre-push run nothing. A fresh clone starts this way." >&2
    echo "  Run: make hooks" >&2
    exit 1
fi

"$lefthook_bin" install >/dev/null
echo "✓ git hooks installed"
