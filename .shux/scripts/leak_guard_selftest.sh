#!/usr/bin/env bash
# Regression test for shux automation process hygiene.

set -euo pipefail

# shellcheck disable=SC2034  # consumed by lib/proc_scope.sh
# `pwd -P`: a daemon's argv is always the physical path (see lib/proc_scope.sh).
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
# shellcheck source=lib/proc_scope.sh disable=SC1091
. "$(dirname "${BASH_SOURCE[0]}")/lib/proc_scope.sh"

repo_root="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
source "${repo_root}/.shux/scripts/lib/shux_harness.sh"

shux_bin="${SHUX_BIN:-${repo_root}/target/release/shux}"
if [ ! -x "${shux_bin}" ]; then
  echo "missing shux binary: ${shux_bin}" >&2
  exit 2
fi

# Assert the guard cleaned up the daemon THIS self-test intentionally leaked.
#
# Attributable by construction: the self-test owns the runtime dir, so it checks that
# dir's pidfile and nothing else. It used to compare a machine-wide `pgrep -x shux`
# against a baseline and TERM+KILL anything new — which SIGKILLed a concurrent session's
# in-flight `shux lens gate` during task 085. A self-test must never be able to kill a
# process it did not create.
assert_leaked_daemon_reaped() {
  local runtime="$1" pidfile pid
  pidfile="${runtime}/shux/shux.pid"
  [ -f "${pidfile}" ] || return 0
  pid="$(cat "${pidfile}" 2>/dev/null || true)"
  case "${pid}" in ''|*[!0-9]*) return 0 ;; esac
  [ "${pid}" -gt 1 ] || return 0
  kill -0 "${pid}" >/dev/null 2>&1 || return 0
  echo "leak guard did not reap the daemon it reported: ${pid} (${runtime})" >&2
  ps -p "${pid}" -o pid=,ppid=,stat=,args= >&2 || true
  kill -TERM "${pid}" >/dev/null 2>&1 || true
  sleep 1
  kill -KILL "${pid}" >/dev/null 2>&1 || true
  exit 1
}

# The runtime dir this test's intentional leak will live in — owned here so the
# post-condition is attributable to exactly one daemon.
selftest_runtime="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak-guard-selftest.XXXXXX")"
# Its daemons run unwrapped, so they get a private state dir here: their saved
# workspaces and daemon-registry entries never land in the real one.
selftest_state="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak-guard-state.XXXXXX")"
export XDG_STATE_HOME="${selftest_state}"
# ONE exit path. The asserts below `exit 1` from inside the trap, which abandons the rest
# of a `;`-joined trap command — so the cleanup that used to trail them was skipped on
# exactly the failure paths the trap exists for, and every run leaked its temp dirs even
# when green. Each assert runs in a subshell (it kills what it reports either way, and
# keeps no state), so a failure is recorded instead of fatal and cleanup always runs.
# Everything a wedge case below creates, on every exit path: the stopped daemon,
# its pane tree's process groups, the subreaper, the bystander's session and the
# runtime dir. The case clears each variable once it has cleaned that part up.
cleanup_wedge() {
  local pid
  [ -z "${wedge_pid:-}" ] || kill -KILL "${wedge_pid}" >/dev/null 2>&1 || true
  for pid in ${wedge_tree:-}; do
    kill -KILL -- "-${pid}" >/dev/null 2>&1 || kill -KILL "${pid}" >/dev/null 2>&1 || true
  done
  [ -z "${holder:-}" ] || kill -KILL "${holder}" >/dev/null 2>&1 || true
  [ -z "${bystander_pid:-}" ] || kill -KILL -- "-${bystander_pid}" >/dev/null 2>&1 || true
  rm -rf "${wedge_runtime}"
}
on_exit() {
  local rc=0 fixture pid born
  [ -z "${wedge_runtime:-}" ] || cleanup_wedge
  [ -z "${baseline_runtime:-}" ] || stop_baseline_daemon
  if [ -n "${foreign_root:-}" ]; then
    stop_foreign_daemon
    for fixture in stopped live owned; do stop_daemon_at "${foreign_root}/${fixture}"; done
  fi
  if [ -n "${pty_runtime:-}" ]; then
    (assert_leaked_daemon_reaped "${pty_runtime}") || rc=1
    rm -rf "${pty_runtime}"
  fi
  (assert_leaked_daemon_reaped "${selftest_runtime}") || rc=1
  for fixture in env pty pty-child xvfb; do
    [ -s "${selftest_runtime}/${fixture}.pid" ] || continue
    IFS=$'\t' read -r pid born <"${selftest_runtime}/${fixture}.pid"
    if is_process "${pid}" "${born}" && ! pid_is_gone "${pid}"; then
      echo "leak guard self-test left its ${fixture} fixture running: ${pid}" >&2
      terminate_pids "${pid}"
      rc=1
    fi
  done
  rm -rf "${selftest_runtime}" "${selftest_state}"
  [ -z "${fake_home:-}" ] || rm -rf "${fake_home}"
  [ -z "${baseline_runtime:-}" ] || rm -rf "${baseline_runtime}"
  [ -z "${foreign_root:-}" ] || rm -rf "${foreign_root}"
  [ "${rc}" -eq 0 ] || exit 1
}
trap on_exit EXIT

