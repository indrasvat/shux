<p align="center">
  <img src="assets/logo.svg" alt="shux" width="400">
</p>

<p align="center">
  <strong>The terminal multiplexer built for AI coding agents</strong><br>
  <em>Typed API. Deterministic state. Zero wrappers needed.</em><br>
  <a href="https://github.com/indrasvat/shux/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/indrasvat/shux/ci.yml?branch=main&style=flat&labelColor=1a1a1a&label=CI" alt="CI"></a>
  <a href="https://codecov.io/gh/indrasvat/shux"><img src="https://codecov.io/gh/indrasvat/shux/branch/main/graph/badge.svg" alt="coverage"></a>
  <a href="https://github.com/indrasvat/shux/releases/latest"><img src="https://img.shields.io/github/v/release/indrasvat/shux?style=flat&labelColor=1a1a1a" alt="release"></a>
  <img src="https://img.shields.io/badge/lang-Rust-DEA584?style=flat&labelColor=1a1a1a" alt="Rust">
  <img src="https://img.shields.io/badge/license-MIT-blue?style=flat&labelColor=1a1a1a" alt="MIT">
</p>

---

Latest coverage report: [Codecov dashboard](https://codecov.io/gh/indrasvat/shux).

## Why shux

Every AI agent orchestration tool today wraps tmux. They do it because no
multiplexer offers a typed API for programmatic control. shux is what tmux
would be if designed today: humans and agents are equal citizens, every
operation is available through both keyboard and JSON-RPC, state is always
queryable, deterministic, and streamable.

```bash
# As a human
shux                                    # attach to last session, or create "default"

# As an agent — every CLI verb mirrors an RPC method 1:1.
# RPC dots become CLI spaces. No top-level shortcuts to memorize.
shux session create work                # → session.create RPC, cwd = caller $PWD
shux session create work --title work   # pin the initial pane border title
shux session list                       # → session.list
shux pane send-keys -s work --text 'j'  # → pane.send_keys
shux rpc call <method> --params @file   # raw fallthrough for any method
```

## Install

The fastest path — pre-built binary for macOS and Linux (x86_64 / aarch64),
verified by SHA-256 and dropped into `~/.local/bin`:

```bash
curl -sSfL https://raw.githubusercontent.com/indrasvat/shux/main/install.sh | bash
```

It also installs the shux agent skill with `npx` (Node.js), and exits non-zero
if that fails. Pass `--no-skill` for the binary alone:

```bash
curl -sSfL https://raw.githubusercontent.com/indrasvat/shux/main/install.sh | bash -s -- --no-skill
```

Pin a version or change the install dir:

```bash
curl -sSfL https://raw.githubusercontent.com/indrasvat/shux/main/install.sh \
  | bash -s -- --version v0.1.0 --dir ~/.bin
```

Or build from source:

```bash
git clone https://github.com/indrasvat/shux.git
cd shux
make install   # → ~/.local/bin/shux
```

Requires Rust 1.93+ and a Unix-like OS (macOS, Linux). For dev setup, see
[`docs/development.md`](docs/development.md).

## Quickstart

```bash
shux                              # attach last session (TTY-only)
shux session create work          # create + attach in the caller's cwd
shux session create work --title work  # also pin the initial pane title
shux pane split -s work           # split the active pane
shux pane snapshot -s work        # PNG of the current frame
shux pane record -s work -p <pane-id> --to pane.raw  # byte-exact PTY capture
shux attention                    # every pane on every daemon that needs you (Prefix a in an attach)
shux attention --all              # everything running on every daemon (or a on that screen)
shux daemon list                  # every shux daemon of yours, with what needs you in each
shux share -s work                # a private read-only browser link (needs cloudflared)
shux share stop                   # end every link when you are done
shux config init                  # scaffold ~/.config/shux/config.toml
```

`shux attention` (or `Prefix a` inside an attach) is one list of every agent
waiting on you, every command that failed and every agent that finished, across
all your shux daemons. `Enter` takes you to the pane, even in another daemon.
Press `a` there for everything that runs: every daemon, session, window and
pane, with what it runs, its CPU and memory and who is attached, and detach,
stop and kill that list exactly what ends before anything does;
see [`docs/users.md`](docs/users.md#what-needs-you-the-attention-screen).

`shux share` gives one person a live, read-only view of a session in their
browser: one use and one hour by default, no account and no SSH. Send the
link privately, and run `shux share stop` when you are done; see
[`docs/share.md`](docs/share.md).

PNG snapshots are headless: no terminal emulator participates. shux bundles a
snapshot font chain for common TUI output out of the box: JetBrains Mono Nerd
Font for primary monospace metrics and Nerd Font icons, Noto Sans Math/Symbols
for arrows, braille spinners, status glyphs, box/progress symbols, and
Miscellaneous Technical glyphs, plus monochrome Noto Emoji for standalone
emoji. Use `appearance.font` only when you want to replace the primary metrics
font; `appearance.font_fallbacks` is for extra snapshot-only fallback coverage.

Every command mirrors an RPC method: `shux session create` is the same
RPC as `session.create`. Drop to the raw form with
`shux rpc call session.create --params @spec.json` when you'd rather
write the payload in a file. CLI-created sessions start in the current
directory of the `shux` invocation unless you pass `--cwd`. Use `--title`
when the initial pane's border label should be pinned instead of following
app-emitted OSC titles or command/cwd auto-title derivation.

For live observation, `shux pane watch` follows the sampled data-plane stream.
For audits, transcripts, or absence-of-bytes checks, use `shux pane record`;
it writes raw PTY bytes before VT processing and before sampled coalescing.

## TUI QA evidence

For repeatable terminal UI verification, use the first-party Sightline package
instead of hand-rolled snapshot scripts when you need a verdict for layout,
keyboard probes, color rendering, or PR evidence:

```bash
plugins/sightline/bin/sightline verify \
  --session work \
  --pane <pane-id> \
  --viewport 80x24 \
  --color-probe-shell \
  --expect-text READY
```

Sightline writes reports, captures, raw color evidence, and PNG snapshots under
`.shux/out/sightline/` by default. If this repository is not checked out, the
`shux` skill includes a helper that downloads only the minimal Sightline package
into a user-scoped cache.

Inside the TUI, shux takes **no keys without the leader** by default so
Option/Alt and Meta shortcuts reach apps (`claude`, `emacs`, `vim`, readline)
unchanged. The leader key is `Ctrl+Space` by default (it shows `LEADER ^Sp` in
the status bar while armed, times out after 2 s, and `Esc` cancels):

| Key | Action |
|---|---|
| `Ctrl+Space \|`/`-` | split vertical / horizontal |
| `Ctrl+Space h`/`j`/`k`/`l` | focus left / down / up / right |
| `Ctrl+Space z` | toggle zoom |
| `Ctrl+Space x` | close pane (asks first if a program is running; idle shells close at once) |
| `Ctrl+Space 1`–`9` | switch to window 1–9 |
| `Ctrl+Space g` | lock mode (passes every key, including the leader, to the pane; `F12` or clicking `LOCKED` leaves) |
| `Ctrl+Space Ctrl+Space` | send literal leader key to the pane |
| `Ctrl+Space d` | detach |
| click any pane | focus it |
| drag a border | resize |
| scroll wheel | scroll the pane's scrollback (or the app under the cursor when it uses the mouse) |
| drag pane text | select visible text and copy on release |
| right-click selected text | open inline Copy / Clear menu |

To restore the previous leaderless `Alt-*` shortcuts (`Alt+Enter`, `Alt+hjkl`,
`Alt+1..9`, etc.), set `preset = "alt"` under `[keys]` in
`~/.config/shux/config.toml` (see [`docs/configuration.md`](docs/configuration.md#keys)).
Individual bindings can be removed with `"<key>" = "none"` under `[keybindings]`.
Apps in the focused pane can copy to your clipboard via OSC 52 by default (reads
are always refused); configure this under `[clipboard]`.

The scroll wheel just works: over a normal pane it scrolls shux's scrollback;
over a mouse-aware app (`vim`, `htop`, `less --mouse`) it scrolls the app; and
over a full-screen pager on the alternate screen (`less`, `man`) it moves by
arrow keys. For keyboard-driven selection and search, use `Ctrl+Space [` to
enter copy mode. Normal visible text copy is mouse-first: drag text, release,
paste.

Scrollback is limited by size, not by lines: about 50 MB per pane and 512 MB
across all panes, both [configurable](docs/configuration.md#scrollback).

## Extend shux with a process plugin

A plugin is any executable that speaks shux's line-delimited
JSON-RPC dialect on stdin/stdout. It subscribes to bus events and can
call the same RPC methods you use from outside (`window.rename`,
`pane.send_keys`, `state.apply`, …). Any language — bash, python,
node — same trust model as a shell function.

```bash
shux plugin install ./my-plugin.sh   # spawn, handshake, register
shux plugin list                      # what's running
shux plugin kill <name>               # graceful shutdown (2s) → SIGKILL
```

The smallest correct shape is
[`examples/plugins/hello/plugin.sh`](examples/plugins/hello/plugin.sh)
(~30 lines of bash). Full protocol is documented in
[`skills/shux/references/plugins.md`](skills/shux/references/plugins.md)
and the task design doc
[`docs/tasks/044a-process-plugins-v0.md`](docs/tasks/044a-process-plugins-v0.md).

## Documentation

Read in this order:

1. [**Quickstart for humans**](docs/users.md) — keybindings, status bar,
   customization, dotfile integration
2. [**Quickstart for agents**](docs/agents.md) — typed JSON-RPC surface,
   `ensure` semantics, event streaming, scripting patterns
3. [**Sharing a session**](docs/share.md) — `shux share`: read-only links a
   guest opens in a browser, what they can see, and how to end them
4. [**Configuration**](docs/configuration.md) — `~/.config/shux/config.toml`
   schema, hot reload, status-bar segments, starship integration
5. [**Architecture**](docs/architecture.md) — daemon model, the seven crates,
   why each one exists, the patterns that hold it all together
6. [**Development**](docs/development.md) — dev setup, make targets, the L1–L4
   testing strategy
7. [**Roadmap**](docs/roadmap.md) — what's done, what's next, milestone plan
8. [**Full PRD**](docs/PRD.md) — design philosophy, competitive analysis,
   plugin WIT interfaces, performance budgets

## License

MIT
