# Attention screen, "everything" view: all that runs, across every daemon

## TL;DR

`shux attention` (and `Prefix a`) gains a second view. Press `a` and the screen stops
showing only what needs you and shows **everything running in every shux daemon of
yours**: each daemon, its sessions, their windows and panes, with what each pane runs,
whether it is busy or quiet, its last command and how it ended, its CPU and memory, who
is attached, live share links and recordings, and the agent state the attention list
already knows. From that one place you can jump to any pane, detach clients, stop a
daemon or kill a session, window or pane. Every destructive action lists exactly what
ends, and acts only on what it listed.

`shux session list` sees one daemon. This view sees all of them, through the daemon
registry `shux daemon list` already reads.

## Usage

| Do | Keys |
|---|---|
| Open on the everything view | `shux attention --all`, or `a` inside the screen |
| Back to "needs you" | `a` again (the header shows both tabs; the active one is lit) |
| Move | `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `g`/`G`, wheel, click |
| Fold / unfold a daemon, session or window | `←`/`h` folds, `→`/`l` unfolds |
| Go there | `↵` on a pane, window or session (double-click too); `↵` on a daemon folds it |
| Mark sessions | `Space` marks the selected session; `i` marks every session that is quiet at least a duration you type (default `2h`) and runs nothing |
| Detach | `D`: the clients attached to the selected session, every session of a selected daemon, or the marked sessions |
| Stop a daemon | `S` on a daemon row |
| Kill | `K`: the selected pane, window or session; on a daemon row, every session in it; or the marked sessions |
| Filter | `/` then text (daemon, session, window or program); the cursor lands on the first row whose own name matches; `^U` clears |
| Back out | `Esc` clears marks, then the filter, then returns to needs-you if you came from there, then closes |
| Close | `q` |

Scripts: `shux attention --all --format json` prints every daemon's tree (shape below);
`--format plain` prints one tab-separated line per pane. Neither starts a daemon.

### Why `a` toggles

`Prefix a` opens the screen; `a` again flips to everything. So "show me all that runs"
is `Prefix a a` from any attach, and the same key flips back. `a` was free on the
needs-you list (its keys are movement, `d u / p q`), it reads as "all", and both views'
footers name it (`a everything`, `a needs you`), so nobody has to remember it. `Tab` was
the obvious alternative and already means "next group" there.

## What the view shows

```
 ◆ attention   needs you 2 │ everything  5 daemons · 8 sessions · 10 panes      1 not answering
                                                         CPU   MEM │ session agent
  ▾ api  live · v0.74.0 · up 4m · 3 sessions            0.0%  197M │ ──────────────────────
    ▸ server  ● running python3 -m http.server 8731     0.0%   21M │ daemon      api
    ▸ tests  ✕ make test failed  1 pane · quiet 4m      0.0%    7M │ quiet       24s
    ▸ agent  ◆ Trust this folder  2 panes · quiet 24s   0.0%  184M │ attached    nobody
  ▸ batch  not answering                                           │
  ▸ billing  live · older build 0.73.2 · 1 session      0.0%    9M │ WINDOWS AND PANES
  ▾ hub  live · v0.74.0 · up 5m · 2 sessions            0.4%   75M │ 1 claude
    ▾ main  you are here  1 attached  ● running bash -lc …   40M   │   ◆ claude  Trust this folder