set +e
SHUX_HARNESS_TIMEOUT_IMPL=bash shux_harness_timeout 1s bash -lc 'sleep 30'
timeout_status=$?
set -e
if [ "${timeout_status}" -ne 124 ]; then
  echo "expected Bash timeout fallback to return 124, got ${timeout_status}" >&2
  exit 1
fi

set +e
.shux/scripts/no_leak_guard.sh bash -lc "
  set -euo pipefail
  env -u SHUX_SOCKET XDG_RUNTIME_DIR=\"${selftest_runtime}\" \"${shux_bin}\" --format json \
    session create leak-guard-selftest-\$\$ -d -- sh -lc 'sleep 60' >/dev/null
"
guard_status=$?
set -e

if [ "${guard_status}" -eq 0 ]; then
  echo "no_leak_guard did not fail for an intentionally leaked daemon" >&2
  exit 1
fi

assert_leaked_daemon_reaped "${selftest_runtime}"

# A wrapped run gets its own XDG_STATE_HOME, gone afterwards (issue #329).
fake_home="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak-guard-home.XXXXXX")"
# shellcheck disable=SC2016  # the wrapped shell expands these, inside the guard's environment
seen_state="$(env -u XDG_STATE_HOME HOME="${fake_home}" .shux/scripts/no_leak_guard.sh \
  bash -c 'test -d "$XDG_STATE_HOME" && printf %s "$XDG_STATE_HOME"')"
if [ -z "${seen_state}" ] || [ -e "${seen_state}" ]; then
  echo "no_leak_guard did not give the run a private XDG_STATE_HOME it then removed (${seen_state:-none})" >&2
  rm -rf "${fake_home}"
  exit 1
fi
orphan_fixture() {
  local kind="$1" program="${2:-}" report status=0 pid
  report="$(.shux/scripts/no_leak_guard.sh python3 - "${kind}" "${program}" \
    "${selftest_runtime}/${kind}.pid" "${pty_runtime:-}" 2>&1 <<'ORPHAN'
from contextlib import closing
import os
from pathlib import Path
import select
import signal
import subprocess
import sys

kind, program, pidfile, pty_runtime = sys.argv[1:]

def record_pid(pid, target=pidfile):
    born = subprocess.check_output(["bash", "-c", '. .shux/scripts/lib/proc_scope.sh; start_time "$1"',
                                    "bash", str(pid)], text=True).rstrip("\n")
    assert born
    Path(target).write_text(f"{pid}\t{born}\n")


if kind != "pty":
    if kind == "env":
        argv = [sys.executable, "-c", "import signal; signal.pause()"]
    else:
        hold = Path(pidfile).with_suffix(".hold")
        os.mkfifo(hold)
        argv = [program, str(hold)]
    child = subprocess.Popen(
        argv,
        cwd=None if kind == "env" else os.environ["SHUX_LEAK_GUARD_DIR"],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    record_pid(child.pid)
else:
    runtime = Path(pty_runtime)
    env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime))
    env.pop("SHUX_SOCKET", None)
    ready = runtime / "pane-ready"
    hold = runtime / "pane-hold"
    os.mkfifo(ready)
    os.mkfifo(hold)
    with os.fdopen(os.open(ready, os.O_RDONLY | os.O_NONBLOCK)) as event:
        subprocess.run([program, "session", "create", "orphan-pty", "-d", "--",
                        "/usr/bin/env", "-u", "SHUX_LEAK_GUARD_DIR", "/bin/sh", "-c",
                        'trap "" HUP TERM; (read -r hold < "$2") & echo "$$ $!" > "$1"; read -r hold < "$2"',
                        "sh", str(ready), str(hold)],
                       env=env, stdout=subprocess.DEVNULL, timeout=15, check=True)
        assert select.select([event], [], [], 10)[0], "pane never reported its PID"
        pane, child = map(int, event.readline().split())
        record_pid(pane)
        record_pid(child, Path(pidfile).with_name("pty-child.pid"))
    daemon = int((runtime / "shux/shux.pid").read_text())
    # Wait on the kernel exit event before the guard looks for the reparented pane.
    if hasattr(select, "kqueue"):
        with closing(select.kqueue()) as queue:
            queue.control([select.kevent(daemon, filter=select.KQ_FILTER_PROC,
                                         flags=select.KQ_EV_ADD, fflags=select.KQ_NOTE_EXIT)], 0)
            os.kill(daemon, signal.SIGKILL)
            assert queue.control(None, 1, 10), "fixture daemon did not exit"
    else:
        fd = os.pidfd_open(daemon)
        os.kill(daemon, signal.SIGKILL)
        assert select.select([fd], [], [], 10)[0], "fixture daemon did not exit"
        os.close(fd)
    (runtime / "shux/shux.pid").unlink(missing_ok=True)
