#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.14"
# dependencies = ["pyte==0.8.2"]
# ///
"""Time from a key to the frame that shows its answer, on a real attach client.

Every subject (each --build, then tmux) runs in turn within a round, on its own
server, runtime directory and config. Numbers need a quiet machine.
"""

import argparse
import fcntl
import json
import math
import os
from pathlib import Path
import random
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tty

import pyte

BEGIN, END = b"\x1b[?2026h", b"\x1b[?2026l"
# Each key is answered with the next of these braille cells, so a frame says which key it shows.
FIRST, GLYPHS = 0x2840, 0xC0
LINES = 2000  # a second, from each pane that floods
now = time.monotonic


# Programs that run inside panes.


def lines_due(start: float, rate: int, printed: int) -> bytes:
    words = ("Compiling", "Checking", "Finished", "warning: unused import in")
    return b"".join(
        f"\x1b[{31 + i % 6}m{words[i % 4]} crate-{i % 97} v1.{i % 40}.{i} {'.' * (i % 50)}\x1b[0m\r\n".encode()
        for i in range(printed, int((now() - start) * rate))
    )


def pane_echo(rate: int) -> None:
    """Answer each key and drag on the first row, printing `rate` lines a second below it."""
    tty.setraw(0)
    os.write(1, b"\x1b[?1002h\x1b[?1006h\x1b[2J\x1b[2;999r\x1b[2;1Hpane-ready")
    start, printed, keys, moves = now(), 0, 0, 0
    while True:
        if select.select([0], [], [], 0.002 if rate else None)[0]:
            data = os.read(0, 4096)
            for _ in range(data.count(b"x")):
                os.write(1, b"\x1b7\x1b[1;1H" + chr(FIRST + keys).encode() + b"\x1b8")
                keys += 1
            if moved := data.count(b"M"):
                moves += moved
                os.write(1, f"\x1b7\x1b[1;3H{moves}\x1b8".encode())
        if rate and (chunk := lines_due(start, rate, printed)):
            os.write(1, chunk)
            printed = int((now() - start) * rate)


def pane_flood(rate: int) -> None:
    start, printed = now(), 0
    while True:
        chunk = lines_due(start, rate, printed)
        printed += chunk.count(b"\n")
        time.sleep(0.002)
        while chunk:
            chunk = chunk[os.write(1, chunk):]


def pane_history(rows: int, rate: int) -> None:
    row = 0
    while True:
        print(f"B{row:08d} \x1b[32mCompiling\x1b[0m crate-{row % 97}", flush=row >= rows)
        row += 1
        if row == rows:
            print("pane-ready", flush=True)
        if row >= rows:
            time.sleep(1 / rate)


# The outer terminal.


class Client:
    def __init__(self, argv: list[str], env: dict[str, str], cols: int, rows: int) -> None:
        self.log: list[tuple[float, bytes]] = []
        self.rows = rows
        self.pid, self.fd = os.forkpty()
        if self.pid == 0:
            self.resize(cols, 0)
            os.execvpe(argv[0], argv, env)

    def resize(self, cols: int, fd: int | None = None) -> None:
        fcntl.ioctl(self.fd if fd is None else fd, termios.TIOCSWINSZ, struct.pack("HHHH", self.rows, cols, 0, 0))

    def send(self, data: bytes) -> float:
        at = now()
        os.write(self.fd, data)
        return at

    def read(self, timeout: float) -> bytes:
        if not select.select([self.fd], [], [], max(0, timeout))[0]:
            return b""
        data = os.read(self.fd, 1 << 20)
        self.log.append((now(), data))
        for query, answer in ((b"\x1b[c", b"\x1b[?62;22c"), (b"\x1b[?u", b"\x1b[?0u"), (b"\x1b[6n", b"\x1b[1;1R")):
            if query in data:
                os.write(self.fd, answer)
        return data

    def watch(self, seconds: float) -> None:
        end = now() + seconds
        while (left := end - now()) > 0:
            self.read(left)

    def wait_for(self, needle: bytes, seconds: float = 20) -> None:
        seen, end = b"", now() + seconds
        while needle not in seen:
            if now() > end:
                raise RuntimeError(f"never saw {needle!r}: {seen[-300:]!r}")
            seen = seen[-4096:] + self.read(end - now())

    def close(self) -> None:
        os.kill(self.pid, signal.SIGKILL)
        os.close(self.fd)
        os.waitpid(self.pid, 0)


