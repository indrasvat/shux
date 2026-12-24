#!/usr/bin/env python3
"""File what the nightly flake search found: one open issue per failing test.

Reads the JUnit reports `make test-stress` keeps (one directory per runner, one
file per run). A test with an open issue gets a comment on it, any other a new
issue, so a test never has two. See docs/testing.md#the-nightly-search.
"""

import argparse
from collections import defaultdict
from dataclasses import dataclass, field
import json
from pathlib import Path
import re
import subprocess
import sys
import xml.etree.ElementTree as ET

LABEL = "flaky-tests"
# A comment holds 65,536 characters; the end of a failure is what names it.
MOST_TEXT = 12_000
# More than this in one night is a broken main or runner, not that many flakes.
MOST_ISSUES = 20


@dataclass
class Test:
    runs: dict[str, int] = field(default_factory=lambda: defaultdict(int))
    failures: dict[str, int] = field(default_factory=lambda: defaultdict(int))
    text: str = ""


def read(reports: Path) -> dict[str, Test]:
    """Every test's runs and failures by runner, and its first failure's text."""
    tests: dict[str, Test] = defaultdict(Test)
    files = sorted(reports.glob("*/run-*.xml"))
    stopped = sorted(reports.glob("*/stopped"))
    # A search that gave way before its first run ended leaves only `stopped`.
    if not files and not stopped:
        raise SystemExit(f"report-flakes: no reports under {reports}")
    for path in stopped:
        print(f"{path.parent.name}: {len(list(path.parent.glob('run-*.xml')))} runs, then {path.read_text().strip()}")
    for path in files:
        runner = path.parent.name
        for case in ET.parse(path).getroot().iter("testcase"):
            test = tests[f"{case.get('classname')} {case.get('name')}"]
            test.runs[runner] += 1
            failed = case.find("failure")
            if failed is None:
                failed = case.find("error")
            if failed is None:
                continue
            test.failures[runner] += 1
            if not test.text:
                output = [case.findtext("system-out"), case.findtext("system-err")]
                said = "\n".join(part.strip() for part in output if part and part.strip())
                # The type tells a timeout from a failed assertion; its text does not.
                test.text = f"[{runner}: {failed.get('type')} after {case.get('time')} s]\n{said or 'no output'}"
    return tests


def body(test: Test, link: str) -> str:
    text = test.text
    if len(text) > MOST_TEXT:
        text = f"[the last {MOST_TEXT} characters]\n{text[-MOST_TEXT:]}"
    # A fence longer than any in the text, so the text cannot end it.
    fence = "`" * max(3, 1 + max((len(run) for run in re.findall("`+", text)), default=0))
    rates = "\n".join(
        f"- {runner}: failed {test.failures[runner]} of {runs} runs" for runner, runs in sorted(test.runs.items())
    )
    return f"The nightly search saw this test fail under CPU load.\n\n{rates}\n- {link}\n\n{fence}text\n{text}\n{fence}\n"


def gh(*args: str, text: str | None = None) -> str:
    return subprocess.run(["gh", *args], input=text, text=True, check=True, stdout=subprocess.PIPE).stdout


def report(tests: dict[str, Test], link: str) -> None:
    listed = gh("issue", "list", "--label", LABEL, "--state", "open", "--limit", "1000", "--json", "number,title")
    # Listed newest first, so the oldest wins if a person ever opened a second one.
    issues = {issue["title"]: str(issue["number"]) for issue in json.loads(listed)}
    for name, test in sorted(tests.items()):
        title = f"Flaky test: {name}"
        if number := issues.get(title):
            url = gh("issue", "comment", number, "--body-file", "-", text=body(test, link))
        else:
            url = gh("issue", "create", "--title", title, "--label", LABEL, "--body-file", "-", text=body(test, link))
        print(f"✗ {name}: {url.strip()}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", type=Path)
    parser.add_argument("--link", required=True, help="the workflow run, for the issue")
    args = parser.parse_args()
    tests = read(args.reports)
    failed = {name: test for name, test in tests.items() if test.failures}
    print(f"{len(failed)} of {len(tests)} tests failed at least once")
    if len(failed) > MOST_ISSUES:
        raise SystemExit("report-flakes: too many to be flakes, so no issue was opened:\n" + "\n".join(sorted(failed)))
    report(failed, args.link)
    return 0


if __name__ == "__main__":
    sys.exit(main())
