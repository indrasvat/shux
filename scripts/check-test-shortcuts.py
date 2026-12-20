#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["ast-grep-py==0.51.3"]
# ///

"""Compare test policy at the merge base with the proposed tree."""

from argparse import ArgumentParser
from collections import Counter, defaultdict
from decimal import Decimal
from io import BytesIO
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib

from ast_grep_py import SgNode, SgRoot


ROOT = Path(__file__).resolve().parents[1]
CONFIG = ".config/nextest.toml"
SHELL_DIRS = (".shux/scripts/", "scripts/", ".claude/automations/")
IGNORE_GUARD = ["bash", str(ROOT / "scripts/check-test-ignores.sh")]
UNITS = {"ns": 1, "us": 1_000, "ms": 1_000_000, "s": 10**9, "m": 60 * 10**9, "h": 3600 * 10**9}
RUST_UNITS = {"nanos": "ns", "micros": "us", "millis": "ms", "secs": "s", "mins": "m", "hours": "h"}
TIMING_CALL = re.compile(
    r"(?:(?:std|core|tokio)::time::)?Duration::(?:new|from_(nanos|micros|millis|secs|mins|hours)(?:_f(?:32|64))?)"
)
TEST_ATTR = re.compile(
    r"^#\!?\[\s*(?:(?:\w+::)*(?:test|rstest)\s*[\](]"
    r"|cfg\s*\(\s*(?:test\s*\)|all\(\s*(?:[^,()]+(?:\([^()]*\))?,\s*)*test\s*[,)]))"
)
WAIT_CALL = re.compile(r"\.\s*(?:try_recv|try_wait)\s*\(")
WAIT_TEST = r"\w+\.(?:try_wait\(\)(?:\?|\.unwrap\(\))?\.is_none|try_recv\(\)\.is_err)\(\)"
PAUSE = r"(?:(?:std::thread::|tokio::time::)?sleep\([^;]+\)(?:\.await)?|(?:std::hint::)?spin_loop\(\)|(?:std::thread::|tokio::task::)?yield_now\(\)(?:\.await)?);?"


def git(*args: str) -> str:
    return subprocess.check_output(["git", "-C", str(ROOT), *args], text=True)


def parse(source: str, language: str) -> SgNode:
    return SgRoot(source, language).root()


def find(root: SgNode, *kinds: str) -> list[SgNode]:
    return root.find_all(any=[{"kind": kind} for kind in kinds])


def diagnostics(path: str, problems: list[str], warning: bool = False) -> None:
    label = "warning" if warning else "error"
    for problem in problems:
        print(f"check-test-shortcuts: {label}: {path}: {problem}", file=sys.stderr)


def time_ns(value: str) -> Decimal | None:
    """Recognize integral or decimal unit pairs, including compound durations."""
    parts = list(re.finditer(r"(\d+(?:\.\d+)?)\s*(ns|us|ms|s|m|h)\s*", value))
    if "".join(part[0] for part in parts) != value:
        return None
    return sum((Decimal(part[1]) * UNITS[part[2]] for part in parts), Decimal())


def timeout(value: str | dict | None) -> tuple[str, int | None] | None:
    if value is None:
        return None
    return (value, None) if isinstance(value, str) else (value["period"], value.get("terminate-after"))


def config_entries(source: str) -> dict[tuple[str, str, int], dict]:
    entries = {}
    for profile, settings in tomllib.loads(source).get("profile", {}).items():
        entries[profile, "", 0] = settings
        counts: Counter[str] = Counter()
        for override in settings.get("overrides", []):
            selector = json.dumps([override.get("filter"), override.get("platform")], sort_keys=True)
            entries[profile, selector, counts[selector]] = override
            counts[selector] += 1
    return entries


