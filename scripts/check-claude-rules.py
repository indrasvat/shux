#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["ast-grep-py==0.51.3", "PyYAML==6.0.3"]
# ///

"""Check concrete source, Git and pull request contracts from CLAUDE.md."""

from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
from urllib.request import Request, urlopen

from ast_grep_py import SgRoot
import yaml


BASELINE = Path("lint/claude-rules-baseline.tsv")
COMMIT = re.compile(
    r"(?:feat|fix|docs|style|refactor|test|chore|perf|build|ci|revert)"
    r"(?:\([a-z0-9][a-z0-9._/-]*\))?!?: [a-z0-9](?:[^\n]*[^.\s])?|"
    r'Revert "[^\n]+"'
)
AUTOSQUASH = re.compile(r"(?:(?:fixup|squash|amend)! )+(.+)")
CLIPPY = {"cli-print", "production-panic", "unwrap-reason", "unsafe-reason"}
SHELL = {"shellcheck-reason", "guard-shell", "cargo-color"}
RUST = {"literal-timeouts", "pane-lock"}
SURFACE = re.compile(
    r"crates/shux/src/(?:cli/.*\.rs|main\.rs|client\.rs|dispatch\.rs|config_validate\.rs|rpc/.*\.rs)"
    r"|crates/shux-core/src/(?:config|theme)\.rs|crates/shux-rpc/src/(?:error|types)\.rs"
)
LITERAL_DURATION = re.compile(r"(?:.*::)?Duration::(?:new|from_\w+)")
# The Entire app adds this to a description, sometimes above its first line.
LINK_BLOCK = re.compile(r"\A<!-- entire-trail-link-start -->.*?<!-- entire-trail-link-end -->(?:[ \t]*\r?\n)+", re.S)
MASKED_FAILURE = re.compile(r"\|\|[ \t]*true(?:[ \t]*[;#)}]|[ \t]*$)")


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], text=True)


def tracked() -> list[Path]:
    return [Path(name) for name in git("ls-files", "-z").split("\0") if name]


def nodes(source: str, language: str, *kinds: str):
    return SgRoot(source, language).root().find_all(any=[{"kind": kind} for kind in kinds])


def evaluates_inline(node, statement) -> bool:
    while node is not None:
        if node.kind() in {"async_block", "closure_expression", "function_item", "const_item", "mod_item"}:
            return False
        if node.range() == statement.range():
            break
        node = node.parent()
    return True


def report(rule: str, findings: list[tuple[str, int, str, str]], warning: bool = False) -> int:
    existing = Counter()
    if BASELINE.is_file() and not warning:
        for line in BASELINE.read_text().splitlines():
            if not line or line.startswith("#"):
                continue
            baseline_rule, path, digest, reason = line.split("\t", 3)
            if not reason.strip() or not re.fullmatch("[a-f0-9]{64}", digest):
                raise ValueError(f"{BASELINE}: malformed exception: {line}")
            existing[baseline_rule, path, digest] += 1
    rejected = 0
    for path, line, snippet, message in dict.fromkeys(map(tuple, findings)):
        digest = hashlib.sha256(snippet.strip().encode()).hexdigest()
        key = rule, path, digest
        if existing[key]:
            existing[key] -= 1
            continue
        severity = "warning" if warning else "error"
        print(f"{path}:{line}: {severity} [{rule}] {message} ({digest})")
        if not warning:
            rejected += 1
    if not rejected:
        print(f"✓ {rule}")
    return int(bool(rejected))


