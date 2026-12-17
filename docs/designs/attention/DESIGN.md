# Attention screen: who needs me, across every shux daemon

## TL;DR

One screen lists every pane, in every shux daemon of this user on this machine, that
needs a person: an agent blocked on a permission, a question or a sign-in, a command
that failed, a program that died, an agent that finished. The selected row's right
half shows the agent's own words and the pane's live screen, in colour. Enter lands
in that pane, even when it lives in another daemon. Opened by `Prefix a` inside any
writable attach and by `shux attention` from any terminal. No setup.

Variant B of the phase-1 mocks; grounded frames in the issue.

## Usage

| Do | Keys |
|---|---|
| Open | `Prefix a` in a writable attach · `shux attention` anywhere |
| Move | `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `g`/`G`, mouse wheel, click |
| Next group | `Tab` / `Shift-Tab` |
| Go to the pane | `Enter` (double-click) |
| Preview at narrow widths | `→` or `p` opens it, `←` returns |
| Dismiss / undo | `d` / `u` (undo stack for the screen's lifetime) |
| Filter | `/` then text; `Enter` keeps it, `Esc` clears it |
| Close | `q`, or `Esc` when nothing is open |

While the filter is being typed every key is text except `Enter` and `Esc`. `Esc`
unwinds one level at a time: filter edit, then the narrow preview, then an applied
filter, then the screen. The footer always lists the keys that work in the current
state.

## What a row is

The daemon that owns a pane decides its rows (`attention.list`); every viewer sees the
same list. A pane gives at most one row per group. Each row belongs to an **episode**:
the stretch from the moment the pane entered that state until it left it. Its age and
place in the queue come from the episode's start, not from the latest report.

| Group | Comes from | Clears when |
|---|---|---|
| Needs you | any OSC 7501 record of the pane in `blocked`; text from the first such record | no record is `blocked` |
| Failed · command | the last command that ended in the pane (`pane.command_ended`) exited with a code other than 0 and 130 | a later command in that pane ends 0 or 130, or the pane is respawned |
| Failed · agent | an OSC 7501 record in `error` | the record leaves `error`, the pane's program exits, or the pane is respawned |
| Failed · program | the pane's program exited non-zero or by signal | the pane is killed or respawned |
| Done | an OSC 7501 record in `done` while no writable client has that pane focused | a writable client focuses the pane, or the record leaves `done` |

- A `done` reported while a writable client has the pane focused was seen and is never
  listed.
- When the program exits non-zero while a record is in `error`, the two collapse into
  the Failed · program row.
- Exit code missing (an end inferred from the next prompt) is never a failure.
  Ctrl-C (130) is the person's own act, not a failure.
- Any row can be dismissed (`d`). A dismissal hides that episode only; the next episode
  of the same kind in that pane shows again. `u` restores the newest dismissal of this
  screen. Restoring only lifts the dismissal: an episode that has ended meanwhile stays
  gone.

### Plain-words rules

Every row has two lines: what, then who and the one action.

| Row | Line 1 (bold) | Line 2 |
|---|---|---|
| Needs you, with record text | the agent's own words, first letter capitalised: `Approve Bash: make release` | `Claude Code in agent · approve or deny` |
| Needs you, no text | `Wants permission to continue` / `Asked you a question` / `Needs you to sign in` / `Is waiting on you` | `Codex in review · approve or deny` / `answer it` / `sign in` / `respond` |
| Failed command | `make test failed` (command text, clipped) or `A command failed` | `exit 2 · tests · read the output, fix, re-run` |
| Failed command, 128+n | `make test was killed (SIGSEGV)` | `exit 139 · tests · read the output, fix, re-run` |
| Failed agent | its words, or `Claude Code stopped with an error` | `Claude Code in agent · read the error` |
| Failed program | `python3 serve.py exited 1` / `npm run dev was killed (SIGSEGV)` | `server · read why it stopped, then restart it` |
| Done | its words, or `Claude Code finished` | `Claude Code in agent · review the result` |

App names: `claude-code` → Claude Code, `codex` → Codex, `grok` → Grok, `agy` →
Antigravity, otherwise the reported app, otherwise the pane's program name.
Location column: `<daemon> › <session>:<window>` plus `.<n>` when the window has more than one
pane. Age: `12s`, `4m`, `2h`, `3d`. Program-authored text (agent words, command text)
is display text only: control characters are removed before it reaches a screen.

### Order

Needs you first, longest waiting at the top (a queue). Failed, then Done, newest at
the top. Ties break on daemon label, then window number.

## Layout

All widths are measured in cells on plain text (`unicode-width`), never on styled
strings. Colours come only from the user's resolved `Theme`.

### 120 columns (list + preview)

```
 ◆ attention   2 need you   2 failed   1 done                3 daemons · 9 panes · live
                                                     │
  NEEDS YOU 2                                        │  api › session api · window agent    ◆ permission
 ▌◆ Approve Bash: make relea…  api › api:agent   8m │  ─────────────────────────────────────────────
 ▌  Claude Code · approve or deny                    │  WAITING ON
                                                     │  approve Bash: make release 2>&1
  ◆ Answer: Should greeting(…  hub › ops:agent   5m │
    Claude Code · answer it                          │  ON SCREEN NOW
                                                     │  (the pane's last lines, in its own colours)
  FAILED 2                                           │
  ✕ make test failed           api › api:tests   2m │
    exit 2 · read the output, fix, re-run            │
  …                                                  │   ↵ go to this pane    d dismiss
 ↑↓ j k move   ↵ go   d dismiss   u undo   / filter   q close              old not answering
```

List width: 46% of the columns, clamped to 56..92. The preview takes the rest.

### 200 columns

Same as 120 with a wider list (92) and preview: longer row text before clipping and
more of the live screen.

### 80 columns (list only)

Under 100 columns the preview is hidden. Each row keeps its two lines; the location
column narrows to 14 and the age to 4. `→`/`p` opens the preview full width for the
selected row; `←`/`Esc` returns to the list. The footer shortens to the keys that fit,
`q close` always among them.

## States

| State | What the screen shows |
|---|---|
| Opening | The frame, the registry's counts per daemon in the header, and `Checking 3 daemons…` in the list, drawn before any socket is touched. Rows appear per daemon as each answers. Never `All clear` before every daemon has answered or timed out. |
| All clear | Centered `All clear` in the ok colour, one muted line under it: `Nothing is waiting on you across 3 daemons.` |
| Daemon unreachable | Its rows stay, line 2 replaced by `api is not answering · last known`; footer tail `api not answering`. A daemon that never answered is named in the footer only. |
| Pane gone | Its row leaves on the next update. `Enter` on a row whose pane went away in between says `That pane has gone away` and stays. |
| Cross-daemon jump | See *Going to a pane*. The screen closes once the target is showing. |
| Filter active | Footer row shows `filter: text▏`; header counts show matches; no match shows `No rows match "text"` (not All clear). |
| Many rows | The list scrolls to keep the selection visible, with `↑ 3 more` / `↓ 5 more` in the muted colour. |
| Read-only attach | `Prefix a` is not bound; `shux attention` from a read-only context lists and previews, and `Enter` prints the attach command. |
| Too small | Under 40×10: one centered line, `Make the terminal larger (40×10)`. |

## Speed and never blocking

- First frame: the registry's counts only (one directory read through a pinned fd, no
  socket). Target under 100 ms from exec, measured on 5 cold and 5 warm runs; time to
  the last daemon's rows is measured and reported separately.
- Each daemon gets two connections, each on its own task: one long-polls
  `events.watch` (filter `attention.changed`, `timeout_ms` 5000, client deadline 7 s),
  the other carries `attention.list`, dismiss, restore, focus and preview (1 s connect,
  2 s request deadline). Results reach the UI task through a channel; the UI task never
  awaits a daemon, so moving the selection never waits.
- `attention.list` returns the daemon's `instance` and `seq`; the watch resumes from
  `seq`. A `gap`, `lagged`, or a changed `instance` replaces that daemon's rows from a
  fresh `attention.list`. The registry is re-read every 2 s to find new daemons.
- The preview is fetched for the selected row only, tagged with a request number; a
  reply for an older request is dropped, so a slow pane never overwrites the one now
  selected. Selection change clears it at once; it refreshes once a second while shown.

## Theme tokens

| Use | Token |
|---|---|
| Needs you glyph, heading, counts, waiting-on text | `status_attention` |
| Failed glyph, heading, exit text, not-answering tail | `status_error` |
| Done glyph, heading, All clear | `status_ok` |
| Selection bar, key names, `↵` button | `status_accent` |
| Row line 1 | `status_fg` |
| Line 2, ages, separators, footer labels | `status_muted` |
| Daemon label | `status_branch` |
| Selected row background, header/footer band | `status_bg` |
| Divider | `border_unfocused` |

Hot-reload: a `config.reloaded` event from the daemon redraws with the new theme;
standalone `shux attention` re-reads the config file when it changes. `NO_COLOR`
draws the same layout without colour (selection shown by `▌` and bold).

## Preview

From the existing `pane.glance {include_cells: true, include_png: false}`: the pane's
cells with their styles. The preview draws the last non-blank rows that fit, clipped
to its width, resetting attributes at every line end, so a pane's colours never bleed
into the screen. No new capture format.

## Status bar

The existing `◆ N waiting` segment counts every daemon of this user, not just this
one, for local writable attaches only (never share viewers or read-only clients). A
background task reads the registry's counts every 2 s into an atomic the status bar
reads; the render path never touches the filesystem. When some are elsewhere it reads
`◆ 3 waiting (1 here)`. A click on it, like `Prefix a`, opens the screen.

## Plumbing

### `pane.command_ended`

```json
{"type":"pane.command_ended","data":{"pane_id":"…","window_id":"…","session_id":"…",
 "exit_code":2,"command":"make test","ended_by":"end"}}
```

Published from the VT's OSC 133 end, before any `pane.wait_command` waiter is woken.
`command` is display text from kitty's `OSC 133;C;cmdline_url=<percent-encoded>`:
decoded, invalid UTF-8 replaced, whitespace controls made spaces, other controls
removed, capped at 1 KiB. A value with a raw space or non-ASCII byte was never encoded
and gives `null`, as does an empty one or none. The shipped integrations send it:
zsh from `preexec`, ble.sh from `PREEXEC`, plain bash from `PS0` reading the line back
from history only when history kept it (the prompt's `HISTCMD` equals PS0's `\!`), so
a line history left out is never named by the one before. `pane.wait_command` returns
it as `command` too. Command text lives in memory only (the VT's records, the event
ring, at the same `ContentRead` sensitivity as the pane's output), never on disk.

### Daemon instance id

Every daemon draws a UUID at start. `events.watch`, `events.history` and
`attention.list` replies carry `instance`; a watcher that sees it change knows the
daemon restarted and `seq` started again, and re-reads state instead of resuming. A
client that found a daemon in the registry checks the instance it answers with
against the entry before trusting it.

### `attention.list`, `attention.dismiss`, `attention.restore`, `attention.changed`

```json
attention.list {} → {"instance":"…","seq":812,"label":"api","rows":[{"key":"…",
  "group":"need","kind":"permission","app":"claude-code","text":"approve Bash: make release",
  "command":null,"exit_code":null,"signal":null,"pane_id":"…","window_id":"…",
  "session_id":"…","session":"api","window":"agent","window_index":1,"pane_index":1,
  "panes_in_window":1,"program":"claude","since":1797404345416}],
  "counts":{"need":1,"fail":1,"done":0}}
attention.dismiss {"key":"…"} → {"dismissed":true}
attention.restore {"key":"…"} → {"restored":true}
```

`key` is `<pane>:<incarnation>:<group>:<episode>`; dismiss and restore act on exactly
that key and answer `false` for any other (an episode that has ended, a respawned
pane). Dismissals live in the owning daemon, in memory; they survive the screen
closing, not a daemon restart. `attention.changed {counts}` is published when the
rows change; a burst of triggers is folded into one recompute. `attention.list` is `ContentRead`; dismiss and restore are `Grantable` (hiding a row
hides a question, so no plugin gets them by default); none is reachable by
a share viewer.

### Registry and `shux daemon list`

- Directory: `$XDG_STATE_HOME/shux/daemons`, else `~/.local/state/shux/daemons`: one
  place per user whatever runtime directory or `TMPDIR` a daemon started with, under
  the home directory rather than shared `/tmp`. Its parent must be owned by us or
  root and not writable by others; `daemons` itself is opened `O_DIRECTORY|O_NOFOLLOW`
  and must be ours with mode 0700. Every later operation (create, rename, read,
  unlink) is relative to that pinned fd. Refused with a message naming the path
  otherwise.
- Entry `<instance>.json`, written by the daemon through the pinned fd (temp file
  `O_CREAT|O_EXCL|O_NOFOLLOW` 0600, then `renameat`) when it starts serving and when
  its counts change: `{instance, pid, version, socket, runtime_dir, label,
  started_at, counts}`. Endpoint metadata and counts only: no command, agent text or
  cwd ever reaches the disk.
- Liveness: the daemon holds `flock` on `<instance>.lock` for its whole life. A reader
  that can take that lock knows the daemon has gone and removes both files; the pid is
  shown, never trusted. Removed on clean stop; leftover temp files are reaped at start.
- Reader checks, in order: entry opened `O_NOFOLLOW` through the pinned fd, a regular
  file of ours; lock held; socket an absolute path to a socket of ours. A client then
  connects (UDS only), checks the peer's uid before sending a byte, and checks the
  `instance` it answers with. A failing entry is listed as `refused` with the reason.
- Label: the runtime directory's name without a leading `shux` (`/tmp/shuxs341` →
  `s341`), `default` for the default one, plus `:<socket>` for a non-default socket.
- `shux daemon list`: label, pid, version, runtime dir, socket, need/fail/done, state
  (`live`, `gone`, `refused: <why>`). JSON with `--format json`.

### Going to a pane

- Same daemon: `pane.focus` (with its window), then close.
- Inside an attach (`Prefix a`), another daemon: the attach client keeps its current
  attach while it connects to the target's attach socket, checks the peer uid and
  instance, and waits for `AttachReady::Ok` on the target session. It then focuses the
  pane over the target's RPC socket, swaps the connection under the same terminal
  guard, resets connection-local input and mouse state, and drops the old attach. A
  refusal or disconnect before the swap leaves the original attach as it was and
  flashes why.
- `shux attention` outside shux: focus, then exec `shux session attach` to the target.
- `shux attention` inside a shux pane, another daemon: prints `Open it with Prefix a`
  and the attach command. No client is moved from inside a pane: no daemon can tell
  which terminal ran the command.

## Failure modes

| Fails | Seen as | Recovery |
|---|---|---|
| Registry dir not private | `shux attention` and `daemon list` refuse, naming the path | fix the mode or owner |
| A daemon hangs | its rows marked last known, footer names it | none needed; the screen stays live |
| A daemon crashed | its entry's lock is free: listed `gone`, files removed | none |
| Shell sends no `cmdline_url` | failed rows say `A command failed` | source the shipped integration |
| Jump target refuses attach | the client stays attached where it was and flashes why | none |

## Plan

1. **PR 1, discovery and model** (`Part of #N`): `cmdline_url` in the integrations and
   the VT, `pane.command_ended`, `command` on `pane.wait_command`; instance id;
   registry with pinned fd and lifetime lock + `shux daemon list`; the attention model
   with `attention.list/dismiss/restore/changed`. Skill rows for each. Gate: VT gate
   (the VT records `cmdline_url`).
2. **PR 2, the screen** (`Closes #N`): `shux attention`, `Prefix a`, the client-owned
   jump, preview, status bar global count, help overlay row, README, docs, website,
   skill; lens gate goldens at 80×24, 120×34, 200×50; real-attach tests for refusal,
   disconnect, two writable attaches, read-only, stalled daemon, rapid selection.
   Gate: TUI gate.

## Review round 1 (dootsabha council: Codex, Grok; Codex synthesis)

Accepted: registry under a pinned fd with fd-relative operations; liveness from a
lifetime lock, pid as a hint; counts only on disk; instance checked on connect;
`client.switch` cut; client-owned handoff that keeps the source until the target is
ready; overlay and global count for writable local attaches only; episode-based row
lifetimes, dismissal keys and restore semantics; Done seen when focused; exit 130 and
missing codes are not failures; 128+n named by signal; two connections per daemon and
request-tagged previews; replay cursor on `attention.list`; filter-mode keys; CWD
column cut; styled preview from the existing cell capture.

Rejected:
- Registry under `$XDG_RUNTIME_DIR`: each unit of work has its own runtime directory,
  so discovery would see one daemon. It moved under the home directory instead, which
  also removes the `/tmp` squatting surface both reviewers raised.
- Parsing kitty's `cmdline=` (shell `%q` quoting): the shipped integrations send
  `cmdline_url`; decoding another shell's quoting is a parser for text we display only.
- Falling back to the prompt line the VT kept: it carries the prompt and edits, and
  would show the wrong text.
- Command text opt-in: it never reaches the disk, and the event ring already carries
  the pane's output at the same sensitivity.
- A third PR: the jump only makes sense with the screen that triggers it.
