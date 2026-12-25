VERDICT: PASS

# Resize drawing: VT and TUI gate, one run and two delta re-audits

## 1. Change under audit

- Closes #442 and #431, part of #394. Branch `fix/resize-drawing`.
- `commit_under_audit`: `a940677f1be6fcde2c5f62984feaefff2806161c`.
- Base: `704f4f51159e6b8bc6dfda8ce3b7eb9b26c7e618`.
- The first run audited `f4d1b1d09bf2765c07db2b7727ff242b8cf13e57`, passed, and had no findings. The first re-audit covered what changed up to `39d910ee7f36f79a50e18e4b75c138b31784f08d`, passed, and had one P3. The second covers only `a940677f`, which fixes that P3.
- Binaries: a release build of the branch for each audited commit, and released 0.77.5 for comparison. All report version 0.77.5, so they were told apart by path. The branch binaries were supplied; the gate did not build them.

## 2. Neutrality

`neutrality.json`: status `pass`, head `a940677f`, base `704f4f51`, tree not dirty, 54 metrics.
Layers, all without a failed case: colour-probe 9, corpus-ab 19, corpus-goldens 19, fuzz 1, leaks 2, live-ab 15.
The parent reported `make check-vt-qa-pregate`, `make check` (on `b5b24d1`) and the resize recording of `make test-frame-integrity` as passing. None was re-run here.

## 3. New surface

From the first run, and still true:

1. The preview of a pane whose grid is behind its layout (`VirtualTerminal::preview`, `size_previews`).
2. A full-screen program sized at once while its hidden history waits (`resize_shown`, `resize_hidden`, `fit_stashed`).
3. Row erase before write on a full repaint under an iTerm2 identity.
4. Text colour on the accent: Copy row, selection, copy hint.
5. The held resize itself: pins, layout changes, detach, restart and config changes inside it.

Changed since then, and the subject of this re-audit:

6. The attach client finishes a frame it has started, even when the terminal changes size inside it. A frame it has not started is still dropped when a newer size is there. A size that comes and goes back inside a started frame makes the client ask for one whole new frame.
7. Program output waits again until 64 ms after the last size of a drag, and frames for new sizes are one display interval apart, both as in 0.77.5. The first run described no wait on output and sizes 2 ms apart; the branch no longer does that.

Changed in `a940677f`, and the subject of the second re-audit:

8. The bytes a client leaves with now also close a link (`ESC ] 8 ; ;`), after closing any open string and the synchronized update. They go out on every exit, and after a panic.

## 4. Attacks

### Second re-audit, on `a940677f`

The bytes were read by a small parser written for this check, which tracks the open link and any unfinished sequence. The same probe was run on 0.77.5, where it does find open links.

| # | Attack | Branch | 0.77.5 |
|---|---|---|---|
| N | The 24 cases of row B again, at the same kinds of cut | Detach, kill and stop: no link open, all modes restored. The 3 link cases with a signal and a terminal that reads on: no link open, all modes restored. The 6 cases with a signal and a terminal that stops for 2.5 s: the known limit of section 5; one of them had a link open | Row B |
| O | 45 signals (TERM, HUP, INT) at random bytes of a screen of links with addresses of 15 to 40 characters, some with `--read-only` | 0 links open, nothing left unfinished. 33 of the 45 cuts had a link or a string open: inside the address, inside a colour, after a lone escape, in the text of the link | 37 of 45 left a link open |
| P | Normal exits, each with a plain attach, `--plain` and `--read-only`: detach and session kill, at rest and inside a cut frame, and TERM inside a cut frame (15 cases) | Every client left. The closing link is there exactly once, no link or update is open, and the only text is shux's own "detached" or "ended" line. A `--plain` attach still gets no link before it leaves | The same without the closing link; TERM left a link open in 2 of 3 |

### First re-audit, on `39d910e`

A real `shux session attach` ran in a pseudo-terminal, and its bytes were replayed through pyte, a terminal emulator that is not shux. For rows A to F the emulator took each new size at once, at the very byte the terminal had read, so a half frame or an old-size frame with no repair would stay on its screen. "At rest" compares every cell, with colours, against a full repaint (`Prefix r`); only the uptime clock and the timed key hint at the end of the status bar are left out.

