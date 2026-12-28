VERDICT: PASS

Nothing serious is open at `4d77777`: no crash, no hang, no lost or wrong text, no key in the wrong place. The findings of rounds 1 and 2 are closed, but for one old, small one. Two new small ones are listed.

Both charters, `shux-vt-solid-qa` and `shux-tui-qa`, in three rounds:

| Round | Read | Verdict |
|---|---|---|
| 1 | `d0307c3..f92160a` | FAIL, F1 |
| 2 | `f92160a..501cfc0`, and F1 | PASS, with F3 and F4 open |
| 3 | `501cfc0..4d77777`, and F1, F3, F4, F5 | PASS |

## 1. Change under audit

- Issue #443, branch `fix/scrolled-view-history`.
- `commit_under_audit`: `4d77777fa84b6a0d2113f50fad4d75cb774d7fbe`. Base: `d0307c3de8efb7d4462762a2153902ce8ea670c9` (0.77.6).
- The branch build against the released 0.77.6 build. Each ran attached inside a pane of a second, private shux, which served as the terminal and took the pictures.

## 2. Neutrality

After the audit, `6689ef9` changed test code only (`crates/shux/src/attach.rs`, two tests a bot review found to be hoping for their race). The gate was not run again for it; the cell comparison was.

`neutrality.json`: status `pass`, base `d0307c3`, head `6689ef9`. Cases, none failed: colour-probe 9, corpus-ab 19, corpus-goldens 19, fuzz 1, leaks 2, live-ab 15. Not re-run.

## 3. New surface

1. Drawing, search, selection and copy read the pane as it was when copy mode opened.
2. Labels `new output below` and `no older lines`; every way out draws the live pane.
3. Pictures (kitty graphics) follow their lines in a scrolled view.
4. Kept history is outside both budgets. Captures, waits and snapshots read the live pane.
5. Kept lines rewrap at every width.
6. Past 1,500,000 rows the pane goes blank, the status bar says why, and copy mode stays open: keys are its own, the mouse does nothing, a wide enough pane shows the same lines again.

## 4. Attacks, round 3

Scripts are in `.shux/out/scrolled-view-history/harness/` (scratch, not committed). "Full history" is 100,000 lines of 96 characters, just under 10 MB, at the default limits. The pane was split and squeezed to 6 columns, unless noted. A program in raw mode wrote down every byte it was given.

**Typing a search as the pane gets too narrow (`v1`, `v2`)**

| Attack | Result |
|---|---|
| `?N050123` and Enter as quick keys, from 300 ms before the resize to 250 ms after | 7 of 7: the program got nothing; after widening the match is on screen |
| The same in one write | 3 of 3 |
| A key every 200 and 400 ms, the resize in the middle | 2 of 2 |
| Pauses of 1.5 and 4 seconds inside the search and before Enter | 2 of 2: nothing, however long the pause |
| A shell with a command half typed, the search typed at 0, 80, 400 and 1600 ms | 4 of 4: nothing ran, and the command was still exactly as typed |

**Drags and sizes (`v1`, `v7`, `v8`)**

| Attack | Result |
|---|---|
| Border dragged by a second client to the narrowest and back, resting 0, 60, 400, 2500 ms, with height changes during the longest | Same line, still reading, message gone |
| The same without a stop, 12 and 50 ms a step | Same |
| The whole window through 4 to 120 columns and back, height changing too, at 0, 25, 120 ms a step | Same |
| 20 times blank and back | Same line; 60 MB in all, 6 MB after leaving |
| Hang hunt: two readers pressing random keys and turning the wheel, sizes changing, another pane and the daemon asked all the time, 50 seconds in two runs | No stall: worst answer 81 ms. No reader's key reached the program |
| Other pane and copy mode during drags | Worst answer 108 ms; a key is drawn in 15 to 27 ms |

**Leaving while blank (`v3`, `v4`, `v6`, `v9`)**

| Attack | Result |
|---|---|
| `q`, `Esc`, `y` | Live pane drawn, right for its size; message and label gone; about 54 MB let go; the next key is the program's. See F6 for `y` |
| Letters, Ctrl-C, Enter and a paste | All stay with copy mode |
| Prefix `o` and `l`, prefix `c` (new window), prefix <code>&#124;</code> (new split), typing at once | The first key onwards arrives there; nothing in the pane that was read |
| Focus moved through the API | Ends copy mode; keys go to the other pane |
| Pane killed; client detached and back; `daemon stop` | Ends at once; memory let go; no message left; 0.06 s |
| History cleared, or nvim started, behind the blank | Still blank, nothing of the live pane shows; the same lines when wide; the live program after `q` |
| Zoom; help over the blank; lock mode | Zoom shows the lines; Esc closes help only; locking ends copy mode |

**Mouse over the blank pane (`v3`)**: click, drag, double click, wheel both ways, right and middle button; and a selection begun before the pane went blank. Nothing copied, selected or moved, no menu, no byte to a program that had asked for the mouse.

**Opened in a pane that is narrow already (`v5 fix open`)**: real rows, the same as the live ones, no message; also at the oldest line, after widening and narrowing again, and when the wheel opens it.