class Mux:
    """shux when it has a binary, tmux otherwise."""

    def __init__(self, binary: str | None) -> None:
        self.shux = binary
        self.dir = tempfile.mkdtemp(prefix="sb-", dir="/tmp")
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("SHUX_SOCKET", "SHUX_PANE", "TMUX"))} | {
            "XDG_RUNTIME_DIR": self.dir, "XDG_CONFIG_HOME": self.dir, "XDG_STATE_HOME": self.dir,
            "TERM": "xterm-256color", "COLORTERM": "truecolor"}
        if binary:
            os.mkdir(f"{self.dir}/shux")
            Path(f"{self.dir}/shux/config.toml").write_text('[keys]\nprefix = "ctrl-b"\n')
        else:
            Path(f"{self.dir}/conf").write_text("set -g history-limit 50000\nset -g default-terminal tmux-256color\nset -g mouse on\n")
        self.tmux = ["tmux", "-u", "-S", f"{self.dir}/s", "-f", f"{self.dir}/conf"]

    def run(self, *argv: str) -> str:
        done = subprocess.run(argv, env=self.env, capture_output=True, text=True, timeout=30)
        if done.returncode:
            raise RuntimeError(f"{argv}: {done.stderr}{done.stdout}")
        return done.stdout.strip()

    def create(self, program: list[str]) -> str:
        if self.shux:
            return json.loads(self.run(self.shux, "--format", "json", "session", "create", "b", "-d", "--", *program))["pane_id"]
        return self.run(*self.tmux, "new-session", "-d", "-PF#{pane_id}", "-sb", "-x160", "-y40", *program)

    def split(self, pane: str, beside: bool, program: list[str]) -> str:
        if self.shux:
            way = "vertical" if beside else "horizontal"
            made = self.run(self.shux, "--format", "json", "pane", "split", "-s", "b", "-p", pane, "-d", way, "--", *program)
            return json.loads(made)["pane"]["id"]
        return self.run(*self.tmux, "split-window", "-PF#{pane_id}", "-t", pane, "-h" if beside else "-v", *program)

    def attach(self, pane: str, cols: int, rows: int) -> Client:
        if self.shux:
            self.run(self.shux, "pane", "focus", "-s", "b", "-p", pane)
            return Client([self.shux, "session", "attach", "b"], self.env, cols, rows)
        self.run(*self.tmux, "select-pane", "-t", pane)
        return Client([*self.tmux, "-T", "sync", "attach", "-t", "b"], self.env, cols, rows)

    def cpu(self, client: Client) -> float:
        """Seconds of CPU the server and the client have used."""
        server = Path(f"{self.dir}/shux/shux.pid").read_text() if self.shux else self.run(*self.tmux, "display", "-p", "#{pid}")
        used = self.run("ps", "-o", "time=", "-p", f"{int(server)},{client.pid}").split()
        return sum(float(part) * 60 ** power for line in used for power, part in enumerate(reversed(line.split(":"))))

    def stop(self) -> None:
        try:
            if self.shux:
                self.run(self.shux, "session", "kill", "b")
                self.run(self.shux, "daemon", "stop")
            else:
                self.run(*self.tmux, "kill-server")
        finally:
            shutil.rmtree(self.dir, ignore_errors=True)


# Measurements.


def pane(kind: str, *args: int) -> list[str]:
    return [sys.executable, __file__, "--pane", kind, *map(str, args)]


