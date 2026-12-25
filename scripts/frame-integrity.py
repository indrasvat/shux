#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["pyte==0.8.2"]
# ///
"""Record and independently replay a real multiplexer attach client."""

import argparse
import base64
from collections import Counter
from collections.abc import Callable
from contextlib import suppress
import errno
import fcntl
import json
import os
from pathlib import Path
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
from typing import BinaryIO

import pyte
from pyte import modes


BEGIN = b"\x1b[?2026h"
END = b"\x1b[?2026l"
REFRESH = b"\x02r"
TICK = 1 / 60
HOLD = 3.0
QUIET = 1.0
FLOOD_BYTES = 40 * 1024 * 1024
FLOOD_HELD = (20, 0.05)
FLOOD_LIVE = (64, 0.005)
COPY_SIZE = (104, 40)
FINAL_SIZE = (132, 45)
# Enough history that shux puts off a pane's rewrap, in rows of every length up
# to the edge of a 110-column window. A window of that height shows them all.
RESIZE_HISTORY = 50_000
RESIZE_ROWS = range(72, 108)
RESIZE_START, RESIZE_BIG, RESIZE_SMALL = (110, 42), (200, 60), (80, 24)
BUILD_ROW = re.compile(r"\bB(\d{8})\b")
CURSOR_ROW = re.compile(rb"\x1b\[(\d+);\d+H")
VIM_ROW = re.compile(r"\bV(\d{5})\b")
VIM_RULER = re.compile(r"\d+,\d+ +(?:Top|Bot|\d+%)")
TERMINAL_SETUP = re.compile(rb"(?:\x1b\[\?(?:1049|1000|1002|1004|1006|2004)h|\x1b\[>0u)*")
BUILD_VIEW_PHASES = {
    "wheel", "copy", "held", "resize-copy", "resize-copy-settled", "resize-live", "split", "vim", "vim-resize", "drain",
    "final-resize",
}


class Screen(pyte.Screen):
    def report_device_status(self, *args: object, **kwargs: object) -> None:
        pass

    def scroll_up(self, count: int = 1, *, private: bool = False) -> None:
        if not private:
            self.scroll_region(count or 1)

    def scroll_down(self, count: int = 1, *tracking: int, private: bool = False) -> None:
        if not tracking and not private:
            self.scroll_region(-(count or 1))

    def scroll_region(self, offset: int) -> None:
        top, bottom = self.margins or (0, self.lines - 1)
        rows = range(top, bottom + 1)
        for row in rows if offset > 0 else reversed(rows):
            source = row + offset
            if top <= source <= bottom and source in self.buffer:
                self.buffer[row] = self.buffer[source]
            else:
                self.buffer.pop(row, None)
        self.dirty.update(rows)


class NarrowedHost(Screen):
    """An iTerm2 window that has just narrowed: it has marked every row as wrapped onto the next.

    A row loses the mark when an erase reaches its last column, or when text runs
    past that column. A row that keeps it joins the next one once the window grows.
    """

    def __init__(self, client: Screen, narrower: int) -> None:
        super().__init__(client.columns - narrower, client.lines)
        self.mode = set(client.mode)
        self.wrapped = set(range(self.lines))

    def draw(self, data: str) -> None:
        for char in data:
            # With text filling the row exactly, the cursor waits past the edge.
            if self.cursor.x == self.columns and modes.DECAWM not in self.mode:
                self.wrapped.discard(self.cursor.y)
            super().draw(char)

    def erase_in_line(self, how: int = 0, private: bool = False) -> None:
        if how == 2 or how == 0 and self.cursor.x < self.columns:
            self.wrapped.discard(self.cursor.y)
        super().erase_in_line(how, private)

    def erase_characters(self, count: int | None = None) -> None:
        if self.cursor.x + (count or 1) >= self.columns:
            self.wrapped.discard(self.cursor.y)
        super().erase_characters(count)


def joined_row(frame: bytes, client: Screen) -> str | None:
    """A row of `frame` a narrower iTerm2 window would join to the one below it."""
    for narrower in range(1, 7):
        host = NarrowedHost(client, narrower)
        ByteStream(host).feed(frame)
        for row in sorted(host.wrapped - {host.lines - 1}):
            return f"row {row + 1} at {host.columns} columns: {host.display[row].rstrip()!r}"
    return None


class ByteStream(pyte.ByteStream):
    # pyte 0.8.2 lacks CSI S/T, which tmux uses to scroll a margin region.
    csi = pyte.ByteStream.csi | {"S": "scroll_up", "T": "scroll_down"}
    events = pyte.ByteStream.events | {"scroll_up", "scroll_down"}


def paints_all(frame: bytes, rows: int) -> bool:
    return {int(row) for row in CURSOR_ROW.findall(frame)} == set(range(1, rows + 1))