**The message (`v5 fix widths`, `badge`)**

| Window | Alone | Beside the sharing badge |
|---|---|---|
| 120 | `too narrow for so much history: widen the pane, or press q` | the same |
| 80 | the same | `too narrow: widen the pane, or press q` |
| 50 | `too narrow: widen the pane, or press q` | `too narrow  q exit` |
| 30 | `too narrow  q exit` | `q exit` |
| 15 | `q exit` | `q exit` |

The same words with `--plain`; in square brackets with `NO_COLOR`. Gone after `q` and once the pane is wide.

**Pictures (`v5 fix picture`)**: none over the blank, nor one the program draws meanwhile; the kept one is back in its place when wide.

**Several clients (`v5 fix clients`, `v8`)**: a second reader with fewer lines keeps reading and has the same rows after; a client that reads nothing sees and types into the live pane throughout. A read-only client goes blank alone, and its `q` works.

**Reload over the blank (`v5 fix theme`)**: history off, light theme, no borders. Still blank, message kept, same line after.

**Again at this build:** the F1 text check, 16 of 16; nvim, lazygit and htop read while they repaint, are resized and quit, 9 of 9; two readers over a cleared history.

## 5. Attacks, rounds 1 and 2

Not repeated unless listed above; the last commit changes only the too narrow case.

| Attack | Branch | 0.77.6 |
|---|---|---|
| nvim, lazygit and htop read while they repaint, are resized and quit | Held, 9 of 9 | Moved, 9 of 9 |
| 80,000 rows into a history limited to 400 KB while reading | 0 pixels changed outside the label row and status bar | Slid |
| History cleared under two readers | Held; a cleared line is still found and copied | Both went blank |
| Limits to 0, malformed file, limits back with a light theme, while reading | Held | Slid |
| Default colours changed while reading, light theme, no borders | 0 pixels changed | Text held |
| Picture deleted, replaced and cleared while reading | 0 pixels changed | Picture vanished |
| Copy mode opened inside a synchronized redraw | No half-drawn frame | Not run |
| Wheel in and out, bursts of 400 up and 500 down | Opens, stays, leaves; nothing reaches the shell | Same |
| Mouse selection dragged past three edges | Copies the kept rows | Same |
| Search with wide text, across a wrap, and with no match | Correct | Same |
| Captures, `glance`, `wait-for`, all three snapshots while read | Live, no label | Same |
| Zoom, split, swap, kill, exit, session killed, `daemon stop` | As documented | Same |
| Memory of a slow squeeze, reader against none (round 2 build) | At most 317 MB against 227 MB | 170 MB against 232 MB |

## 6. Findings

### Closed

| | Was | Now |
|---|---|---|
| F1, serious, wrong text | Under 20 columns kept lines lost characters, on screen and in the copy | Every line whole from 19 to 2 columns, and after widening |
| F3, smaller | Keys typed elsewhere were lost after copy mode closed by itself | It no longer closes; first key onwards arrives |
| F4, smaller | A 60 ms stop at a narrow width closed copy mode | Stays open, resting 2.5 seconds included |
| F5, smaller | An old message stayed when the wheel opened copy mode again | The message follows what is shown |

A correction to round 2: it named prefix right arrow as a way to another pane. That key makes the pane wider. The keys lost there were typed into the pane that had been read.

### Open, all small

**F2, old: a picture that reaches the pane's last row covers the copy label** and a search being typed. 0.77.6 does it when copy mode opens on such a picture; here scrolling can bring one there as well. To see it: draw a picture on the last rows, prefix `[`, `/abc`.

**F6, new: `y` over the blank pane copies text nobody can see.** With nothing selected it puts the one character under the hidden cursor on the clipboard, in place of what was there; with a selection made before, it copies that, correctly. To see it: full history, prefix `[`, squeeze the pane to 6 columns, `y`. Without a blank pane `y` does the same on both builds, but there the cursor is in view. 0.77.6 has no blank pane.

**F7, new: the message is hard to read with a light status bar.** It is written in the bar's background colour on pink, so light on light. To see it: `[theme] status_bg = "#eff1f5"`, then as F6. The existing `Close? [y/N]` question is built from the same colours; the message has only taken them over.

Same on both builds, not from this change: while a pane is read, a click on another pane does not move the focus, and the wheel over it scrolls the pane being read; a pane whose program has exited goes on being read until the reader leaves; a picture survives `clear`.

## 7. Unreached and residual risk

- 100 MB of output: not run, output was capped at about 10 MB. The author's log shows the rows moved at 0 of 101 looks, against 101 of 101 on 0.77.6; read, not repeated.
- The author's figure for the most one reader holds: not measured on its own.
- The lock order fault of the commit before was not reproduced; only its absence was looked for, with real clients, for 50 seconds.
- A real GUI terminal, a terminal with the kitty keyboard protocol, a `shux share` guest, an upgrade while reading, a loaded machine.

## 8. Cleanup

Every daemon started was stopped through its own runtime folder and its PID checked gone with `ps`. None is left. State lived in one private temporary folder, still there.
