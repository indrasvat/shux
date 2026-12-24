VERDICT: PASS

# Resize drawing: VT and TUI gate, one run

## 1. Change under audit

- Closes #442 and #431, part of #394. Branch `fix/resize-drawing`.
- `commit_under_audit`: `f4d1b1d09bf2765c07db2b7727ff242b8cf13e57`. The one commit after it adds evidence only.
- Base: `704f4f51159e6b8bc6dfda8ce3b7eb9b26c7e618`.
- Binaries: a release build of the branch, and released 0.77.5 for comparison. Both report version 0.77.5, so they were told apart by path. The branch binary was supplied for this audit and built after the audited commit; the gate did not rebuild it.

## 2. Neutrality

`neutrality.json`: status `pass`, head `f4d1b1d0`, base `704f4f51`, tree not dirty, 54 metrics.
Layers, all without a failed case: colour-probe 9, corpus-ab 19, corpus-goldens 19, fuzz 1, leaks 2, live-ab 15.
The parent ran `make check-vt-qa-pregate` and reported it passing. Neither was re-run.

## 3. New surface

1. The preview of a pane whose grid is behind its layout (`VirtualTerminal::preview`, `size_previews`).
2. A full-screen program sized at once while its hidden history waits (`resize_shown`, `resize_hidden`, `fit_stashed`).
3. No 64 ms hold on output after a resize, and resize frames 2 ms apart.
4. Row erase before write on a full repaint under an iTerm2 identity.
5. Text colour on the accent: Copy row, selection, copy hint.
6. The held resize itself: pins, layout changes, detach, restart and config changes inside it.

## 4. Attacks

A real `shux session attach` ran in a pseudo-terminal, and its bytes were replayed through pyte, a terminal emulator that is not shux. Unless noted, each pane had 60,000 coloured lines behind it. "Settled" means nothing was drawn for 0.3 s or more. Seven of the eight scripts ran on both binaries. The hidden-history script (row 5) ran on the branch only. Scripts ran one at a time under the leak guard.

| # | Attack | Branch | 0.77.5 |
|---|---|---|---|
| 1 | vim, nvim, less, lazygit, htop, btop: 5 jumps (61x18 to 200x60), a 90-step drag, then quit 12 ms after another resize | 0 torn frames; 90 to 92 frames per drag. Client text equals the pane, and vim, nvim and less redraw to the same picture (htop and btop animate, so those were judged by eye). After quit the visible shell text and `tput` size are right | 35 to 46 frames per drag (htop and btop not run). The text after quit is the same in both builds |
| 2 | Static panes: window grow and shrink, 2 splits, zoom and unzoom of 2 panes with resizes while zoomed, pane resize, swap, kill | One frame per change and it is the final one. Splits add frames while the new pane's own program prints | An extra wrong frame on every change |
| 3 | 12 storms of 6 mixed resizes, zooms and pane resizes, each inside the last one's hold | All end with the client equal to the panes | Same |
| 4 | 18 random screens x 5 jumps: wide and emoji text, colours, links, scroll region, no-wrap, hidden cursor, alternate screen. Half under an iTerm2 identity | First frame equals the settled one, cell by cell with colours and cursor, in 90 of 90. Every row erased under iTerm2, no erase otherwise | 19 of 30 first frames differ |
| 5 | 16 escape sequences sent 10 ms after a resize, before the hidden history caught up, against the same sent after 400 ms, at 2 sizes: leaving 1049/1047/47, full reset, ED 3, saved cursor, soft reset, leave and re-enter, sync open across the swap, cursor report, no-wrap, margins, wide text | 32 of 32 end the same: screen, cursor, and up to 900 rows of screen and history | Not run |
| 6 | `pane set-size` 2, 20, 45 and 60 ms after a resize, then `--unpin`; also with vim over the history | The pin wins at once and holds. Unpinned, the pane returns to the layout | Not compared |
| 7 | Detach and reattach in a hold, attach to another session in a hold, client killed in a hold | First frame is the final one; client equals pane | First frame after a reattach is not final |
| 8 | Daemon stopped 12 ms after a resize and started again: shell, vim open, vim just quit | Same pane, client equals pane, about 700 lines of recent history whole and in order | Same |
| 9 | Config changed between two sizes: no border, thick border, colours, malformed file, bad values, 200 KB scrollback | Client equals pane each time; the malformed file kept the last good settings, as in 0.77.5 | Same |
| 10 | Window switch 4, 30, 55 and 200 ms after a resize | No wrong frame. The only extra frames are the old window, unchanged, or the final picture again | 1 to 3 extra frames |
| 11 | Two writable clients resized together, 3 rounds | The sizing client equals the pane. The other shows its clipped view; its cells were not compared | Same |
| 12 | A live log (about 100 lines a second) through a 200-step drag | 442 frames, none torn or with a gap; all 400 lines whole | 353 frames, none torn |
| 13 | Clicks in a hold on 2 panes at 3 sizes; wheel in a hold; a full-screen program that reports the mouse | The pane under the pointer gets focus; leaving copy mode returns to live. Reports from 5 ms on carry the right cell | Clicks at 60 ms or sooner never reached the program |
| 14 | Contrast on the accent: selection with 6 themes, Copy row with 3 | Copy row 8.5, 21.0 and 5.2. Selection 3.7 to 21.0; the two lowest (3.7 and 4.1) use the better of the two colours the theme offers | Copy row 1.3 by default, 2.1 on green; selection 1.0 with a white accent on a white bar |
| 15 | Cost | Idle 0.07 s of CPU in 5 s. Typing p50 4.3 to 4.7 ms, p90 6.8 to 7.1 ms. Output 53.9 frames a second. Three-pane drag of 180 sizes: 177 to 179 frames, 1.0 to 1.1 s of CPU in 3.5 s | Idle 0.08 s. Typing p50 3.9 ms, p90 6.0 ms. Output 54.4. 175 frames, 0.75 s of CPU |
| 16 | A 4 MB single line, and 60,000 rows of blanks, dragged 80 steps | 80 of 80 frames each. p50 at most 8.7 ms, worst 25.2 ms | 80 and 79 frames; p50 10.5 and 17.6 ms |
| 17 | A terminal that reads nothing for 1.4 s and 120 sizes | 1 frame, the last size, 13 KB | 2 frames |