ORPHAN
  )" || status=$?
  pid="$(cut -f1 "${selftest_runtime}/${kind}.pid" 2>/dev/null || true)"
  if [ "${status}" -ne 1 ] || [ -z "${pid}" ] ||
    ! grep -Eq "orphan automation process\(es\):(.* )?${pid}( |$)" <<<"${report}"; then
    echo "no_leak_guard did not report its ${kind} fixture (pid ${pid:-missing}, status ${status}):" >&2
    echo "${report}" >&2
    exit 1
  fi
  if [ "${kind}" = pty ]; then
    pid="$(cut -f1 "${selftest_runtime}/pty-child.pid")"
    if ! grep -Eq "orphan automation process\(es\):(.* )?${pid}( |$)" <<<"${report}"; then
      echo "no_leak_guard did not report the orphaned pane descendant ${pid}:" >&2
      echo "${report}" >&2
      exit 1
    fi
  fi
}

orphan_fixture env
pty_runtime="$(mktemp -d /tmp/shux-lpty.XXXXXX)"
orphan_fixture pty "${shux_bin}"

# An orphaned X server or GUI terminal — the shapes the issue #175 rig owns.
#
# Before `Xvfb`/`kitty` were added to the orphan allowlist this was a silent
# hole: measured, a leaked Xvfb with its cwd inside this repo and no controlling
# tty matched neither branch of `orphan_candidate_pids`, so the guard reported
# success while the server ran on, holding its display number for good.
#
# The fixture is `bash` blocked on a FIFO, exec'd through a symlink named `Xvfb`
# (not `cat`: in uutils coreutils it is one program that looks itself up by name).
# `ps -o comm=` reports the exec'd path's basename, which is the whole of what the
# guard matches on, so the link exercises the real matching path — and this case
# then runs on a machine with no X server installed, which is most of them. Not a
# copy: macOS SIGKILLs a copied Apple platform binary at exec, so a copied
# binary died at once, left nothing behind, and this case failed on every Mac.
ln -s "$(command -v bash)" "${selftest_runtime}/Xvfb"
orphan_fixture xvfb "${selftest_runtime}/Xvfb"

# An orphan from an interrupted run belongs to the manual reaper. A second daemon
# is started from a path outside REPO_ROOT: the reaper's central
# safety claim is that it never selects one, and only asserting inclusion left dropping
# the scope filter entirely invisible. The reaper is only ever run with `--dry-run` —
# a self-test must never be able to kill a process it did not create — so this also has
# to prove `--dry-run` kills nothing, which nothing downstream would notice.
baseline_runtime="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak-guard-baseline.XXXXXX")"
foreign_root="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak-guard-foreign.XXXXXX")"

