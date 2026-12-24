#!/usr/bin/env python3
"""Self-test of the nightly flake search: scripts/nightly-flakes.sh and report-flakes.py.

A stand-in `gh` on PATH plays GitHub, so nothing leaves the machine.
"""

import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
FAKE_GH = """#!/usr/bin/env python3
import json, os, pathlib, sys
root = pathlib.Path(os.environ["FAKE_GH"])
args = sys.argv[1:]
issues = json.loads((root / "issues.json").read_text())
if args[0] == "api":
    answer = root / "runs.json"
    asked = root / "asked"
    count = int(asked.read_text()) if asked.exists() else 0
    asked.write_text(str(count + 1))
    # A failing answer, then a whole good one (four states), over and over.
    if not answer.exists() or "FAKE_GH_STUMBLES" in os.environ and count % 5 == 0:
        sys.exit(1)
    state = args[1].split("status=")[1].split("&")[0]
    runs = [run for run in json.loads(answer.read_text()) if run["status"] == state]
    os.execvp("jq", ["jq", "-r", "-n", "--argjson", "in", json.dumps({"workflow_runs": runs}), "$in | " + args[args.index("--jq") + 1]])
if args[1] == "list":
    only_open = args[args.index("--state") + 1] == "open"
    print(json.dumps([i for i in reversed(issues) if i["open"] or not only_open]))
elif args[1] == "create":
    issues.append({"number": len(issues) + 1, "open": True, "title": args[args.index("--title") + 1],
                   "said": [sys.stdin.read()]})
    print(f"https://example.invalid/{len(issues)}")
elif args[1] == "comment":
    next(i for i in issues if str(i["number"]) == args[2])["said"].append(sys.stdin.read())
(root / "issues.json").write_text(json.dumps(issues))
"""


def junit(*cases: tuple[str, str | None]) -> str:
    body = "".join(
        f'<testcase name="{name}" classname="shux::lens_loop" time="120.017">'
        + (f'<failure type="test timeout"/><system-err>{said}</system-err>' if said else "")
        + "</testcase>"
        for name, said in cases
    )
    return f'<testsuites><testsuite name="shux::lens_loop">{body}</testsuite></testsuites>'