| # | Attack | Branch | 0.77.5 |
|---|---|---|---|
| A | 100 random runs beside a pane with a colour in every cell: one size, up to 9 sizes, or A to B to A, at a random byte of a frame, on a terminal that reads slowly, in pieces of 17 to 97 bytes, or stops. Often a log with bells and clipboard writes next to it | 262 sizes landed inside a frame. At rest 0 of 100 wrong. No update left open, no unpaired mark, no cancelled frame in 273 frames | At rest 0 of 100 wrong, but 122 frames cancelled part-way (147 finished) |
| B | Leaving inside a cut frame: detach, TERM, HUP, INT, session kill, daemon stop; the terminal reads on at once or after 2.5 s; plain colours or a screen of links (24 cases) | Every client left. Detach, kill and stop: all modes restored, the cut frame finished, at most one more frame. Signals: finding 1, and the known limit under it | Same, and the link of finding 1 also stays open after detach and daemon stop |
| C | The terminal stops inside a frame through 120 sizes, then reads again | The rest of the cut frame, then 1 full frame at the last size; the other 7 writes are bells and marks of 9 to 89 bytes. All drawn in 55 ms. At rest right | The cut frame is cancelled, then one repaint; 29 ms |
| D | The same with 120 size signals and no new size | 1 full frame after the cut one, 58 ms. At rest right | 5 repaints of about 2.8 KB, 48 ms |
| E | Size signals with no new size as fast as they can be sent for 3 s, over a log (about 1,800 a second) | 90 frames, the log kept moving (214 lines), 0.20 s of daemon CPU | 98 frames, 219 lines, 0.15 s |
| F | Keys typed while the terminal is stopped inside a frame | They reach the program at once | Same |
| G | One pane with a log of about 80 lines a second; sizes 8, 16, 40 and 200 ms apart | Frames in the drag 101, 111, 49, 80. None torn, no log line missing inside a frame. First frame after the last size in 8 to 22 ms, at the right size. Output moves again 68 to 72 ms after the last size, then about 50 frames a second | 65, 115, 49, 80 frames. 6 to 16 ms; output again after 70 to 73 ms |
| H | The same with three panes, typing into a second one during the drag | Echo p50 15, 15, 39, 9 ms; p90 17, 24, 45, 23 ms. Output again after 65 to 71 ms | Echo p50 14, 22, 38, 13 ms; p90 22, 25, 51, 26 ms. Output again after 71 to 96 ms |
| I | A second client while the first is dragged at 8, 16 and 40 ms, with a colour in every cell and with the log only | Second client 107 to 114 frames in 2 s, longest wait 56 ms. Dragged client 58 to 85 whole frames, none cancelled | With the full-colour pane at 8 and 16 ms: second client 55 and 66 frames; dragged client 7 and 19 whole frames, 69 and 67 cancelled |
| J | nvim, lazygit and htop: 5 jumps, then drags with sizes 8, 16, 40 and 200 ms apart, then quit 12 ms after another resize (first run's row 1) | None torn. Drag frames at 8 ms: 57, 43, 63 for 90 sizes; the last one is at the final size. nvim and lazygit equal the pane, and nvim is the same after its own redraw. After quit the shell text and `tput` size are right | None torn. 38, 35, 48 frames; the rest is the same |
| K | First run's rows 2 and 3 again: grow, shrink, splits, zoom, pane resize, swap, kill, and 12 storms | One frame per change and it is the final one; splits add frames while the new program prints. All 12 storms end equal to the panes | Not re-run |
| L | First run's rows 7, 6, 8 and 9 again: detach and reattach in a hold, client killed in a hold, pins, daemon restart, config changes | First frame after a reattach is the final one. Client equals pane every time; about 570 to 700 lines of history whole and in order | Not re-run |
| M | Three panes with 60,000 lines each, 180 sizes 16 ms apart, twice; typing at rest | 179 and 173 frames, 1.56 and 2.22 s of daemon CPU in 3.7 s. Typing p50 1.7 ms, p90 6.2 ms | 171 and 173 frames, 1.48 and 1.81 s. Typing p50 3.9 ms, p90 6.7 ms |

One window snapshot, of htop after its drag, was opened and looked at: whole, coloured, at the right size.

Checks that a passing result means something: the comparison at rest reported a single changed digit of the uptime clock before that clock was left out, and the same scan that finds no cancelled frame on the branch finds 122 on 0.77.5 in row A.

### First run, on `f4d1b1d`

These rows ran before the changes of section 3, points 6 and 7. Frame counts, delays and cost that depended on the shorter wait have been taken out, and rows G to J and M give the present ones. Unless noted, each pane had 60,000 coloured lines behind it. "Settled" means nothing was drawn for 0.3 s or more. Row 5 ran on the branch only.

| # | Attack | Branch | 0.77.5 |
|---|---|---|---|
| 1 | vim, nvim, less, lazygit, htop, btop: 5 jumps (61x18 to 200x60), a 90-step drag, then quit 12 ms after another resize | 0 torn frames. Client text equals the pane, and vim, nvim and less redraw to the same picture (htop and btop animate, so those were judged by eye). After quit the visible shell text and `tput` size are right. In part re-run as row J | The text after quit is the same in both builds (htop and btop not run) |
| 2 | Static panes: window grow and shrink, 2 splits, zoom and unzoom of 2 panes with resizes while zoomed, pane resize, swap, kill | One frame per change and it is the final one. Splits add frames while the new pane's own program prints. Re-run as row K | An extra wrong frame on every change |
| 3 | 12 storms of 6 mixed resizes, zooms and pane resizes, each inside the last one's hold | All end with the client equal to the panes. Re-run as row K | Same |
| 4 | 18 random screens x 5 jumps: wide and emoji text, colours, links, scroll region, no-wrap, hidden cursor, alternate screen. Half under an iTerm2 identity | First frame equals the settled one, cell by cell with colours and cursor, in 90 of 90. Every row erased under iTerm2, no erase otherwise | 19 of 30 first frames differ |
| 5 | 16 escape sequences sent 10 ms after a resize, before the hidden history caught up, against the same sent after 400 ms, at 2 sizes: leaving 1049/1047/47, full reset, ED 3, saved cursor, soft reset, leave and re-enter, sync open across the swap, cursor report, no-wrap, margins, wide text | 32 of 32 end the same: screen, cursor, and up to 900 rows of screen and history | Not run |
| 6 | `pane set-size` 2, 20, 45 and 60 ms after a resize, then `--unpin`; also with vim over the history | The pin wins at once and holds. Unpinned, the pane returns to the layout. Re-run as row L | Not compared |
| 7 | Detach and reattach in a hold, attach to another session in a hold, client killed in a hold | First frame is the final one; client equals pane. Re-run as row L, except the other session | First frame after a reattach is not final |
| 8 | Daemon stopped 12 ms after a resize and started again: shell, vim open, vim just quit | Same pane, client equals pane, about 700 lines of recent history whole and in order. Re-run as row L | Same |
| 9 | Config changed between two sizes: no border, thick border, colours, malformed file, bad values, 200 KB scrollback | Client equals pane each time; the malformed file kept the last good settings, as in 0.77.5. Re-run as row L | Same |
| 10 | Window switch 4, 30, 55 and 200 ms after a resize | No wrong frame. The only extra frames are the old window, unchanged, or the final picture again | 1 to 3 extra frames |
| 11 | Two writable clients resized together, 3 rounds | The sizing client equals the pane. The other shows its clipped view; its cells were not compared | Same |
| 12 | A live log through a 200-step drag | No frame torn or with a gap; all 400 lines whole. Frame counts: row G | None torn |
| 13 | Clicks in a hold on 2 panes at 3 sizes; wheel in a hold; a full-screen program that reports the mouse | The pane under the pointer gets focus; leaving copy mode returns to live. Reports from 5 ms on carry the right cell | Clicks at 60 ms or sooner never reached the program |
| 14 | Contrast on the accent: selection with 6 themes, Copy row with 3 | Copy row 8.5, 21.0 and 5.2. Selection 3.7 to 21.0; the two lowest (3.7 and 4.1) use the better of the two colours the theme offers | Copy row 1.3 by default, 2.1 on green; selection 1.0 with a white accent on a white bar |
| 15 | Cost | Figures taken out. Present ones: rows G, H and M | |
| 16 | A 4 MB single line, and 60,000 rows of blanks, dragged 80 steps | The settled screen equals the pane. Frame counts and delays taken out; not measured again | Same |
| 17 | A terminal that reads nothing for 1.4 s and 120 sizes | 1 frame, the last size. Present form, with a frame cut: row C | 2 frames |

Window snapshots of 6 of the random screens are pixel-identical between the two binaries. Five snapshots were opened and looked at: htop, btop, two random screens, and two panes after the clicks. Tofu for wide text in snapshots is a documented limit and is the same in 0.77.5.

## 5. Findings

None open. The second re-audit found nothing new.

**1. P3, fixed in `a940677f`: a signal that ended the client inside a frame could leave a link open.** After TERM, HUP or INT the terminal was restored, but if the frame was cut between the start and the end of a link, nothing closed that link, so what the shell printed next could be part of it. 0.77.5 has it too, and there also after a detach and a daemon stop.

- Steps: show a pane full of OSC 8 links, change the size, read the terminal in small pieces until a frame has started and the last link sequence is an opening one, then send TERM to the client.
- On `39d910e` 4 of 6 link cases ended with a link open. In 3 the terminal read on: those are the defect. In the fourth it had stopped reading, which is the limit below.
- Check of the fix: rows N, O and P. No link stays open when the terminal reads on.

Known limit, the same in both builds and written into the code: if the terminal reads nothing for half a second after a signal, the client discards what is unread, the restoring bytes with it, and exits. The closing link is among those bytes, so in that case a link can still stay open, together with the terminal modes. The line settings of the terminal are still restored.

Cost: the drag of three long panes used 1.56 and 2.22 s of daemon CPU against 1.48 and 1.81 s. Two runs each are too few to call that a difference. The first run's larger gap, a third to a half more, was measured when frames for new sizes were 2 ms apart, and no longer describes the branch.

The probe's own errors, so nobody repeats them: pyte prints the kitty keyboard reset `CSI = 0 ; 1 u` as text; `pane list` names its field `is_focused`; pyte takes long enough over a 70 KB frame to make a second client look slow, so row I counted frames without it.

## 6. Unreached, and what remains

- Real terminal windows, iTerm2's joined rows among them, are checked separately by the parent. This run shows only what bytes are sent and what pyte makes of them.
- Second re-audit: `--plain` and `--read-only` were tried for leaving only (rows O and P). The exit after a panic was not driven; it writes the same bytes, and a unit test covers it. No real terminal was watched closing the link. A replay in tmux was tried and is not counted, because it did not show the open link of 0.77.5 either.
- Rows A to M ran on `39d910e` and were not repeated: `a940677f` changes only the bytes written on leaving.
- Not tried in either re-audit: opening the attention screen or switching session inside a cut frame (that screen reads every daemon of the user, which this run had to leave alone), images inside a cut frame, a frame cut on Linux, and vim, less and btop on the new build.
- Rows 4, 5, 10, 11, 13, 14 and 16 were not run again. The change does not touch the code that rows 4, 5 and 14 test. Rows 10, 11, 13 and 16 pass through the changed frame timing; rows G to M cover that timing with other work.
- Not driven in either run: `vicaya` and `vivecaka` live (neutrality replays recordings of both), and a custom snapshot font.
- History was checked for about the last 570 to 700 lines after pins and restarts and up to 900 rows in row 5, not for all 60,000 lines.
- In rows 1 and J, only the shell text visible after each quit was checked.

## 7. Cleanup

Every script held the machine lock and ran alone, in its own runtime directory, under the leak guard. Each completed one stopped its own daemon with exit 0. Five runs crashed on an error of the script itself; the guard caught and stopped their daemons. After the last run no process of this audit was left, and its runtime directories were removed. The TUIs used private config, so the user's own files were not written. No source file was changed and nothing was committed.