stop_daemon_at() {
  local runtime="$1" pid
  pid="$(cat "${runtime}/shux/shux.pid" 2>/dev/null || true)"
  case "${pid}" in '' | *[!0-9]*) return 0 ;; esac
  [ "${pid}" -gt 1 ] || return 0
  terminate_pids "${pid}"
  # A daemon that had to be SIGKILLed leaves its pidfile behind, and the pid is free to
  # be recycled the moment it dies. Drop the file so a later call cannot signal whatever
  # inherited the number — the rule lib/proc_scope.sh was written to record.
  rm -f "${runtime}/shux/shux.pid"
}
stop_baseline_daemon() { stop_daemon_at "${baseline_runtime}"; }
stop_foreign_daemon() { stop_daemon_at "${foreign_root}/run"; }

# Match a pid as a whole field, never as a substring: `ps` lines carry socket paths and
# `mktemp` suffixes full of digits, so `case $listing in *${pid}*` passes on the wrong
# process, and against a list of bare pids `456` matches `1456`.
names_pid() {
  local pid="$1" text="$2" fields
  fields="$(printf '%s\n' "${text}" | awk '{print $1}')"
  # shellcheck disable=SC2086  # deliberate split: these are pids
  pid_in_list "${pid}" ${fields}
}

env -u SHUX_SOCKET XDG_RUNTIME_DIR="${baseline_runtime}" "${shux_bin}" --format json \
  session create leak-guard-baseline-$$ -d -- sh -lc 'sleep 60' >/dev/null
baseline_pid="$(cat "${baseline_runtime}/shux/shux.pid")"

mkdir -p "${foreign_root}/bin" "${foreign_root}/run"
cp "${shux_bin}" "${foreign_root}/bin/foreign-shux"
(cd "${foreign_root}" && env -u SHUX_SOCKET XDG_RUNTIME_DIR="${foreign_root}/run" \
  "${foreign_root}/bin/foreign-shux" --format json \
  session create leak-guard-foreign-$$ -d -- sh -lc 'sleep 60' >/dev/null)
foreign_pid="$(cat "${foreign_root}/run/shux/shux.pid")"

# An outside daemon may start and stop while the guard runs. The same deliberate
# write by a guarded daemon must still fail after the daemon has stopped.
env HOME="${fake_home}" python3 - "${foreign_root}" "${shux_bin}" <<'STOPPED'
import os
from pathlib import Path
import select
import subprocess
import sys

root = Path(sys.argv[1])
runtime = root / "stopped"
runtime.mkdir()
fixture_env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime))
for key in ("SHUX_SOCKET", "XDG_STATE_HOME", "SHUX_LEAK_GUARD_DIR"):
    fixture_env.pop(key, None)
shux = str(root / "bin/foreign-shux")
guard = [".shux/scripts/no_leak_guard.sh"]
start = [shux, "session", "create", "stopped", "-d", "--", "sleep", "60"]
stop = [shux, "daemon", "stop"]
servers = Path(os.environ["HOME"]) / ".local/state/shux/servers"
live_runtime = root / "live"
live_runtime.mkdir()
live_env = dict(fixture_env, XDG_RUNTIME_DIR=str(live_runtime), XDG_STATE_HOME=str(root / "live-state"))
live_shux = sys.argv[2]

