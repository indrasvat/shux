# Running commands and waiting: the details

SKILL.md has the recipes. This is what each answer means, and what to do when one is refused.

## Contents

- [When `pane run` refuses](#when-pane-run-refuses)
- [How a `pane run` ended](#how-a-pane-run-ended)
- [`pane wait-command`](#pane-wait-command)
- [`pane wait-status` with an id](#pane-wait-status-with-an-id)

## When `pane run` refuses

With the integration sourced, the pane shows only `cargo test -q` and its
output, and the result says `"boundaries": "osc133"`. Without it, shux frames
the line with markers the shell prints (`"boundaries": "markers"`) and the
watcher sees them. `--boundaries osc133` insists on the shell's own marks
(waiting up to `--timeout` for its prompt); `--boundaries markers` forces the
old framing.

**A line goes only to a shell's empty prompt**: the shell's marks say it is
at its prompt, its line editor reads the terminal in raw mode, and nothing
else was sent to it. Anything else is refused with `error.data.reason`, and
nothing is typed. Transient states (a prompt not drawn yet, prompt hooks
running) are waited out first, up to `--timeout`:

| `reason` | The pane's input would go to | Do |
|---|---|---|
| `command_running` | a command the shell reports running | `pane wait-command`, then retry |
| `input_pending` | a line already sent that has not started (`send-keys … C-j` just before, or input still queued) | `pane wait-command` for it, then retry |
| `input_present` | keys sent to the prompt that submitted nothing: the editor holds text, or is in another mode | `send-keys --data Aw==` (C-c) for a fresh prompt, then retry |
| `other_program` | another program in the foreground (a REPL, `ssh`, `less`); a shell started from the pane's, at its own integrated prompt, is not one | wait for it, or `--boundaries markers` to type into it |
| `prompt_not_ready` | the prompt mark is drawn but no line editor reads (the terminal is in line mode): a prompt hook, or a line the shell accepted, runs | wait, then retry |
| `hidden_input` | a password prompt (`sudo`, `read -s`) | answer it with `send-keys`, or cancel it |
| `full_screen` | a full-screen program (an editor) | quit it first |
| `not_a_shell` | a pane whose program is not a shell, and reports no prompt | `--boundaries markers` to type into it anyway |
| `no_prompt` | nothing reported a prompt within `--timeout` | source the integration, or `--boundaries markers` |
| `pane_held` | an earlier `pane run` still holding the pane (it timed out, or runs) | wait for its end (`wait-command --after` its `as_of`), then retry |
| `own_pane` | the pane this `shux` itself runs in (exit 2); `send-keys` refuses it too | pass `-p` with the pane you mean |


## How a `pane run` ended

| `state` | Meaning | CLI exit |
|---|---|---|
| `completed` | it ended: read `exit_code`. `ended_by: "prompt"` / `"next_command"` means the shell never reported the end (a nested shell, `exec bash`), so `exit_code` is null | 0 |
| `not_run` | the shell drew its next prompt without starting the line; `stdout` is what it replied. Plain bash and zsh do this for a syntax error or a comment; ble.sh runs such a line, so there it is `completed` with `exit_code` 2 | 3 |
| `timed_out` | still running at `--timeout`; `stdout` is what it wrote so far, and the pane stays held; `hint` is the exact command that gets its end. `phase: "awaiting_start"` means the line never started (the shell may want more input); `hidden_input: true` means the terminal was reading with echo off, as a password prompt does | 1 |
| `cancelled` / `pane_gone` / `overrun` | cancelled; the pane went away; more lines came ahead of it than are kept | 3 |

- **Keep waiting, don't re-run.** After `timed_out` with `boundaries: osc133`,
  wait for the same command's end with its output. `as_of` is a sequence
  stamp (not a time) read just before the line was typed:
  `shux --format json pane wait-command -p "$P" --after "$(jq .as_of <<<"$R")" --timeout 1h --output`
  The `pane run` result is frozen at its timeout (`pane command-status` keeps
  returning it); only `wait-command` reports the command's own end. Its
  answer is under `.result` and says `outcome` where `pane run` says `state`:
  `jq '.result | {outcome, exit_code, stdout}'`.
- **A password prompt** never answers itself: the run times out with
  `hidden_input: true` (a sync result's `phase` stays `executing`; branch on
  `hidden_input`). Send the answer to that pane, `-s` and `-p` both:
  `send-keys -s S -p "$P" --text 'hunter2'`, then Enter. A program's own
  prompt takes Enter (`--data DQ==`) or C-j (`--data Cg==`) alike; only
  ble.sh's line editor needs C-j. Then wait as above.
  With `--async`, `pane.command_status` shows `phase: "awaiting_input"` the
  moment the terminal starts reading with echo off.
- **One command per pane.** While one holds the pane, another `pane run` is
  refused (`reason: "pane_held"`), naming its `running_command_id`: wait for
  it, then retry. `--async` returns at once; poll with `shux pane
  command-status <ID>` (`phase`: `awaiting_start`, `executing`,
  `awaiting_input`). `shux pane command-cancel <ID>` sends it C-c, which a
  person watching the pane may not want.
- **One line.** A control character (Tab, ESC, C-c…) in the command is
  refused: typed, it would act as a key. A shell that reports its boundaries
  runs one command per line, so join lines with `;` or `&&`.
- **Which command is yours** is decided from the screen: the first line the
  shell read whose text holds yours. A line typed ahead of it is never taken
  for it.
- **CLI exit codes** are shux's, never the command's: 0 ended, 1 timed out,
  2 bad arguments or no such pane/session, 3 everything else (refused, not
  run…). Errors come as `{"error": {code, message, data}}` on stdout under
  `--format json`. `--timeout` takes `60` (seconds) or `60s`, `2m`, `1h`;
  at most 1h.

## `pane wait-command`

- **The first command that started after the floor** is the one returned.
  One already running when you read the floor is never taken for it.
- **To wait for the next command,** pass the returned `.result.started` as
  `--after`. Commands typed back to back are each returned, in order.
- **`stdout`** (with `--output`) is the stream between the command's start
  and its end, not the screen: output longer than the screen and lines wider
  than it come back whole, named as `pane run` names it. The last few MiB of
  commands' output are kept; an older command's comes back `stdout: null,
  evicted: true`.
- **A timeout with `no_integration: true`** means the shell has never
  reported a prompt or a command: source the integration, or use a route below.
- **Under ble.sh,** submit with C-j (`--data Cg==`), not Enter: ble.sh can
  take scripted keystrokes for a paste and wait in `-- MULTILINE --`.
- `pane status` reports the shell's state as `.result.commands.shell`:
  `unknown`, `at_prompt`, `running` or `between`; `.line_pending` and
  `.input_present` say whether a line or keys were sent to the prompt.

## `pane wait-status` with an id

The wait counts a report even if the record moves on at once (`done`, then
`idle`). Reusing an id? Once the previous command with that id has finished,
read the floor, send the command, and pass it: only a newer report counts.

```bash
AS_OF=$(shux --format json pane status -p "$P" | jq .result.as_of)
# ...send the command as above...
shux pane wait-status -p "$P" --id deploy-7 --after "$AS_OF" --state done,error
```