def rust_findings(rule: str, files: list[Path]) -> list:
    findings = []
    for path in files:
        name = str(path)
        if not re.fullmatch(r"crates/[^/]+/src/.*\.rs", name):
            continue
        source = path.read_text()
        lines = source.splitlines()
        if rule == "literal-timeouts":
            if name == "crates/shux/src/timeouts.rs" or "Duration::" not in source:
                continue
            for call in nodes(source, "rust", "call_expression"):
                function, args = call.field("function"), call.field("arguments")
                if function is None or args is None or not LITERAL_DURATION.fullmatch(function.text()):
                    continue
                if not any(arg.kind() in {"integer_literal", "float_literal"} for arg in args.named_children()):
                    continue
                line = call.range().start.line
                if any(re.search(r"// timeout-allow: \S", text) for text in lines[max(0, line - 1):line + 1]):
                    continue
                findings.append((name, line + 1, lines[line], "move the literal to timeouts.rs or explain the exception"))
        elif "io_state" in source:
            # The direct let-binding form is the contract. Check only following
            # siblings, stopping at an explicit drop of that guard.
            for declaration in nodes(source, "rust", "let_declaration"):
                pattern, value = declaration.field("pattern"), declaration.field("value")
                if pattern is None or value is None or pattern.kind() != "identifier":
                    continue
                if not re.fullmatch(r"(?:[\w.]+\.)?io_state\.lock\(\)\.await", value.text()):
                    continue
                guard = pattern.text()
                sibling = declaration.next()
                while sibling is not None:
                    if re.fullmatch(r"(?:std::mem::)?drop\(" + guard + r"\);", sibling.text()):
                        break
                    for call in sibling.find_all(any=[{"kind": "await_expression"}, {"kind": "call_expression"}]):
                        if not evaluates_inline(call, sibling):
                            continue
                        fn = call.field("function")
                        blocking = fn is not None and re.match(
                            r"(?:(?:std::)?fs::|.*\.(?:canonicalize|is_dir|is_file|exists)$)", fn.text()
                        )
                        if call.kind() == "await_expression" or blocking:
                            line = call.range().start.line
                            findings.append((name, line + 1, call.text(), f"direct await or filesystem call in the {guard} lock scope"))
                    sibling = sibling.next()
    return findings


def shell_findings(rule: str, files: list[Path]) -> list:
    findings = []
    for path in files:
        if path.suffix != ".sh":
            continue
        name = str(path)
        source = path.read_text()
        lines = source.splitlines()
        if rule == "guard-shell":
            if not re.fullmatch(r"(?:scripts|\.shux/scripts)/(?:[^/]*(?:check|guard)[^/]*)\.sh", name):
                continue
            root = SgRoot(source, "bash").root()
            first = next((child.text() for child in root.named_children() if child.kind() != "comment"), "")
            if first != "set -euo pipefail":
                findings.append((name, 1, first, "first command must be set -euo pipefail"))
            for node in nodes(source, "bash", "list"):
                raw = node.text()
                if not MASKED_FAILURE.search(raw) or not raw.rstrip().endswith("|| true"):
                    continue
                line = node.range().end.line
                if any(re.search(r"# mask-failure: \S", text) for text in lines[max(0, line - 1):line + 1]):
                    continue
                findings.append((name, line + 1, raw, "give || true an adjacent # mask-failure: reason"))
        elif rule == "shellcheck-reason":
            for node in nodes(source, "bash", "comment"):
                raw = node.text()
                directive, _, explanation = raw[1:].partition("#")
                if re.match(r"\s*shellcheck\s", directive) and re.search(r"\bdisable\s*=", directive) and not explanation.strip():
                    findings.append((name, node.range().start.line + 1, raw, "ShellCheck suppression needs an inline reason"))
        else:
            for node in nodes(source, "bash", "pipeline", "command_substitution"):
                for child in node.named_children():
                    raw = child.text()
                    if child.kind() == "command" and re.match(r"cargo\s", raw) and not re.search(
                        r"--color(?:=|\s+)never\b", raw
                    ):
                        findings.append((name, child.range().start.line + 1, raw, "check whether this Cargo output parser needs --color never"))
    return findings


def pr_event() -> dict:
    event = os.environ.get("GITHUB_EVENT_PATH")
    if event and os.environ.get("GITHUB_EVENT_NAME") == "pull_request":
        return json.loads(Path(event).read_text())["pull_request"]
    return {}