# The ready line comes from inside the guard, before either saved workspace exists.
with subprocess.Popen(guard + ["sh", "-c", "echo ready; read -r done"],
                      env=fixture_env, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as check:
    live_started = False
    try:
        if not select.select([check.stdout], [], [], 10)[0] or check.stdout.readline() != b"ready\n":
            raise RuntimeError("guarded command did not signal readiness")
        subprocess.run(start, env=fixture_env, check=True, timeout=15, stdout=subprocess.DEVNULL)
        subprocess.run(stop, env=fixture_env, check=True, timeout=15)
        assert list(servers.glob("*/workspace.json")), "stopped daemon did not leave a workspace"
        subprocess.run([live_shux, *start[1:]], env=live_env, check=True, timeout=15, stdout=subprocess.DEVNULL)
        live_started = True
    finally:
        check.communicate(b"done\n", timeout=15)
        if live_started:
            subprocess.run([live_shux, "daemon", "stop"], env=live_env, check=True, timeout=15)
    if check.returncode:
        raise RuntimeError(f"guard blamed an unrelated stopped daemon (status {check.returncode})")

runtime = root / "owned"
runtime.mkdir()
fixture_env["XDG_RUNTIME_DIR"] = str(runtime)
owned = subprocess.run(
    guard + ["sh", "-c", 'unset XDG_STATE_HOME; "$@" && "$1" daemon stop', "sh"] + start,
    env=fixture_env, stderr=subprocess.PIPE, text=True, timeout=30,
)
if owned.returncode != 1 or "command wrote a workspace into the real state directory" not in owned.stderr:
    raise RuntimeError(f"guard missed its own stopped daemon (status {owned.returncode}): {owned.stderr}")
print("leak guard attributed only the guarded daemon's saved workspace")
STOPPED

.shux/scripts/no_leak_guard.sh true

# A CLIENT that merely mentions `__daemon` is not a daemon. It was one while the match
# was a substring of the whole argv, which made it exempt here and a kill target there.
env -u SHUX_SOCKET XDG_RUNTIME_DIR="${baseline_runtime}" "${shux_bin}" \
  events watch --filter 'pane.__daemonx' >/dev/null 2>&1 &
client_pid=$!
sleep 1
if names_pid "${client_pid}" "$(shux_daemon_pids)"; then
  echo "a shux client with __daemon in its argv was classified as a daemon (${client_pid})" >&2
  describe_pid "${client_pid}" >&2
  kill -KILL "${client_pid}" >/dev/null 2>&1 || true
  exit 1
fi
kill -TERM "${client_pid}" >/dev/null 2>&1 || true
wait "${client_pid}" 2>/dev/null || true

reap_listing="$(.shux/scripts/reap_daemons.sh --dry-run)"
if ! names_pid "${baseline_pid}" "${reap_listing}"; then
  echo "reap_daemons.sh did not select the already-running daemon ${baseline_pid}" >&2
  echo "${reap_listing}" >&2
  exit 1
fi
if names_pid "${foreign_pid}" "${reap_listing}"; then
  echo "reap_daemons.sh selected a daemon outside this checkout (${foreign_pid})" >&2
  echo "${reap_listing}" >&2
  exit 1
fi
for pid in "${baseline_pid}" "${foreign_pid}"; do
  if pid_is_gone "${pid}"; then
    echo "reap_daemons.sh --dry-run stopped daemon ${pid}" >&2
    exit 1
  fi
done

# Reached through a symlink the scoping must still hold: the daemon's argv is the
# physical path, so a logical REPO_ROOT matched nothing and the reaper reported — out
# loud — that no daemons of this checkout were running.
symlinked_root="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak-guard-link.XXXXXX")/link"
ln -sfn "${REPO_ROOT}" "${symlinked_root}"
symlinked_listing="$(cd "${symlinked_root}" && .shux/scripts/reap_daemons.sh --dry-run)"
rm -rf "$(dirname "${symlinked_root}")"
if ! names_pid "${baseline_pid}" "${symlinked_listing}"; then
  echo "reap_daemons.sh missed daemon ${baseline_pid} when reached through a symlink" >&2
  echo "${symlinked_listing}" >&2
  exit 1
fi

# A closed diagnostic stream must preserve the wrapped command's exit status.
guard_marker="$(mktemp "${TMPDIR:-/tmp}/shux-leak-guard-marker.XXXXXX")"
rm -f "${guard_marker}"
set +e
.shux/scripts/no_leak_guard.sh sh -c "touch '${guard_marker}'; exit 7" 2>&-
closed_stderr_status=$?
set -e
if [ "${closed_stderr_status}" -ne 7 ] || [ ! -f "${guard_marker}" ]; then
  echo "no_leak_guard with stderr closed: status ${closed_stderr_status} (want 7), command ran: $([ -f "${guard_marker}" ] && echo yes || echo no)" >&2
  rm -f "${guard_marker}"
  exit 1
fi
rm -f "${guard_marker}"

# Assert with the guard's own instrument, not `kill -0`: an orphan reparented to a
# non-reaping init stays a zombie for a while, and `kill -0` cannot tell that from a
# running daemon.
stop_baseline_daemon
if names_pid "${baseline_pid}" "$(shux_daemon_pids)"; then
  echo "leak guard self-test could not stop its own baseline daemon ${baseline_pid}" >&2
  describe_pid "${baseline_pid}" >&2
  exit 1
fi
stop_foreign_daemon

# Every descendant of a pid (mirrors reap_daemons.sh, which this must not trust).
tree_pids() {
  local pid
  for pid in $(ps -axo pid=,ppid= | awk -v p="$1" '$2 == p { print $1 }'); do
    printf '%s\n' "${pid}"
    tree_pids "${pid}"
  done
}

