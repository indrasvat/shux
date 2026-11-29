# The daemon: what survives it, and upgrades

## Contents

- [The workspace survives the daemon](#the-workspace-survives-the-daemon)
- [Stopping cleanly](#stopping-cleanly)
- [After an upgrade: keep working](#after-an-upgrade-keep-working)

## The workspace survives the daemon

A daemon saves its workspace under `$XDG_STATE_HOME/shux/servers/<socket>/`: sessions,
windows, the split layout (zoom included), pane titles and each pane's last directory.
The next daemon on the same socket restores it, however the last one ended: `daemon
stop`, SIGTERM, `kill -9`, a crash or a reboot. The next command that needs a daemon
starts it; `version`, `daemon status`, `daemon stop`, `daemon upgrade` and `config`
commands don't.

- **Each restored pane gets a fresh shell** in its last directory, started with the new
  daemon's `$SHELL` and environment. Running programs and scrollback are not restored. A
  pane started with `-- <argv>` comes back as a shell, not as that program.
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

Restore needs a local filesystem (working locks, atomic rename, directory fsync); NFS is
not supported.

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
