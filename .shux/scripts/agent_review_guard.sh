#!/usr/bin/env bash
# Bound a reviewer and clean up the one process group this guard launches.
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "usage: .shux/scripts/agent_review_guard.sh <label> <timeout-seconds> <command> [args...]" >&2
  exit 2
fi

program="$(cat <<'PY'
import os
import signal
import subprocess
import sys
import time


def wait_until(pid: int, deadline: float) -> bool:
    while True:
        # Keep the leader's PID reserved until the last group signal.
        if os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT):
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        time.sleep(min(remaining, 0.05))


def signal_group(pgid: int, signum: int) -> None:
    try:
        os.killpg(pgid, signum)
    except ProcessLookupError:
        pass
    except PermissionError:
        # macOS may return EPERM once only the unreaped group leader remains.
        if not os.waitid(os.P_PID, pgid, os.WEXITED | os.WNOHANG | os.WNOWAIT) or live_group_members(pgid):
            raise


def live_group_members(pgid: int) -> list[str]:
    table = subprocess.check_output(["ps", "-axo", "pid=,pgid=,stat="], text=True)
    members = []
    for row in table.splitlines():
        pid, group, state = row.split()
        if int(group) == pgid and int(pid) != pgid and not state.startswith("Z"):
            members.append(pid)
    return members


def main() -> int:
    label, seconds, *command = sys.argv[1:]
    if not seconds.isascii() or not seconds.isdecimal() or int(seconds) == 0:
        print("agent review guard: timeout must be positive whole seconds", file=sys.stderr)
        return 2
    timeout = int(seconds)
    proc = subprocess.Popen(command, start_new_session=True)
    signal.signal(signal.SIGTERM, lambda sig, _frame: sys.exit(128 + sig))
    try:
        if not wait_until(proc.pid, time.monotonic() + timeout):
            signal_group(proc.pid, signal.SIGTERM)
            wait_until(proc.pid, time.monotonic() + 1.5)
            print(f"agent review guard: {label} timed out after {timeout}s", file=sys.stderr)
            return 124
        remaining = live_group_members(proc.pid)
        if remaining:
            print(f"agent review guard: {label} left processes in its group: {', '.join(remaining)}", file=sys.stderr)
            return 1
    finally:
        signal_group(proc.pid, signal.SIGKILL)
        proc.wait()
    assert proc.returncode is not None
    return proc.returncode if proc.returncode >= 0 else 128 - proc.returncode


if __name__ == "__main__":
    sys.exit(main())
PY
)"
exec python3 -c "${program}" "$@"
