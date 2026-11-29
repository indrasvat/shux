#!/usr/bin/env bash
# Assert agent-facing skill docs keep high-friction CLI/RPC shape gotchas explicit.
# Output paths live in each verb's --help, checked against real output by
# crates/shux/tests/cli_shape.rs; the skill must send agents there.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SKILL="$ROOT/skills/shux/SKILL.md"

fail=0
err() { printf '  \033[31m✗\033[0m %s\n' "$1"; fail=1; }
ok()  { printf '  \033[32m✓\033[0m %s\n' "$1"; }

[[ -f "$SKILL" ]] || { err "missing required file: ${SKILL#"$ROOT"/}"; exit 1; }

printf '\033[34m▶ skill doc drift\033[0m\n'

skill_text="$(tr '\n' ' ' < "$SKILL")"

if [[ "$skill_text" == *"shux <noun> <verb> --help"* ]] \
  && [[ "$skill_text" == *'"Output (--format json)"'* ]]; then
  ok "SKILL.md sends agents to --help's Output (--format json) section for output paths"
else
  err "SKILL.md must say output paths are in \`shux <noun> <verb> --help\` under \"Output (--format json)\""
fi

if [[ "$skill_text" == *"pane.snapshot"* ]] \
  && [[ "$skill_text" == *"-o frame.png"* ]] \
  && [[ "$skill_text" == *"omit \`--format json\`"* ]] \
  && [[ "$skill_text" == *"png_base64"* ]]; then
  ok "SKILL.md documents pane snapshot -o JSON stdout behavior"
else
  err "SKILL.md must document that \`pane snapshot -o\` plus JSON still prints the full result including \`png_base64\`"
fi

echo
if [[ $fail -eq 0 ]]; then
  printf '\033[32m✓ skill docs match shipped CLI gotchas\033[0m\n'
else
  printf '\033[31m✗ skill doc drift detected\033[0m\n'
fi
exit $fail
