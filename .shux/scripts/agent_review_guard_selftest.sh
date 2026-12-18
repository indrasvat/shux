#!/usr/bin/env bash
set -euo pipefail

python3 - <<'PY'
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile


guard = os.environ.get("REVIEW_GUARD", ".shux/scripts/agent_review_guard.sh")


def timeout_kills_its_child() -> None:
    child = subprocess.run(
        [guard, "timeout-selftest", "2", sys.executable, "-c", """
import signal
import subprocess
import sys

# Keep the fixture parent alive through SIGTERM so its existing wait reaps the child.
signal.signal(signal.SIGTERM, lambda _signum, _frame: None)
child = subprocess.Popen([sys.executable, "-c", "import threading; threading.Event().wait()"])
print(child.pid, flush=True)
child.wait()
print("reaped child", flush=True)
"""],
        text=True, capture_output=True, timeout=10,
    )
    assert child.returncode == 124, child
    lines = child.stdout.splitlines()
    assert lines[-1:] == ["reaped child"], f"fixture did not reap its own child: {child.stdout!r}"
    pid = int(lines[0])
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        pass
    else:
        raise AssertionError(f"guarded child {pid} survived its timeout")
    print("✓ reviewer timeout cleaned up its own child")


def unrelated_reviewer_survives(work: Path) -> None:
    gate = work / "go"
    os.mkfifo(gate)
    pidfile = work / "canary.pid"
    # Run old implementations against the real canary only, so a red run
    # cannot select another worker's processes on this machine.
    ps = work / "ps"
    ps.write_text("""#!/usr/bin/env python3
import os
from pathlib import Path
import sys
if sys.argv[1:] == ["-axo", "pid=,args="]:
    pidfile = Path(os.environ["REVIEW_GUARD_CANARY_PID"])
    if not pidfile.exists():
        sys.exit(0)
    os.execv("/bin/ps", ["ps", "-o", "pid=,args=", "-p", pidfile.read_text()])
os.execv("/bin/ps", ["ps", *sys.argv[1:]])
""")
    ps.chmod(0o700)
    env = dict(os.environ, PATH=f"{work}:{os.environ['PATH']}", REVIEW_GUARD_CANARY_PID=str(pidfile))
    with subprocess.Popen(
        [guard, "unrelated-selftest", "10", sys.executable, "-c",
         "import sys; print('ready', flush=True); open(sys.argv[1]).read()", str(gate)],
        env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as wrapped:
        assert wrapped.stdout is not None
        assert select.select([wrapped.stdout], [], [], 8)[0], "guarded reviewer never started"
        assert wrapped.stdout.readline().strip() == "ready"
        with subprocess.Popen(
            [sys.executable, "-c", "import sys; sys.stdin.read()", "dootsabha-canary"],
            stdin=subprocess.PIPE,
        ) as canary:
            try:
                pidfile.write_text(str(canary.pid))
                with gate.open("w") as release:
                    release.write("done")
                _, stderr = wrapped.communicate(timeout=12)
                assert canary.poll() is None, "the guard killed an unrelated dootsabha-like reviewer"
                assert wrapped.returncode == 0, stderr
            finally:
                if canary.poll() is None:
                    canary.terminate()
    print("✓ unrelated dootsabha-like reviewer survived")


with tempfile.TemporaryDirectory(prefix="shux-review-guard-") as directory:
    unrelated_reviewer_survives(Path(directory))
timeout_kills_its_child()
PY