def frames(log: list[tuple[float, bytes]]) -> list[tuple[float, bytes]]:
    """When each frame could first be seen: the end of its synchronized update, or its arrival without one."""
    out, pending = [], b""
    for at, data in log:
        pending += data
        while pending:
            begin = pending.find(BEGIN)
            if begin == 0:
                if (end := pending.find(END)) < 0:
                    break
                end += len(END)
            else:
                # The mark itself can be cut in two by a read: keep its first half for the next one.
                half = next((n for n in range(len(BEGIN) - 1, 0, -1) if pending.endswith(BEGIN[:n])), 0)
                end = begin if begin > 0 else len(pending) - half
                if not end:
                    break
            out.append((at, pending[:end]))
            pending = pending[end:]
    return out


def spread(seconds: list[float]) -> dict[str, float]:
    ordered = sorted(seconds)
    if not ordered:
        return {"n": 0}
    pick = {f"p{p}": ordered[min(len(ordered) - 1, len(ordered) * p // 100)] for p in (50, 95, 99)}
    return {"n": len(ordered)} | {k: round(v * 1000, 1) for k, v in (pick | {"max": ordered[-1]}).items()}


def typing(mux: Mux, keys: int, floods: int = 0, own: int = 0, every: float | None = None,
           drag: bool = False) -> tuple[list[float], dict]:
    """Type into one pane while `floods` others print; `every` holds a key down, `drag` moves the mouse 500 times a second."""
    top = mux.create(pane("flood", LINES) if floods else ["cat"])
    typed = mux.split(top, True, pane("echo", own))
    for _ in range(floods - 1):
        top = mux.split(top, False, pane("flood", LINES))
    client = mux.attach(typed, 160, 40)
    try:
        client.watch(2)
        gaps, sent = random.Random(7), []
        if drag:
            client.send(b"\x1b[<0;100;20M")
        used = mux.cpu(client)
        for _ in range(keys):
            sent.append(client.send(b"x"))
            end = sent[-1] + (every or gaps.uniform(0.03, 0.12))
            while drag and now() < end:
                client.send(b"\x1b[<32;%d;20M" % random.randint(90, 150))
                client.watch(0.002)
            client.watch(end - now())
        used = mux.cpu(client) - used
        client.watch(1)
    finally:
        client.close()
    drawn = [(at, data) for at, data in frames(client.log) if at >= sent[0]]
    times: list[float] = []
    for at, data in drawn:
        for cell in re.findall(rb"\xe2[\xa1-\xa3][\x80-\xbf]", data):
            # The frame also answers the keys before this one that it drew over.
            times += [at - since for since in sent[len(times):ord(cell.decode()) - FIRST + 1]]
    busy = [(at, data) for at, data in drawn if at <= sent[-1]]
    span = sent[-1] - sent[0]
    # A frame with a colour in it carries the other panes' lines: a key's answer has none.
    others = [sent[0], *(at for at, data in busy if re.search(rb"\x1b\[(?:\d+;)*3[1-6]m|38;5;[1-6]\D", data)), sent[-1]]
    extra = {"unanswered": len(sent) - len(times), "cpu %": round(100 * used / span), "frames/s": round(len(busy) / span),
             "KB/s": round(sum(len(data) for _, data in busy) / span / 1000)}
    if floods:
        extra |= {"other panes": spread([b - a for a, b in zip(others, others[1:])])}
    return times + [math.inf] * (len(sent) - len(times)), extra


def paging(mux: Mux, keys: int) -> tuple[list[float], dict]:
    """Page through copy mode 1,500 rows back while the pane prints 50 rows a second."""
    client = mux.attach(mux.create(pane("history", 4500, 50)), 120, 38)
    try:
        client.wait_for(b"pane-ready", 30)
        client.watch(0.5)
        client.send(b"\x02[")
        client.watch(0.3)
        for _ in range(1500 // 34):
            client.send(b"\x1b[5~")
            client.watch(0.004)
        client.watch(0.6)
        # A size change repaints everything, so the replay can start there.
        client.resize(121)
        client.watch(0.3)
        mark = len(client.log)
        client.resize(120)
        client.watch(0.6)
        gaps, sent = random.Random(9), []
        for key, way in ((b"\x1b[5~", -1), (b"\x1b[6~", 1)):
            for _ in range(keys // 2):
                sent.append((client.send(key), way))
                client.watch(gaps.uniform(0.06, 0.13))
        client.watch(0.5)
    finally:
        client.close()
    screen = pyte.Screen(120, 38)
    stream = pyte.ByteStream(screen)
    tops: list[tuple[float, int]] = []
    for at, data in frames(client.log[mark:]):
        stream.feed(re.sub(rb"\x1b\[(?:[>?=][0-9;]*u|6n)", b"", data))
        rows = [int(found[1]) for line in screen.display[1:-2] if (found := re.search(r"B(\d{8})", line))]
        if rows and (not tops or tops[-1][1] != rows[0]):
            tops.append((at, rows[0]))
    # A key is answered at the row its page lands on, so a late page cannot pass for the next key's.
    # Two pages can share a frame; any other distance means the view hit an end or did not hold its place.
    moved = {abs(b[1] - a[1]) for a, b in zip(tops, tops[1:])}
    page = min(moved, default=0)
    if page < 30 or any(rows % page for rows in moved):
        raise RuntimeError(f"paging moved by {sorted(moved)} rows: the view hit an end or did not hold its place")
    times, row = [], tops[0][1]
    for at, way in sent:
        row += way * page
        times.append(next((t for t, top in tops if t > at and (top - row) * way >= 0), math.inf) - at)
    return times, {"unanswered": times.count(math.inf)}


SCENARIOS = {
    "idle": lambda mux, keys: typing(mux, keys),
    "flood": lambda mux, keys: typing(mux, keys, floods=4),
    "own-flood": lambda mux, keys: typing(mux, keys, own=LINES),
    "held-key": lambda mux, keys: typing(mux, keys, floods=4, every=1 / 30),
    "mouse": lambda mux, keys: typing(mux, keys, floods=4, drag=True),
    "paging": paging,
}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scenarios", nargs="*", metavar="scenario", help=f"any of: {', '.join(SCENARIOS)} (default: all)")
    parser.add_argument("--build", action="append", default=[], metavar="NAME=PATH", help="a shux binary; repeatable")
    parser.add_argument("--keys", type=int, default=150, help="keys per scenario, build and round")
    parser.add_argument("--rounds", type=int, default=2)
    args = parser.parse_args()
    if unknown := set(args.scenarios) - set(SCENARIOS):
        parser.error(f"no such scenario: {', '.join(sorted(unknown))}")
    if args.keys > GLYPHS:
        parser.error(f"--keys is at most {GLYPHS}, one glyph each")
    subjects: list[tuple[str, str | None]] = [(n, str(Path(p).resolve(strict=True))) for n, p in (b.split("=", 1) for b in args.build)]
    if shutil.which("tmux"):
        subjects.append(("tmux", None))
    else:
        print("tmux is not installed: no comparison with it", file=sys.stderr)
    pooled: dict[tuple[str, str], list[float]] = {}
    for turn in range(args.rounds):
        for scenario in args.scenarios or SCENARIOS:
            for name, binary in subjects[:: -1 if turn % 2 else 1]:
                load = os.getloadavg()[0]
                mux = Mux(binary)
                try:
                    times, extra = SCENARIOS[scenario](mux, args.keys)
                finally:
                    mux.stop()
                pooled.setdefault((scenario, name), []).extend(times)
                print(f"{scenario:10} {name:8} load {load:5.1f}  {json.dumps(spread(times) | extra)}", flush=True)
    print("\nAll rounds, key to screen in ms (PRD 14.1: p50 8, p99 25)")
    for scenario in args.scenarios or SCENARIOS:
        for name, _ in subjects:
            print(f"{scenario:10} {name:8} {json.dumps(spread(pooled[scenario, name]))}")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--pane"]:
        {"echo": pane_echo, "flood": pane_flood, "history": pane_history}[sys.argv[2]](*map(int, sys.argv[3:]))
    else:
        main()
