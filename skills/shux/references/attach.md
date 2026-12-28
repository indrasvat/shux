# Attached-client keys, close prompts, lock mode, clipboard and focus

Default interactive attach behaviour and its `[keys]` / `[clipboard]` settings in
`~/.config/shux/config.toml` (hot-reloaded).

## Keys and leader

- **Leader-only by default.** No bare or `Alt-*` shortcuts are intercepted without the
  leader, so `Alt+x`, `Alt+Enter`, `Alt+1..9`, etc. pass straight to applications.
- **Visible leader + timeout.** Pressing the leader (`Ctrl+Space` by default) arms it
  and highlights `LEADER ^Sp` with live hints in the status bar within one frame. It
  clears automatically after `[keys].prefix_timeout_ms` (default `2000`; `0` disables
  timeout). Unbound keys and `Esc` after the leader are swallowed; pressing the leader
  twice sends the literal leader key to the pane.
- **Second leader.** Set `[keys].prefix2` (e.g. `"ctrl-b"`) for an optional second
  leader key.
- **Restore legacy Alt keys.** Set `[keys] preset = "alt"` to opt back into the 26
  legacy `Alt-*` root bindings (`Alt+Enter`, `Alt+hjkl`, `Alt+arrows`, `Alt+|`, `Alt+\`,
  `Alt+-`, `Alt+z`, `Alt+x`, `Alt+Tab`, `Alt+n`/`p`, `Alt+1..9`).
- **Everything else passes through unchanged.** A pane's program reads the bytes it would
  read in a bare terminal: Shift+Enter adds a line in Claude Code, where the terminal
  tells it from Enter (Ghostty, kitty, not Terminal.app). In a pane that asked for
  nothing special, Ctrl+@ and Ctrl+2 are the leader too (one byte for all three), and
  a lone Esc reaches the program 10 to 15 ms late.
- **A leader or binding a plain terminal cannot tell apart** (`ctrl-;`,
  `ctrl-shift-enter`) works over every program where the terminal has the kitty keyboard
  protocol. The program still gets each key in the form it asked for. Not `shift-space`:
  Ghostty and kitty type a plain space for it unless the program asks for every key.
- **Unbind any key.** Under `[keybindings]`, map any key or `"prefix <key>"` to
  `"none"` or `"unbind"` (e.g. `"alt-x" = "none"`, `"prefix x" = "none"`).

## Busy-pane close confirmation

- `Prefix x` closes an idle shell or an exited pane immediately.
- When the pane is busy (a non-shell foreground program or pipeline member, a shell
  running a script or `-c`, an `exec`'d program, an alternate-screen app, a running
  OSC 133 command, or a Ctrl-Z stopped job), the status bar prompts
  `Close '<program>'? [y/N]` (or `Close busy pane? [y/N]`, noting when closing ends the
  session). Press `y` to close; any other key, paste or click cancels.
- RPC and CLI kills (`shux pane kill`, `pane.kill`) keep their immediate behaviour.

## Lock mode

- `Prefix g` enters lock mode: every key — including the leader and any `Alt-*` preset
  bindings — passes straight to the focused pane. Locking also closes help, copy mode
  and a pending close prompt, so none of them takes a key.
- The status bar keeps a `LOCKED · <key> to unlock` pill at column 0 (clickable to
  unlock). Leave lock mode in one step with `[keys].unlock` (default `"f12"`,
  automatically falling back if `"f12"` is configured as a leader).

## OSC 52 clipboard (`[clipboard]`)

- `osc52 = "write"` (default) forwards validated OSC 52 clipboard writes from the
  **focused** pane to the attached client's terminal; `osc52 = "off"` disables forwarding.
- `max_bytes` caps decoded payload size (default `1048576` = 1 MiB, hard max 4 MiB).
  Oversize, malformed, empty, or unfocused-pane writes are dropped.
- **Reads (`?`) are always refused** and never answered with clipboard contents.
- With multiple attached clients, writes route only to the last writable, non-`--plain`
  client that sent input to that pane (never `--read-only`, `--plain`, or share guests).

## The bell

- A bell (BEL) from any pane of the session, focused or not and in any window, rings every
  terminal attached to it, `--read-only` ones too, at most once a second. More within that
  second are dropped, not queued.
- `--plain` attaches and share guests never hear it.

## Long pastes on macOS

- A program that stops reading holds the rest of a long paste in shux, in order, with
  whatever is typed after it.
- **Ctrl-C, Ctrl-\ or Ctrl-Z drops what is held** and reaches the program at once, so
  the rest of the paste does not land in the shell afterwards. In a program that turned
  these keys off (raw mode, such as vim), and inside a paste, it is input like any other
  and waits its turn. A `send-keys` call that sends only that key does the same.

## Copy mode shows the lines it opened with

- The view, the search and the copy read the pane as it was when the reader entered
  (`Prefix [`, or the wheel scrolled up). Output, a clear, a full-screen program or a
  full history changes none of it, and **the bottom rows are not live**. The label says
  `new output below` once the program has written, `no older lines` at the top.
- Leaving (`q`, `Esc`, `y`, the wheel back at the bottom, moving focus) shows the live
  pane at once. To watch output while reading, attach a second client.
- `pane capture`, `wait-for` and snapshots always read the live pane, never a reader's view.
- A new size keeps the place and the search and drops the selection. Growing the window at
  the end shows older rows above the last line; shrinking it back returns to the rows held
  before, unless you moved in between.
- A new width that would wrap the kept lines into more than 1.5 million rows (a pane of a few
  columns with a nearly full history) shows a blank pane and `too narrow for so much history`
  in the status bar. Copy mode is still open: keys are its own, a search goes on, the mouse
  does nothing there, `q` leaves. A wide enough pane shows the same lines again.

## Focus events and cursor

- Attach enables DEC mode 1004 on the outer terminal and turns it off on every exit
  path; `\x1b[I` / `\x1b[O` reach only the focused pane and only when its app enabled
  mode 1004 (including across pane switches).
- Blinking cursor shapes (`DECSCUSR` 1, 3, 5) stay blinking through attach and `DECRQSS`.