class Replay:
    """Delay presentation during sync, even when a delimiter spans PTY reads.

    With `repaints`, a new size starts at the frame that addresses all of its
    rows: frames drawn before the client heard of it are judged at the old one.
    """

    def __init__(
        self, cols: int, rows: int, inspect: Callable[[float, tuple[str, ...], str], None], *, repaints: bool = False,
    ) -> None:
        self.screen = Screen(cols, rows)
        self.stream = ByteStream(self.screen)
        self.inspect = inspect
        self.pending = b""
        self.sync = False
        self.frame = bytearray()
        self.frames: list[float] = []
        self.startup_outside = bytearray()
        self.outside = 0
        self.next_tick = 0.0
        self.bad_delimiters = 0
        self.resize_revision = 0
        self.frame_revision = 0
        self.visible = tuple(self.screen.display)
        self.repaints = repaints
        self.new_size: tuple[int, int] | None = None
        self.unplaced = bytearray()

    def shown(self) -> tuple[str, ...]:
        return self.visible if self.sync else tuple(self.screen.display)

    def advance(self, t: float) -> None:
        while self.next_tick < t:
            if not self.sync:
                self.visible = tuple(self.screen.display)
            self.inspect(self.next_tick, self.visible, "sample")
            self.next_tick += TICK

    def feed(self, t: float, data: bytes) -> None:
        self.advance(t)
        buf = self.pending + data
        while buf:
            index = buf.find(b"\x1b[?2026")
            if index < 0:
                index = len(buf)
                for size in range(min(len(buf), len(BEGIN) - 1), 0, -1):
                    if BEGIN.startswith(buf[-size:]):
                        index -= size
                        break
            if index:
                self.feed_cells(buf[:index])
                buf = buf[index:]
            if len(buf) < len(BEGIN):
                break
            if buf.startswith(BEGIN):
                self.bad_delimiters += self.sync
                self.sync = True
                self.frame.clear()
                self.frame_revision = self.resize_revision
                buf = buf[len(BEGIN):]
            elif buf.startswith(END):
                self.bad_delimiters += not self.sync
                self.place()
                self.sync = False
                self.frames.append(t)
                self.visible = tuple(self.screen.display)
                self.inspect(t, self.visible, "ESU")
                buf = buf[len(END):]
            else:
                self.feed_cells(buf[:1])
                buf = buf[1:]
        self.pending = buf

    def feed_cells(self, data: bytes) -> None:
        if not self.sync:
            if self.frames:
                self.outside += len(data)
            else:
                self.startup_outside.extend(data)
        else:
            self.frame.extend(data)
            if self.new_size:
                self.unplaced.extend(data)
                return
        self.stream.feed(data)

    def place(self) -> None:
        """Draw a frame that ended after a resize, at the size it was drawn for."""
        if self.new_size:
            cols, rows = self.new_size
            if paints_all(self.unplaced, rows):
                self.screen.resize(lines=rows, columns=cols)
                self.new_size = None
        self.stream.feed(bytes(self.unplaced))
        self.unplaced.clear()

    def resize(self, t: float, cols: int, rows: int) -> None:
        self.advance(t)
        if not self.repaints:
            self.screen.resize(lines=rows, columns=cols)
            self.resize_revision += 1
        elif (cols, rows) != (self.screen.columns, self.screen.lines) or self.new_size:
            self.new_size = (cols, rows)


class ShowsOnResize(Replay):
    """Ghostty and iTerm2: a resize ends the hiding, so a half-drawn update shows."""

    def resize(self, t: float, cols: int, rows: int) -> None:
        super().resize(t, cols, rows)
        self.sync = False


class AttachClosed(RuntimeError):
    pass


class AttachPty:
    def __init__(self, argv: list[str], env: dict[str, str], log: BinaryIO, cols: int, rows: int) -> None:
        self.start = time.monotonic()
        self.log = log
        self.cols, self.rows = cols, rows
        self.queries = self.drawn = b""
        self.in_frame = False
        self.pid, self.fd = os.forkpty()
        if self.pid == 0:
            try:
                fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
                os.execvpe(argv[0], argv, env)
            except OSError as error:
                os.write(2, str(error).encode())
                os._exit(127)

    def record(self, kind: str, **fields: object) -> None:
        self.log.write((json.dumps({"t": time.monotonic() - self.start, "kind": kind, **fields}) + "\n").encode())

    def send(self, data: bytes) -> None:
        os.write(self.fd, data)
        self.record("input", data=base64.b64encode(data).decode())

    def resize(self, cols: int, rows: int, *, between_frames: bool = True) -> None:
        # Read what was drawn for the old size first, up to the gap after a frame:
        # replayed at the new size, it would look torn.
        expires = time.monotonic() + 1
        while between_frames and (remaining := expires - time.monotonic()) > 0 and (
            self.in_frame or select.select([self.fd], [], [], 0)[0]
        ):
            self.read(remaining)
        self.cols, self.rows = cols, rows
        self.record("size", cols=cols, rows=rows)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    def read_for(self, seconds: float) -> None:
        expires = time.monotonic() + seconds
        while (remaining := expires - time.monotonic()) > 0:
            self.read(remaining)

    def phase(self, label: str) -> None:
        self.record("phase", label=label)

    def read(self, timeout: float) -> bytes:
        if not select.select([self.fd], [], [], timeout)[0]:
            return b""
        try:
            data = os.read(self.fd, 65536)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            raise AttachClosed("attach client closed unexpectedly") from error
        if not data:
            raise AttachClosed("attach client closed unexpectedly")
        self.record("output", data=base64.b64encode(data).decode())
        parts = {
            b"\x1b[c": b"\x1b[?62;22c",
            b"\x1b[0c": b"\x1b[?62;22c",
            b"\x1b[?u": b"\x1b[?0u",
            b"\x1b[6n": f"\x1b[{self.rows};1R".encode(),
        }
        queries = self.queries + data
        for match in re.finditer(rb"\x1b\[(?:0?c|\?u|6n)", queries):
            if match.end() > len(self.queries):
                self.send(parts[match[0]])
        self.queries = queries[-max(map(len, parts)) + 1:]
        drawn = self.drawn + data
        if (begun := drawn.rfind(BEGIN)) != (ended := drawn.rfind(END)):
            self.in_frame = begun > ended
        self.drawn = drawn[-len(BEGIN) + 1:]
        return data

    def wait_for(self, marker: bytes, deadline: float = 8) -> bytes:
        buf = bytearray()
        expires = time.monotonic() + deadline
        while marker not in buf:
            remaining = expires - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(f"attach never displayed {marker!r}: {bytes(buf[-160:])!r}")
            buf.extend(self.read(remaining))
        return bytes(buf)

    def wait_for_text(self, text: str, replay: Replay | None = None, *, shown: bool = True) -> None:
        """Wait for a frame with `text`, or without it. Frames may each paint a piece of a word."""
        replay = replay or Replay(self.cols, self.rows, lambda *args: None)
        expires = time.monotonic() + 8
        while any(text in row for row in replay.shown()) != shown:
            if (remaining := expires - time.monotonic()) <= 0:
                screen = "\n".join(row.rstrip() for row in replay.shown() if row.strip())
                raise RuntimeError(f"attach never {'showed' if shown else 'removed'} {text!r}:\n{screen}")
            replay.feed(0, self.read(remaining))

    def wait_while_drawing(self, text: str) -> None:
        """Wait for the end of a long output, for as long as it keeps coming."""
        marker, tail = text.encode(), b""
        # Only an attach that never stops drawing gets this far.
        expires = time.monotonic() + 1200
        while marker not in tail:
            if time.monotonic() > expires:
                raise RuntimeError(f"attach was still drawing, without {text!r}: {tail[-160:]!r}")
            if not (data := self.read(8)):
                self.send(REFRESH)
                return self.wait_for_text(text)
            tail = tail[-len(marker):] + data

    def close(self) -> None:
        try:
            with suppress(ProcessLookupError):
                os.kill(self.pid, signal.SIGTERM)
                # A stopped client acts on the signal only once it runs again.
                os.kill(self.pid, signal.SIGCONT)
        finally:
            os.close(self.fd)
            os.waitpid(self.pid, 0)

    def detach(self) -> None:
        self.phase("teardown")
        self.send(b"\x02d")
        deadline = time.monotonic() + 8
        try:
            while (remaining := deadline - time.monotonic()) > 0 and self.read(remaining):
                pass
        except AttachClosed:
            return
        raise RuntimeError("attach client did not detach")


