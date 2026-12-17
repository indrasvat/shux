#!/usr/bin/env bash
# The attention screen's lens-gate goldens: two fixture daemons ("api", "hub")
# with five panes that need you, failed or finished, then `shux lens gate` on
# every scenario in .shux/fixtures/lens-gate/attention. Fixed paths under
# /tmp/shux-attn-gate keep each scenario's run identity the same on every
# machine. UPDATE=1 blesses changed frames. Every daemon it starts is stopped.
#
# usage: scripts/attention-gate.sh <shux-binary>
set -euo pipefail

bin=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
repo=$(cd "$(dirname "$0")/.." && pwd)
fixtures=$repo/.shux/fixtures/lens-gate/attention
root=${ATTN_GATE_ROOT:-/tmp/shux-attn-gate}

step() { printf '\033[1;36m▶ %s\033[0m\n' "$*"; }
fail() { printf '\033[1;31m✗ %s\033[0m\n' "$*" >&2; exit 1; }
on() { XDG_RUNTIME_DIR=$root/shux$1 "$root/bin/shux" "${@:2}"; }

stop_all() {
  local d pid
  for d in api hub gate; do
    [ -d "$root/shux$d" ] || continue
    pid=$(cat "$root/shux$d/shux/shux.pid" 2>/dev/null || true)
    # The caller's binary: one found under $root may not be ours.
    XDG_RUNTIME_DIR=$root/shux$d "$bin" daemon stop >/dev/null 2>&1 || true
    # `daemon stop` returns once asked; give the process a bounded time to go.
    for _ in $(seq 50); do
      { [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; } && break
      sleep 0.1
    done
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      printf '\033[1;31m✗ daemon %s (pid %s) survived daemon stop\033[0m\n' "$d" "$pid" >&2
      return 1
    fi
  done
}

[ -x "$bin" ] || fail "no shux binary at $1"
# A fixed path in a shared /tmp: someone else may have made it first.
if [ -L "$root" ]; then fail "$root is a symlink; remove it"; fi
if [ -e "$root" ]; then
  owner=$(stat -f %u "$root" 2>/dev/null || stat -c %u "$root")
  [ "$owner" = "$(id -u)" ] || fail "$root belongs to uid $owner, not you; remove it"
  stop_all
  rm -r -- "$root"
fi
mkdir -m 700 "$root"
trap 'stop_all' EXIT

step "fixture under $root"
mkdir -p "$root/bin" "$root/registry" "$root/gatereg" "$root/state" "$root/config-default"
chmod 700 "$root" "$root/registry" "$root/gatereg"
cp "$bin" "$root/bin/shux"
cp "$fixtures/pane.sh" "$fixtures/serve" "$root/bin/"
for c in maxed malformed; do
  mkdir -p "$root/config-$c/shux"
  cp "$fixtures/configs/$c.toml" "$root/config-$c/shux/config.toml"
done
XDG_CONFIG_HOME=$root/config-init "$root/bin/shux" config init >/dev/null

export SHUX_REGISTRY_DIR=$root/registry XDG_STATE_HOME=$root/state
export XDG_CONFIG_HOME=$root/config-default PATH=$root/bin:/usr/bin:/bin
unset SHUX SHUX_SOCKET
for d in api hub gate; do mkdir -p "$root/shux$d" && chmod 700 "$root/shux$d"; done

step "api: agent (permission), tests (failed command), server (crashed)"
on api session create api -d -- bash "$root/bin/pane.sh" permission >/dev/null
on api window rename -s api -w 1 -n agent >/dev/null
on api window create -s api -n tests -- bash "$root/bin/pane.sh" failed >/dev/null
on api window create -s api -n server -- serve >/dev/null
step "hub: agent (question), review (done)"
on hub session create hub -d -- bash "$root/bin/pane.sh" question >/dev/null
on hub window rename -s hub -w 1 -n agent >/dev/null
on hub window create -s hub -n review -- bash "$root/bin/pane.sh" "done" >/dev/null

step "wait for all five rows"
rows=0
for _ in $(seq 100); do
  rows=$("$root/bin/shux" --format json attention | jq '.rows | length')
  [ "$rows" = 5 ] && break
  # A bounded poll of the daemons' own state.
  sleep 0.1
done
[ "$rows" = 5 ] || fail "the fixture shows $rows rows, not 5"

update=()
[ "${UPDATE:-0}" = 1 ] && update=(--update --reason "${UPDATE_REASON:-attention screen goldens}")
status=0
for s in "$fixtures"/*.toml; do
  step "lens gate $(basename "$s")"
  if ! XDG_RUNTIME_DIR=$root/shuxgate SHUX_REGISTRY_DIR=$root/gatereg "$root/bin/shux" lens gate "$s" ${update[@]+"${update[@]}"}; then
    status=1
    printf '\033[1;31m✗ %s\033[0m\n' "$(basename "$s")"
  fi
done
if [ "$status" -ne 0 ]; then fail "attention gate failed"; fi
printf '\033[1;32m✓ attention gate: every scenario matches its goldens\033[0m\n'
