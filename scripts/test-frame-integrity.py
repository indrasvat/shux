#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["pyte==0.8.2"]
# ///
"""Replay a Vim startup update split across two PTY reads."""

from collections import deque
from pathlib import Path
import runpy
from types import SimpleNamespace
import unittest
from unittest.mock import patch


frame = runpy.run_path(str(Path(__file__).with_name("frame-integrity.py")))


class FragmentedVim:
    cols = 110
    rows = 42

    def __init__(self) -> None:
        self.output: deque[bytes] = deque()
        self.pages = iter((36, 72, 36))
        self.keys: list[bytes] = []
        self.now = 0.0

    def send(self, data: bytes) -> None:
        self.keys.append(data)
        if data == b"vim\r":
            self.output.extend((frame["BEGIN"] + b"\x1b[2;57HV00000", b"\x1b[39;57HV00037" + frame["END"]))
        elif data in (b"\x06", b"\x15"):
            self.output.append(frame["BEGIN"] + f"\x1b[2;57HV{next(self.pages):05}".encode() + frame["END"])

    def phase(self, _label: str) -> None:
        pass

    def read(self, timeout: float) -> bytes:
        if self.output:
            return self.output.popleft()
        self.now += timeout
        return b""

    def wait_for(self, marker: bytes) -> bytes:
        data = self.read(8)
        assert marker in data
        return data


class VimStartTest(unittest.TestCase):
    def test_initial_top_comes_from_the_complete_update(self) -> None:
        client = FragmentedVim()
        scroll_vim = frame["scroll_vim"]
        with patch.dict(scroll_vim.__globals__, time=SimpleNamespace(monotonic=lambda: client.now)):
            scroll_vim(client)
        self.assertEqual(client.keys[-3:], [b"\x06", b"\x06", b"\x15"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