def command(argv: list[str], env: dict[str, str]) -> None:
    print("▶", subprocess.list2cmdline(argv), flush=True)
    subprocess.run(argv, env=env, check=True, timeout=15)


def shux_menu(client: AttachPty) -> None:
    """Open the copy menu, clear the selection with it, and see it gone."""
    for event in (b"\x1b[<0;10;5M", b"\x1b[<32;22;5M"):
        client.send(event)
        client.read_for(0.04)
    client.send(b"\x1b[<0;22;5m")
    client.wait_for(b"\x1b]52;")
    client.read_for(2 * TICK)
    replay = Replay(client.cols, client.rows, lambda *args: None)
    client.send(b"\x1b[<2;12;5M")
    client.wait_for_text("Clear", replay)
    # Clear is one row below the pointer. Escape would also reach whichever
    # pane is active by the time shux reads it.
    client.send(b"\x1b[<0;13;6M\x1b[<0;13;6m")
    client.wait_for_text("Clear", replay, shown=False)


def tmux_menu(client: AttachPty, argv: list[str], env: dict[str, str]) -> None:
    args = [*argv, "display-menu", "-T", "frame-menu", "Dismiss", "d", ""]
    print("▶", subprocess.list2cmdline(args), flush=True)
    # The tmux command client can wait for the attached client to dismiss the menu.
    with subprocess.Popen(args, env=env) as menu:
        try:
            client.wait_for_text("frame-menu")
            client.read_for(2 * TICK)
            client.send(b"q")
            if status := menu.wait(timeout=15):
                raise subprocess.CalledProcessError(status, args)
        finally:
            if menu.poll() is None:
                menu.kill()


def build_log(start: Path) -> None:
    # Count printable log bytes, independently of terminal styling. Keep the
    # held rows inside the existing history cap, then accelerate the live
    # split workload. Both rates keep feeding the attach throughout.
    tty = termios.tcgetattr(sys.stdin.fileno())
    tty[3] &= ~termios.ECHO
    termios.tcsetattr(sys.stdin.fileno(), termios.TCSANOW, tty)
    print("frame-ready", flush=True)
    fd = os.open(start, os.O_RDONLY)
    try:
        if os.read(fd, 1) != b"1":
            raise RuntimeError("missing flood start signal")
    finally:
        os.close(fd)
    written, line = 0, 0
    fast = start.with_name("live-rate")
    color, reset = b"\x1b[38;2;125;180;220m", b"\x1b[0m"
    while written < FLOOD_BYTES:
        now = time.monotonic()
        batch = bytearray()
        live = fast.exists()
        count, interval = FLOOD_LIVE if live else FLOOD_HELD
        for _ in range(count):
            line += 1
            # A live split can shrink to 37 columns during the Vim sweep.
            task = f"crate_{line % 997:03d}" if live else f"shux::terminal::pane_{line % 17:02d} (release target)"
            text = f"B{line:08d}  Compiling {task}".encode()
            written += len(text) + 1
            batch.extend(color + text + reset + b"\n")
        sys.stdout.buffer.write(batch)
        sys.stdout.buffer.flush()
        # Pace the workload itself, independent of the frame under test.
        time.sleep(max(0, interval - (time.monotonic() - now)))
    print(f"frame-done-{written}", flush=True)
    sys.stdin.read()


def resize_log(start: Path) -> None:
    """A long history, then a live log. The cursor waits at the end of each row."""
    print("frame-ready", flush=True)
    start.read_bytes()
    line = 0
    # A colour per cell makes one frame more than any pty holds unread.
    colored = start.with_name("colored")
    while True:
        batch = 500 if line < RESIZE_HISTORY else FLOOD_HELD[0]
        colors = colored.exists()
        for _ in range(batch):
            line += 1
            text = f"B{line:08d}  Compiling "
            bar = range(RESIZE_ROWS[line % len(RESIZE_ROWS)] - len(text))
            fill = "".join(f"\x1b[38;2;{(line + cell) % 256};180;220m=" for cell in bar) + "\x1b[0m" if colors else "=" * len(bar)
            sys.stdout.write(f"\n{text}{fill}")
        sys.stdout.flush()
        time.sleep(FLOOD_HELD[1] if line >= RESIZE_HISTORY else 0.01)


