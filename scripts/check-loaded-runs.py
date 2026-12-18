#!/usr/bin/env python3
"""Grep tracked runners for load generators and unguarded test repetitions."""

from pathlib import Path
import re
import subprocess


STRESS = re.compile(r'''(?:^|[\s"'(&;|])(?:[^\s"']*/)?stress-ng(?=\s+-|["']\s*,|\s*(?:[;&|]|$))''')
SUITE = re.compile(r"\b(?:nextest\s+run|cargo(?:\s+\+\S+)?\s+test)\b|(?:\bmake|\$\(MAKE\))\s+test(?:\s|[\"';&|]|$)|\$\(NEXTEST(?:_RUN)?\)")
REPEAT = re.compile(r"--stress-(?:count|duration)(?:[=\s\"']|$)|s2_settle_flake_gate_100x")
GUARD = re.compile(r'^\s*loaded_run\s+(?:.*\s)?-- "\$@"\s*$')
LOOP = re.compile(r"(?:^|[;&]\s*)(for|while|until|done)\b")
LOGICAL_LINE = re.compile(r"(?:[^\n]*\\\n)*[^\n]*(?:\n|$)")


def problems(path: str, source: str) -> list[tuple[int, str]]:
    findings = []
    guarded = False
    sourced = False
    loops = 0
    makefile = path == "Makefile" or path.endswith(".mk")
    benchmark = not makefile and re.search(r"(?m)^\s*[^#\n]*\bhyperfine\s", source)
    number = 1
    for match in LOGICAL_LINE.finditer(source):
        line = match[0].rstrip("\n").replace("\\\n", " ")
        start = number
        number += match[0].count("\n")
        if line.lstrip().startswith("#") or (makefile and not line.startswith("\t")):
            continue
        if re.match(r"^\s*(?:source|\.)\s+[^\n]*loaded-run\.sh", line):
            sourced = True
        if sourced and GUARD.fullmatch(line):
            guarded = True
        tokens = [match.group(1) for match in LOOP.finditer(line)]
        loops += sum(token != "done" for token in tokens)
        if (STRESS.search(line) or "--watch-stress" in line) and path != "scripts/loaded-run.py":
            findings.append((start, "launch stress-ng through scripts/loaded-run.py --stress"))
        elif not guarded and "$(LOADED_RUN)" not in line:
            repeats_suite = SUITE.search(line) and ((loops and "--no-run" not in line) or benchmark)
            if repeats_suite or (REPEAT.search(line) and SUITE.search(line)):
                findings.append((start, "acquire the machine lock before repeating a test suite"))
        loops = max(0, loops - tokens.count("done"))
    return findings


def main() -> int:
    # These are commands, not mentions in documentation or fixture output.
    assert problems("scripts/unlocked.sh", 'for i in 1 2; do make test; done\n')
    assert problems("scripts/unlocked.sh", 'cargo nextest run \\\n --stress-count=20\n')
    assert problems("scripts/unlocked.sh", 'echo \\\n ok\nfor i in 1 2; do make test; done\n')[0][0] == 3
    assert problems("scripts/unlocked.sh", 'env VAR=1 /usr/bin/stress-ng --cpu 10 &\n')
    assert not problems("scripts/guarded.sh", 'source scripts/loaded-run.sh\n'
                        'loaded_run -- "$@"\nfor i in 1 2; do make test; done\n')
    candidates = subprocess.run(
        ["git", "grep", "-IlzE", "stress-ng|--watch-stress|nextest|make|NEXTEST|cargo test"],
        capture_output=True, check=False,
    )
    if candidates.returncode > 1:
        raise SystemExit(candidates.stderr.decode())
    failed = False
    for name in candidates.stdout.decode().split("\0"):
        if not name or name == "scripts/check-loaded-runs.py" or not Path(name).is_file():
            continue
        path = Path(name)
        source = path.read_text(errors="replace")
        if not (name in {"Makefile", "lefthook.yml"} or source.startswith("#!") or
                path.suffix in {".mk", ".sh", ".bash", ".zsh", ".py", ".js", ".mjs", ".ts"}):
            continue
        for line, message in problems(name, source):
            print(f"{name}:{line}: {message}")
            failed = True
    if not failed:
        print("✓ loaded-run guard: tracked stress and repeated test runs use the machine lock")
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
