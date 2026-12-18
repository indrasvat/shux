#!/usr/bin/env python3
"""Machine-wide lease and process supervision for shux's heavy test commands."""

import argparse
from contextlib import contextmanager, suppress
import fcntl
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time
from collections.abc import Iterator


# Keep the inode across runs. Unlinking a flock file can give two callers
# different inodes to lock. A fixed path also joins worktrees with different TMPDIRs.
LOCK_PATH = Path("/tmp/shux-loaded-run.lock")
FD_ENV = "SHUX_LOADED_RUN_FD"


class Refused(Exception):
    pass


def holder(fd: int) -> str:
    try:
        pid, worktree, started = json.loads(os.pread(fd, 16_384, 0).splitlines()[0])
        if not isinstance(pid, int) or pid <= 0:
            raise ValueError("invalid holder PID")
        age = max(0, int(time.time() - started))
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return f"{worktree} (PID {pid} exited, a descendant still holds the lock after {age}s)"
        except PermissionError:
            pass
        return f"{worktree} (PID {pid}, held for {age}s)"
    except (IndexError, ValueError, TypeError):
        return "a run publishing its owner details"


@contextmanager
def lease() -> Iterator[tuple[int, bool]]:
    fd = os.open(LOCK_PATH, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        # A nested guard must inherit the actual locked description. An env
        # string, or a fresh open of the same file, cannot inherit the lease.
        parent = -1
        with suppress(ValueError, OSError):
            candidate = int(os.environ.get(FD_ENV, "-1"))
            if candidate != fd and os.path.samestat(os.fstat(candidate), os.fstat(fd)):
                fcntl.flock(candidate, fcntl.LOCK_EX | fcntl.LOCK_NB)
                parent = candidate
        if parent >= 0:
            yield parent, True
            return
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Refused(f"another run holds the machine lock: {holder(fd)}") from None
        worktree = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"], text=True, capture_output=True, check=False,
        ).stdout.strip() or os.getcwd()
        record = json.dumps([os.getpid(), worktree, time.time()]) + "\n"
        os.pwrite(fd, record.encode(), 0)
        os.ftruncate(fd, len(record))
        yield fd, False
    finally:
        os.close(fd)


def cap(env: dict[str, str], name: str, cores: int) -> None:
    requested = env.get(name)
    if not requested or (name == "NEXTEST_JOBS" and requested == "num-cpus"):
        return
    if int(requested) > cores:
        print(f"loaded-run: clamped {name}={env[name]} to {cores} (macOS cores)", file=sys.stderr)
        env[name] = str(cores)


def kill_group(child: subprocess.Popen, sig: int) -> None:
    with suppress(ProcessLookupError):
        os.killpg(child.pid, sig)


def watch_stress(executable: str, load: str) -> None:
    hog = subprocess.Popen(
        [executable, "--cpu", load, "--timeout", "0"], start_new_session=True,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        print(hog.pid, flush=True)
        # The supervisor owns the only write end. EOF also covers SIGKILL.
        sys.stdin.buffer.read(1)
    finally:
        # Do not reap the leader first: its PID reserves the process-group ID.
        kill_group(hog, signal.SIGKILL)
        hog.wait()


def supervise(args: argparse.Namespace, fd: int, nested: bool, env: dict[str, str]) -> int:
    interrupted = 0

    def on_signal(sig: int, _frame: object) -> None:
        nonlocal interrupted
        interrupted = sig

    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, on_signal)

    watcher = None
    child = None
    finished = False
    try:
        if args.stress and int(env.get("STRESS_LOAD", "0")) > 0 and not interrupted:
            stress = shutil.which("stress-ng")
            if stress is None:
                raise Refused(f"STRESS_LOAD={env['STRESS_LOAD']} needs stress-ng installed")
            watcher = subprocess.Popen(
                [sys.executable, __file__, "--watch-stress", stress, env["STRESS_LOAD"]],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env,
                pass_fds=(fd,), start_new_session=True,
            )
            pid = watcher.stdout.readline().strip()
            if not pid:
                raise Refused("stress-ng could not start")
            env["SHUX_STRESS_PID"] = pid
        if not interrupted:
            if not args.allow_nested:
                env.pop(FD_ENV)
            child = subprocess.Popen(
                args.command, env=env, pass_fds=(fd,) if args.allow_nested else (),
                start_new_session=not nested,
            )
            while not interrupted:
                try:
                    status = child.wait(timeout=0.1)
                    finished = status == 0 and not interrupted
                    return 128 - status if status < 0 else status
                except subprocess.TimeoutExpired:
                    pass
        return 128 + interrupted
    finally:
        if watcher is not None:
            watcher.stdin.close()
            watcher.stdout.close()
            watcher.wait()
        if child is not None and child.returncode is None:
            # Nested supervisors and their workloads share the outer command
            # group. Forward the original signal so child cleanup traps run.
            sig = interrupted or signal.SIGTERM
            with suppress(ProcessLookupError):
                if nested:
                    os.kill(child.pid, sig)
                else:
                    kill_group(child, sig)
            child.wait()
        if finished and not nested:
            # Only nesting entry points export the FD. Release it explicitly
            # after they finish so a detached utility cannot keep a stale lease.
            fcntl.flock(fd, fcntl.LOCK_UN)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--allow-nested", action="store_true", help="pass the lease to guarded subcommands")
    parser.add_argument("--pre-push", action="store_true", help="take the lock without a load check")
    parser.add_argument("--entry", help="shell script to enter once under the lease")
    parser.add_argument("--load", help="environment variable holding the requested CPU hog count")
    parser.add_argument("--stress", action="store_true", help="supervise stress-ng using STRESS_LOAD")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.command[:1] == ["--"]:
        args.command.pop(0)
    if not args.command:
        parser.error("expected a command after --")

    try:
        with lease() as (fd, nested):
            env = dict(os.environ, SHUX_LOADED_RUN_FD=str(fd))
            env.pop("SHUX_STRESS_PID", None)
            if args.entry:
                env["SHUX_LOADED_RUN_ENTRY"] = args.entry
            if env.get("CI", "").lower() not in {"true", "1"}:
                cores = os.cpu_count() or 1
                if not nested and not args.pre_push:
                    load = os.getloadavg()[0]
                    if load > cores:
                        raise Refused(f"1-minute load {load:.2f} exceeds {cores} cores")
                if os.uname().sysname == "Darwin":
                    if args.load:
                        cap(env, args.load, cores)
                    cap(env, "NEXTEST_JOBS", cores)
                    env["SHUX_LOADED_NEXTEST_JOBS"] = env.get("NEXTEST_JOBS", str(cores))
            return supervise(args, fd, nested, env)
    except (Refused, OSError, ValueError) as error:
        print(f"loaded-run: refusing: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    if sys.argv[1:2] == ["--watch-stress"]:
        os.fstat(int(os.environ[FD_ENV]))
        watch_stress(*sys.argv[2:])
    else:
        sys.exit(main())