def pull_request(pr: dict) -> dict:
    if pr:
        # The event keeps its original body when someone edits the PR and
        # re-runs a job. Use the current PR body with the original refs.
        api = os.environ["GITHUB_API_URL"]
        repo = os.environ["GITHUB_REPOSITORY"]
        request = Request(f"{api}/repos/{repo}/pulls/{int(pr['number'])}", headers={
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "Accept": "application/vnd.github+json",
        })
        with urlopen(request, timeout=15) as response:
            return {**pr, "body": json.load(response)["body"]}
    body = os.environ.get("RULES_PR_BODY")
    if body:
        return {"body": Path(body).read_text()}
    if os.environ.get("RULES_PRE_PUSH"):
        try:
            existing = json.loads(subprocess.check_output(
                ["gh", "pr", "view", "--json", "state,body"], text=True
            ))
            if existing["state"] == "OPEN":
                return existing
        except (OSError, subprocess.CalledProcessError):
            pass
        raise ValueError("no open PR description available; set RULES_PR_BODY=/absolute/path/to/body.md")
    return {}


def pr_errors(body: str, added: int, head: str) -> list[str]:
    lines = LINK_BLOCK.sub("", body).splitlines()
    errors = []
    if not lines or not re.fullmatch(r"(?:Closes|Part of) #[1-9][0-9]*", lines[0]):
        errors.append("first line must be Closes #N or Part of #N")
    try:
        start = lines.index("## Verification matrix") + 1
    except ValueError:
        return [*errors, "add a ## Verification matrix"]
    matrix = []
    for line in lines[start:]:
        if line.startswith("#"):
            break
        if line:
            matrix.append(line)
    rows = [row for row in matrix if re.match(r"- \[[ xX]\]", row)]
    if not rows:
        errors.append("verification matrix needs checklist rows")
    for row in rows:
        if row.startswith("- [ ]") and not re.search(r"\b(?:N/A|Pending)\s+[—–-]\s+\S", row):
            errors.append(f'an unchecked row must contain "N/A - reason" or "Pending - reason": {row}')
    if not any(re.search(r"\b(?:local )?[1-5]/5\b.+\S", row) for row in rows):
        errors.append('one checklist row must give the local review rounds used, 1/5 to 5/5, then the reviewer: "- [x] review budget: 1/5, Claude Sonnet"')
    if added > 200:
        hashes = re.findall(
            r"\b[0-9a-f]{7,40}\b",
            " ".join(row for row in rows if "simplification" in row.lower() and not row.startswith("- [ ]")),
        )
        if not any(
            subprocess.run(["git", "merge-base", "--is-ancestor", sha, head], capture_output=True).returncode == 0
            for sha in hashes
        ):
            errors.append("name the reviewed simplification SHA for diffs over 200 added lines")
    return errors