def least_log_rows(rows: tuple[str, ...]) -> int:
    """How many rows of `resize_log` a left-hand pane of this frame must show."""
    width = rows[0].find("┬") - 1 if "┬" in rows[0] else len(rows[0]) - 2
    return (len(rows) - 3) // -(-max(RESIZE_ROWS) // width) - 1


def stopped_inside_a_frame(client: AttachPty) -> bool:
    """Stop the client as it draws. True if the rest of a frame it began is still unwritten."""
    client.read(1)
    os.kill(client.pid, signal.SIGSTOP)
    os.waitpid(client.pid, os.WUNTRACED)
    # What it wrote before it stopped may hold the end of the frame.
    while client.read(0):
        pass
    return client.in_frame and not client.drawn.endswith(BEGIN[1:])


def resize_inside_a_frame(client: AttachPty, size: tuple[int, int], daemon: int) -> None:
    """Resize once the client has written part of a frame, and hold the next frame back."""
    expires = time.monotonic() + 8
    while not stopped_inside_a_frame(client):
        os.kill(client.pid, signal.SIGCONT)
        if time.monotonic() > expires:
            raise RuntimeError("the log never drew a frame in more than one piece")
    os.kill(daemon, signal.SIGSTOP)
    try:
        client.resize(*size, between_frames=False)
        os.kill(client.pid, signal.SIGCONT)
        expires = time.monotonic() + 1
        while client.in_frame and (remaining := expires - time.monotonic()) > 0:
            client.read(remaining)
        client.phase("cut-shown")
    finally:
        os.kill(daemon, signal.SIGCONT)


def resize_scenarios(client: AttachPty, binary: str, env: dict[str, str], area: Path) -> None:
    def resize_to(size: tuple[int, int]) -> None:
        client.resize(*size)
        wait_until_full(size)

    def wait_until_full(size: tuple[int, int]) -> None:
        replay = Replay(*size, lambda *args: None)
        expires = time.monotonic() + 8
        while "frames" not in (rows := replay.shown())[-1] or len(numbered_rows(rows, BUILD_ROW)) < least_log_rows(rows):
            if (remaining := expires - time.monotonic()) <= 0:
                raise RuntimeError(f"the log never filled its pane at {size[0]}x{size[1]}")
            replay.feed(0, client.read(remaining))
        client.read_for(0.1)

    client.wait_for_text("frame-ready")
    (area / "start").write_bytes(b"1")
    replay = Replay(client.cols, client.rows, lambda *args: None)
    # Only a pane that never reads its program's output gets this far.
    expires = time.monotonic() + 300
    while max((number for _, number in numbered_rows(replay.shown(), BUILD_ROW)), default=0) < RESIZE_HISTORY:
        if time.monotonic() > expires:
            raise RuntimeError("the pane never read its history")
        replay.feed(0, client.read(8))
    client.phase("jump")
    for size in (RESIZE_BIG, RESIZE_SMALL, RESIZE_BIG, RESIZE_START):
        resize_to(size)
    client.phase("drag")
    resize_sweep(client)
    resize_to(RESIZE_START)
    client.phase("cut")
    daemon = int((area / "shux" / "shux.pid").read_text())
    (area / "colored").touch()
    for taller in (2, 4, 6):
        size = (RESIZE_START[0], RESIZE_START[1] + taller)
        resize_inside_a_frame(client, size, daemon)
        wait_until_full(size)
    (area / "colored").unlink()
    resize_to(RESIZE_START)
    client.phase("new-split")
    command([binary, "pane", "split", "-s", "frames", "-d", "vertical", "--", "/bin/sh", "-c",
             'printf "split-ready\\n"; read -r hold'], env)
    client.wait_for_text("split-ready")
    client.read_for(0.2)


def check_resize(path: Path) -> list[str]:
    """Every frame of a resize fills the pane with whole rows, and joins none in iTerm2.

    A size that lands inside a frame leaves no part of it on a host that shows it.
    """
    phase = "startup"
    replay: Replay | None = None
    host: ShowsOnResize | None = None
    cut: list[str] = []
    short: dict[str, list[str]] = {}
    torn: dict[str, list[str]] = {}
    joined: list[str] = []
    counts: Counter[str] = Counter()

    def inspect(t: float, rows: tuple[str, ...], reason: str) -> None:
        if phase == "startup" or reason != "ESU":
            return
        counts[phase] += 1
        numbers = numbered_rows(rows, BUILD_ROW)
        size = f"{len(rows[0])}x{len(rows)}"
        if len(numbers) < (least := least_log_rows(rows)):
            short.setdefault(phase, []).append(f"{len(numbers)} of at least {least} log rows at {size}, {t:.3f} s")
        elif gap := first_discontinuity(numbers):
            torn.setdefault(phase, []).append(f"{gap[0][1]} above {gap[1][1]} at {size}, {t:.3f} s")
        assert replay is not None
        if phase == "drag" and paints_all(replay.frame, len(rows)):
            counts["full"] += 1
            if row := joined_row(bytes(replay.frame), replay.screen):
                joined.append(f"{row}, {t:.3f} s")

    ended = False
    with path.open("rb") as records:
        for record in map(json.loads, records):
            t = record["t"]
            if replay is None or host is None:
                replay = Replay(record["cols"], record["rows"], inspect, repaints=True)
                host = ShowsOnResize(record["cols"], record["rows"], lambda *args: None)
            elif record["kind"] == "size":
                counts["inside"] += phase == "cut" and host.sync
                replay.resize(t, record["cols"], record["rows"])
                host.resize(t, record["cols"], record["rows"])
            elif record["kind"] == "output":
                replay.feed(t, base64.b64decode(record["data"]))
                host.feed(t, base64.b64decode(record["data"]))
            elif record["kind"] == "phase" and record["label"] == "cut-shown":
                if gap := first_discontinuity(numbered_rows(host.shown(), BUILD_ROW)):
                    cut.append(f"{gap[0][1]} above {gap[1][1]}, {t:.3f} s")
            elif record["kind"] == "phase":
                phase = record["label"]
            elif record["kind"] == "end":
                ended = True
                break
    if not ended or replay is None or any(not counts[name] for name in ("jump", "drag", "cut", "inside", "new-split", "full")):
        return [f"shux: incomplete resize capture: {dict(counts)}"]
    print(f"shux: resize frames {dict(counts)}", flush=True)
    faults = [(short, "drew a pane without its rows"), (torn, "mixed rows"), ({"drag": joined} if joined else {}, "left rows iTerm2 joins")]
    errors = [
        f"shux: {phase} {what} in {len(found)} of {counts[phase]} frames, first {found[0]}"
        for by_phase, what in faults for phase, found in by_phase.items()
    ]
    if cut:
        errors.append(f"shux: a resize left a frame half drawn {len(cut)} times in {counts['inside']}, first {cut[0]}")
    return errors


