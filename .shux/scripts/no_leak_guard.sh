#!/usr/bin/env bash
# Run a command and hard-fail if it leaves behind any new `shux` process or
# orphaned automation child process. The orphan check protects the macOS PTY
# pool and catches detached test fixtures without sweeping up unrelated OS
# workers that may appear during a run.
#
# This protects automation from leaking daemons while avoiding destructive
# broad cleanup: PIDs that existed before the command are never killed.

set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: .shux/scripts/no_leak_guard.sh <command> [args...]" >&2
  exit 2
fi

# shellcheck disable=SC2034  # consumed by lib/proc_scope.sh
# `pwd -P`: a daemon's argv is always the physical path (see lib/proc_scope.sh).
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
# Process scoping lives in ONE place — see the header of proc_scope.sh for why.
# shellcheck source=lib/proc_scope.sh disable=SC1091
. "$(dirname "${BASH_SOURCE[0]}")/lib/proc_scope.sh"

shux_pids() { shux_daemon_pids; }

# shellcheck disable=SC2207  # mapfile is bash 4+; macOS ships bash 3.2
baseline_shux=($(shux_pids))
# shellcheck disable=SC2207  # mapfile is bash 4+; macOS ships bash 3.2
baseline_orphans=($(orphan_candidate_pids))

# Pre-existing daemons stay exempt — a guard must never blame a command for, or kill,
# a process it did not start, and a concurrent session in this checkout is entitled to
# its daemon. But exempt was also SILENT, so a daemon orphaned by an interrupted run
# was invisible to every later invocation and accumulated forever: four of them sat in
# `ps` through a full green `make check` (issue #179). Say they are there.
#
# The warning is advisory, so a failed write must never stop the wrapped command from
# running. Under `set -e` it did: with stderr closed or full the guard aborted before
# `"$@"` and exited 1 — its own "leaked daemon" status, for a run that executed nothing —
# and through a pipe someone closed early it died of SIGPIPE. A subshell keeps both
# inside: the signal lands on the child, and `|| true` absorbs the status.
if [ "${#baseline_shux[@]}" -gt 0 ]; then
  (
    echo "⚠ shux leak guard: ${#baseline_shux[@]} shux daemon(s) from this checkout were already"
    echo "  running before this command, so they are EXEMPT from the check below:"
    for pid in "${baseline_shux[@]}"; do
      describe_pid "${pid}"
    done
    echo "  If no session of yours is using them, \`make reap\` stops them."
  ) >&2 || true
fi

# A daemon saves its workspace under $XDG_STATE_HOME (issue #329). A wrapped
# run gets a private one, so test daemons never write into the real one or
# restore each other's leftovers across runs. A server directory appearing in
# the real one is a leak like any other.
real_servers="${HOME:-/nonexistent}/.local/state/shux/servers"
list_servers() { find "${real_servers}" -mindepth 1 -maxdepth 1 2>/dev/null | sort || true; }
owned_by_foreign_daemon() {
  local dir="$1" pid socket args binary endpoint parent
  pid="$(cat "${dir}/owner" 2>/dev/null)" || return 1
  case "${pid}" in ''|*[!0-9]*) return 1 ;; esac
  socket="$(jq -er '.socket | strings | select(startswith("/"))' "${dir}/workspace.json" 2>/dev/null)" || return 1
  args="$(ps -ww -p "${pid}" -o args= 2>/dev/null)" || return 1
  binary="${args%% __daemon --socket *}"
  [ "${binary}" != "${args}" ] || return 1
  # A developer build may be installed under another name. Match the daemon
  # entry point and its recorded socket rather than the executable basename.
  case "${binary}" in /*) ;; *) return 1 ;; esac
  ! path_in_checkout "${binary}" || return 1
  endpoint="${args#"${binary} __daemon --socket "}"
  case "${endpoint}" in /*) ;; *) return 1 ;; esac
  # The Unix socket length limit can force argv to use a shorter symlink spelling.
  parent="$(cd -- "${endpoint%/*}/" 2>/dev/null && pwd -P)" || return 1
  [ "${parent%/}/${endpoint##*/}" = "${socket}" ]
}
servers_before="$(list_servers)"
private_state=""
if [ -z "${XDG_STATE_HOME:-}" ]; then
  private_state="$(mktemp -d "${TMPDIR:-/tmp}/shux-state.XXXXXX")"
  export XDG_STATE_HOME="${private_state}"
  trap 'rm -rf "${private_state}"' EXIT
fi

signal_status=0
trap 'signal_status=129' HUP
trap 'signal_status=130' INT
trap 'signal_status=143' TERM
set +e
"$@"
cmd_status=$?
set -e
if [ "$signal_status" -ne 0 ]; then
  cmd_status=$signal_status
fi

while IFS= read -r dir; do
  [ -n "${dir}" ] || continue
  if owned_by_foreign_daemon "${dir}"; then
    continue
  fi
  echo "shux leak guard: command wrote a workspace into the real state directory: ${dir}" >&2
  cmd_status=1
done < <(comm -13 <(printf '%s\n' "${servers_before}") <(list_servers))

# shellcheck disable=SC2207  # mapfile is bash 4+; macOS ships bash 3.2
after_shux=($(shux_pids))
new_shux_pids=()
set +u
for pid in "${after_shux[@]}"; do
  [ -n "${pid}" ] || continue
  if ! pid_in_list "${pid}" "${baseline_shux[@]:-}"; then
    new_shux_pids+=("${pid}")
  fi
done
set -u

if [ "${#new_shux_pids[@]}" -gt 0 ]; then
  echo "shux leak guard: command left new shux process(es): ${new_shux_pids[*]}" >&2
  for pid in "${new_shux_pids[@]}"; do
    describe_pid "${pid}" >&2
  done
  terminate_pids "${new_shux_pids[@]}"
fi

# Re-scan after daemon cleanup: killing a daemon must not strand pane commands.
# shellcheck disable=SC2207  # mapfile is bash 4+; macOS ships bash 3.2
after_orphans=($(orphan_candidate_pids))
new_orphan_pids=()
set +u
for pid in "${after_orphans[@]}"; do
  [ -n "${pid}" ] || continue
  if ! pid_in_list "${pid}" "${baseline_orphans[@]:-}"; then
    new_orphan_pids+=("${pid}")
  fi
done
set -u

if [ "${#new_orphan_pids[@]}" -gt 0 ]; then
  echo "shux leak guard: command left new orphan automation process(es): ${new_orphan_pids[*]}" >&2
  for pid in "${new_orphan_pids[@]}"; do
    describe_pid "${pid}" >&2
  done
  terminate_pids "${new_orphan_pids[@]}"
fi

if [ "${#new_shux_pids[@]}" -gt 0 ] || [ "${#new_orphan_pids[@]}" -gt 0 ]; then
  exit 1
fi

exit "${cmd_status}"
