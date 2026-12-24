# Every shux command

One line per command, so you know it exists and where to read more. For flags,
arguments and where the ids sit in `--format json` output, the installed binary is the
authority: run `shux <noun> <verb> --help` (`-h` for the short form). Every `--help` here only prints; none starts a daemon or
changes anything. A unit test fails the build when a command is missing from this
table or listed here but gone from the CLI. Hidden internal commands and short aliases
(`ses`, `win`) are left out.

Most verbs mirror an RPC method (`shux pane send-keys` ↔ `pane.send_keys`); their
JSON shapes are in [api.md](api.md).

## Contents

- [Sessions](#sessions) · [Windows](#windows) · [Panes](#panes) · [Lens](#lens)
- [Daemon, config and setup](#daemon-config-and-setup) · [Plugins](#plugins)
- [Clients, sharing, events, state and raw RPC](#clients-sharing-events-state-and-raw-rpc)

## Sessions

| Command | What it does |
|---|---|
| `shux session create` | Create a session, running a shell or `-- <argv>`; `--wait` waits for that program to exit |
| `shux session list` | List sessions (`--include-scratch` adds lens scratch sessions) |
| `shux session kill` | Kill a session and everything in it; the kill is saved before it returns |
| `shux session rename` | Rename a session |
| `shux session attach` | Attach this terminal to a session. Use `--read-only` to watch. Redraw follows the latest window size during a drag; a pane with a deep history rewraps once the drag pauses. A scrolled copy view follows its retained rows through resize. |
| `shux session snapshot` | PNG of the session's active window, composed with borders and status bar |
| `shux session save` | Write a live session out as a template TOML: each pane's cwd and its launch argv, verbatim, so read it for secrets before committing it |
| `shux session restore` | Recreate a session from a template TOML, running the commands saved in it |

## Windows

| Command | What it does |
|---|---|
| `shux window list` | List a session's windows, numbered from 1 |
| `shux window create` | Add a window; `--wait` waits for its program to exit |
| `shux window layout` | Print the split tree and each pane's rectangle at a given `--cols`/`--rows`, unzoomed (JSON names a zoomed pane in `zoomed_pane`) |
| `shux window kill` | Kill a window |
| `shux window rename` | Rename a window |
| `shux window focus` | Make a window the active one |
| `shux window reorder` | Move a window to another position |
| `shux window snapshot` | PNG of a window's composed panes |

## Panes

| Command | What it does |
|---|---|
| `shux pane list` | List a window's panes |
| `shux pane split` | Split a pane: `-d vertical` puts the new pane beside it, `-d horizontal` below; `-r` is the share the pane being split keeps ([sizes](api.md#pane-management)); `--wait` waits for its program to exit |
| `shux pane focus` | Focus a pane by id |
| `shux pane focus-dir` | Move focus up, down, left or right |
| `shux pane resize` | Grow or shrink a pane along an axis (`horizontal`/`vertical`) |
| `shux pane zoom` | Toggle zoom on a pane |
| `shux pane swap` | Swap two panes |
| `shux pane kill` | Kill a pane |
| `shux pane title` | Set or clear a pane's title |
| `shux pane send-keys` | Type text (`--text`) or raw bytes (`--data`, base64) into a pane |
| `shux pane run` | Run one command in a pane's shell; returns its output and exit code |
| `shux pane command-status` | The state of a `pane run --async` command |
| `shux pane command-cancel` | Send C-c to the command holding a pane and free it |
| `shux pane wait-command` | Wait for a typed command to end; its exit code, and `--output` its output |
| `shux pane wait-exit` | Wait for a pane's program to exit; its exit code or signal |
| `shux pane wait-status` | Wait for a program's own OSC 7501 report (`--id`, `--state`) |
| `shux pane status` | What a pane's programs report about themselves, and the shell's state |
| `shux pane wait-for` | Wait until a pane's text matches (or stops matching) `--text`/`--regex` |
| `shux pane capture` | The pane's visible text |
| `shux pane snapshot` | PNG of one pane |
| `shux pane set-size` | Set a pane's exact cols × rows and pin it there |
| `shux pane watch` | Stream sampled live output (lossy; never use it to prove absence) |
| `shux pane record` | Record a pane's raw PTY bytes losslessly to a file |
| `shux pane glance` | One frame's PNG, text and revision, all from the same instant |
| `shux pane wait-settled` | Wait until a pane stops repainting |
| `shux pane checkpoint` | Remember the current frame for a later `pane diff` |
| `shux pane diff` | Which cells changed since a checkpoint; `--heat PATH` also writes a heat-map PNG |
## Lens

| Command | What it does |
|---|---|
| `shux lens run` | Spawn a program, no shell, in a hidden self-cleaning scratch session — [lens.md](lens.md) |
| `shux lens gate` | Run a TOML scenario and compare its frames to committed goldens, for CI — [gate.md](gate.md) |
| `shux lens gate init` | Write a new scenario from a template, and its first goldens once approved; refused in CI |
| `shux lens gate review` | Step through changed frames and bless, reject or skip each, for a person |

## Daemon, config and setup

| Command | What it does |
|---|---|
| `shux daemon status` | Whether a daemon runs for this runtime dir, its pid, and how its workspace is saved |
| `shux daemon list` | Every daemon of yours on this machine, whatever its runtime dir: label, pid, version, socket and how many panes need you, failed or finished; `--socket <path>` reads only that daemon; never starts one — [daemon.md](daemon.md#every-daemon-of-yours) |
| `shux attention` | Every pane on every daemon of yours that needs you, failed or finished, in one queue; Enter goes to the pane. `--format json` / `plain` (or no terminal) prints the rows; `--all` (or `a` on the screen) shows everything running on every daemon, with detach, stop and kill; `--socket <path>` reads only that daemon; never starts a daemon — [daemon.md](daemon.md#everything-that-needs-you-shux-attention) |
| `shux daemon stop` | Stop this runtime dir's daemon; `--discard` also forgets its saved workspace — [daemon.md](daemon.md) |
| `shux daemon upgrade` | Switch the daemon to this build: now when idle, `--when-idle` once its sessions end, `--force` stops it now, ending its programs, and the next command starts this build — [daemon.md](daemon.md) |
| `shux version` | This CLI's build and the running daemon's; never starts a daemon |
| `shux init` | Create `.shux/` in the current project |
| `shux shell-integration` | Print the bash or zsh hooks that report command boundaries (OSC 133) |
| `shux config init` | Write a starter `~/.config/shux/config.toml`, status-bar settings inline |
| `shux config path` | Print the config file in effect |
| `shux config show` | Print the default config |
| `shux config validate` | Check the config; prints `line:col` for each error, exit 1 on any |
| `shux config reset-hints` | Bring back the first-launch hints for people (demos, recordings) |
| `shux resume install` | Add an agent's (`claude`, `codex`, `grok`, `agy`) session-start hook so a restart brings it back in its pane — [daemon.md](daemon.md) |
| `shux resume uninstall` | Remove that hook, leaving the agent's other hooks as they were |

## Plugins

Protocol, manifest and grants: [plugins.md](plugins.md).

| Command | What it does |
|---|---|
| `shux plugin scaffold` | Create a new plugin in a directory |
| `shux plugin create` | Same as `plugin scaffold` |
| `shux plugin init` | Create a new plugin in the current directory |
| `shux plugin install` | Start a plugin and register it; hot reload is on unless `--no-watch` |
| `shux plugin list` | Running plugins |
| `shux plugin reload` | Restart a plugin from its source |
| `shux plugin kill` | Stop a plugin gracefully, then kill it |
| `shux plugin stop` | Same as `plugin kill` |
| `shux plugin grant` | Allow a plugin a sensitive RPC (plugins are denied by default) |
| `shux plugin revoke` | Take a grant back |
| `shux plugin grants` | A plugin's grants |
| `shux plugin audit` | Tail a plugin's audit log |

## Clients, sharing, events, state and raw RPC

| Command | What it does |
|---|---|
| `shux client list` | Every attached client: session, size, when it attached |
| `shux client detach` | End one client's connection |
| `shux share` | A private read-only browser link to a session — [share.md](share.md) |
| `shux share create` | Same as bare `shux share` |
| `shux share list` | Live links, their expiry, uses left and viewers |
| `shux share revoke` | End a link and drop its viewers (`all` for every link) |
| `shux share kick` | Drop one viewer; the link stays |
| `shux share stop` | End every link and close the tunnel |
| `shux events watch` | Stream bus events as JSON lines |
| `shux events history` | The last N events, without waiting |
| `shux state apply` | Apply a template TOML atomically — [templates.md](templates.md) |
| `shux rpc call` | Send any RPC method with JSON params (`--params @file`, `--params -`) |
