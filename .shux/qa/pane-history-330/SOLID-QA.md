VERDICT: PASS

# SOLID VT + TUI QA: pane-history-330

## 1. Change under audit

- Issue #330, "restore each pane's coloured scrollback after the daemon restarts".
- Branch `feat/pane-scrollback-persist`. Base `ab7377e9d5a25e95cddb143e3577c38a7a1b8567` (0.70.0).
- `commit_under_audit`: `df6e37a0e2` (HEAD `d0aae68` adds only QA bookkeeping).
- Binaries: `/tmp/s330-ev/bin/shux-branch` (branch), `/tmp/s330-ev/bin/shux-base` (base).
- Both charters (shux-vt-solid-qa and shux-tui-qa) ran in this one audit.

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
