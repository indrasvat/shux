#!/usr/bin/env bash
# attention-gate.sh starts in a fixed /tmp path that someone else may have
# created first. Prove it never runs a binary it finds there, and refuses a
# root that is a symlink.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
fails=0
ok() { printf '\033[32m  ✓ %s\033[0m\n' "$*"; }
bad() { printf '\033[31m  ✗ %s\033[0m\n' "$*" >&2; fails=$((fails + 1)); }

# The binary under test: fails at once, so the gate stops after its cleanup.
fake=$scratch/fake-shux
printf '#!/bin/sh\nexit 1\n' > "$fake"
chmod +x "$fake"

# A planted tree: a leftover-looking daemon dir and a binary that leaves a mark.
plant() {
  mkdir -p "$1/bin" "$1/shuxapi"
  printf '#!/bin/sh\ntouch %s\n' "$2" > "$1/bin/shux"
  chmod +x "$1/bin/shux"
}

marker=$scratch/ran-planted
plant "$scratch/root" "$marker"
ATTN_GATE_ROOT=$scratch/root bash "$here/attention-gate.sh" "$fake" >/dev/null 2>&1 || true
if [ -e "$marker" ]; then bad "ran the binary planted in an existing root"; else ok "a planted binary is never run"; fi

marker=$scratch/ran-via-link
plant "$scratch/elsewhere" "$marker"
ln -s "$scratch/elsewhere" "$scratch/link"
if ATTN_GATE_ROOT=$scratch/link bash "$here/attention-gate.sh" "$fake" >/dev/null 2>&1; then
  bad "accepted a root that is a symlink"
else
  ok "a symlinked root is refused"
fi
if [ -e "$marker" ]; then bad "ran the binary behind a symlinked root"; fi
if [ ! -e "$scratch/elsewhere/bin/shux" ]; then bad "removed files behind a symlinked root"; fi

if [ "$fails" -ne 0 ]; then
  printf '\033[1;31m✗ attention-gate self-test: %s failure(s)\033[0m\n' "$fails" >&2
  exit 1
fi
printf '\033[1;32m✓ attention-gate self-test passed\033[0m\n'
