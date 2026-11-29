//! The "Output (--format json)" section of the `--help` of each verb agents
//! parse. A line that starts with a path is a promise: `tests/cli_shape.rs`
//! runs the verb and fails when that path is missing or null. `(--flag)` after
//! a path means the flag adds it.

pub const SESSION_CREATE: &str = "\
Output (--format json):
  .id                         the session's id (there is no .session_id)
  .window_id                  its first window's id  .pane_id                    its first pane's id
  .result.outcome (--wait)    with --wait all of it sits under .result:
  .result.created.id (--wait)   the session above, as .result.created
  .result.pane_id (--wait)    the pane waited on
  .result.exit_code (--wait)  `exited`: the program's code (null: a signal)";

pub const SESSION_LIST: &str = "\
Output (--format json):
  .sessions[].id              an object wrapping the list, not a bare array
  .sessions[].name
  .sessions[].pane_id         each session's first pane";

pub const WINDOW_CREATE: &str = "\
Output (--format json):
  .id                         the window's id
  .pane_id                    its first pane's id
  .index                      its number, from 1, as -w takes it";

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
  .result.outcome (--wait)    with --wait, the wait's result instead:
  .result.pane_id (--wait)    the new pane
  .result.exit_code (--wait)  `exited`: the program's code (null: a signal)";

pub const PANE_RUN: &str = "\
Output (--format json):
  .state                      completed, not_run, timed_out, cancelled, ...
  .exit_code                  the command's own code (`completed` only)
  .stdout                     what it wrote, ANSI-stripped
  .command_id                 for `pane command-status` / `command-cancel`
  .boundaries                 osc133 or markers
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
  .text_preview               the lines it matched in
A timeout is {\"error\": ...}, exit 1.";

pub const WAIT_SETTLED: &str = "\
Output (--format json):
  .result.settled             true; a timeout exits 1
  .result.revision            the frame it settled on, for glance / diff";

pub const WAIT_STATUS: &str = "\
Output (--format json):
  .result.outcome             matched, timeout, pane_gone, ...
  .result.pane_id
  .result.summary.state       the most urgent record's state
  .result.reported.state (--id)  the state that record reported";

pub const WAIT_COMMAND: &str = "\
Output (--format json):
  .result.outcome             completed, timeout, overrun, ...
  .result.pane_id
  .result.exit_code           the command's own code (null: not reported)
  .result.started             pass as --after to wait for the next command
  .result.stdout (--output)   what it wrote (null with evicted: true)";

pub const WAIT_EXIT: &str = "\
Output (--format json):
  .result.outcome             exited, timeout, killed, ...
  .result.pane_id
  .result.exit_code           `exited`: the program's code (null: a signal)";