Window snapshots of 6 of the random screens are pixel-identical between the two binaries. Five snapshots were opened and looked at: htop, btop, two random screens, and two panes after the clicks. Tofu for wide text in snapshots is a documented limit and is the same in 0.77.5.

Checks that a passing result means something: the same scripts report wrong frames on 0.77.5 (rows 2, 4, 7, 10, 14), and the leak guard caught and stopped the daemon of three scripts that crashed on their own errors.

## 5. Findings

No P0, P1, P2 or P3 defect was reproduced.

Two measured costs, neither judged a defect:

- A drag of three panes with long histories uses about a third to a half more daemon CPU than 0.77.5 (1.0 to 1.1 s against 0.75 s over 3.5 s). The preview is drawn for each size.
- Typing p50 was 4.3 and 4.7 ms in two runs against 3.9 ms in one run. With 40 keys a run this does not show a real difference, nor rule out one below a millisecond.

The probe's own errors, so nobody repeats them: pyte prints the kitty keyboard reset `CSI = 0 ; 1 u` as text, and `pane list` names its field `is_focused`.

## 6. Unreached, and what remains

- Real terminal windows, iTerm2's joined rows among them, are checked separately by the parent. This run shows only that the erase bytes are sent for each row, not what iTerm2 draws from them.
- Switching session from inside one attach was not driven: that screen reads every daemon of the user, which this run had to leave alone. Detaching in a hold and attaching to another session was.
- Not driven: `--plain`, images and cut links (the parent lists them as covered), `vicaya` and `vivecaka` live (neutrality replays recordings of both), and a custom snapshot font.
- History was checked for about the last 570 to 700 lines after pins and restarts and up to 900 rows in row 5, not for all 60,000 lines.
- In row 1, only the shell text visible after each quit was checked. Row 5 checked deeper history behind a full-screen program.
- The accepted limits given for this audit were not re-tested, except that a normal-screen pane reports its old size to a snapshot during the hold and the new one after it.

## 7. Cleanup

Every completed script stopped its own daemon with exit 0 under the leak guard. After the last one, no process of this run was left and its runtime directory was removed. The TUIs used private config; the user's own htop, btop and nvim files were not written. No tracked file was changed.
