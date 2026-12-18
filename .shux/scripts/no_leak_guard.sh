#!/usr/bin/env bash
# Fail if the wrapped command leaves a daemon, an orphaned automation child,
# or a workspace in the default state directory.
set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: .shux/scripts/no_leak_guard.sh <command> [args...]" >&2
  exit 2
fi

# shellcheck source=lib/proc_scope.sh disable=SC1091
. "$(dirname "${BASH_SOURCE[0]}")/lib/proc_scope.sh"

run_dir="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak.XXXXXX")"
trap 'rm -rf -- "${run_dir}"' EXIT
run_dir="$(cd "${run_dir}" && pwd -P)"
export SHUX_LEAK_GUARD_DIR="${run_dir}"
export SHUX_LEAK_GUARD_PROTECTED_STATE="${HOME:-}/.local/state/shux"
marker="${run_dir}/pane-owner"
: >"${marker}"
if [ -z "${XDG_STATE_HOME:-}" ]; then
  export XDG_STATE_HOME="${run_dir}/state"
  mkdir "${XDG_STATE_HOME}"
fi

owned_by_run() {
  local pid="$1" field args cwd fd
  if [ -r "/proc/${pid}/environ" ]; then
    while IFS= read -r -d '' field; do
      [ "${field}" != "SHUX_LEAK_GUARD_DIR=${run_dir}" ] || return 0
    done 2>/dev/null <"/proc/${pid}/environ"
    for fd in /proc/"${pid}"/fd/*; do
      [ "$(readlink "${fd}" 2>/dev/null)" != "${marker}" ] || return 0
    done
  else
    args="$(ps -Eww -p "${pid}" -o args= 2>/dev/null)" || return 1
    case " ${args} " in *" SHUX_LEAK_GUARD_DIR=${run_dir} "*) return 0 ;; esac
    if lsof -nP -a -p "${pid}" -Fn "${marker}" 2>/dev/null | grep -Fx "n${marker}" >/dev/null; then
      return 0
    fi
  fi
  # macOS hides the environment of protected system executables. A fixture
  # launched in this private directory still carries the run's identity in its cwd.
  cwd="$(pid_cwd "${pid}")"
  case "${cwd}" in "${run_dir}"|"${run_dir}/"*) return 0 ;; esac
  return 1
}

run_daemon_candidates() {
  local pid args binary
  ps -axww -o pid=,args= | while read -r pid args; do
    case "${args}" in
      /*" __daemon --socket "*)
        binary="${args%% __daemon --socket *}"
        if [ -x "${binary}" ] ||
          [ "$(ps -ww -p "${pid}" -o comm= 2>/dev/null)" = "${binary}" ] ||
          [ "$(readlink "/proc/${pid}/exe" 2>/dev/null)" = "${binary} (deleted)" ]; then
          printf '%s\n' "${pid}"
        fi
        ;;
    esac
  done
}

mac_owned_candidates() {
  local candidates="$1" pid args
  # Read the candidate environments and open files in batches. One lsof
  # per unrelated daemon can make a scan take minutes on a busy host.
  ps -Eww -p "${candidates}" -o pid=,args= 2>/dev/null | while read -r pid args; do
    case " ${args} " in *" SHUX_LEAK_GUARD_DIR=${run_dir} "*) printf '%s\n' "${pid}" ;; esac
  done || true
  { lsof -nP -a -p "${candidates}" -Fpn -- "${marker}" 2>/dev/null || true; } |
    awk -v marker="${marker}" '/^p/ {pid = substr($0, 2)} substr($0, 2) == marker && /^n/ {print pid}'
  { lsof -nP -a -p "${candidates}" -d cwd -Fpn 2>/dev/null || true; } |
    awk -v root="${run_dir}" '
      /^p/ {pid = substr($0, 2)}
      /^n/ {path = substr($0, 2); if (path == root || index(path, root "/") == 1) print pid}
    '
}

reap_run_leaks() {
  local kind="$1" candidates="$2" pid csv
  local eligible=() pids=()
  while read -r pid; do
    case " ${reaped} " in *" ${pid} "*) continue ;; esac
    if [ -n "${pid}" ]; then eligible+=("${pid}"); fi
  done <<<"${candidates}"
  [ "${#eligible[@]}" -gt 0 ] || return 0
  if [ "$(uname -s)" = Darwin ]; then
    csv="$(IFS=,; printf '%s' "${eligible[*]}")"
    while read -r pid; do
      if [ -n "${pid}" ]; then pids+=("${pid}"); fi
    done < <(mac_owned_candidates "${csv}" | awk '/^[0-9]+$/ && !seen[$0]++')
  else
    for pid in "${eligible[@]}"; do
      if owned_by_run "${pid}"; then pids+=("${pid}"); fi
    done
  fi
  if [ "${#pids[@]}" -gt 0 ]; then
    echo "shux leak guard: command left ${kind} process(es): ${pids[*]}" >&2 || true
    for pid in "${pids[@]}"; do describe_pid "${pid}" >&2 || true; done
    terminate_pids --if owned_by_run "${pids[@]}"
    reaped="${reaped} ${pids[*]}"
    cmd_status=1
  fi
}

signal_status=0
trap 'signal_status=129' HUP
trap 'signal_status=130' INT
trap 'signal_status=143' TERM
cmd_status=0
"$@" || cmd_status=$?
if [ "${signal_status}" -ne 0 ]; then
  cmd_status=${signal_status}
fi

if [ -s "${run_dir}/escaped-workspaces" ]; then
  while IFS= read -r workspace; do
    echo "shux leak guard: command wrote a workspace into the real state directory: ${workspace}" >&2 || true
  done <"${run_dir}/escaped-workspaces"
  cmd_status=1
fi

reaped=""
daemons="$(run_daemon_candidates)"
reap_run_leaks "shux daemon" "${daemons}"
# Reaping a pane can itself orphan a descendant. Look again whenever a pass
# found another owned process and leave already-handled PIDs alone.
while :; do
  before="${reaped}"
  orphans="$(orphan_candidate_pids)"
  reap_run_leaks "orphan automation" "${orphans}"
  [ "${before}" != "${reaped}" ] || break
done
exit "${cmd_status}"
