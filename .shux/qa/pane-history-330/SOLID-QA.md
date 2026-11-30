VERDICT: PASS

# SOLID VT + TUI QA: pane-history-330

## 1. Change under audit

- Issue #330, "restore each pane's coloured scrollback after the daemon restarts".
- Branch `feat/pane-scrollback-persist`. Base `ab7377e9d5a25e95cddb143e3577c38a7a1b8567` (0.70.0).
- `commit_under_audit`: `ad82a1b` (second delta re-audit, `a98f1b9..ad82a1b`). The
  first delta (`df6e37a..a98f1b9`, FAIL) and the full audit at `df6e37a0e2` are kept
  below.
- Binaries: `/tmp/s330-ev/bin/shux-branch-ad82a1b` (this delta),
  `/tmp/s330-ev/bin/shux-branch-a98f1b9`, `/tmp/s330-ev/bin/shux-branch` (`df6e37a`),
  `/tmp/s330-ev/bin/shux-base` (base).
- Both charters (shux-vt-solid-qa and shux-tui-qa) ran in this one audit.

## Delta re-audit a98f1b9..ad82a1b

Neutrality at `ad82a1b` (`neutrality.json`, head `ad82a1b94c`): `pass`, with 0 failed on
every layer. The delta deletes `idle_prompt_span` and its trim: `PaneHistory::from_vt`
now saves every primary-screen row except notices and trailing blank rows. The
`daemon.md` skill text is updated to say one stale prompt row is left per restart.
Scripts are in `.shux/out/pane-history-330/scripts/` (`d5c.sh`, `d7.sh`, `d8.sh`,
`d9.sh`, `d3.sh`, `d10.sh`, `d11.sh`); outputs are in `.shux/out/pane-history-330/d*/`.

| # | Attack | Result |
|---|---|---|
| D5c | For each of three `.bashrc` prompts (`qa$ `, `info-line\nqa$ `, `qa$\n`), two background jobs: one ending in a newline, then `BGB-1/BGB-2/BGB-PART` with no final newline. Restart 1 is kill -9, restarts 2 and 3 are graceful | **Held (F1 closed).** All 5 background rows survive all 3 restarts for every prompt. Exactly one prompt is added per restart (`qa` rows go 3, 4, 5, 6; the 2-line prompt adds one `info-line` plus one `qa$` each time). One restore line is visible, and 0 are saved |
| D2 equivalent | `PS1='qa$\n'`, as in F2 | **Held (F2 is now the accepted cost).** Growth is one prompt per restart and nothing else; it is bounded and documented |
| D7/D8/D9 | Periodic-save coverage: two foreground commands, background output after a job-done notice, output ending without a newline; the saved file read at +2 s through +10 s, then after a graceful stop | **Held.** Every live row is in the saved file within one tick (2 s). `a98f1b9` matches on D7 |
| D3 again | Links, underline colours and styles, and graphemes at 120x40 on `ad82a1b` | **Held.** 0 changed px once the live cursor cell on the kept old-prompt row is masked; that cell is the only difference, and it is the cursor (`pixel-metrics/d12-links-underline-graphemes-120x40-pane-ad82a1b.json`) |
| D10 | 200x80 full probe, restart (0 px over rows 0-69). The restored pane resized to 61x50 against a live control (0 px, at the new offset of 2 rows: kept prompt plus restore line) | **Held** (`pixel-metrics/d12-restore-200x80-pane-ad82a1b.json`, `d12-restored-vs-live-resize-61x50-pane-ad82a1b.json`) |
| D11 | vim in the alternate screen, then kill -9; ED3 followed by kill -9; `wait-for` on restored rows | **Held.** The restored pane holds the shell's lines from behind vim, the command line included. 0 SECRET rows come back. `wait-for PROBE-DONE` on restored rows exits 1, and `--absent` exits 0 |

Harness note: my first D5 run sourced `env.sh` after setting `B`, which reset it to the
`df6e37a` binary. Its "lost rows" result was the old trim, not `ad82a1b`. I caught it
before reporting and reran it as `d5c.sh` on the right binary. The table above shows
only that rerun.

### Findings

None. F1 is closed. F2 is replaced by the documented and accepted cost of one prompt row
per restart, which D5c confirms is exact and bounded.

Delta cleanup: I stopped every `/tmp/qd*` daemon. No `__daemon` process and no pidfile
remain, and no job, vim or probe children are left. The `/tmp/qd*` scratch dirs (inert,
no sockets in use) are still there: the guard hook blocked `rm -rf` on them, so they
need a manual delete.

