#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["pyte==0.8.2"]
# ///
"""Replay hand-made updates: a split Vim startup, a late frame, a new split."""

import base64
from collections import deque
from contextlib import redirect_stdout
from io import BytesIO, StringIO
import json
import os
from pathlib import Path
import runpy
import signal
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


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


class TypedSplit(FragmentedVim):
    """tmux leaves the cursor in the new pane and writes the typed word there, just before a flood redraw."""

    wait_for_text = frame["AttachPty"].wait_for_text

    def __init__(self) -> None:
        super().__init__()
        self.output.append(b"\x1b[1;57Hsplit-ready\x1b[2;57H")

    def send(self, data: bytes) -> None:
        if data == b"split-typed\r":
            self.output.append(b"split-typed" + frame["BEGIN"] + b"\x1b[HB00000001  Compiling crate" + frame["END"])


class SplitTest(unittest.TestCase):
    def test_a_word_written_at_the_cursor_is_seen_before_a_flood_redraw(self) -> None:
        client = TypedSplit()
        scenario = frame["vim_scenario"]
        typed = Mock(side_effect=InterruptedError)
        fakes = {"command": Mock(), "scroll_vim": typed, "time": SimpleNamespace(monotonic=lambda: client.now)}
        with tempfile.TemporaryDirectory() as area, patch.dict(scenario.__globals__, fakes):
            with self.assertRaises(InterruptedError):
                scenario(client, "tmux", [], {}, Path(area), flood=True)
        typed.assert_called_once_with(client)


def update(rows: dict[int, str]) -> dict[str, object]:
    text = "".join(f"\x1b[{row};1H\x1b[K{text}" for row, text in rows.items()).encode()
    return {"kind": "output", "data": base64.b64encode(frame["BEGIN"] + text + frame["END"]).decode()}


def build(first: int, count: int) -> dict[int, str]:
    return {row + 2: f"│B{first + row:08d}  Compiling crate" for row in range(count)}


class CheckTest(unittest.TestCase):
    COLS = 40
    ROWS = 9

    def defects(self, phase: str, *records: dict[str, object]) -> str:
        """The torn and blank rows `check` finds in a shux recording of `records`."""
        size = {"kind": "size", "cols": self.COLS, "rows": self.ROWS}
        start = [size, update(build(1, 6) | {1: "top", 8: "end", 9: "frame-ready split-typed"}), {"kind": "phase", "label": phase}]
        with tempfile.NamedTemporaryFile("w", suffix=".jsonl") as log:
            for n, record in enumerate([*start, *records, {"kind": "end"}]):
                print(json.dumps({"t": n / 10, **record}), file=log)
            log.flush()
            with redirect_stdout(StringIO()):
                errors = frame["check"](Path(log.name), "shux", False)
        return "\n".join(e for e in errors if "mixed rows" in e or "went blank" in e or "never repainted" in e)

    SMALLER = {"kind": "size", "cols": 40, "rows": 7}
    REPAINT = update(build(20, 4) | {1: "top", 6: "end", 7: "status"})

    def test_a_frame_drawn_before_a_resize_is_read_at_its_own_size(self) -> None:
        self.assertEqual(self.defects("resize-live", self.SMALLER, update(build(4, 6)), self.REPAINT), "")

    def test_torn_rows_around_a_resize_are_found(self) -> None:
        torn = update(dict(list(build(4, 6).items())[:3]))
        self.assertIn("mixed rows", self.defects("resize-live", self.SMALLER, torn, self.REPAINT))
        self.assertIn("mixed rows", self.defects("resize-live", self.SMALLER, self.REPAINT, torn))
        repaint = update(build(20, 2) | {4: "│B00000099"} | {1: "top", 5: "│B00000023", 6: "end", 7: "status"})
        self.assertIn("mixed rows", self.defects("resize-live", self.SMALLER, repaint))

    def test_a_full_frame_of_the_taller_size_is_not_the_repaint(self) -> None:
        late = update(build(4, 5) | {1: "top", 7: "│B00000099", 8: "end", 9: "status"})
        self.assertIn("mixed rows", self.defects("resize-live", self.SMALLER, late, self.REPAINT))

    def test_a_resize_that_brings_no_repaint_is_found(self) -> None:
        self.assertIn("never repainted at 40x7", self.defects("resize-live", self.SMALLER))


