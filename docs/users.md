# shux for humans

Quick reference for using shux interactively. For the full design rationale,
see [`PRD.md`](PRD.md).

## Sessions, windows, panes

A **session** is a named workspace that persists across attaches.
A session contains one or more **windows**. A window contains a layout tree of
**panes**, each running its own shell or command.

```bash
shux                          # attach to last session, or create "default"
shux session create work      # create + attach in the caller's cwd
shux session create work -d   # create without attaching
shux session list             # list sessions
shux session kill work        # destroy a session
shux session rename -s work -n staging
shux session attach work      # attach to existing
shux session attach work --read-only   # watch it: no keys reach it
```

### Split ratio

`pane split --ratio 0.3` (`-r`) gives the pane **being split** 0.3 of the space
and the new pane the rest. tmux's `split-window -l` sizes the new pane instead.
Values are held between 0.05 and 0.95; layout templates' `ratio` means the same.

Attached, the panes share your terminal at that ratio. In a session no client
that can type has attached to, there is no terminal to share:

- A window split only at 0.5 (the default) keeps every pane 80x24.
- Once a window has any other ratio, its panes are sized as on the smallest
  terminal that gives each of them 80x24: `-d vertical -r 0.3` gives 80 and 185
  columns. The other panes of that window fill their share too.
- That terminal is at most 500x140, so an extreme ratio is only approached. A
  window with too many panes to fit it at 80x24 each puts every pane back to
  80x24, programs already running included.

`stty size` and `window snapshot` show these sizes. They are set when a pane of
that window is split (or a template applied) while any split in it is not 0.5,
whether this split or `pane resize` made it so; closing a pane or `pane resize`
alone leaves them as they are. Once a client has attached, detaching leaves the
panes at the sizes it gave them, and a pane split after that is 80x24 until the
next attach. After a daemon restart, a session restored with any pane larger
than 80x24 keeps its sizes, ratios or not.

## Keybindings

By default shux intercepts **no keys without the leader**, so `Option`/`Alt`
and `Meta` shortcuts reach apps (`claude`, `emacs`, `vim`, readline) unchanged.
The leader key is `Ctrl+Space` (configurable via `[keys].prefix`, with an
optional second leader `[keys].prefix2`). While armed, the status bar displays
`LEADER ^Sp` with live hints and clears after `prefix_timeout_ms` (default 2 s)
or `Esc`.

### Inside the TUI

| Key | Action |
|---|---|
| `Ctrl+Space \|` or `v` | split vertical |
| `Ctrl+Space -` or `s` | split horizontal |
| `Ctrl+Space space` | smart split (wider→vertical, taller→horizontal) |
| `Ctrl+Space h`/`j`/`k`/`l` | focus left / down / up / right |
| `Ctrl+Space o` | cycle focus to next pane |
| `Ctrl+Space z` | toggle zoom |
| `Ctrl+Space x` | close focused pane (asks `[y/N]` if a program or stopped job is running; idle shells close at once) |
| `Ctrl+Space c` | new window |
| `Ctrl+Space n`/`p` | next / previous window |
| `Ctrl+Space 1`–`9` | switch to window 1–9 |
| `Ctrl+Space ←/→/↑/↓` | resize focused pane |
| `Ctrl+Space a` | the attention screen: every pane on every daemon that needs you, failed or finished; `Enter` goes there |
| `Ctrl+Space g` | lock mode: passes every key (including the leader) straight to the pane; `F12` (or clicking the `LOCKED` pill) leaves |
| `Ctrl+Space r` | force redraw |
| `Ctrl+Space d` | detach |
| `Ctrl+Space Ctrl+Space` | send literal leader key to the pane |
| **mouse click** on a pane | focus that pane |
| **mouse drag** on a border | resize the split |
| **mouse drag** on pane text | select visible text and copy on release |
| **right-click** selected text | open inline `Copy` / `Clear` menu |

To bring back the legacy leaderless `Alt-*` shortcuts (`Alt+Enter`, `Alt+hjkl`,
`Alt+arrows`, `Alt+x`, `Alt+1..9`, etc.), opt in via `~/.config/shux/config.toml`:

```toml
[keys]
preset = "alt"
```

