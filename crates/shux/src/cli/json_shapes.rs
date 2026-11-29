//! The "Output (--format json)" section of the `--help` of each verb agents
//! parse. A line that starts with a path is a promise: `tests/cli_shape.rs`
//! runs the verb and fails when that path is missing or null. `(--flag)` after
//! a path means the flag adds it; `(signal)` means a signal ended the program.

pub const SESSION_CREATE: &str = "\
Output (--format json):
  .id                         the session's id (there is no .session_id)
  .window_id                  its first window's id
  .pane_id                    its first pane's id
  .result.created.id (--wait)  with --wait the session moves to .result.created
  .result.pane_id (--wait)    the pane waited on
  .result.outcome (--wait)    exited, timeout, killed, ... (as pane wait-exit)
  .result.exit_code (--wait)  the program's code; a signal gives .result.signal";

pub const SESSION_LIST: &str = "\
Output (--format json):
  .sessions[].id              an object wrapping the list, not a bare array
  .sessions[].name
  .sessions[].pane_id         the active pane of its first window";

pub const WINDOW_CREATE: &str = "\
Output (--format json):
  .id                         the window's id
  .pane_id                    its first pane's id (not with --ensure)
  .index                      its number, from 1, as -w takes it
  .result.created.id (--wait)  with --wait the window moves to .result.created
  .result.pane_id (--wait)    the pane waited on
  .result.exit_code (--wait)  the program's code; a signal gives .result.signal";

pub const WINDOW_LIST: &str = "\
Output (--format json):
  .[].id                      a bare array of windows
  .[].index                   the number -w takes, from 1
  .[].active_pane_id";

pub const PANE_LIST: &str = "\
Output (--format json):
  .[].id                      a bare array of panes
  .[].window_id
  .[].title
No size or position: a pane's size is `pane capture`'s .cols and .rows, and
`window layout` places every pane at a given window size.";

pub const PANE_SPLIT: &str = "\
Output (--format json):
  .pane.id                    the new pane's id
  .split_from                 the pane it was split from
  .result.pane_id (--wait)    with --wait, the wait's result instead
  .result.outcome (--wait)    exited, timeout, killed, ... (as pane wait-exit)
  .result.exit_code (--wait)  the program's code; a signal gives .result.signal";

pub const PANE_RUN: &str = "\
Output (--format json):
  .state                      completed, not_run, timed_out, cancelled, ...
  .exit_code                  the command's own code (`completed` only)
  .stdout                     what it wrote, ANSI-stripped
  .command_id                 for `pane command-status` / `command-cancel`
  .boundaries                 osc133 or markers
  .command_id (--async)       with --async only this and .state (running)
A refusal is {\"error\": {code, message, data}}: read .error.data.reason.";

pub const PANE_CAPTURE: &str = "\
Output (--format json):
  .text                       the captured lines
  .pane_id
  .cols                       the pane's size now
  .rows
  .cursor.row";

pub const PANE_STATUS: &str = "\
Output (--format json):
  .result.as_of               the floor for wait-command / wait-status --after
  .result.pane_id
  .result.commands.shell      unknown, at_prompt, running or between";

pub const WAIT_FOR: &str = "\
Output (--format json):
  .matched                    true
  .pane_id
  .text_preview               the tail of the last capture (clipped)
A timeout is {\"error\": ...}, exit 1.";

pub const WAIT_SETTLED: &str = "\
Output (--format json):
  .result.settled             true, or false on a timeout (exit 1)
  .result.revision            the last frame, for glance / diff";

pub const WAIT_STATUS: &str = "\
Output (--format json):
  .result.outcome             matched, timeout, pane_gone, disabled, ...
  .result.pane_id
  .result.summary.state       the most urgent state (`matched` only)
  .result.reported.state (--id)  what that record reported (`matched` only)";

pub const WAIT_COMMAND: &str = "\
Output (--format json):
  .result.outcome             completed, timeout, overrun, pane_gone, ...
  .result.pane_id
  .result.exit_code           its own code (`completed` only; null: unknown)
  .result.started             `completed` only: --after for the next command
  .result.stdout (--output)   `completed`: what it wrote (null if evicted)
A timeout gives .result.no_integration: true if the shell never reported.";

pub const WAIT_EXIT: &str = "\
Output (--format json):
  .result.outcome             exited, timeout, killed, not_started, unknown
  .result.pane_id
  .result.exit_code           `exited` with a code
  .result.signal (signal)     `exited` by a signal: its number, and
  .result.signal_name (signal)  its name, instead of .result.exit_code";
