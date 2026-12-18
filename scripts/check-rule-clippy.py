#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = []
# ///

"""Collect compiler-resolved rule violations once for the four Rust targets."""

import json
import os
from pathlib import Path
import subprocess
import sys


LINTS = {
    "cli-print": ("print_stdout", "print_stderr"),
    "production-panic": ("panic",),
    "unwrap-reason": ("unwrap_used", "allow_attributes_without_reason"),
    "unsafe-reason": ("undocumented_unsafe_blocks",),
}


def main() -> None:
    output = Path(sys.argv[1])
    output.unlink(missing_ok=True)
    command = [
        "cargo", "clippy", "--workspace", "--lib", "--bins", "--color", "never",
        "--locked", "--message-format=json", "--",
        *[f"-Wclippy::{lint}" for lint in LINTS["unwrap-reason"]],
        *[f"--force-warn=clippy::{lint}" for rule, group in LINTS.items() if rule != "unwrap-reason" for lint in group],
        "--cap-lints", "warn",
    ]
    print("+", " ".join(command), flush=True)
    env = dict(os.environ, CLIPPY_CONF_DIR=str(Path.cwd()))
    reports = {name: [] for name in LINTS}
    lookup = {f"clippy::{lint}": name for name, group in LINTS.items() for lint in group}
    with subprocess.Popen(command, env=env, stdout=subprocess.PIPE, text=True) as proc:
        assert proc.stdout is not None
        for line in proc.stdout:
            report = json.loads(line)
            if report["reason"] != "compiler-message":
                continue
            message = report["message"]
            rule = lookup.get((message["code"] or {}).get("code"))
            if not rule:
                if message["level"] == "error":
                    print(message["rendered"], file=sys.stderr)
                continue
            for span in message["spans"]:
                if not span["is_primary"]:
                    continue
                path = span["file_name"]
                if rule == "cli-print" and path == "crates/shux/src/style.rs":
                    continue
                snippet = "\n".join(part["text"] for part in span["text"])
                if message["code"]["code"] == "clippy::allow_attributes_without_reason" and not any(
                    f"clippy::{lint}" in snippet
                    for lint in ("unwrap_used", "undocumented_unsafe_blocks", "panic", "print_stdout", "print_stderr")
                ):
                    continue
                reports[rule].append([path, span["line_start"], snippet, message["message"]])
        if proc.wait():
            raise SystemExit("Clippy failed before the rule diagnostics were complete")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(reports), encoding="utf-8")


if __name__ == "__main__":
    main()