def config_changes(old: str, new: str) -> tuple[list[str], list[str]]:
    before, after = config_entries(old), config_entries(new)
    errors, warnings = [], []

    def retry_count(settings: dict) -> int:
        retries = settings.get("retries", 0)
        return retries if isinstance(retries, int) else retries["count"]

    def precedence(entries: dict) -> dict[str, list[tuple]]:
        ordered = defaultdict(list)
        for key, settings in entries.items():
            if key[1] and ("retries" in settings or "slow-timeout" in settings):
                ordered[key[0]].append(key)
        return ordered

    before_order, after_order = precedence(before), precedence(after)
    for profile in before_order.keys() & after_order.keys():
        old_order, new_order = before_order[profile], after_order[profile]
        common = set(old_order) & set(new_order)
        if [key for key in old_order if key in common] != [key for key in new_order if key in common]:
            warnings.append(f"profile.{profile} reorders timeout or retry overrides; check overlapping filters")

    for key in before.keys() | after.keys():
        profile, selector, _ = key
        label = f"profile.{profile}" + (f" override {selector}" if selector else "")
        prior, current = before.get(key, {}), after.get(key, {})
        if retry_count(current) > retry_count(prior):
            errors.append(f"{label} enables or changes retries")

        def effective(entries: dict, settings: dict) -> tuple[str, int | None] | None:
            parent = entries.get((profile, "", 0), {})
            default = entries.get(("default", "", 0), {})
            return timeout(settings.get("slow-timeout", parent.get("slow-timeout", default.get("slow-timeout"))))

        if selector and "slow-timeout" not in prior and "slow-timeout" not in current:
            continue
        old_timeout, new_timeout = effective(before, prior), effective(after, current)
        if old_timeout == new_timeout or old_timeout is None:
            continue
        old_period, old_limit = old_timeout
        if new_timeout is None:
            if old_limit is not None:
                errors.append(f"{label} removes its slow-test termination limit")
            continue
        new_period, new_limit = new_timeout
        old_ns, new_ns = time_ns(old_period), time_ns(new_period)
        if old_period != new_period and (old_ns is None or new_ns is None):
            warnings.append(f"{label} changed a slow-timeout period that could not be compared")
        elif old_ns is not None and new_ns is not None and new_ns > old_ns:
            errors.append(f"{label} raises slow-timeout period from {old_period} to {new_period}")
        if old_limit is not None and (new_limit is None or new_limit > old_limit):
            errors.append(f"{label} relaxes terminate-after from {old_limit} to {new_limit}")
    return sorted(set(errors)), sorted(set(warnings))


def scoped(node: SgNode) -> bool:
    for item in [node, *node.ancestors()]:
        lead = item.prev()
        while lead is not None and lead.kind() in {"attribute_item", "line_comment", "block_comment"}:
            if TEST_ATTR.match(lead.text()):
                return True
            lead = lead.prev()
    return False


def location(node: SgNode) -> str:
    owners = []
    for parent in node.ancestors():
        if parent.kind() in {"function_item", "mod_item", "const_item", "static_item", "impl_item"}:
            name = parent.field("name") or parent.field("type")
            if name is not None:
                owners.append(name.text())
    return "::".join(reversed(owners))