class ResizeCheckTest(unittest.TestCase):
    """A 110-column host, whose log rows reach at most column 108."""

    COLS, ROWS = 110, 9

    def defects(self, phase: str | None = None, frame_drawn: dict[str, object] | None = None) -> str:
        """What `check_resize` finds when one phase draws this frame instead of a good one."""
        records: list[dict[str, object]] = [{"kind": "size", "cols": self.COLS, "rows": self.ROWS}]
        for name in ("jump", "drag", "new-split"):
            drawn = frame_drawn if name == phase and frame_drawn else self.drawn(name)
            records += [{"kind": "phase", "label": name}, drawn]
        return self.check([*records, *self.resized_inside_a_frame(), {"kind": "end"}])

    def resized_inside_a_frame(self, left_out: int = 0) -> list[dict[str, object]]:
        """A taller size that lands after two rows of a newer frame, which ends without its last log rows."""
        rows = [f"\x1b[{row};1H\x1b[2K{line}".encode() for row, line in build(4, 6).items()]
        rest = b"".join(rows[2:len(rows) - left_out])
        return [
            {"kind": "phase", "label": "cut"}, self.drawn("cut"),
            {"kind": "output", "data": base64.b64encode(frame["BEGIN"] + b"".join(rows[:2])).decode()},
            {"kind": "size", "rows": self.ROWS + 2},
            {"kind": "output", "data": base64.b64encode(rest + (b"\x18" if left_out else frame["END"])).decode()},
            {"kind": "phase", "label": "cut-shown"},
        ]

    def check(self, records: list[dict[str, object]]) -> str:
        with tempfile.NamedTemporaryFile("w", suffix=".jsonl") as log:
            for n, record in enumerate(records):
                print(json.dumps({"t": n / 10, "cols": self.COLS, "rows": self.ROWS, **record}), file=log)
            log.flush()
            with redirect_stdout(StringIO()):
                return "\n".join(frame["check_resize"](Path(log.name)))

    def drawn(self, phase: str, rows: dict[int, str] | None = None) -> dict[str, object]:
        title, page = "╭─ log ─╮", rows or build(1, 6)
        if phase == "new-split":
            title = "╭" + "─" * 54 + "┬" + "─" * 53 + "╮"
            page = rows or {row: f"│B{row // 2:08d}  Compiling" if row % 2 == 0 else "│==" for row in range(2, 8)}
        return update(page | {1: title, 8: "╰─", 9: "frames"})

    def test_good_frames_pass(self) -> None:
        self.assertEqual(self.defects(), "")

    def test_a_pane_that_fills_late_is_found(self) -> None:
        self.assertIn("jump drew a pane without its rows", self.defects("jump", self.drawn("jump", {**dict.fromkeys(range(2, 8), "│"), **build(1, 2)})))

    def test_a_split_that_shows_the_right_end_of_the_wide_pane_is_found(self) -> None:
        cut = {row: f"│0{row}  Compiling" for row in range(2, 8)}
        self.assertIn("new-split drew a pane without its rows", self.defects("new-split", self.drawn("new-split", cut)))

    def test_rows_of_two_moments_are_found(self) -> None:
        self.assertIn("jump mixed rows", self.defects("jump", self.drawn("jump", build(1, 5) | {7: "│B00000099"})))

    def test_only_an_erase_that_reaches_the_edge_stops_iterm2_joining_rows(self) -> None:
        # The third log row ends exactly at the edge of a host two columns narrower.
        rows = build(1, 6)
        rows[4] = rows[4].ljust(self.COLS - 2, "=")
        lines = {1: "╭─ log ─╮"} | rows | {8: "╰─", 9: "frames"}

        def painted(before: str, after: str) -> dict[str, object]:
            text = "\x1b[?7l" + "".join(f"\x1b[{row};1H{before}{line}{after}" for row, line in lines.items())
            return {"kind": "output", "data": base64.b64encode(frame["BEGIN"] + text.encode() + frame["END"]).decode()}

        self.assertIn("drag left rows iTerm2 joins in 1 of 1 frames, first row 4 at 108 columns", self.defects("drag", painted("", "\x1b[K")))
        self.assertEqual(self.defects("drag", painted("\x1b[2K", "")), "")
        self.assertEqual(self.defects("drag", painted("\x1b[K", "")), "")

    def test_a_frame_a_resize_leaves_half_drawn_is_found(self) -> None:
        phases = [record for name in ("jump", "drag", "new-split") for record in ({"kind": "phase", "label": name}, self.drawn(name))]
        found = self.check([{"kind": "size"}, *phases, *self.resized_inside_a_frame(left_out=2), {"kind": "end"}])
        self.assertIn("a resize left a frame half drawn 1 times in 1, first 7 above 5", found)

    def test_a_recording_without_every_phase_fails(self) -> None:
        start = {"kind": "size"}
        self.assertIn("incomplete", self.check([start, {"kind": "end"}]))
        self.assertIn("incomplete", self.check([start, {"kind": "phase", "label": "jump"}, self.drawn("jump"), {"kind": "end"}]))
        self.assertIn("incomplete", self.check([]))


class CloseTest(unittest.TestCase):
    def test_a_client_left_stopped_is_closed(self) -> None:
        # It catches the signals, as the attach client does.
        program = 'trap "exit 0" HUP TERM; echo ready; while :; do read -r line; done'
        client = frame["AttachPty"](["/bin/sh", "-c", program], dict(os.environ), BytesIO(), 80, 24)
        client.wait_for(b"ready")
        os.kill(client.pid, signal.SIGSTOP)
        os.waitpid(client.pid, os.WUNTRACED)
        hung = []

        def end_the_wait(*args: object) -> None:
            hung.append(True)
            os.kill(client.pid, signal.SIGKILL)

        previous = signal.signal(signal.SIGALRM, end_the_wait)
        signal.alarm(5)
        try:
            client.close()
        finally:
            signal.alarm(0)
            signal.signal(signal.SIGALRM, previous)
        self.assertFalse(hung, "close waited for a client that was still stopped")


if __name__ == "__main__":
    unittest.main(verbosity=2)