# One wedged daemon, reaped for real.
#
# The pane's shell backgrounds a `sleep` that ignores SIGHUP before it execs, so a
# daemon's SIGKILL strands a grandchild that outlives the pane's own shell. With
# `subreaper`, the daemon is started below a child subreaper, as under `systemd --user`
# on a desktop: its orphans are adopted by that, not by init, and nothing reaps them.
# With `forking`, the pane keeps forking children that ignore HUP and TERM, so some are
# born after the reaper's first walk of the tree. With `handoff`, a pane process waits
# for the daemon to die, then forks a child and exits: the child's parent is gone and
# no lineage leads back to the daemon unless the tree was frozen before the kill.
reap_wedged_daemon() {
  local mode="$1" wedge_runtime wedge_pid wedge_tree="" bystander_needle
  local bystander_pid="" wedge_reap_status bystander_alive pid holder="" ready
  wedge_runtime="$(mktemp -d "${TMPDIR:-/tmp}/shux-leak-guard-wedge.XXXXXX")"
  wedge_runtime="$(cd "${wedge_runtime}" && pwd -P)"
  # Give the real reaper a checkout containing only this fixture's binary.
  local scripts="${wedge_runtime}/.shux/scripts"
  mkdir -p "${scripts}/lib" "${wedge_runtime}/bin"
  cp .shux/scripts/reap_daemons.sh "${scripts}/"
  cp .shux/scripts/lib/proc_scope.sh "${scripts}/lib/"
  cp "${shux_bin}" "${wedge_runtime}/bin/shux"
  wedge_pid=""
  # Every early exit goes through here, so a failed setup leaks nothing.
  abort_wedge() {
    echo "leak guard self-test: $1" >&2
    local victim
    for victim in ${wedge_pid:+$(tree_pids "${wedge_pid}")} ${wedge_pid} ${holder}; do
      kill -KILL "${victim}" >/dev/null 2>&1 || true
    done
    [ -z "${holder}" ] || wait "${holder}" 2>/dev/null || true
    wedge_pid="" holder=""
    rm -rf "${wedge_runtime}"
    exit 1
  }
  bystander_needle="leak-guard-bystander-$$"
  local pane="trap '' HUP; sleep 401 & exec sleep 400"
  # Unique to this run, so the survivor scan below cannot count another suite's sleeps.
  local fork_needle="7$$"
  [ "${mode}" != forking ] ||
    pane="trap '' HUP TERM; while :; do sleep ${fork_needle} & sleep 0.05; done"
  if [ "${mode}" = handoff ]; then
    # `read` is a builtin, so the daemon's death is seen before a reaper's next step.
    cat >"${wedge_runtime}/handoff.sh" <<HANDOFF
trap '' HUP TERM
while read -r _ _ state _ </proc/\$1/stat 2>/dev/null && [ "\${state}" != Z ]; do sleep 0.01; done
sleep ${fork_needle} &
HANDOFF
    pane="trap '' HUP TERM; sh '${wedge_runtime}/handoff.sh' \$PPID & exec sleep 400"
  fi
  set -- env -u SHUX_SOCKET XDG_RUNTIME_DIR="${wedge_runtime}" "${wedge_runtime}/bin/shux" --format json \
    session create leak-guard-wedge-$$ -d -- sh -c "${pane}"
  if [ "${mode}" = subreaper ]; then
    ready="${wedge_runtime}/subreaper-ready"
    python3 -c '
import ctypes, subprocess, sys, time
assert ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0
subprocess.run(sys.argv[2:], check=True, stdout=subprocess.DEVNULL)
open(sys.argv[1], "w").close()
time.sleep(600)
' "${ready}" "$@" &
    holder=$!
    for _ in $(seq 100); do
      [ -e "${ready}" ] && break
      sleep 0.1
    done
    if [ ! -e "${ready}" ]; then
      wedge_pid="$(cat "${wedge_runtime}/shux/shux.pid" 2>/dev/null || true)"
      abort_wedge "the subreaper ${holder} never reported its session created"
    fi
  else
    "$@" >/dev/null || {
      wedge_pid="$(cat "${wedge_runtime}/shux/shux.pid" 2>/dev/null || true)"
      abort_wedge "could not create the wedged daemon's session"
    }
  fi
  wedge_pid="$(cat "${wedge_runtime}/shux/shux.pid" 2>/dev/null || true)"
  [ -n "${wedge_pid}" ] || abort_wedge "the wedged daemon wrote no pidfile"
  if [ -n "${holder}" ] && [ "$(ps -p "${wedge_pid}" -o ppid= | tr -d '[:space:]')" != "${holder}" ]; then
    abort_wedge "daemon ${wedge_pid} is not below the subreaper ${holder}"
  fi
  # The backgrounded sleep is forked after the session is created; wait for it.
  for _ in $(seq 50); do
    wedge_tree="$(tree_pids "${wedge_pid}")"
    [ "$(printf '%s\n' "${wedge_tree}" | grep -c .)" -ge 2 ] && break
    sleep 0.1
  done
  if [ "$(printf '%s\n' "${wedge_tree}" | grep -c .)" -lt 2 ]; then
    abort_wedge "wedged daemon ${wedge_pid} had no pane tree to strand"
  fi
  # Too wedged to service SIGTERM, so the reaper must escalate to SIGKILL — the only path
  # that strands pane children, because SIGKILL runs none of the daemon's teardown.
  kill -STOP "${wedge_pid}"
  # A process this checkout orphans DURING the reap window, owned by nobody the reap
  # touched. Attribution by "appeared between two snapshots" killed it.
  #
  # A new session leader, orphaned as soon as its launcher exits. python3 rather than
  # `setsid(1)`, which macOS does not ship — there the bystander was never created and
  # this case failed with an empty pid. Cleanup signals the whole session, so nothing
  # outlives this block.
  bystander_pid="$(python3 - "${bystander_needle}" <<'BYSTANDER'
import subprocess
import sys

p = subprocess.Popen(
    ["sh", "-c", "sleep 300; : " + sys.argv[1]],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    start_new_session=True,
    close_fds=True,
)
print(p.pid)
BYSTANDER
)"
  if [ -z "${bystander_pid}" ] || pid_is_gone "${bystander_pid}"; then
    echo "could not start the bystander process this case needs" >&2
    exit 1
  fi

  set +e
  "${scripts}/reap_daemons.sh"
  wedge_reap_status=$?
  set -e
  bystander_alive=1
  pid_is_gone "${bystander_pid}" && bystander_alive=0
  kill -KILL -- "-${bystander_pid}" >/dev/null 2>&1 || true
  bystander_pid=""
  pid_is_gone "${wedge_pid}" && wedge_pid=""
  # Checked before the subreaper exits, which would hand its orphans to init.
  local survivors=""
  for pid in ${wedge_tree}; do
    pid_is_gone "${pid}" || survivors="${survivors} ${pid}"
  done
  if [ "${mode}" = forking ] || [ "${mode}" = handoff ]; then
    # shellcheck disable=SC2009  # ps|grep is required by the process-hygiene rule
    for pid in $(ps -axo pid=,args= | grep -E "^ *[0-9]+ sleep ${fork_needle}\$" | awk '{ print $1 }'); do
      case " ${survivors} " in *" ${pid} "*) ;; *) pid_is_gone "${pid}" || survivors="${survivors} ${pid}" ;; esac
    done
  fi
  for pid in ${survivors}; do
    echo "reap_daemons.sh left the wedged daemon's pane process running (${pid})" >&2
    describe_pid "${pid}" >&2
    kill -KILL "${pid}" >/dev/null 2>&1 || true
  done
  if [ -n "${holder}" ]; then
    kill -TERM "${holder}" >/dev/null 2>&1 || true
    wait "${holder}" 2>/dev/null || true
  fi
  wedge_tree="" holder=""
  [ -z "${survivors}" ] || exit 1

  if [ "${wedge_reap_status}" -ne 0 ]; then
    echo "reap_daemons.sh failed on a wedged daemon (status ${wedge_reap_status})" >&2
    exit 1
  fi
  if [ "${bystander_alive}" -ne 1 ]; then
    echo "reap_daemons.sh killed a process it did not strand" >&2
    exit 1
  fi
  rm -rf "${wedge_runtime}"
  wedge_runtime=""
}

reap_wedged_daemon plain
reap_wedged_daemon forking
# PR_SET_CHILD_SUBREAPER is Linux-only, and `handoff` watches /proc.
if [ "$(uname -s)" = "Linux" ]; then
  reap_wedged_daemon subreaper
  reap_wedged_daemon handoff
fi

# Pid reuse between the reaper's steps, forced in a pid namespace it cannot leak out of.
.shux/scripts/reap_pid_reuse_selftest.sh

echo "shux leak guard self-test passed"