```

A tree, folded so the first screen is a summary: daemons open, sessions folded except
the one you are in, which is selected. The right half (at 100+ columns; narrower
terminals get the tree alone) shows the selection:

| Selected | Right half |
|---|---|
| Daemon | state, pid, version, uptime, counts, attached clients, share tunnel and links, recordings, what a stop brings back, runtime dir, socket; what `D`, `S`, `K` do here |
| Session | daemon, age, quiet, `you are here`, attached clients (terminal, read-only, share guest; size), then every window and pane with its state |
| Window | its session and daemon, its panes with their state |
| Pane | its state, program, foreground job, cwd, CPU, memory, size, last command and exit, the agent a restart resumes; below, the pane's live screen in colour |

### Per row

| Level | Shows |
|---|---|
| Daemon | label, then `live · v… · up … · N sessions`, `not answering`, `refused: why`, or, for a daemon of another shux build, `older build …` / `newer build …` in place of the version; summed CPU and memory |
| Session | mark box while marking, name, `you are here`, `N attached`, `⇡ shared (N watching)`, its most pressing pane state, panes (and windows when more than one), `quiet …` |
| Window | number, name, panes; folded: what its busiest pane runs |
| Pane | number, state glyph, what it runs, one line of state, `⏺ rec` while recorded; CPU, memory |

Pane state, first match wins:

| Glyph | When | Line |
|---|---|---|
| `◆` amber | the attention list has a needs-you row for the pane, or its agent reports `blocked` | the needs-you view's words |
| `✕` red | a failed row (program died, agent error, last command failed) that the pane has not moved past | `exited 1`, `killed by signal 9`, `last: make test exited 2` |
| `●` | a command runs: one typed into the shell (OSC 133), a foreground job, the pane's own program when it is not an interactive shell, or an agent `working` | `running · quiet 3s`, `Claude Code working` |
| `✓` green | agent done | `Claude Code finished` |
| `○` muted | a shell at its prompt | `at prompt · quiet 6h · last: ls` |

A failed command is not the pane's state once the pane runs something new; exit 130
(Ctrl-C) and a missing exit code are not failures.

**Quiet** is the time since the pane's screen last changed (the VT's last mutation). It
is not "idle": a build printing nothing is quiet and busy. A session's quiet is its
least quiet pane's.

**CPU and memory** cover the pane's shell and its foreground process group, read by the
daemon from the kernel (`proc_pidinfo` on macOS, `/proc` on Linux): resident memory,
and CPU as the share of one core used since the previous read (so a pane can pass
100%). A first read has no previous one and shows `—`; the screen reads again 250 ms
later, then every second. A process that starts between two reads counts in full. One
that cannot be read (gone, another user) adds nothing. Jobs put in the background with
`&` are in another process group and are not counted.

## Safety

Three actions, three keys, three words, and none is one keystroke from happening.

| Action | Key | What it does | Comes back? |
|---|---|---|---|
| **Detach** | `D` | Disconnects the terminals attached to a session (or to every session of a daemon). Every program keeps running. | Attach again any time. |
| **Stop** | `S`, daemon rows only | Stops one daemon: every program in every one of its sessions ends. | **The sessions do, the programs do not.** The next shux command that reaches it brings every saved session back: same names and layout, a fresh shell in each pane's last directory, the old scrollback above it. Only agents with a resume hook come back where they were; unsaved editor work is lost. With `[restore] workspace` off, nothing comes back, and the dialog says so. A stop is not a kill. |
| **Kill** | `K` | Ends the selected pane, window or session and removes it; on a daemon row, every session the dialog lists (the daemon keeps running, and a session made after the dialog opened is kept). | **No.** Gone for good. |

Killing a window's last pane kills the window; killing a session's last window kills
the session. The dialog's title and list say which.

### Daemons of other builds

A daemon of an older or newer shux release is read through the calls it has
(`session.list`, `window.list`, `pane.list`, `client.list`), so its sessions, windows
and panes are listed; a field it cannot report is left blank, never the whole row. Its
row says `older build 0.73.2` or `newer build 0.73.4` in place of the version.

- `S` stops it with this binary's `shux daemon stop`, which checks the pidfile and the
  process before signalling and waits for it to exit.
- `U` (daemon rows, older builds) upgrades it: `shux daemon upgrade --when-idle`. Nothing
  ends; the dialog lists its sessions and says the daemon is replaced once the last one
  ends, or now when it holds none. A newer build is refused ("upgrade it from that
  build"), and so is a daemon of this build.
- `D` and `K` go through its own calls, sending only the parameters it accepts. When it
  lacks one, the footer says so and offers `S` or `U`, and nothing opens.
- Releases from before the daemon registry (0.70.0 is one) never registered, so the
  view cannot list them.

### Every confirmation lists what ends

Each action opens a modal dialog, coloured by action (detach accent, stop amber, kill
red), built from the screen's latest read. It lists, for each session it touches, every
window and every pane's program, marking agents (`agent: Claude Code`), running commands
(`running now`) and recordings; for a detach, each client (terminal, read-only viewer,
share guest, size). Then the consequence in plain words, then the keys.

- Lists longer than the dialog scroll inside it (`↑↓`, `PgUp`/`PgDn`; nothing jumps past the middle). **It cannot be
  confirmed until every line has been drawn in full**; a line too long for the dialog
  goes on below it, indented, broken between words, never cut. Until then its last line says
  "read the whole list before confirming". The "more below" marker has a row of its
  own, and pages turned while the terminal is too short to show a line count for
  nothing.
- `y` confirms a plain one; `n`, `Esc` or a bare `↵` cancels. `↵` confirms only a typed
  name, and a mistyped one stays in the field to be fixed.
- While a dialog is open, every other key and the mouse go nowhere else.

### Typing the name

These cannot be confirmed with `y`; the dialog shows the word whole on a line of its
own, however long, asks for it to be typed exactly, and only `↵` after it confirms:

| Action | Type |
|---|---|
| a kill reaching an agent pane (OSC 7501 app, or one a restart would resume), a session someone is attached to, or the session you are in | the session's name |
| `S` or `K` on a daemon row | the daemon's label (with its pid when two daemons share a label) |
| a bulk kill | `kill N`, N being the number of sessions |
| a bulk stop of marked daemons | `stop N`, N being the number of daemons |

### You are inside it

The session the screen was opened from (`Prefix a`), or that holds the pane
`shux attention` runs in (`SHUX_PANE_ID`), is marked `you are here` and starts selected.
A dialog touching it says so on its first line: "This is the session you are in: this
screen and your terminal close" (a detach: "you are detached too"). A stop or kill of it
needs its name typed; a detach confirms with `y`. In a bulk action, the screen's own
daemon acts last.

### Bulk

`Space` marks sessions. `i` marks every session that is quiet at least a typed duration
(`30m`, `2h`, `1d`; default `2h`) **and runs nothing**: every pane is a shell at its
prompt, no agent, nobody attached, no share link, no recording, not yours. Under a
filter it marks only the sessions the filter shows; a duration that does not parse stays
in the prompt to be fixed. The header
shows `N marked`; `Esc` clears marks, and so does leaving the view. With marks, `D` and
`K` act on the marked sessions only, and the footer says so.

`Space` on a daemon row marks the daemon. With daemons marked, `S` stops them all
(type `stop N`) and `U` upgrades them all; the dialog lists each daemon, its build and
its sessions, and the screen's own daemon goes last. `D` and `K` refuse daemon marks.

A bulk kill never includes a protected session (agent pane, someone attached, yours):
those are listed under "KEPT: protected, kill one at a time" and left alone. The dialog
lists every marked session in full, daemon by daemon, before anything happens.

### Never on a daemon that is not answering

`D`, `S`, `K` and `↵` on anything in a daemon that is not answering, refused,
or not read yet say why in the footer ("batch is not answering; nothing was done") and
open nothing.

On confirmation, before anything is done, **every** daemon in the action is read again:
it must be the same instance, and the panes that would end (each with its version,
foreground job, agent presence and exit) and the clients that would be let go must be
exactly those listed. Any difference and nothing at all is done: "api changed since
you confirmed; nothing was done, look again". Each kill then carries the
version it was confirmed at (`expected_version`), so the daemon itself refuses one that
changed in between. A call that times out reports that it may still have happened.

### Results

The footer says what happened: "Killed session scratch (2 panes)", "Detached 1 client
on hub", "Stopped api; its 3 sessions come back when a shux command next reaches
it", or why not. A bulk action stops at its first failure and says what was done before
it.

## Speed

- First frame from the registry alone (no socket): under 100 ms from exec. Daemons fill
  in as each answers.
- One read-only RPC per daemon, `daemon.overview`, polled once a second while the
  everything view is showing (never while the needs-you view is), on that daemon's own
  task, with the connect and request caps the feed already uses. A frozen daemon costs
  one stuck task, never a key: keys are handled by the UI task, which never awaits a
  daemon.
- The daemon reads the tree under one graph snapshot and one hold of the pane I/O lock,
  then samples processes after releasing it.

## `daemon.overview`

Read-only; for plugins it is a `ContentRead` method (it carries command lines and
commands). Times are Unix milliseconds. Share links are described by session, never by
id or URL.

```json
{
  "instance": "0698…", "label": "api", "version": "0.74.0", "pid": 51203,
  "started_at_ms": 1797533071270, "now_ms": 1797533999000, "restores": true,
  "shares": {"tunnel": "up", "links": [{"session_id": "…", "expires_in_ms": 3000000, "viewers": 1}]},
  "sessions": [{
    "id": "…", "version": 7, "name": "ops", "created_at_ms": 1797533071270,
    "clients": [{"id": "…", "cols": 120, "rows": 34, "read_only": false, "share": false, "attached_at_ms": 1797533076000}],
    "windows": [{
      "id": "…", "version": 3, "index": 1, "name": "agents", "active": true,
      "panes": [{
        "id": "…", "version": 2, "index": 1, "active": true, "cols": 118, "rows": 30,
        "program": "bash -l", "foreground": "claude", "cwd": "/Users/me/w/api",
        "running": false, "quiet_ms": 4021,
        "last_command": {"text": "make test", "exit_code": 2},
        "exited": null,
        "agent": {"app": "claude-code", "state": "blocked"},
        "resumes": "claude",
        "recording": false,
        "cpu_pct": 12.5, "rss_bytes": 429916160
      }]
    }]
  }]
}
```

`shux attention --all --format json` prints `{"view": "all", "daemons": [...], "rows":
[...]}`: one daemon per registry entry with `label`, `socket`, `state` (`live`,
`not_answering`, `refused`), `why` when not live, the overview fields when it answered,
and `build` (`older build 0.73.2`) for a daemon of another build; `rows` are the needs-you rows, naming their panes by `pane_id`.
`--format plain` prints, per pane: `daemon instance session session_id window.pane
pane_id state program quiet_s cpu_pct rss_bytes cwd`; daemons not read go to stderr. A
daemon of another build reports no quiet time or prompt: its shells read `unknown` and
`quiet_s` is `-`, and the screen shows `state not read`.

## What this does not do

- No typing into panes from here, and no answering an agent's prompt (wrong-pane risk;
  the needs-you view's rule).
- No signal menu. Kill ends a pane; a job is stopped from its pane.
- Daemons of other users are never listed (the registry is per uid and every socket's
  peer uid is checked).