def duration_calls(nodes: list[SgNode]) -> dict[tuple[str, str], list[tuple[Decimal, int]]]:
    durations = defaultdict(list)
    for node in nodes:
        callee = node.field("function")
        args = node.field("arguments")
        if callee is None or args is None:
            continue
        match = TIMING_CALL.fullmatch(callee.text())
        literal = args.named_children()
        if not match:
            continue
        values = [arg.text().replace("_", "") for arg in literal]
        if not all(re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", value) for value in values):
            continue
        if match[1] is None and len(values) == 2:
            duration = Decimal(values[0]) * UNITS["s"] + Decimal(values[1])
        elif match[1] is not None and len(values) == 1:
            duration = Decimal(values[0]) * UNITS[RUST_UNITS[match[1]]]
        else:
            continue
        # Only pair values when the containing statement agrees after removing
        # the duration expression. Moving or adding a wait is ambiguous.
        site = next(
            (parent for parent in node.ancestors()
             if parent.kind() in {"let_declaration", "expression_statement", "const_item", "static_item"}),
            node.parent(),
        )
        if site is None:
            continue
        left = site.text().replace(node.text(), "<duration>", 1)
        key = (location(node), "".join(left.split()))
        durations[key].append((duration, node.range().start.line + 1))
    return durations


def shell_shortcut(node: SgNode) -> str | None:
    words = [child.text().strip("'\"") for child in node.named_children() if child.kind() != "variable_assignment"]
    while words and (
        words[0] in {"sudo", "command", "env", "exec", "rtk", "proxy"}
        or words[0].endswith("/no_leak_guard.sh")
    ):
        words.pop(0)
    end = words.index("--") if "--" in words else len(words)
    if not words:
        return None
    command = PurePosixPath(words[0]).name
    if command in {"pgrep", "pkill"} and any(
        re.fullmatch(r"-[a-zA-Z]*f[a-zA-Z]*|--full", arg) for arg in words[1:end]
    ):
        return f"argv-wide process matching: {' '.join(words)}"
    start = 2 if len(words) > 1 and words[1].startswith("+") else 1
    cargo_test = command == "cargo" and (
        words[start:start + 1] == ["test"] or words[start:start + 2] == ["nextest", "run"]
    )
    fallback = command == "run-cargo-test.sh" or (
        command == "bash" and len(words) > 1 and words[1].endswith("/run-cargo-test.sh")
    )
    if cargo_test or fallback:
        args = words[start:]
        serial = re.compile(r"--test-threads=1|-j=?1|--jobs=1")
        if any(serial.fullmatch(arg) for arg in args) or any(
            flag in {"--test-threads", "-j", "--jobs"} and count == "1" for flag, count in zip(args, args[1:])
        ):
            return f"serial Cargo test flag: {' '.join(words)}"
    if command == "cargo" and words[start:start + 2] == ["nextest", "run"]:
        args = words[start + 2:end]
        if any(re.fullmatch(r"--retries=0*[1-9][0-9]*", arg) for arg in args) or any(
            flag == "--retries" and re.fullmatch(r"0*[1-9][0-9]*", count)
            for flag, count in zip(args, args[1:])
        ):
            return f"nextest enables command-line retries: {' '.join(words)}"
    return None


def unsafe_commands(path: str, source: str) -> Counter[str]:
    if path == "Makefile":
        source = re.sub(r"\\\n[\t ]*", " ", source)
        source = "\n".join(
            line.lstrip("\t").lstrip("@+-") if line.startswith("\t") else line.split("=", 1)[1]
            for line in source.splitlines()
            if line.startswith("\t") or re.match(r"^NEXTEST_RUN\s*[:?+]?=", line)
        )
    return Counter(match for node in find(parse(source, "bash"), "command") if (match := shell_shortcut(node)))


def rust_scans(source: str, whole: bool, kit: bool) -> tuple[dict, Counter[str], Counter[str]]:
    root = parse(source, "rust")
    whole |= any(n.kind() == "inner_attribute_item" and TEST_ATTR.match(n.text()) for n in root.children())
    calls = [n for n in find(root, "call_expression") if whole or scoped(n)]
    problems, warnings = Counter(), Counter()
    if root.find(kind="ERROR") is not None:
        warnings["unparsed Rust syntax can hide shortcut checks"] += 1
    for node in find(root, "while_expression", "loop_expression") if not kit else []:
        if not whole and not scoped(node):
            continue
        body = node.field("body")
        condition = node.field("condition")
        if body is None:
            continue
        compact = "".join(body.text().split())
        if condition is not None and re.fullmatch(WAIT_TEST, "".join(condition.text().split())) and re.fullmatch(
            rf"\{{(?:{PAUSE})?\}}", compact,
        ):
            problems[f"hand-rolled wait: {node.text().splitlines()[0].strip()}"] += 1
        elif condition is None and re.fullmatch(
            rf"\{{if(?:letSome\(\w+\)=)?\w+\.(?:try_recv\(\)\.is_ok|try_wait\(\)(?:\?|\.unwrap\(\))?\.is_some)\(\)\{{break;?\}};?(?:{PAUSE})?\}}",
            compact,
        ):
            problems[f"hand-rolled wait: {location(node)}: {compact}"] += 1
        elif WAIT_CALL.search(node.text()) or re.search(r"\bsleep(?:_until)?\s*\(", node.text()):
            warnings[f"review possible polling loop in {location(node)}: {node.text().splitlines()[0].strip()}"] += 1
    for node in find(root, "call_expression"):
        text = node.text()
        if re.match(r'(?:std::process::)?Command::new\(\s*"(?:[^"]*/)?(?:pgrep|pkill)"\s*\)', text):
            parent = node.parent()
            if parent is not None and parent.kind() == "field_expression":
                continue
            flag = re.search(r'"(?:-[a-zA-Z]*f[a-zA-Z]*|--full)"', text)
            if flag:
                problems[f"argv-wide process matching: {text}"] += 1
    return duration_calls(calls), problems, warnings


def compare_rust(path: str, old: str, new: str, whole: bool) -> tuple[list[str], list[str]]:
    kit = path.startswith("crates/shux-testkit/")
    old_d, old_p, old_w = rust_scans(old, whole, kit)
    new_d, new_p, new_w = rust_scans(new, whole, kit)
    errors = list(new_p - old_p)
    warnings = list(new_w - old_w)
    for key in old_d.keys() & new_d.keys():
        prior, current = old_d[key], new_d[key]
        if len(prior) == len(current) == 1 and prior[0][0] < current[0][0]:
            errors.append(f"line {current[0][1]}: {key[0]} lengthens a Duration from {prior[0][0]}ns to {current[0][0]}ns")
        elif len(prior) == len(current) and any(
            previous < changed for (previous, _), (changed, _) in zip(sorted(prior), sorted(current), strict=True)
        ):
            warnings.append(f"{key[0]} lengthens a Duration at a repeated call site")
        elif len(prior) != len(current) and max(prior)[0] < max(current)[0]:
            warnings.append(f"{key[0]} gains a larger Duration at a repeated call site")
    moved_from = {name for name, _ in old_d.keys() - new_d.keys()}
    moved_to = {name for name, _ in new_d.keys() - old_d.keys()}
    warnings.extend(f"{name}: compare Duration values at rewritten call sites" for name in moved_from & moved_to)
    return sorted(errors), sorted(warnings)


def ignores(source: str) -> list[tuple[str, str]]:
    if "ignore" not in source:
        return []
    with tempfile.NamedTemporaryFile(mode="w", suffix=".rs") as file:
        file.write(source)
        file.flush()
        output = subprocess.check_output([*IGNORE_GUARD, "--scan", file.name], text=True)
        return [tuple(line.removeprefix(file.name).split("\t", 1)) for line in output.splitlines()]


def new_ignores(path: str, old: str, new: str) -> list[str]:
    prior = Counter(reason for _, reason in ignores(old))
    records = []
    for line, reason in ignores(new):
        if prior[reason]:
            prior[reason] -= 1
        else:
            records.append(f"{path}{line}\t{reason}\n")
    return records


def test_only_files(head: str | None) -> set[str]:
    def scan(root: Path) -> set[str]:
        result = subprocess.check_output(["bash", str(ROOT / "scripts/test-only-files.sh"), str(root)], text=True)
        return {row.split("\t", 1)[0] for row in result.splitlines()}

    if head is None:
        return scan(ROOT)
    source = subprocess.check_output(["git", "-C", str(ROOT), "archive", head, "crates"])
    with tempfile.TemporaryDirectory() as tmp, tarfile.open(fileobj=BytesIO(source)) as archive:
        archive.extractall(tmp, members=(m for m in archive if m.isfile() and m.name.endswith(".rs")),
                           filter="data")
        return scan(Path(tmp))


def check(base: str, head: str | None, file: str | None) -> bool:
    if file and file not in {CONFIG, "Makefile"} and not (file.startswith("crates/") and file.endswith(".rs")) and not (
        file.startswith(SHELL_DIRS) and file.endswith(".sh")
    ):
        return True
    merge_base = git("merge-base", base, head or "HEAD").strip()
    changes = iter(git("diff", "--name-status", "-z", "-M", merge_base, *([head] if head else [])).split("\0"))
    paths = {}
    for status in changes:
        if not status:
            break
        old_path = next(changes)
        if status.startswith("R"):
            paths[next(changes)] = old_path
        else:
            paths[old_path] = old_path
    if head is None:
        for added in git("ls-files", "--others", "--exclude-standard", "-z").split("\0"):
            if added:
                paths[added] = added
    if file:
        paths = {file: paths[file]} if file in paths else {}
    test_only = test_only_files(head) if any(path.startswith("crates/") and path.endswith(".rs") for path in paths) else set()

    def source(tree: str | None, path: str) -> str:
        if tree is None:
            target = ROOT / path
            return target.read_text() if target.is_file() and not target.is_symlink() else ""
        result = git("ls-tree", "-z", tree, "--", path)
        return git("show", f"{tree}:{path}") if result else ""

    passed = True
    records = []
    hook_warnings = []
    for path, old_path in sorted(paths.items()):
        if path == CONFIG:
            errors, warnings = config_changes(source(merge_base, old_path), source(head, path))
        elif path.startswith("crates/") and path.endswith(".rs"):
            parts = PurePosixPath(path).parts
            whole = path in test_only or path.startswith("crates/shux-testkit/") or (len(parts) > 3 and parts[2] == "tests")
            old, new = source(merge_base, old_path), source(head, path)
            errors, warnings = compare_rust(path, old, new, whole)
            records.extend(new_ignores(path, old, new))
        elif path == "Makefile" or path.endswith(".sh"):
            errors = sorted(unsafe_commands(path, source(head, path)) - unsafe_commands(path, source(merge_base, old_path)))
            warnings = []
        else:
            continue
        diagnostics(path, errors)
        if file and warnings:
            hook_warnings.extend(warnings)
        else:
            diagnostics(path, warnings, warning=True)
        passed &= not errors
    if records:
        result = subprocess.run([*IGNORE_GUARD, "--validate"], input="".join(records), text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        if result.returncode:
            diagnostics("test ignores", result.stdout.splitlines())
            passed = False
    if hook_warnings and passed:
        print(json.dumps({"hookSpecificOutput": {"hookEventName": "PostToolUse",
                                                 "additionalContext": "\n".join(f"Warning: {file}: {message}" for message in hook_warnings)}}))
    elif hook_warnings and file:
        diagnostics(file, hook_warnings, warning=True)
    return passed


def self_test() -> None:
    base = '[profile.default]\nretries = 0\nslow-timeout = { period = "30s", terminate-after = 4 }\n'
    for description, new in [
        ("nextest retries", base.replace("retries = 0", "retries = { count = 1 }")),
        ("slow-timeout period", base.replace('"30s"', '"1m"')),
        ("terminate-after", base.replace("terminate-after = 4", "terminate-after = 5")),
        ("remove terminate-after", base.replace(', terminate-after = 4', '')),
    ]:
        assert config_changes(base, new)[0], description
        print(f"  ✓ rejects {description}")
    assert config_changes(base, base) == ([], [])
    cases = [
        ("Duration", "#[test] fn t() { wait(Duration::from_secs(2)); }",
         "#[test] fn t() { wait(Duration::from_millis(2_001)); }"),
        ("BUDGET", "const BUDGET: Duration = Duration::from_secs(1);",
         "const BUDGET: Duration = Duration::new(1, 1);"),
        ("busy wait", "", "#[test] fn t() { while child.try_wait().unwrap().is_none() {} }"),
        ("poll with sleep", "", "#[test] fn t() { loop { if rx.try_recv().is_ok() { break; } sleep(time); } }"),
        ("argv-wide process match", "", '#[test] fn t() { Command::new("pkill").arg("-f").arg("shux"); }'),
    ]
    for description, old, new in cases:
        path = "crates/shux-testkit/src/lib.rs" if description == "BUDGET" else "crates/shux/src/lib.rs"
        assert compare_rust(path, old, new, description == "BUDGET")[0], description
        print(f"  ✓ rejects {description}")
    assert compare_rust("crates/shux/src/lib.rs", "", "fn t() { while rx.try_recv().is_err() {} }", False) == ([], [])
    assert compare_rust("crates/shux/src/lib.rs", "",
                        "#[cfg(all(unix, test))] fn t() { while rx.try_recv().is_err() {} }", False)[0]
    assert compare_rust("crates/shux/src/lib.rs", "",
                        "mod tests { #![cfg(test)] } fn t() { while rx.try_recv().is_err() {} }", False) == ([], [])
    assert compare_rust("crates/shux/tests/test.rs", "", "", True) == ([], [])
    assert not unsafe_commands("scripts/test.sh", "# pkill -f shux\necho pkill -f\npgrep -- -f\n")
    assert unsafe_commands("scripts/test.sh", "if command pgrep -if shux; then sudo /usr/bin/pkill --full shux; fi")
    assert unsafe_commands("Makefile", "NEXTEST_RUN = cargo +stable nextest run --retries=1")
    assert unsafe_commands("Makefile", "test:\n\t@cargo nextest run --retries \\\n\t 1")
    assert not unsafe_commands("scripts/test.sh", 'cargo nextest run --retries 0 -- --retries 1\necho "cargo nextest run --retries 1"')
    assert unsafe_commands("scripts/test.sh", "cargo test -- --test-threads=1")
    assert unsafe_commands("scripts/test.sh", "cargo nextest run -j 1")
    assert not unsafe_commands("scripts/test.sh", "cargo build -j 1")
    assert unsafe_commands("Makefile", "\t@.shux/scripts/no_leak_guard.sh bash scripts/run-cargo-test.sh --workspace -- --test-threads=1")
    assert not unsafe_commands("scripts/test.sh", "cargo nextest run -j 8")
    assert not unsafe_commands("scripts/test.sh", 'cargo nextest run --retries $N 1\ncargo nextest run "--retries 1"')
    print("  ✓ rejects a positive nextest --retries flag")
    assert not new_ignores("test.rs", '#[ignore = "see #1"]\nfn t() {}', '\n#[ignore = "see #1"]\nfn t() {}')
    records = new_ignores("test.rs", "", "#[test]\n#[ignore]\nfn t() {}")
    result = subprocess.run([*IGNORE_GUARD, "--validate"], input="".join(records), text=True, capture_output=True)
    assert result.returncode == 1 and "bare ignore" in result.stdout
    print("  ✓ rejects a bare ignore and accepts empty input")


def main() -> int:
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="origin/main")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--head", help="check this commit instead of the working tree")
    mode.add_argument("--hook", action="store_true", help="read a Claude PostToolUse payload from stdin")
    mode.add_argument("--pre-push", action="store_true", help="read Git's pushed refs from stdin")
    parser.add_argument("--self-test", action="store_true", help="exercise each rule before checking the diff")
    args = parser.parse_args()
    try:
        if args.self_test:
            self_test()
        file = None
        if args.hook:
            path = json.load(sys.stdin)["tool_input"].get("file_path")
            if not path or not Path(path).resolve().is_relative_to(ROOT):
                return 0
            file = Path(path).resolve().relative_to(ROOT).as_posix()
        heads = [args.head]
        if args.pre_push:
            heads = []
            for line in sys.stdin:
                _, sha, _, _ = line.split()
                if sha.strip("0"):
                    heads.append(sha)
        if not all(check(args.base, head, file) for head in heads):
            return 2 if args.hook else 1
    except (OSError, subprocess.CalledProcessError, tarfile.TarError, ValueError, KeyError) as err:
        diagnostics("cannot complete the check", [str(err)])
        return 2 if args.hook else 1
    if not args.hook:
        print("✓ no test shortcuts added")
    return 0


if __name__ == "__main__":
    sys.exit(main())