class Nightly(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        gh = self.dir / "bin/gh"
        gh.parent.mkdir()
        gh.write_text(FAKE_GH)
        gh.chmod(0o755)
        (self.dir / "bin/cargo").write_text('#!/bin/sh\nexit "${FAKE_CARGO:-0}"\n')
        (self.dir / "bin/cargo").chmod(0o755)
        self.issues([])
        self.env = {**os.environ, "PATH": f"{gh.parent}:{os.environ['PATH']}", "FAKE_GH": str(self.dir),
                    "GITHUB_REPOSITORY": "o/r"}

    def issues(self, issues: list[dict]) -> None:
        (self.dir / "issues.json").write_text(json.dumps(issues))

    def night(self, *runs: str) -> list[dict]:
        """Report `runs` of one runner; the issues afterwards."""
        reports = Path(tempfile.mkdtemp(dir=self.dir))
        (reports / "flakes-linux").mkdir()
        for i, run in enumerate(runs, 1):
            (reports / f"flakes-linux/run-{i}.xml").write_text(run)
        subprocess.run([sys.executable, SCRIPTS / "report-flakes.py", reports, "--link", "https://run"],
                       env=self.env, check=True, stdout=subprocess.PIPE)
        return json.loads((self.dir / "issues.json").read_text())

    def busy(self, runs: list[dict] | None) -> int:
        if runs is not None:
            (self.dir / "runs.json").write_text(json.dumps(runs))
        return subprocess.run(["bash", SCRIPTS / "nightly-flakes.sh", "busy"], env=self.env, check=False,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE).returncode

    def test_one_issue_per_failing_test_then_a_comment(self) -> None:
        good, bad = junit(("a", None), ("b", None)), junit(("a", None), ("b", "why red ```"))
        issues = self.night(good, bad, bad)
        self.assertEqual([i["title"] for i in issues], ["Flaky test: shux::lens_loop b"])
        said = issues[0]["said"][0]
        self.assertIn("flakes-linux: failed 2 of 3 runs", said)
        self.assertIn("[flakes-linux: test timeout after 120.017 s]\nwhy red ```\n````", said)
        self.assertIn("https://run", said)
        issues = self.night(bad)
        self.assertEqual(len(issues), 1)
        self.assertIn("failed 1 of 1 runs", issues[0]["said"][1])

    def test_a_closed_issue_is_not_reused(self) -> None:
        self.issues([{"number": 1, "open": False, "title": "Flaky test: shux::lens_loop b", "said": []}])
        self.assertEqual(len(self.night(junit(("b", "again")))), 2)

    def test_no_failure_files_nothing_and_no_report_is_an_error(self) -> None:
        self.assertEqual(self.night(junit(("a", None))), [])
        with self.assertRaises(subprocess.CalledProcessError):
            self.night()

    def test_a_search_that_gave_way_before_a_run_ended_is_no_error(self) -> None:
        reports = Path(tempfile.mkdtemp(dir=self.dir))
        (reports / "flakes-linux").mkdir()
        (reports / "flakes-linux/stopped").write_text("a PR or main run wants the runner\n")
        said = subprocess.run([sys.executable, SCRIPTS / "report-flakes.py", reports, "--link", "https://run"],
                              env=self.env, check=True, text=True, stdout=subprocess.PIPE).stdout
        self.assertIn("0 runs, then a PR or main run wants the runner", said)

    def test_a_broken_suite_opens_no_issues(self) -> None:
        with self.assertRaises(subprocess.CalledProcessError):
            self.night(junit(*((f"t{i}", "no") for i in range(21))))
        self.assertEqual(json.loads((self.dir / "issues.json").read_text()), [])

    def test_busy_counts_only_fresh_pr_and_main_runs(self) -> None:
        def run(status: str, event: str, started: str = "2999-01-01T00:00:00Z", branch: str = "main") -> dict:
            # A re-run keeps the day it was created.
            return {"status": status, "event": event, "created_at": "2020-01-01T00:00:00Z", "run_started_at": started,
                    "name": "CI", "head_branch": branch, "html_url": "https://run"}
        self.assertEqual(self.busy([run("queued", "pull_request", branch="x")]), 0)
        self.assertEqual(self.busy([run("in_progress", "push", branch="x")]), 1)
        self.assertEqual(self.busy([run("in_progress", "push")]), 0)
        self.assertEqual(self.busy([run("in_progress", "schedule"), run("completed", "push"),
                                    run("queued", "push", "2020-01-01T00:00:00Z")]), 1)

    def test_busy_says_so_when_github_does_not_answer(self) -> None:
        self.assertEqual(self.busy(None), 2)

    def start(self, recipe: str, seconds: int = 1000, runs: list[dict] | None = None) -> subprocess.Popen[str]:
        """Start the search over a stand-in checkout whose test-stress is `recipe`."""
        (self.dir / "runs.json").write_text(json.dumps(runs or []))
        self.tree = Path(tempfile.mkdtemp(dir=self.dir))
        (self.tree / "scripts").mkdir()
        (self.tree / "scripts/nightly-flakes.sh").write_text((SCRIPTS / "nightly-flakes.sh").read_text())
        (self.tree / "Makefile").write_text(f"test-stress:\n\t@{recipe}\n")
        return subprocess.Popen(["bash", self.tree / "scripts/nightly-flakes.sh", "hunt"], text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True,
                                env={**self.env, "HUNT_SECONDS": str(seconds), "HUNT_POLL": "0.1",
                                     "STRESS_JUNIT_DIR": str(self.tree / "junit")})

    def end(self, search: subprocess.Popen[str]) -> tuple[int, str]:
        """How it ended and what it said. A test left behind holds the pipe, and fails this."""
        said, _ = search.communicate(timeout=60)
        return search.returncode, said

    # `exec` in a subshell, so a search that ends only make leaves the tests holding the pipe.
    TESTS = "echo running beside $$STRESS_LOAD hogs; (exec sleep 100)"

    def test_the_search_ends_at_its_limit(self) -> None:
        code, said = self.end(self.start("touch $$STRESS_JUNIT_DIR/run-1.xml; " + self.TESTS, seconds=1))
        self.assertEqual((code, "time is up" in said), (0, True), said)
        self.assertIn(f"beside {2 * os.cpu_count()} hogs", said)
        code, said = self.end(self.start(self.TESTS, seconds=1))
        self.assertEqual((code, "no run of the suite ended" in said), (1, True), said)

    def test_the_search_gives_way_to_a_waiting_pr(self) -> None:
        code, said = self.end(self.start(self.TESTS, runs=[
            {"status": "queued", "event": "pull_request", "run_started_at": "2999-01-01T00:00:00Z", "name": "CI",
             "head_branch": "x", "html_url": "https://run"}]))
        self.assertEqual(code, 0, said)
        self.assertIn("wants the runner", (self.tree / "junit/stopped").read_text())

    def test_the_search_ends_when_it_cannot_ask_whether_to_give_way(self) -> None:
        search = self.start(self.TESTS)
        (self.dir / "runs.json").unlink()
        code, said = self.end(search)
        self.assertEqual((code, "three times" in said), (1, True), said)

    def test_a_stumble_now_and_then_does_not_end_the_search(self) -> None:
        self.env["FAKE_GH_STUMBLES"] = "1"
        (self.dir / "asked").unlink(missing_ok=True)
        code, said = self.end(self.start("while [ $$(cat $$FAKE_GH/asked || echo 0) -lt 25 ]; do sleep 0.1; done"))
        self.assertEqual((code, "ended by itself" in said), (1, True), said)

    def test_a_cancelled_search_leaves_no_test_running(self) -> None:
        for how in (signal.SIGINT, signal.SIGTERM):
            search = self.start(self.TESTS)
            self.assertIn("running", search.stdout.readline())
            os.killpg(search.pid, how)
            self.assertEqual(self.end(search)[0], 143)

    def test_a_search_that_cannot_run_fails(self) -> None:
        self.assertEqual(self.end(self.start("false"))[0], 1)
        self.env["FAKE_CARGO"] = "101"
        code, said = self.end(self.start(self.TESTS))
        self.assertEqual((code, "running" in said), (1, False), said)


if __name__ == "__main__":
    unittest.main()
