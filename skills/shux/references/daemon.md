# The daemon: what survives it, and upgrades

## Contents

- [The workspace survives the daemon](#the-workspace-survives-the-daemon)
- [Coding agents come back in their pane](#coding-agents-come-back-in-their-pane)
- [Stopping cleanly](#stopping-cleanly)
- [Every daemon of yours](#every-daemon-of-yours)
- [Everything that needs you: `shux attention`](#everything-that-needs-you-shux-attention)
  - [Everything that runs: `a`, or `shux attention --all`](#everything-that-runs-a-or-shux-attention---all)
- [After an upgrade: keep working](#after-an-upgrade-keep-working)

## The workspace survives the daemon

A daemon saves its workspace under `$XDG_STATE_HOME/shux/servers/<socket>/`: sessions,
windows, the split layout (zoom included), pane titles and each pane's last directory.
The next daemon on the same socket restores it, however the last one ended: `daemon
stop`, SIGTERM, `kill -9`, a crash or a reboot. The next command that needs a daemon
starts it; `version`, `daemon status`, `daemon stop`, `daemon upgrade` and `config`
commands don't.

- **Each restored pane gets a fresh shell** in its last directory, started with the new
  daemon's `$SHELL` and environment. Running programs are not restored, except coding
  agents that reported how to resume (next section). A pane started with `-- <argv>`
  comes back as a shell, not as that program.
- **Its scrollback comes back above that shell**, cell for cell: colours, styles, wide
  characters, links and soft wraps. One dim `shux: restored
  after a daemon restart` line separates it from the new prompt. It is the primary
  screen only: a pane that was in vim comes back with the shell lines from behind vim,
  in the shell's colours, not vim's. The rows are laid back as cells, never replayed, so
  no old title, status report or command mark comes with them. The pane is saved as it
  showed, its last prompt included, so each restart leaves that old prompt line above
  the restore line: shells mark where a prompt starts but not where it ends, so a prompt
  can't be told from output a background job printed after it.
- **`pane wait-for` never matches restored rows** or the restore line; `pane capture`,
  snapshots and copy mode show them. A shell that redraws over the lines above its first
  prompt can hide the restore line: ble.sh does, in any terminal. One that clears the
  screen as it starts erases the restored rows that were on screen; the rest stay in
  scrollback.
- **A pane whose saved scrollback can't be trusted** (cut short, damaged, from a newer
  build, an impossible size) comes back as a plain shell that says `scrollback not
  restored: <reason>`; the file goes to `quarantine/` and the other panes are unaffected.
- **Programs left by a killed daemon** keep running until the next daemon starts. It
  then stops each recorded shell's process group, but only when that shell is provably
  the one recorded (same boot, same start time); a program that left the group survives.
- **Ids and names come back the same**, so a pane id saved before the stop still works.
- **Lens scratch sessions are never saved.**
- **A kill is saved before it returns.** Once `session kill`, `window kill` or `pane kill`
  has returned, that thing stays gone even if the daemon dies a moment later. If the
  saved file can't be rewritten, shux deletes it or marks it unusable instead, so the
  kill still holds but the whole saved workspace is lost (`daemon status` says so). Only
  when none of that works is the kill refused, with an error naming the state directory.
- **Other changes are saved within about 2 s.** A `kill -9` sooner than that can lose the
  last change.
- **A pane call waits until restored shells are up**, so keys sent right after a restart
  reach the shell.
- **An untrusted file is set aside, never half-restored**: a newer schema, another
  socket's file, or one that is damaged or too large goes to `quarantine/` and the daemon
  starts empty. So does a workspace whose restore failed twice.

```bash
shux --format json daemon status | jq .workspace   # saving or failing, where, attempts, quarantined
shux window layout -s demo -w 1 --cols 120 --rows 40   # the split tree, to check a restore
```

`[restore] workspace = false` in `~/.config/shux/config.toml` turns it off. The last
saved `workspace.json` then stays on disk untouched, and kills made while it is off are
not recorded: turning it back on restores that older copy. Run `daemon stop --discard`
before turning it off if you don't want that.

**Scrollback can hold secrets a program printed**, so it is handled more strictly:

- Each pane's is `history-<pane>.jsonl` (0600) beside `workspace.json`, saved at most
  every 2 s while it changes, and once more at `daemon stop`. All panes together stay
  under 32 MiB; a pane over its share loses its oldest rows first.
- Clearing the scrollback (ED 3, `printf '\e[3J'`, or `reset`) deletes every saved copy
  before the cleared screen can be seen, so a `kill -9` right after it brings none of it
  back. `clear` clears the scrollback only where its terminfo entry has `E3`; for the
  `tmux-256color` shux panes use, macOS's has none, so there `clear` leaves the
  scrollback, on screen and on disk.
- Closing a pane deletes every saved copy of it, set-aside ones too, before the close
  returns.
- `[restore] scrollback = false` deletes every saved scrollback, set-aside copies
  included, within 2 s, at `daemon stop`, or at the next start; `workspace = false`
  deletes them at the next start. `daemon stop --discard` deletes them too.

Restore needs a local filesystem (working locks, atomic rename, directory fsync); NFS is
not supported.

### Scrollback size

```toml
[scrollback]
pane_bytes = 50000000
total_bytes = 512000000
```

`pane_bytes` budgets uncompressed history per pane. `total_bytes` budgets
page allocations across the daemon and reserves space for compression and
readers. Both exclude the live terminal screen. Set either to zero to disable
history at that level. Changes apply to running panes and the next restore.
When a pane runs out of room, its oldest history is discarded first. Copy mode
keeps its own hold on the lines it opened with, outside both budgets, until the
reader leaves: they stay readable, searchable and selectable after the pane has
discarded or cleared them (from memory only; nothing of it is saved). Search and
copy include cold history and join soft wraps. If a selection exceeds the size of one clipboard
write, copy mode keeps the selection and shows a message.

When a pane gets a new width, all of its history rewraps, however deep: every
row has the pane's width, and images, a copy-mode view and its search stay on
their text. A pane whose history takes more than a few milliseconds to rewrap
waits until its size has been still for 50 ms, so a drag costs it one resize.
Until then its program and its grid both keep the old size, which is what
`capture` and snapshots report, while the client that sizes the pane already
draws it at the new one; a click on it then only focuses the pane. A full-screen
program (vim, htop) takes every size at once: only the history behind it waits,
or is rewrapped when the program ends. `pane set-size`
does not wait: the next capture or snapshot sees the size it set. After
a resize the history is uncompressed again, within `total_bytes`, until the
background compressor catches up. Older history files still restore, within
the configured memory limits.

## Coding agents come back in their pane

A pane running Claude Code, Codex, Grok or agy comes back running it, in the same
conversation, after any restart that restores the workspace. The agent reports how to
resume itself over OSC 7577 from its session-start hook, which you install once per agent:

```bash
shux resume install claude      # or: codex, grok, agy. Idempotent; keeps your other hooks
shux --format json pane status "$P" | jq .result.resume   # what this pane would resume, and why not
```

- **What runs is rebuilt, never replayed.** shux builds `claude --resume <id>` (or the
  agent's equivalent) from a built-in rule plus the flags the agent was really started
  with, read from the OS: flags that shape the session (`--model`, permission modes)
  come back, flags that pick or start one (`-c`, a prompt) don't, and a flag the rule
  doesn't list, or a run like `claude -p`, is not resumed. `reason` in `pane status`
  says which check failed. After a restart, `.result.last_restore` (`program`,
  `resumed`, `reason`) says how that pane's restore went, even once the shell has
  cleared the line shux drew above its prompt.
- **Quitting the resumed agent leaves your shell**, started as usual, with your startup
  files run. A pane whose first program was the agent itself comes back as that.
- **Automation waits for the handoff**: `send-keys` and `pane run` sent while a resumed
  agent is being started wait (up to a minute), then reach the agent or the shell, never
  the line shux typed. Refused with reason `resuming` if it takes longer.
- **Once per report.** A resume is recorded as used before it runs: if it fails, or the
  daemon dies with it, the next restart gives that pane a shell.
- **bash and zsh only** for an agent started from a shell; others get a shell and the
  reason `shell_unsupported`. The handoff waits for an OSC 133 prompt mark or an
  active line editor with bracketed paste enabled. If bracketed paste is disabled,
  add `eval "$(shux shell-integration bash)"` or the `zsh` equivalent to the startup
  file. For macOS's system Bash 3.2, switch to zsh or Bash 4.4 or newer for shell-launched
  resume. Bash 3.2 cannot enable bracketed paste or use shux's Bash integration.
- **Startup questions:** use a plain `read`. A startup read that uses readline (`read -e`)
  or zle (`vared`) can enable bracketed paste before the first prompt and receive the
  resume line as its answer.
- **Codex**: start it with `--no-daemon`. By default it runs hooks in one background
  process shared by every pane, and the hook then can't tell which pane it is in (it
  fails loudly rather than guess). Codex also asks you to trust a new hook once.
- **Off switches**: `[resume] programs = false`, or `[resume.trust.<agent>] enabled =
  false`; `[resume.trust.<agent>] dir = ["~/code"]` limits where an agent resumes, and
  `[resume.trust.<agent>.flags] "--flag" = "drop"` changes one flag. A `config.toml` that
  fails to load at daemon start resumes nothing (`reason: config_invalid`).

## Stopping cleanly

| You want | Run |
|---|---|
| Your sessions gone, on a daemon others also use | `shux session kill` each of yours; never stop the daemon |
| Nothing left, on a daemon only you use | kill your sessions, then `shux daemon stop`, or just `shux daemon stop --discard` |
| The daemon gone, its sessions back on the next command | `shux daemon stop` |

`daemon stop` and `--discard` act on the whole daemon: every session on it, whoever
started it. Use them only on a daemon you started yourself, in your own
`XDG_RUNTIME_DIR`, with no `SHUX_SOCKET` set (it overrides the runtime dir), and with
the same `XDG_STATE_HOME` the daemon ran under (that is where `--discard` looks).
`--discard` works with no daemon running, and kills a daemon that ignores SIGTERM.
It cannot be undone: the saved workspace and every pane's saved scrollback are deleted,
and nothing brings them back.

## Every daemon of yours

Each daemon, whatever its `XDG_RUNTIME_DIR`, writes one small entry to a per-user
registry when it starts and removes it when it stops: its label (the runtime dir's
last part without a `shux` prefix, so `/tmp/shuxapi` is `api`; `default` without one;
`:<name>` added for a socket not called `shux.sock`), pid, version, socket, and how many of its panes need you,
failed or finished. `shux daemon list` reads it; `--format json` gives
`{"daemons": [{"state": "live" | "gone" | "refused", …}]}`. It never starts a daemon.

- **Where:** `$XDG_STATE_HOME/shux/daemons`, else `~/.local/state/shux/daemons`;
  `SHUX_REGISTRY_DIR` (absolute) overrides it, which keeps a test's throwaway daemons
  out of your real list.
- **Live or gone:** a daemon holds a lock on its entry while it runs, so an entry
  whose daemon was killed with `-9` shows `gone` once and is removed.
- **Refused:** the directory must be yours and closed to others (mode `0700`), and an
  entry must be a regular file you own, naming a socket you own. Anything else is
  listed as `refused` with the reason and never connected to.
- **One daemon:** `--socket <path>` typed on the command narrows `daemon list` and
  `shux attention` to the daemon serving that socket, and fails with
  `no running daemon of yours serves <path>` when none does. `SHUX_SOCKET` does not
  narrow them: it only picks the daemon other commands talk to.

## Everything that needs you: `shux attention`

One queue of every pane, on every daemon in the registry, that needs a person: an
agent blocked on you (OSC 7501 `blocked`), a command or program that failed, an agent
that finished. Needs first, oldest at the top; then failures and finishes, newest
first. Each row says in plain words what happened and what to do, and where:
`<daemon> › <session>:<window>`, plus `.<pane index>` when the window has several panes.

- **Open it:** `Prefix a` in a writable attach, or `shux attention` in any terminal.
  It never starts a daemon, and a daemon that does not answer within a second never
  holds it up: its rows stay, marked `not answering · last known`, and the header says
  `1 of 3 not answering` (`1 down` when narrow) instead of `live`. A daemon that
  freezes later is noticed when its next reply is missed, within about 7 s. `Enter`
  on such a row says so and stays.
- **Keys:** `↑`/`↓` or `j`/`k` move, `Tab` jumps a group, `Enter` goes to the pane,
  `d` dismisses a row and `u` undoes it, `/` filters, `a` shows everything (below), `q` or `Esc` closes. The footer
  always lists them. Below 100 columns the preview opens with `→`.
- **Going to a pane:** in an attach, `Enter` focuses the pane, and when the pane is in
  another session or another daemon the same terminal is attached there. From
  `shux attention` outside shux the terminal attaches; inside a shux pane it focuses a
  pane of its own daemon and prints the attach command for another's. A jump that does
  not end shows `Esc stays here · going to …`; `Esc` or `q` gives it up. Footer messages
  leave on their own after 5 s.
- **Dismiss** hides one episode in the owning daemon (`attention.dismiss`, undone by
  `attention.restore`); the pane's next episode shows again. A dismissal the daemon
  refuses puts the row back. Closing waits up to 3 s for dismissals still in flight.
- **Status bar:** `◆ N waiting` counts panes blocked on you in this session; a
  writable attach adds the rest of your daemons: `◆ 3 waiting (1 here)`, or
  `◆ 2 waiting elsewhere`.
- **For scripts and agents:** `shux --format json attention` prints
  `{"daemons": [{label, instance, socket, state, counts}], "rows": [...]}`, each row
  with `group` (`need` / `fail` / `done`), `kind`, `session`, `window`, `pane_id`,
  `daemon`, `location`, `title` and `detail` (the screen's two lines), and `text`,
  `command` or `exit_code` where they apply. `--format plain` prints
  `group  location  title  detail`, tab-separated, and names on stderr each daemon it
  could not read (its rows are missing). Without a terminal it prints JSON.

### Everything that runs: `a`, or `shux attention --all`

`a` in the attention screen (so `Prefix a a` from an attach) switches to a tree of
**every** daemon, session, window and pane, and `a` switches back; `shux attention
--all` opens on it. Each pane shows what it runs, a state (`◆` needs you, `✕` failed,
`●` running, `✓` done, `○` at its prompt), how long its screen has been quiet, its last
command and exit, CPU and memory (its shell and foreground job), and `⏺ rec`; sessions
show who is attached, share links and `you are here`. The selected pane's live screen
is on the right.

- **Keys:** `←`/`→` fold, `Enter` goes there, `Space` marks a session, `i` marks every
  session quiet at least a typed duration that runs nothing (every pane a live shell
  shux has read holding its own terminal: a session with an exited pane, or a pane
  shux cannot read, is left unmarked; under a filter, only sessions it shows),
  `/` filters, `D` detaches,
  `S` stops a daemon (daemon rows only), `U` upgrades an older-build one, `K` kills the selected pane, window or session,
  every session of a selected daemon, or the marked sessions.
- **Detach, stop and kill differ.** Detach lets terminals go and keeps every program.
  Stop ends a daemon's programs; its saved sessions come back on the next shux command
  (fresh shells, old scrollback; only agents with a resume hook resume). Kill is gone
  for good; `K` on a daemon kills every session it lists and leaves the daemon running.
- **Confirmations** list every window and pane that ends, and cannot be confirmed until
  the whole list has been on screen. A kill that reaches an agent pane, an attached
  session or your own session needs the session name typed; `S` and `K` on a daemon,
  its label; a bulk kill, `kill N`, and it keeps (and lists) protected sessions.
- **Daemons of other builds are listed and acted on.** An older or newer release is
  read through its own `session.list`/`window.list`/`pane.list`, and its row says
  `older build X` or `newer build X`. `S` stops it (this binary's `daemon stop`), `U`
  upgrades an older one (`daemon upgrade --when-idle`; nothing ends), and `D`/`K` send
  only the parameters it accepts, or the footer says which call it lacks. `Space` on a
  daemon row marks it; `S`/`U` then act on every marked daemon (`stop N` typed).
  Releases from before the daemon registry (0.70.0 is one) never registered and are
  not listed.
- **Nothing is done on a daemon that is not answering or refused.** Before
  acting, each daemon is read again; if what would end differs from what was listed
  (a command or recording started counts), nothing is done. Kills carry `expected_version`.
- **For scripts and agents:** `shux --format json attention --all` prints `{"view":
  "all", "daemons": [...], "rows": [...]}`: each daemon's `label`, `socket`, `state`
  (`live`, `not_answering`, `refused`), `why`, `build` for another build, and, when live, its
  [`daemon.overview`](api.md#daemonoverview) tree. `--format plain` prints one line per
  pane: `daemon instance session session_id window.pane pane_id state program quiet_s
  cpu_pct rss_bytes cwd`, with `state` one of `needs_you`, `error`, `working`, `done`,
  `running`, `idle`, `exited`, or `unknown` (a shell on another build, which reports no
  prompt state; its `quiet_s` is `-`). The JSON and plain forms only read; detach, stop and
  kill are on the screen, for a person, or the `client`/`daemon`/`session`/`window`/
  `pane` commands for a script.

## After an upgrade: keep working

Upgrading replaces the binary, not the daemons already running. Keep using `shux` as
before: a CLI of the new build **serves itself from the running daemon** of an older
build. Your sessions, panes and agents are untouched, and nothing exits 10.

- **The daemon holds sessions:** every command runs against it. A call it cannot serve
  (a method or parameter added since) fails alone, exit **11**, and says what is missing;
  nothing of it ran. Under `--format json`: `{"error": {"code": -32016, "data": {"kind":
  "daemon_too_old", "exit_code": 11, "method", "params", "daemon_version",
  "client_version", "upgrade"}}}`. The next call still works.
- **The daemon holds none:** the next command replaces it with the new build. An older
  CLI never replaces a newer daemon.
- **It switches on its own:** once a CLI of a newer release has talked to a busy daemon
  of this release or later, the daemon retires the moment its last session ends (the
  status bar shows `↑ <version> at idle`), and the next command starts the newer build.
  `shux daemon upgrade --when-idle` asks for that from any build. `--force` stops the
  daemon now, ending its programs; the next command that needs a daemon starts this build,
  which restores the saved workspace with fresh shells. Bare `daemon upgrade` swaps an
  idle daemon, says `current` (exit 0) when it already runs this exact build, says
  `pending` when the switch is already armed, and refuses (exit 1) a busy daemon of the
  same release.
- **The status bar** shows `↑ <version>` once a newer CLI has talked to the daemon.
  `shux version --format json` gives `daemon: null` when none runs and `mismatch: true`
  when the builds differ, plus `daemon.compat` (`same`, `compatible`, `legacy_0_64`,
  `legacy`, `wire_break`) and `daemon.upgrade_pending`.

```bash
shux pane run -s agent -p "$P" -c 'make test'   # works against the old daemon
shux daemon upgrade --when-idle                 # switch builds when the work is done
```

Exit 10 (`daemon_in_use`, -32015) is left for daemons that cannot be served safely: a
build from before 0.64 that holds sessions, one that did not say which build it is, and
one of another wire generation with no copy of its build left. Its message names the
`daemon stop` for that socket and runtime dir. A **0.64.0** daemon is served too, but only
with calls it takes whole (it ignores keys it does not know, inside `state apply` ops
too), so a newer call fails with exit 11 before it is sent. A shipped CLI of 0.64 or
earlier still refuses (exit 10) against a newer daemon: that is its own code.

A daemon of another **wire generation** (a protocol change, rare) is never spoken to by
the new CLI: the command is run, unchanged, by that daemon's own build, which each daemon
keeps under its runtime dir. On a TTY one muted stderr line says so.