def diff_check(rule: str) -> list[str]:
    pr = pr_event()
    head = pr.get("head", {}).get("sha", "HEAD")
    base = pr.get("base", {}).get("sha", os.environ.get("BASE_REF") or "origin/main")
    base = git("merge-base", base, head).strip()
    added = {path for path in git("diff", "-z", "--name-only", "--diff-filter=A", "--no-renames", base, head).split("\0") if path}
    changed = {path for path in git("diff", "-z", "--name-only", base, head).split("\0") if path}
    if rule == "commit-form":
        commits = git("log", "--no-merges", "--format=%s", f"{base}..{head}").splitlines()
        return [f"non-conventional commit subject: {subject}" for subject in commits if not COMMIT.fullmatch(subject)]
    if rule == "frozen-docs":
        return [f"{path}: archive or shared ledger additions are forbidden" for path in sorted(added) if path.startswith("docs/tasks/") or re.search(
            r"(?:^|/)(?:progress|learnings|session-log|ledger)\.md$", path, re.I
        )]
    if rule == "committed-pngs":
        failures = []
        for path in sorted(added):
            if Path(path).suffix.lower() != ".png":
                continue
            if not (path.startswith(".shux/goldens/") or "fixtures" in Path(path).parts[:-1]):
                failures.append(f"{path}: PNG must be in .shux/goldens or a fixtures directory")
                continue
            manifest = Path(path).with_name("PNG-MANIFEST.tsv")
            entries = git("show", f"{head}:{manifest}").splitlines() if str(manifest) in tracked_at(head) else []
            if not any(line.startswith(f"{Path(path).name}\t") and line.split("\t", 1)[1].strip() for line in entries):
                failures.append(f"{path}: {manifest} must name the file and explain its durable purpose")
        return failures
    if rule == "skill-update":
        relevant = [path for path in sorted(changed) if SURFACE.fullmatch(path)]
        if not relevant or any(path.startswith("skills/shux/") for path in changed):
            return []
        pr = pull_request(pr)
        if re.search(r"^Skill: no change needed, because \S", pr.get("body") or "", re.M):
            return []
        if not pr and not os.environ.get("RULES_PRE_PUSH"):
            print("warning [skill-update]: supply RULES_PR_BODY to verify the rationale locally")
            return []
        return ["update skills/shux/ or explain why the tracked surface changes need no update: " + ", ".join(relevant)]
    if rule == "pr-form":
        pr = pull_request(pr)
        if not pr:
            return []
        counts = git("diff", "--numstat", "-z", "--no-renames", base, head).split("\0")
        return pr_errors(pr.get("body") or "", sum(int(row.split("\t", 1)[0]) for row in counts if row and row[0].isdigit()), head)
    if rule == "comment-density":
        lines = [
            line for line in git("diff", "--unified=0", base, head, "--", ":(glob)crates/*/src/**/*.rs").splitlines()
            if line.startswith("+") and not line.startswith("+++") and line[1:].strip()
        ]
        comments = sum(line[1:].lstrip().startswith(("//", "/*", "* ")) for line in lines)
        if lines and comments / len(lines) > 0.17:
            return [f"{comments}/{len(lines)} added Rust lines look like comments (reference: 17%)"]
        return []
    if rule == "test-on-base":
        test_paths = [path for path in sorted(changed) if re.fullmatch(r"crates/[^/]+/tests/.*\.rs", path)]
        if not test_paths:
            return []
        selection = os.environ.get("RULES_BASE_TEST")
        if not selection:
            return ["no base test selected; confirm the regression tests fail on the base for the intended reason: " + ", ".join(test_paths)]
        output = run_test_on_base(base, head, test_paths, selection)
        output = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", output)
        failures = [line.strip() for line in output.splitlines() if re.search(r"\bFAIL\s+\[", line)]
        if failures:
            return ["base test run reported failure; confirm the intended assertion failed: " + "; ".join(failures)]
        return ["no nextest test failure in the base run; inspect for passing tests or build errors"]
    raise ValueError(f"unknown diff check: {rule}")


def tracked_at(head: str) -> set[str]:
    return set(git("ls-tree", "-r", "-z", "--name-only", head).split("\0"))


def run_test_on_base(base: str, head: str, paths: list[str], selection: str) -> str:
    package, separator, test = selection.partition("::")
    if not separator or not re.fullmatch(r"[a-zA-Z0-9_-]+", package) or not re.fullmatch(r"[a-zA-Z0-9_:]+", test):
        raise ValueError("RULES_BASE_TEST must be crate::test_name")
    candidate_paths = set(paths) & tracked_at(head)
    env = dict(os.environ)
    for name in git("rev-parse", "--local-env-vars").splitlines():
        env.pop(name, None)
    env.pop("SHUX_SOCKET", None)
    with tempfile.TemporaryDirectory(prefix="shuxred-", dir="/tmp") as directory:
        worktree = Path(directory) / "base"
        git("worktree", "add", "--detach", str(worktree), base)
        try:
            runtime = Path(directory) / "rt"
            runtime.mkdir(mode=0o700)
            env["XDG_RUNTIME_DIR"] = str(runtime)
            env["XDG_STATE_HOME"] = str(Path(directory) / "state")
            for path in sorted(candidate_paths):
                destination = worktree / path
                destination.parent.mkdir(parents=True, exist_ok=True)
                destination.write_text(git("show", f"{head}:{path}"))
            command = ["make", "test-focus", f"PKG={package}", f"FILTER=-E {shlex.quote(f'test(={test})')}"]
            print("+", shlex.join(command), f"on base {base[:12]}", flush=True)
            result = subprocess.run(command, cwd=worktree, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            print(result.stdout, end="")
            return result.stdout
        finally:
            git("worktree", "remove", "--force", str(worktree))


def dependency_findings() -> list:
    data = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked", "--color", "never"], text=True
    ))
    return [
        (str(Path(pkg["manifest_path"]).relative_to(Path.cwd())), 1, "anyhow", "library-only package declares anyhow")
        for pkg in data["packages"]
        if pkg["id"] in data["workspace_members"]
        and not any("bin" in target["kind"] for target in pkg["targets"])
        and any(dep["name"] == "anyhow" and dep["kind"] is None for dep in pkg["dependencies"])
    ]


