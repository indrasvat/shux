#!/usr/bin/env python3
"""Exercise the real lock without loading the machine or sharing its lock file."""

import os
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import tempfile
import unittest


HELPER = Path(__file__).with_name("loaded-run.py").resolve()
DRIVER = """\
import os, runpy, sys
from pathlib import Path
script, lock, load, *command = sys.argv[1:]
module = runpy.run_path(script)
module['main'].__globals__['LOCK_PATH'] = Path(lock)
os.cpu_count = lambda: 10
os.getloadavg = lambda: (float(load), 0, 0)
os.uname = lambda: type('Uname', (), {'sysname': 'Darwin'})()
sys.argv = [script, *command]
sys.exit(module['main']())
"""


class LoadedRunTest(unittest.TestCase):
    def setUp(self):
        fixture = tempfile.TemporaryDirectory()
        self.addCleanup(fixture.cleanup)
        scratch = fixture.name
        self.lock = Path(scratch, "lock")
        self.first = Path(scratch, "first")
        self.second = Path(scratch, "second")
        self.first.mkdir()
        self.second.mkdir()
        self.env = os.environ.copy()
        for name in ("CI", "SHUX_LOADED_RUN_FD", "SHUX_LOADED_NEXTEST_JOBS"):
            self.env.pop(name, None)

    def command(self, *args, load=0):
        return [sys.executable, "-c", DRIVER, str(HELPER), str(self.lock), str(load), *args]

    def run_child(self, *args, load=0):
        return subprocess.run(
            self.command(*args, load=load), cwd=self.second, env=self.env,
            capture_output=True, text=True, timeout=5,
        )

    def test_refuses_other_worktree_then_recovers_stale_metadata(self):
        holder = subprocess.Popen(
            self.command("--", sys.executable, "-uc", 'print("held"); input()'),
            cwd=self.first, env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True,
        )
        self.addCleanup(holder.communicate, "\n", 5)
        with selectors.DefaultSelector() as ready:
            ready.register(holder.stdout, selectors.EVENT_READ)
            self.assertTrue(ready.select(5), "holder never acknowledged the lock")
            self.assertEqual(holder.stdout.readline().strip(), "held")
        refused = self.run_child("--pre-push", "--", "echo", "ran")
        self.assertNotEqual(refused.returncode, 0)
        self.assertEqual(refused.stdout, "")
        self.assertIn(str(self.first), refused.stderr)
        self.assertIn(f"PID {holder.pid}", refused.stderr)
        self.assertRegex(refused.stderr, r"for \d+s")
        holder.send_signal(signal.SIGTERM)
        self.assertEqual(holder.wait(timeout=5), 143)
        self.assertIn(str(holder.pid), self.lock.read_text())
        resumed = self.run_child("--", "echo", "ran")
        self.assertEqual(resumed.stdout.strip(), "ran", resumed.stderr)

    def test_load_refusal_and_ci_bypass(self):
        result = self.run_child("--", "echo", "ran", load=10.01)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertIn("10.01", result.stderr)
        self.assertIn("10 cores", result.stderr)
        self.env["CI"] = "true"
        ci = self.run_child("--", "echo", "ran", load=10.01)
        self.assertEqual(ci.stdout.strip(), "ran", ci.stderr)

    def test_inherited_environment_without_the_fd_still_checks_load(self):
        self.env["SHUX_LOADED_RUN_FD"] = "3"
        result = self.run_child("--", "echo", "ran", load=99)
        self.assertEqual(result.stdout, "")
        self.assertIn("exceeds 10 cores", result.stderr)

    def test_clamps_macos_jobs_and_load(self):
        self.env.update(STRESS_LOAD="20", NEXTEST_JOBS="80")
        result = self.run_child("--load", "STRESS_LOAD", "--", "bash", "-c",
                                'echo "$STRESS_LOAD/$NEXTEST_JOBS"')
        self.assertEqual(result.stdout.strip(), "10/10", result.stderr)
        self.assertIn("STRESS_LOAD=20", result.stderr)
        self.assertIn("NEXTEST_JOBS=80", result.stderr)

    def test_stress_group_dies_when_its_supervisor_is_killed(self):
        fake = self.first / "stress-ng"
        fake.write_text("#!/bin/sh\nexec sleep 10\n")
        fake.chmod(0o700)
        self.env.update(STRESS_LOAD="1", PATH=f"{self.first}:{self.env['PATH']}")
        with subprocess.Popen(
            self.command("--stress", "--", "bash", "-c", 'echo "$SHUX_STRESS_PID"; read -r _'),
            cwd=self.first, env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True,
        ) as runner:
            with selectors.DefaultSelector() as ready:
                ready.register(runner.stdout, selectors.EVENT_READ)
                if not ready.select(5):
                    runner.kill()
                    self.fail("the stress process never started")
                hog = int(runner.stdout.readline().strip())
            runner.kill()
            runner.communicate(timeout=5)
            state = subprocess.run(["ps", "-p", str(hog), "-o", "stat="],
                                   capture_output=True, text=True).stdout.strip()
            alive = bool(state) and not state.startswith("Z")
            if alive:
                # This PID and group came from this runner's private fixture.
                os.killpg(hog, signal.SIGKILL)
            self.assertFalse(alive, f"stress process {hog} survived the loss of its supervisor")


if __name__ == "__main__":
    unittest.main(verbosity=2)
