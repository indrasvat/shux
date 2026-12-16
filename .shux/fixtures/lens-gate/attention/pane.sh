#!/usr/bin/env bash
# One fixture pane for the attention screen: colourful output, then the
# report that puts it on the screen. Fixture data only.
set -uo pipefail
mode=$1
b64() { printf '%s' "$1" | base64 | tr -d '\n'; }
# shellcheck disable=SC1003  # ST is ESC + a literal backslash
report() { printf '\033]7501;%s\033\\' "$1"; }
case "$mode" in
  permission)
    printf '\033[1;38;2;198;160;246m●\033[0m \033[1mClaude Code\033[0m  \033[38;5;244mrelease prep\033[0m\n\n'
    printf '  \033[38;2;166;218;149m✓\033[0m Bumped version to 0.72.0\n'
    printf '  \033[38;2;166;218;149m✓\033[0m Updated CHANGELOG.md\n'
    printf '  \033[38;2;238;212;159m?\033[0m Run \033[1mmake release 2>&1\033[0m\n\n'
    printf '  \033[7m Yes \033[0m  No  Always\n'
    report "state=blocked:id=perm:kind=permission:app=claude-code:msg=$(b64 'approve Bash: make release 2>&1')"
    ;;
  question)
    printf '\033[1;38;2;116;199;236m◇\033[0m \033[1mCodex\033[0m\n\n'
    printf '  The tests call greeting() in two places.\n'
    printf '  \033[38;2;238;212;159mShould greeting() say "hello" or "hi"?\033[0m\n'
    report "state=blocked:id=ask:kind=question:app=codex:msg=$(b64 'Should greeting() say "hello" or "hi"?')"
    ;;
  done)
    printf '\033[1;38;2;198;160;246m●\033[0m \033[1mClaude Code\033[0m\n\n'
    printf '  \033[38;2;166;218;149m✓\033[0m Refactored the parser into 4 files\n'
    printf '  \033[38;2;166;218;149m✓\033[0m 212 tests pass\n'
    report "state=done:id=task:app=claude-code:msg=$(b64 'Refactor finished: 4 files changed, 212 tests pass')"
    ;;
  failed)
    printf '\033]133;A\007$ make test\n\033]133;C;cmdline_url=make%%20test\007'
    printf 'running 214 tests\n'
    printf 'test parser::rejects_empty ... \033[1;31mFAILED\033[0m\n'
    printf 'test parser::keeps_order ... \033[1;31mFAILED\033[0m\n'
    printf '\n\033[1;31merror\033[0m: 2 tests failed\n'
    printf '\033]133;D;2\007'
    ;;
esac
exec sleep 86400