def branch_errors() -> list[str]:
    if subprocess.run(["git", "symbolic-ref", "--quiet", "HEAD"], capture_output=True, text=True).stdout.strip() == "refs/heads/main":
        return ["commits must be made on a topic branch"]
    if pr_event().get("head", {}).get("ref") == "main":
        return ["pull requests must come from a topic branch"]
    return []


def check_push() -> None:
    if sys.stdin.isatty():
        return
    head = git("rev-parse", "HEAD").strip()
    for line in sys.stdin:
        _local, sha, remote, _old_sha = line.split()
        if remote == "refs/heads/main":
            raise ValueError("direct pushes to main are forbidden")
        if remote.startswith("refs/heads/") and sha.strip("0"):
            if sha != head:
                raise ValueError("check out the branch being pushed so its source is checked")
            if subprocess.run(["git", "diff", "--quiet", "HEAD", "--"]).returncode:
                raise ValueError("the pushed branch needs a clean tracked worktree")


def main() -> int:
    rule = sys.argv[1]
    if rule in CLIPPY:
        return report(rule, json.loads(Path(sys.argv[2]).read_text())[rule])
    if rule in SHELL:
        return report(rule, shell_findings(rule, tracked()), warning=rule == "cargo-color")
    if rule in RUST:
        return report(rule, rust_findings(rule, tracked()))
    if rule == "library-anyhow":
        return report(rule, dependency_findings())
    if rule == "topic-branch":
        errors = branch_errors() if os.environ.get("RULES_COMMIT") or os.environ.get("RULES_PRE_PUSH") or os.environ.get("GITHUB_EVENT_NAME") == "pull_request" else []
    elif rule == "push-refs":
        check_push()
        return 0
    elif rule == "commit-form" and len(sys.argv) > 2:
        subjects = subprocess.check_output(
            ["git", "stripspace", "--strip-comments"], input=Path(sys.argv[2]).read_text(), text=True
        ).splitlines()
        subject = subjects[0] if subjects else ""
        if subject.startswith("Merge ") and subprocess.run(
            ["git", "rev-parse", "--quiet", "--verify", "MERGE_HEAD"], capture_output=True
        ).returncode == 0:
            return 0
        if autosquash := AUTOSQUASH.fullmatch(subject):
            subject = autosquash[1]
        errors = [] if COMMIT.fullmatch(subject) else [f"non-conventional commit subject: {subject}"]
    elif rule == "skill-size":
        source = Path("skills/shux/SKILL.md").read_text()
        errors = []
        if len(source.splitlines()) > 500:
            errors.append("skills/shux/SKILL.md exceeds 500 lines")
        # Parse the description scalar rather than counting YAML folding and quoting syntax.
        frontmatter = source.split("---", 2)
        if len(frontmatter) != 3 or frontmatter[0]:
            raise ValueError("skills/shux/SKILL.md needs YAML frontmatter")
        description = yaml.safe_load(frontmatter[1])["description"]
        if not isinstance(description, str) or not description.strip() or len(description) >= 1024:
            errors.append("skills/shux/SKILL.md description must contain 1–1023 characters")
    else:
        errors = diff_check(rule)
    advisory = rule in {"comment-density", "test-on-base"}
    for error in errors:
        print(f"{'warning' if advisory else 'error'} [{rule}] {error}")
    if not errors or advisory:
        print(f"✓ {rule}")
    return int(bool(errors) and not advisory)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as err:
        label = "warning" if sys.argv[1] in {"cargo-color", "comment-density", "test-on-base"} else "error"
        print(f"{label} [{sys.argv[1]}] could not complete check: {err}", file=sys.stderr)
        sys.exit(int(label == "error"))