def resize_sweep(client: AttachPty, redrew: Callable[[tuple[str, ...]], bool] | None = None) -> None:
    """Resize again and again, each time not before the pane's program `redrew` at the last size."""
    sizes = [(110 - offset, 42 - offset // 2, 1 / 30) for offset in (*range(2, 16, 2), *range(14, -2, -2))]
    for cols, rows, pause in (*sizes, (76, 25, 0.12), (135, 47, 0.12), (110, 42, 0.12)):
        same = (cols, rows) == (client.cols, client.rows)
        client.resize(cols, rows)
        if redrew is None or same:
            client.read_for(pause)
            continue
        # Blank until the full frame a new size brings.
        replay = Replay(cols, rows, lambda *args: None)
        resized = time.monotonic()
        while (waited := time.monotonic() - resized) < pause or not redrew(replay.shown()):
            if waited > 8:
                raise RuntimeError(f"the pane was never redrawn at {cols}x{rows}")
            replay.feed(0, client.read(pause - waited if waited < pause else 8 - waited))


def resize_and_settle(client: AttachPty, size: tuple[int, int]) -> None:
    """Resize a view nothing else is drawing in, and wait for its last frame."""
    client.resize(*size)
    replay = Replay(*size, lambda *args: None)
    expires = time.monotonic() + 8
    drawn = False
    while time.monotonic() < expires:
        data = client.read(QUIET)
        if not data and drawn:
            return
        replay.feed(0, data)
        # Both products name the session in the bottom row of a complete redraw.
        drawn = drawn or bool("frames" in replay.visible[-1] and numbered_rows(replay.visible, BUILD_ROW))
    raise RuntimeError(f"attach {'never went quiet' if drawn else 'never redrew'} at {size[0]}x{size[1]}")


def scroll_view(
    client: AttachPty, pattern: re.Pattern[str], moves: list[tuple[bytes, int]],
    *, initial_top: int | None = None,
) -> None:
    # The flood can paint unrelated frames between a key and its response.
    # Wait for the affected view's row to move, using the same VT as replay.
    replay = Replay(client.cols, client.rows, lambda *args: None)

    def wait_for_top(accept: Callable[[int], bool], failure: str) -> int:
        expires = time.monotonic() + 8
        while (remaining := expires - time.monotonic()) > 0:
            replay.feed(0, client.read(remaining))
            rows = replay.shown()
            if numbers := numbered_rows(rows, pattern):
                top = numbers[0][1]
                if accept(top):
                    return top
        raise RuntimeError(f"view {pattern.pattern} {failure}")

    if initial_top is None:
        client.send(REFRESH)
        top = wait_for_top(lambda row: True, "never showed a numbered row")
    else:
        top = wait_for_top(lambda row: row == initial_top, f"never showed its initial top row ({initial_top})")
    for key, direction in moves:
        client.send(key)
        top = wait_for_top(lambda row: (row - top) * direction > 0, f"did not move from row {top}")


def flood_scenarios(
    client: AttachPty, product: str, argv: list[str], env: dict[str, str], area: Path,
) -> None:
    mouse_up = b"\x1b[<64;11;8M"
    mouse_down = b"\x1b[<65;11;8M"
    prefix = b"\x02"
    client.wait_for_text("frame-ready")
    with (area / "start").open("wb") as start:
        start.write(b"1")
    client.phase("live")
    client.wait_for_text("Compiling")
    if product == "tmux":
        command([*argv, "display-message", "-d", "500", "frame-toast"], env)
        client.wait_for_text("frame-toast")

    client.phase("wheel")
    for direction in (mouse_up, mouse_down, mouse_up):
        for _ in range(8):
            client.send(direction)
            client.read_for(0.04)
    client.send(b"q")
    client.phase("copy")
    client.send(prefix + b"[")
    copy_up, copy_down = (b"\x1b[5~", -1), (b"\x1b[6~", 1)
    scroll_view(client, BUILD_ROW, [copy_up] * 3 + [copy_down] * 3 + [copy_up] * 3)
    client.phase("held")
    client.read_for(HOLD)
    client.phase("resize-copy")
    resize_sweep(client)
    client.phase("resize-copy-settled")
    resize_and_settle(client, COPY_SIZE)
    client.send(b"q")

    client.phase("resize-live")
    resize_sweep(client)
    client.phase("help")
    client.send(prefix + b"?")
    client.wait_for_text("Pane focus" if product == "shux" else "bind-key")
    client.read_for(2 * TICK)
    client.send(b"q")

    client.phase("menu")
    if product == "shux":
        shux_menu(client)
    else:
        tmux_menu(client, argv, env)

    vim_scenario(client, product, argv, env, area, flood=True)
    client.phase("final-resize")
    resize_and_settle(client, FINAL_SIZE)
    client.phase("idle")
    client.read_for(HOLD)


def vim_scenario(
    client: AttachPty, product: str, argv: list[str], env: dict[str, str], area: Path, *, flood: bool,
) -> None:
    client.phase("split")
    text = area / "frame-vim"
    vim_finished = area / "vim-finished"
    with text.open("w") as output:
        for i in range(10_000):
            output.write(f"V{i:05d}  frame integrity in vim\n")
    second = ('stty -echo; printf "split-ready\\n"; read -r msg; printf "%s\\n" "$msg"; '
              # Vim clears, then draws, in writes a frame can land between. Marked
              # as one update, a blank Vim pane can only be the multiplexer's.
              r"""read -r again; vim -Nu NONE --cmd 'set ruler' --cmd 'let &t_cl = "\e[?2026h" . &t_cl' """
              r"""--cmd 'let &t_ve .= "\e[?2026l"' -i NONE -n -R "$1" && : > "$2" """)
    if not flood:
        second += ' && printf "vim-finished\\n" && read -r hold'
    split = ["pane", "split", "-s", "frames", "-d", "vertical", "--"] if product == "shux" else ["split-window", "-h", "-t", "frames"]
    command([*argv, *split, "/bin/sh", "-c", second, "frame", str(text), str(vim_finished)], env)
    # One screen for both waits: tmux writes the typed word at the cursor it left.
    replay = Replay(client.cols, client.rows, lambda *args: None)
    client.wait_for_text("split-ready", replay)
    if flood:
        (area / "live-rate").touch()
    client.send(b"split-typed\r")
    client.wait_for_text("split-typed", replay)
    scroll_vim(client)
    client.phase("vim-resize")
    # The ruler sits on the pane's bottom row once Vim has drawn all of it.
    bottom = -3 if product == "shux" else -2
    resize_sweep(client, lambda rows: VIM_RULER.search(rows[bottom]) is not None)
    client.phase("drain")
    client.send(b":qa!\r")
    if flood:
        client.wait_while_drawing("frame-done-")
    else:
        client.wait_for_text("vim-finished")
    # The flood can end before Vim has read its quit command.
    expires = time.monotonic() + 8
    while not vim_finished.exists():
        if time.monotonic() > expires:
            raise RuntimeError("Vim did not exit after the resize sweep")
        client.read_for(TICK)


def scroll_vim(client: AttachPty) -> None:
    client.send(b"vim\r")
    client.phase("vim")
    # Replay the entire startup paint. A PTY read can end before its ESU.
    scroll_view(client, VIM_ROW, [(b"\x06", 1), (b"\x06", 1), (b"\x15", -1)], initial_top=0)


def capture(binary: str, product: str, log_path: Path, mode: str) -> None:
    cols, rows = (100, 32) if mode == "smoke" else (110, 42)
    with tempfile.TemporaryDirectory(prefix="shx-fr-", dir="/tmp") as runtime:
        area = Path(runtime)
        if mode in ("smoke", "vim"):
            workload = ["/bin/sh", "-c", "stty -echo; printf 'frame-ready\\n'; read -r msg; printf '%s\\n' \"$msg\"; read -r hold"]
        else:
            os.mkfifo(area / "start")
            workload = [sys.executable, str(Path(__file__).resolve()), f"--{mode}-log", str(area / "start")]
        env = os.environ | {
            "XDG_RUNTIME_DIR": runtime,
            "XDG_CONFIG_HOME": runtime,
            "XDG_STATE_HOME": runtime,
            "TERM": "xterm-256color",
            "COLORTERM": "truecolor",
            "SHUX_GRAPHICS": "off",
        }
        for key in ("SHUX_SOCKET", "SHUX_PANE_ID", "TMUX"):
            env.pop(key, None)
        if mode == "resize":
            env["TERM_PROGRAM"] = "iTerm.app"
        if product == "shux":
            config = area / "shux"
            config.mkdir()
            (config / "config.toml").write_text('[keys]\nprefix = "ctrl-b"\n[program_status]\nenabled = false\n')
            create = [binary, "session", "create", "frames", "-d", "--", *workload]
            attach = [binary, "session", "attach", "frames"]
            cleanup = [[binary, "session", "kill", "frames"], [binary, "daemon", "stop"]]
            server = [binary]
        else:
            config = area / "tmux.conf"
            # Replay prefix chords as keystrokes even when they arrive in one write.
            config.write_text(
                "set -g mouse on\n"
                "set -g assume-paste-time 0\n"
                "set -g status-interval 0\n"
                "set -g status-right ''\n"
                "set -g history-limit 5000\n"
                "bind-key ? list-keys\n"
            )
            server = ["tmux", "-S", f"{runtime}/tmux", "-f", str(config)]
            create = [*server, "new-session", "-d", "-s", "frames", *workload]
            attach = [*server, "-T", "sync", "attach-session", "-t", "frames"]
            cleanup = [[*server, "kill-server"]]
        command(create, env)
        try:
            with log_path.open("wb") as log:
                client = AttachPty(attach, env, log, cols, rows)
                try:
                    client.record("size", cols=cols, rows=rows)
                    if mode == "smoke":
                        client.wait_for_text("frame-ready")
                        client.send(b"frame-live\r")
                        client.wait_for_text("frame-live")
                        client.send(REFRESH)
                        client.wait_for(END)
                    elif mode == "resize":
                        resize_scenarios(client, binary, env, area)
                    elif mode == "vim":
                        client.wait_for_text("frame-ready")
                        vim_scenario(client, product, server, env, area, flood=False)
                    else:
                        flood_scenarios(client, product, server, env, area)
                    client.record("end")
                    client.detach()
                finally:
                    client.close()
        finally:
            capture_failed = sys.exception() is not None
            cleanup_error = None
            for argv in cleanup:
                try:
                    command(argv, env)
                except (OSError, subprocess.SubprocessError) as error:
                    print(f"cleanup failed: {error}", file=sys.stderr, flush=True)
                    cleanup_error = cleanup_error or error
            if cleanup_error is not None and not capture_failed:
                raise cleanup_error


def numbered_rows(rows: tuple[str, ...], pattern: re.Pattern[str]) -> tuple[tuple[int, int], ...]:
    return tuple((y, int(match[1])) for y, row in enumerate(rows) if (match := pattern.search(row)))


def first_discontinuity(numbers: tuple[tuple[int, int], ...]) -> tuple[tuple[int, int], tuple[int, int]] | None:
    for upper, lower in zip(numbers, numbers[1:]):
        if lower[1] != upper[1] + 1:
            return upper, lower
    return None


def check(path: Path, product: str, smoke: bool) -> list[str]:
    phase = "startup"
    seen: set[str] = set()
    checks: set[str] = set()
    held: set[tuple[tuple[int, int], ...]] = set()
    viewport: dict[str, set[int]] = {"wheel": set(), "copy": set()}
    vim_tops: list[int] = []
    torn: dict[str, tuple[str, float, tuple[int, int], tuple[int, int]]] = {}
    blank: dict[str, float] = {}
    torn_counts: Counter[str] = Counter()
    blank_counts: Counter[str] = Counter()
    held_change: float | None = None
    flood = 0
    replay = None
    resized_copy_tops: set[int] = set()

    def inspect(t: float, rows: tuple[str, ...], reason: str) -> None:
        nonlocal flood, held_change
        text = "\n".join(rows)
        for token in ("frame-ready", "frame-live", "split-typed"):
            if token in text:
                seen.add(token)
        if smoke:
            return
        if match := re.search(r"frame-done-(\d+)", text):
            flood = max(flood, int(match[1]))
        numbers = numbered_rows(rows, BUILD_ROW)
        if phase in ("wheel", "copy") and numbers:
            viewport[phase].add(numbers[0][1])
        if phase in ("vim", "vim-resize"):
            vim_rows = numbered_rows(rows, VIM_ROW)
            if vim_rows:
                top = vim_rows[0][1]
                if phase == "vim" and (not vim_tops or vim_tops[-1] != top):
                    vim_tops.append(top)
            elif vim_tops:
                blank.setdefault(phase, round(t, 3))
                blank_counts[phase] += 1
            if gap := first_discontinuity(vim_rows):
                torn.setdefault(reason, (phase, round(t, 3), *gap))
                torn_counts[reason] += 1
        if phase in BUILD_VIEW_PHASES:
            if len(numbers) < 2:
                blank.setdefault(phase, round(t, 3))
                blank_counts[phase] += 1
            if gap := first_discontinuity(numbers):
                torn.setdefault(reason, (phase, round(t, 3), *gap))
                torn_counts[reason] += 1
        copy_visible = "COPY" in text if product == "shux" else re.search(r"\[\d+/\d+\]", text) is not None
        if phase == "held":
            if held_change is None and held and numbers not in held:
                held_change = round(t, 3)
            held.add(numbers)
        if (
            reason == "ESU"
            and replay is not None
            and replay.frame_revision == replay.resize_revision
            and "frames" in rows[-1]
        ):
            size = (replay.screen.columns, replay.screen.lines)
            if phase == "resize-copy-settled" and size == COPY_SIZE and copy_visible and numbers:
                resized_copy_tops.add(numbers[0][1])
                checks.add("resized-copy-view")
            if phase == "final-resize" and size == FINAL_SIZE and numbers:
                checks.add("final-redraw")
        if phase in ("copy", "held") and copy_visible:
            checks.add("copy-mode")
        if phase == "help" and ("Pane focus" if product == "shux" else "bind-key") in text:
            checks.add("help")
        if phase == "menu" and ("Clear" if product == "shux" else "frame-menu") in text:
            checks.add("menu")
        if ("welcome to shux" if product == "shux" else "frame-toast") in text:
            checks.add("toast")

    ended = False
    idle_duration = 0.0
    phase_at = 0.0
    teardown_bytes = 0
    window_bytes: dict[str, int] = {"idle": 0, "held": 0}
    first_window_output: dict[str, float] = {}
    with path.open("rb") as records:
        for raw in records:
            record = json.loads(raw)
            t = record["t"]
            if replay is None:
                if record["kind"] != "size":
                    return [f"{product}: capture must begin with its PTY dimensions"]
                # tmux redraws a new size in several updates.
                replay = Replay(record["cols"], record["rows"], inspect, repaints=product == "shux")
            elif record["kind"] == "size":
                replay.resize(t, record["cols"], record["rows"])
            elif record["kind"] == "output":
                data = base64.b64decode(record["data"])
                if ended:
                    teardown_bytes += len(data)
                    continue
                if phase in window_bytes:
                    window_bytes[phase] += len(data)
                    first_window_output.setdefault(phase, round(t, 3))
                replay.feed(t, data)
            elif record["kind"] == "phase":
                replay.advance(t)
                phase = record["label"]
                phase_at = t
            elif record["kind"] == "end":
                replay.advance(t)
                if phase == "idle":
                    idle_duration = t - phase_at
                ended = True

    required = {"frame-ready", "frame-live"} if smoke else {"frame-ready", "split-typed"}
    if replay is None or not ended or not replay.frames or not required.issubset(seen):
        return [f"{product}: incomplete capture: {sorted(seen)}"]
    print(f"{product}: {len(replay.frames)} ESUs, {replay.outside} bytes outside sync", flush=True)
    print(f"{product}: terminal setup {len(replay.startup_outside)} B outside sync, teardown {teardown_bytes} B", flush=True)
    errors = []
    if replay.new_size:
        errors.append(f"{product}: never repainted at {replay.new_size[0]}x{replay.new_size[1]}")
    delimiter_defects = replay.bad_delimiters + int(replay.sync) + bool(replay.pending)
    if delimiter_defects:
        message = f"{product}: unbalanced synchronized updates (count {delimiter_defects})"
        if product == "shux":
            errors.append(message)
        else:
            print(f"\033[33m⚠ {message}\033[0m", flush=True)
    if product == "shux" and replay.outside:
        errors.append(f"{product}: {replay.outside} bytes outside synchronized updates")
    if product == "shux" and not TERMINAL_SETUP.fullmatch(replay.startup_outside):
        errors.append(f"{product}: drawing bytes before the first synchronized update")
    if smoke:
        return errors
    # A stalled reader sees late frames in a burst, so no short window can be
    # held to the cap. The whole run can: a stall moves frames, never adds one.
    span = replay.frames[-1] - replay.frames[0]
    rate = (len(replay.frames) - 1) / span if span else 0.0
    print(
        f"{product}: {flood:,} flood bytes, {rate:.1f} ESUs/s, held {window_bytes['held']} B and "
        f"{len(held)} views, idle {window_bytes['idle']} B",
        flush=True,
    )
    if flood < FLOOD_BYTES:
        errors.append(f"{product}: fewer than {FLOOD_BYTES:,} fixture bytes reached the pane")
    if product == "shux" and rate > 62:
        errors.append(f"{product}: {rate:.1f} frames a second, over the display rate")

    def report_defect(message: str, detail: str = "") -> None:
        if product == "tmux":
            print(f"\033[33m⚠ {product}: {message}{detail}\033[0m", flush=True)
        else:
            errors.append(f"{product}: {message}")

    if len(held) != 1 or not next(iter(held), ()):
        detail = f" ({len(held)} views"
        if held_change is not None:
            detail += f", first change at {held_change:.3f} s"
        report_defect("held viewport moved or never showed the build log", detail + ")")
    else:
        top = next(iter(held))[0][1]
        print(f"{product}: held top {top}, top after copy resize {sorted(resized_copy_tops)}", flush=True)
        if product == "shux" and resized_copy_tops != {top}:
            errors.append(f"{product}: resized copy viewport did not keep row {top}")
    if window_bytes["held"] > 64_000:
        report_defect(
            f"wrote {window_bytes['held']} B during held scroll",
            f" (first write at {first_window_output['held']:.3f} s)",
        )
    if window_bytes["idle"]:
        report_defect(
            f"wrote {window_bytes['idle']} B during idle",
            f" (first write at {first_window_output['idle']:.3f} s)",
        )
    if idle_duration < HOLD:
        report_defect(f"idle hold covered only {idle_duration:.3f} seconds")
    if torn:
        report_defect(f"mixed rows first seen at {torn}", f" (counts by presentation: {dict(torn_counts)})")
    if blank:
        report_defect(f"expected content went blank at {blank}", f" (counts by phase: {dict(blank_counts)})")
    for task, tops in viewport.items():
        if len(tops) < 2:
            report_defect(f"{task} did not visibly scroll", f" ({len(tops)} distinct top rows)")
    vim_steps = list(zip(vim_tops, vim_tops[1:]))
    if not any(old < new for old, new in vim_steps) or not any(old > new for old, new in vim_steps):
        report_defect("Vim did not visibly scroll in both directions", f" ({len(vim_steps)} observed steps)")
    for missing in sorted({"copy-mode", "resized-copy-view", "final-redraw", "toast", "help", "menu"} - checks):
        report_defect(f"{missing} never appeared")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shux")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--flood-log", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--resize-log", type=Path, help=argparse.SUPPRESS)
    only = parser.add_mutually_exclusive_group()
    only.add_argument("--smoke", action="store_true", help="exercise only basic updates and wire framing")
    only.add_argument("--vim-only", action="store_true", help="exercise the Vim split, scrolling and resize without a flood")
    only.add_argument("--resize-only", action="store_true", help="resize and split a pane with a long history, without a flood")
    parser.add_argument("--replay", action="store_true", help="check existing recordings")
    parser.add_argument("--product", choices=("shux", "tmux"), action="append")
    args = parser.parse_args()
    if args.flood_log:
        build_log(args.flood_log)
        return 0
    if args.resize_log:
        resize_log(args.resize_log)
        return 0
    if args.out is None or (not args.replay and args.shux is None):
        parser.error("--out and --shux are required for recording")
    if args.replay and args.vim_only:
        parser.error("--vim-only requires a live capture")
    args.out.mkdir(parents=True, exist_ok=True)
    products = args.product or ("shux", "tmux")
    if args.resize_only and "shux" not in products:
        parser.error("--resize-only records shux alone")
    mode = "smoke" if args.smoke else "vim" if args.vim_only else "flood"
    runs = [] if args.resize_only else [(product, mode) for product in products]
    if mode == "flood" and "shux" in products:
        runs.append(("shux", "resize"))
    errors = []
    for product, mode in runs:
        path = args.out / (f"{product}-resize.jsonl" if mode == "resize" else f"{product}.jsonl")
        if not args.replay:
            try:
                capture(args.shux, product, path, mode)
            except (RuntimeError, subprocess.SubprocessError, OSError) as exc:
                errors.append(f"{product}: {exc}")
                continue
        if mode == "resize":
            errors.extend(check_resize(path))
        elif mode != "vim":
            errors.extend(check(path, product, mode == "smoke"))
    for error in errors:
        print(f"\033[31m✗ {error}\033[0m")
    if not errors:
        print("\033[32m✓ Vim scenario\033[0m" if args.vim_only else "\033[32m✓ Frame integrity\033[0m")
    return bool(errors)


if __name__ == "__main__":
    raise SystemExit(main())