You can also unbind any individual key with `[keybindings]`, e.g. `"alt-x" = "none"`
or `"prefix x" = "none"`. See [`configuration.md`](configuration.md#keys).

### Keys reach the program unchanged

A program in a pane gets a key exactly as it would in your terminal without shux.
`Shift+Enter` adds a line in Claude Code, and Neovim can map `Ctrl+Shift` keys. shux
keeps your terminal in the keyboard mode the focused pane asked for, and takes only the
leader, the key after it, and any key you bind yourself. In lock mode it takes only the
key that unlocks.

- **It depends on your terminal.** Ghostty, kitty and other terminals with the kitty
  keyboard protocol or modifyOtherKeys tell `Shift+Enter` from `Enter`. Terminal.app
  sends the same byte for both, with or without shux.
- **vim does not ask to have keys told apart in a pane.** It goes by the terminal's name,
  which there is `tmux-256color`, and it does not ask in tmux either. So it gets what your
  terminal sends unasked. Ghostty tells `Shift+Enter` from `Enter` and `Ctrl+Shift+K` from
  `Ctrl+K`, so vim can map all four. kitty sends `Enter` for `Shift+Enter` until it is
  asked, so vim cannot tell those two apart there. Neovim asks, and can.
- **`Ctrl+@` and `Ctrl+2` are the leader too** in a program that asked for nothing
  special, a shell for one: terminals send the same byte for them as for `Ctrl+Space`.
  In a program that asked to tell keys apart, they are its own.
- **`Esc` arrives 10 to 15 ms later** in such a program, because an arrow key starts with the
  same byte. The waits editors have of their own are longer.
- **A paste** arrives in one piece, marked as a paste when the program asked for that.

### Copying text

Applications running in the focused pane can copy to your system clipboard via
OSC 52 by default (configurable under `[clipboard]`; clipboard reads are always
refused). Apps that opt into terminal focus reporting (DEC mode 1004, such as
Neovim `FocusGained`/`FocusLost`) receive focus events as you switch panes or
terminal windows, and blinking cursor shapes (`DECSCUSR` 1, 3, 5) are preserved.
For visible text, use the normal mouse path: drag over text in a pane and
release. shux keeps the selected range highlighted and copies it through
OSC 52 so it can work locally and over SSH when the outer terminal permits
OSC 52 clipboard writes. Right-click the visible selection for the inline
`Copy` / `Clear` menu. Typing into the pane clears the selection and sends
your input to the running program.

For scrollback, search, or keyboard-only selection, use copy mode:
`Ctrl+Space [` enters copy mode, `/` and `?` search, `v` starts selection,
`y` yanks, and `q` / `Esc` exits. Scrolling up with the wheel opens it too, and
scrolling back down to the bottom leaves it.

While you read, the lines stay as they were when you started: nothing the
program prints, clears or redraws moves or replaces them, however long you stay.
That includes the rows at the bottom, which are not live either. The label says
`new output below` once there is something new to go back to, and `no older lines`
at the top of the history. A new window size keeps your place and your search,
and drops the selection. A pane squeezed to a few columns can be too narrow for
a nearly full history: it goes blank and the status bar says so. Widen it to read on
at the same line, or press `q`.

Each pane keeps about 50 MB of history, about 512 MB across all panes; both
limits are [configurable](configuration.md#scrollback). Search and copy cover
all of it. Resizing rewraps the history, and a pane with a deep history waits
for a drag to pause before it resizes.

### The bell

A bell from any pane of the session, focused or not and in any window, rings every
terminal attached to it, at most once a second. An attach with `--plain` and a browser
watching through `shux share` stay silent.

## What needs you: the attention screen

`Ctrl+Space a` in an attach, or `shux attention` in any terminal, shows one list of
every pane, across all your shux daemons, that needs you: an agent waiting on a
permission or a question, a command or program that failed, an agent that finished.
The selected row's question or failing output is on the right, with the pane's own
screen under it.

`↑`/`↓` or `j`/`k` move, `Enter` goes to the pane (attaching to it there when it is
in another session or daemon), `d` dismisses a row and `u` brings it back, `/`
filters, `q` closes. Nothing to set up: agents and shells that report their state
(OSC 7501, or the shell integration's command ends) appear on their own. The status
bar's `◆ N waiting` counts the panes waiting on you in this session, and the rest
when there are some elsewhere: `◆ 3 waiting (1 here)`.

Press `a` on that screen (or run `shux attention --all`) to see **everything**
running in every daemon: a tree of daemons, sessions, windows and panes, each pane
with what it runs, whether it is running or at its prompt, how long it has been
quiet, its last command and exit, its CPU and memory, and who is attached. `a`
switches back. From there:

- `Enter` goes to a pane, window or session.
- `D` **detaches** the terminals attached to a session; every program keeps running.
- `S` on a daemon **stops** it: every program ends, and its sessions come back on the
  next shux command (fresh shells, old scrollback). A stop is not a kill.
- `K` **kills** a pane, window or session, or every session of a daemon: gone for good.
- `Space` marks sessions, and `i` marks every session that has been quiet for a while
  and runs nothing; `D` or `K` then act on the marked ones.

Every confirmation lists each window and pane that ends, and asks you to type the
session's name when an agent or an attached terminal is in it, or when it is the
session you are in. A daemon that is not answering is never acted on.

## Running commands directly

shux can launch a pane with a specific command instead of a shell:

```bash
shux session create vim -- vim foo.rs        # pane runs vim
shux session create top -- top                # pane runs top
shux session create srv -- python3 -m http.server 8000
```

The pane lifetime equals the command lifetime: when it exits, the pane EOFs.

## Sending input from outside

Useful for scripts and agents that drive an attached session:

```bash
shux pane send-keys -s work -t "git status\n"   # types "git status<Enter>"
shux pane run -s work -c 'cargo test'           # runs it in the pane's shell, prints its output
shux pane capture -s work --lines 50            # captures last 50 lines as text
shux pane record -s work -p <pane-id> --to pane.raw --duration-ms 10000
```

`pane capture` reads visible VT text. `pane watch` is a sampled live byte
stream. For byte-exact transcripts or absence-of-bytes audits, use
`pane record`; it records raw PTY bytes before sampled coalescing.

## Customization

Generate a starter config:

```bash
shux config init      # writes ~/.config/shux/config.toml
shux config path      # prints the effective path
shux config show      # prints the canonical defaults
```

The daemon hot-reloads the file: edits land in attached sessions on the next
render frame, no restart needed (mirrors `tmux source-file`).

For schema details — appearance, keys, shell overrides, status-bar segments —
see [`configuration.md`](configuration.md).

## Status bar

Out of the box: session name, window indicator, clock, all in Catppuccin
colors. To extend with anything that prints to stdout (CPU, IP, git branch,
weather, kubernetes context, …) drop a `[[statusbar.segment]]` into your
config. starship is the canonical example:

```toml
[[statusbar.segment]]
zone = "right"
command = ["starship", "prompt"]
interval_ms = 1000
fallback = " (starship not installed) "
env = { STARSHIP_SHELL = "cmd", TERM = "xterm-256color" }
starship_config = '''
# any starship config — fully embedded, hot-reloadable
add_newline = false
format = "$git_branch$rust$time"
[time]
disabled = false
time_format = "%H:%M:%S"
'''
```

Full schema in [`configuration.md`](configuration.md#status-bar).

## Loading your shell dotfiles

shux spawns the user's shell as `$SHELL -l -i` (login + interactive — same
as iTerm2's default), so `~/.bashrc` / `~/.zshrc` runs and starship / atuin
/ ble.sh / etc. all initialize. shux also overrides `TERM_PROGRAM=shux` and
exports `SHUX=1`, which lets users guard config:

```bash
# Skip the rich starship PS1 inside shux (the status bar carries it).
if command -v starship >/dev/null 2>&1; then
  if [[ -n $SHUX ]]; then
    PS1='\[\e[36m\]❯\[\e[0m\] '
  else
    eval "$(starship init bash)"
  fi
fi
```

`shux config init` prints this snippet for you to copy into your bashrc.

### Shell integration (command boundaries)

Add one line, last in your rc file, and your shell tells shux where each
command starts and how it ended (OSC 133). Scripts and agents can then wait
for a typed command with `shux pane wait-command`:

```bash
eval "$(shux shell-integration bash)"   # ~/.bashrc, after ble.sh and starship (bash 4.4+)
eval "$(shux shell-integration zsh)"    # ~/.zshrc
```

Nothing is drawn, and your prompt and existing hooks are left as they were.

## When something goes wrong

```bash
shux rpc call system.health      # daemon health check
shux session list --format json  # raw machine-readable state
RUST_LOG=debug shux session list # verbose logs
pkill -f 'shux.*__daemon'        # force-kill the daemon
```

Daemon socket lives at `$XDG_RUNTIME_DIR/shux/shux.sock` or
`$TMPDIR/shux-$UID/shux.sock`. PID file: same dir, `shux.pid`.