## Delta re-audit df6e37a..a98f1b9 (FAIL; ad82a1b supersedes it)

Neutrality at `a98f1b9` (`neutrality.json`, head `a98f1b9ebd`): `pass`, with 0 failed
on every layer. The delta is one commit: `idle_prompt_span` keeps the span when the
cursor is at column 0 with no wrap pending, and `decode_run_into`/`make_cell` share one
`Arc<ExtendedAttrs>` per run. Earlier layers the delta can't reach (colour probes,
vim/nvim alternate screen, ED3, quarantine, config states, render paths) still stand
from the `df6e37a` audit. Scripts are in `.shux/out/pane-history-330/scripts/`
(`d1.sh`, `d2b.sh`, `d3.sh`, `d4b.sh`); outputs are in `.shux/out/pane-history-330/d*/`.

| # | Attack | Result |
|---|---|---|
| D1 | `(sleep 1; printf 'BGA-%s\n' 1 2) &` at an idle integrated prompt, then kill -9 twice | **Held.** BGA-1 and BGA-2 survive both restarts |
| D1b | Same, but the job's last line has no newline: `(sleep 1; printf 'BGB-%s\n' 1 2; printf 'BGB-%s' PART) &` | **FAIL, F1.** All three lines vanish from the restored pane, including the two that ended in a newline |
| D1c | Ordinary `qa$ ` prompt, and a 2-line prompt (`PS1='info-line\nqa2$ '`), across 2 kill -9 restarts | **Held.** Neither prompt was saved, no prompts stacked, and one restore line each time |
| D2 | `PS1='qa$\n'` in `.bashrc` (the prompt's last line is empty), 3 graceful restarts | **FAIL, F2, a regression.** One prompt row is added per restart (2, then 3, then 4). The `df6e37a` binary holds at 2 |
| D3 | Shared link Arc: OSC 8 links (with and without `id=`), SGR 58 underline colours (truecolor, 256, colon form), underline styles 4:2 to 4:5, link plus curly underline, graphemes (combining, ZWJ family, flag, VS16), and a grapheme inside a link. 120x40, restart | **Held.** 0 changed px (`pixel-metrics/d3-links-underline-graphemes-120x40-pane.json`). Every link (`/a`, `/b`, `/c`, `/g`, `/x`) is saved again from the restored grid |
| D3b | Copy-on-write: a lone combining mark (`\xcc\x81`) written onto one restored plain cell of a shared-link run | **Held.** Only that cell changes (`ṕlain-link-run`); its run-mates are untouched, and it saves back with the same single link |
| D4 | 3000 rows × 100 linked cells, each row with its own 4,000-byte URL (a 12.4 MB history file) | **Held.** Daemon RSS was 120 MB idle, 190 MB live and 154 MB restored. Restored is below live, so there is no blow-up |
| D5 | Lens `to_cells` | Not driven end to end. It shares `decode_run_into`, and the values are unchanged; only the Arc identity is now shared. Mutation goes through `Arc::make_mut` (`cell.rs:290-328`), and D3b shows it is copy-on-write |

### Findings

**F1 (P1, incomplete fix of the bot-review P1).** Background output whose last line has
no trailing newline is still erased from every save, and so is everything that output
printed above it on earlier rows. The cursor sits at column > 0, so the new guard
`cursor.col > 0 || auto_wrap_pending` still reads the pane as an idle prompt, and the
span from `prompt_start` to the cursor (which covers every row the job printed) is
trimmed.

Reproduction (bash 5 with `eval "$(shux shell-integration bash)"`, isolated
`XDG_RUNTIME_DIR` and `XDG_STATE_HOME`):

```
shux session create bgp -d
shux pane send-keys -s bgp --text "(sleep 1; printf 'BGB-%s\n' 1 2; printf 'BGB-%s' PART) &"; shux pane send-keys -s bgp --data Cg==
shux pane wait-for -s bgp --text BGB-PART            # live: "qa$ BGB-1 / BGB-2 / BGB-PART"
# wait for one save tick (>2 s), then:
kill -9 "$(shux --format json daemon status | jq -r .pid)"; shux session list >/dev/null
shux pane capture -s bgp -l 30 --format plain        # BGB-1, BGB-2, BGB-PART all gone
```

Evidence: `.shux/out/pane-history-330/d1/bgp-0.txt` (live) and `bgp-1.txt` and
`bgp-2.txt` (restored). A graceful `daemon stop` loses it the same way
(`d2/live.txt` against `d2/r1.txt`).

**F2 (P3, a regression in a98f1b9).** A prompt whose last line is empty (`PS1` ending
in `\n`) leaves the cursor at column 0, so it is no longer trimmed, and it stacks one
row per restart. This breaks the documented "restarts don't stack prompts".
Reproduction: `.shux/out/pane-history-330/scripts/d2b.sh`. On a98f1b9 the prompt row
count goes 2, 3, 4 (`d2/r1.txt`..`r3.txt`). Run on the `df6e37a` binary
(`TAG=d2o BIN=/tmp/s330-ev/bin/shux-branch`), it stays at 2.

Both findings have one cause: the cursor column is used to decide whether output
landed. A guard that tests whether the cursor still sits exactly where the prompt ended
(the shell integration's prompt-end/command-start mark), rather than testing column 0,
would separate "output landed" from "idle prompt" in both directions.

Delta cleanup: I stopped the `/tmp/qd1`, `qd2`, `qd2o`, `qd3` and `qd4` daemons. No
pidfile and no `__daemon` process remain, and no probe or job children are left. I
removed the scratch dirs.

## 2. Neutrality

`.shux/qa/pane-history-330/neutrality.json`: `status: pass`, base `ab7377e9…`, head
`df6e37a0…`. colour-probe 9/0, corpus-ab 19/0, corpus-goldens 19/0, fuzz 1/0, leaks 2/0,
live-ab 15/0 (cases/failed). `make check-vt-qa-pregate` was green
(`.shux/out/pane-history-330/pregate.log`).

## 3. New surface

1. The history encoder and decoder (`shux-vt/src/history.rs`): runs, styles, wide cells,
   grapheme cells, hyperlinks, wrap flags and wrap gaps.
2. Saving: a periodic save (about every 2 s, when the pane changed), a save at
   `daemon stop`, the 32 MiB cap, and an idle prompt left out of the save.
3. Seeding on restart: rows laid back at the saved size and then resized (rewrap),
   restored cells marked, and the dim restore line.
4. `pane wait-for` ignoring restored rows.
5. A pane in the alternate screen: the primary screen is what gets saved.
6. Deleting saved copies: on ED3 (`\e[3J`), on pane close, under
   `[restore] scrollback=false` (including on hot reload), and under `--discard`.
7. A saved file that can't be trusted is quarantined, and the pane says
   `scrollback not restored: <reason>`.
8. Config: the new `[restore] scrollback` key, and the text `config init` writes for it.
9. Render paths: pane, window and session snapshot, `pane capture`, and live attach.

## 4. Attacks

Scratch and scripts are in `.shux/out/pane-history-330/` (scripts in `scripts/`).
Every daemon ran under its own `XDG_RUNTIME_DIR`, `XDG_STATE_HOME`, `XDG_CONFIG_HOME`
and `HOME`, with `SHELL=/opt/homebrew/bin/bash` and shux shell integration.

| # | Attack | Result | Evidence |
|---|---|---|---|
| A1 | 120x40 pane, default config. Ran the colour probe (basic, 256, truecolor, SGR attributes, CJK, emoji, OSC 8 link, a 230-column wrapped line, 60 scroll lines), then `daemon stop` and restart. Compared screen rows, shifted by the one row the restore line adds. | 0 changed px out of 779,760 | `pixel-metrics/a1-restore-120x40-pane.json`, `out/.../a1/after.png` |
| A2 | 200x80 pane with the whole probe on screen, restarted. Compared rows 0-69. | 0 px | `pixel-metrics/a2-restore-200x80-pane.json` |
| A2b | Restored pane resized to 61x50, against a live control pane in the same daemon given the same probe and the same resize. Tests rewrap of restored rows against live reflow. | 0 px; capture text identical apart from the restore line | `pixel-metrics/a2-restored-vs-live-resize-61x50-pane.json` |
| A3 | `vim -u NONE` in the alternate screen when the daemon died. SIGKILL (`kill -9`), not `daemon stop`. | Restored the primary screen from behind vim in the shell's colours, with no vim cells; 0 px against the pre-vim frame | `pixel-metrics/a3-vim-altscreen-sigkill-pane.json`, `a3/v-after.png` |
| A3b | A plain probe pane in the same SIGKILL restart. | 0 px | `pixel-metrics/a3-sigkill-pane.json` |
| A4 | Printed 100 `SECRET-n` lines, then `printf '\e[3J'`, waited past a save tick, then SIGKILL. | The saved file held 0 SECRET rows, and the restored pane showed none | `a3/k-*.txt`, `scripts/ed3b.sh` |
| A4b | ED3 on screen, base against branch. | Both binaries leave an identical screen, so the diff changes nothing here | `scripts/ed3ab.sh` |
| A5 | `pane wait-for --text PROBE-DONE` with the needle only in restored rows; then the same with `--absent`. | Exit 1 (timed out); `--absent` exit 0, as documented | `scripts/a5b.sh` |
| A5b | Edited one pane's file to `cols:1001` and cut another's off at 3000 bytes, then restarted. | Each pane said `scrollback not restored: wrong-size` or `…: truncated`. Both files went to `quarantine/` (0600). The third pane restored normally, and daemon status stayed `ok` | `a3/a5-*.png` |
| A6 | Hot reload: `scrollback=false`, then `true`, then malformed TOML, then a value of the wrong type, then a `config init` file. | false deleted every file, the quarantined ones included. true saved again. Malformed and wrong-type config kept the last good config, and saving went on. `config init` writes `scrollback = true` with an accurate comment, and a restart under it restored | `scripts/a6.sh` |
| A6b | Idle pane, `scrollback=false` hot reload, with a real 1 s timer. | 1 file before, 0 within 2 s, and none written at `daemon stop` | `scripts/a6c.sh` |
| A7 | `border_style="none"`. Split window: one pane with the probe, one in `nvim --clean` (alternate screen). Restart; window and session snapshot; a real `session attach` client run inside a pane of a second daemon at 160x48. | Both panes restored in colour on every path. The attach client draws the restored rows, the restore lines and the status bar correctly. The only overlay is the first-attach welcome box, which is existing UX | `a7/win-after.png`, `a7o/attach-after.png` |
| F1 | `make fuzz-history FUZZ_SECONDS=120`. Neutrality's fuzz layer covers only `scanner_vs_vte` and `vt_program_status_stream`, so this decoder was not in it. | 12,640,322 runs, no crash | `out/.../fuzz-history.log` |

## 5. Findings

No P0, P1, P2 or P3 findings reproduced.

Two things I saw and could not reproduce:

- On the first A3 run, one capture of the ED3 pane showed `ED3-DONE` on row 0 while its
  saved file had it on the bottom row. Two clean reruns (`ed3b.sh`, a full rerun of the
  A3 sequence as `a3r`) put it on the bottom row in the live grid, in the saved file and
  in the restored pane alike. Because I could not reproduce it, I am not reporting it as
  a finding. If it recurs, look at what clears and homes the screen after `\e[3J` under
  ble-less bash; it is not in the restore path.
- Scripting trap, not a defect: `pane wait-settled --quiet 3s` returns at once on a pane
  that has already been quiet that long, so it cannot be used as a timer. An early A6
  reading ("files still present 3 s after scrollback=false") was this artifact, and A6b,
  with a real timer, superseded it.

## 6. Unreached and residual risk

- The 32 MiB total cap and the per-pane share eviction were not driven; that would need
  more than 32 MiB of scrollback across panes.
- Pane-close deletion and `daemon stop --discard` were not driven directly. The A6
  deletion paths and the quarantine sweep held.
- htop, btop and lazygit were not driven across a restart. vim and nvim covered the
  alternate screen, and the live-ab and corpus neutrality layers cover btop and lazygit
  rendering at 0/0.
- No second client attached at the same time, and no resize while the daemon was down;
  restart size comes from `set-size` or the attach.
- None of these is one of the PR's acceptance criteria that this audit could not reach.

## 7. Cleanup

I started daemons under these runtime dirs: `/tmp/qa1`, `qa2`, `qa3`, `qa3r`, `qa6`,
`qa6c`, `qa7`, `qa7o`, `qebase`, `qebranch` and `qed3b`. I stopped each with
`shux daemon stop`. Afterwards no `.pid` file was left in any of them, and `ps` showed
no `__daemon --socket /private/tmp/q…` and no leftover vim, nvim or probe children. I
removed the scratch runtime, state, config and home dirs. I did not touch the
`/tmp/qa329*` dirs, which an earlier run left. No source was edited and nothing was
committed.
