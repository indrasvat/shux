#!/usr/bin/env python3
"""Self-test of the nightly flake search: scripts/nightly-flakes.sh and report-flakes.py.

A stand-in `gh` on PATH plays GitHub, so nothing leaves the machine.
"""

import json
import os
from pathlib import Path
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
    if not answer.exists():
        sys.exit(1)
    state = args[1].split("status=")[1].split("&")[0]
    runs = [run for run in json.loads(answer.read_text()) if run["status"] == state]
    os.execvp("jq", ["jq", "-r", "-n", "--argjson", "in", json.dumps({"workflow_runs": runs}), "$in | " + args[args.index("--jq") + 1]])
if args[1] == "list":
    print(json.dumps([i for i in issues if i["open"]]))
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
        f'<testcase name="{name}" classname="shux::lens_loop">'
        + (f'<failure message="x">m</failure><system-err>{said}</system-err>' if said else "")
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
        self.assertIn("why red ```\n````", said)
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
        def run(status: str, event: str, created: str = "2999-01-01T00:00:00Z", branch: str = "main") -> dict:
            return {"status": status, "event": event, "created_at": created, "name": "CI", "head_branch": branch,
                    "html_url": "https://run"}
        self.assertEqual(self.busy([run("queued", "pull_request", branch="x")]), 0)
        self.assertEqual(self.busy([run("in_progress", "push", branch="x")]), 1)
        self.assertEqual(self.busy([run("in_progress", "push")]), 0)
        self.assertEqual(self.busy([run("in_progress", "schedule"), run("completed", "push"),
                                    run("queued", "push", "2020-01-01T00:00:00Z")]), 1)

    def test_busy_says_so_when_github_does_not_answer(self) -> None:
        self.assertEqual(self.busy(None), 2)

    def hunt(self, recipe: str, seconds: int, runs: list[dict]) -> subprocess.CompletedProcess[str]:
        """Run the search over a stand-in checkout whose test-stress is `recipe`."""
        (self.dir / "runs.json").write_text(json.dumps(runs))
        tree = Path(tempfile.mkdtemp(dir=self.dir))
        (tree / "scripts").mkdir()
        (tree / "scripts/nightly-flakes.sh").write_text((SCRIPTS / "nightly-flakes.sh").read_text())
        (tree / "Makefile").write_text(f"test-stress:\n\t@{recipe}\n")
        return subprocess.run(["bash", tree / "scripts/nightly-flakes.sh", "hunt"], check=False, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60,
                              env={**self.env, "HUNT_SECONDS": str(seconds), "HUNT_POLL": "0.1",
                                   "STRESS_JUNIT_DIR": str(self.dir)})

    def test_the_search_ends_at_its_limit_and_for_a_waiting_pr(self) -> None:
        waiting = {"status": "queued", "event": "pull_request", "created_at": "2999-01-01T00:00:00Z", "name": "CI",
                   "head_branch": "x", "html_url": "https://run"}
        # `exec` in a subshell, so a search that ends only make leaves the tests holding the pipe.
        done = self.hunt("(exec sleep 1000)", 1, [])
        self.assertEqual((done.returncode, "time is up" in done.stdout), (0, True), done.stdout)
        done = self.hunt("(exec sleep 1000)", 1000, [waiting])
        self.assertEqual((done.returncode, "wants the runner" in done.stdout), (0, True), done.stdout)
        self.assertIn("wants the runner", (self.dir / "stopped").read_text())

    def test_a_search_that_cannot_run_fails(self) -> None:
        self.assertEqual(self.hunt("false", 1000, []).returncode, 1)


if __name__ == "__main__":
    unittest.main()
