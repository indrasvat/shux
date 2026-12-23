VERDICT: PASS

VT and TUI gates, one run. No P0, P1 or P2. Three P3 findings, listed below.

## 1. Change under audit

- Issue #394, branch `fix/394-resize-edges`.
- `commit_under_audit`: c24030bce4a47876dab2060dcef58f7321e59222. The later commit adds only `.shux/qa/`.
- Base for comparison: caf9425e (v0.76.2). Both builds used the same profile.

## 2. Neutrality (cited, not re-run)

`neutrality.json`: `status: pass`, base caf9425e, head c24030bc, not dirty, 54 metrics.
No failures in any layer: colour-probe 9, corpus-ab 19, corpus-goldens 19, live-ab 15, fuzz 1, leaks 2.

## 3. New surface

1. `CopyModeState::reshape`: caps the top row after a resize and holds the old top for a shrink.
2. `CopyView::back_at_entry`: when a view opened by the wheel closes.
3. The compact search prompt (iTerm2 identity) keeps trailing spaces.
4. `render_multi_pane_with(frame, overlay, popups)`: copy menu, help and welcome message are drawn after the edge fill.

## 4. Attacks

An attach client ran inside a shux pane on private daemons, on both builds unless marked. Scripts,
captures, cell dumps and PNGs are scratch, in `.shux/out/394-resize-edges/qa/` (`aN.sh`, output in `Nbase/`, `Npr/`).
Run one with `NAME=<n> BIN=<shux> bash .shux/out/394-resize-edges/qa/aN.sh`.

| Attack | Script | Result on the change |
|---|---|---|
| Copy mode, 20 to 34 to 12 to 50 to 20 rows | a1 | No blank text rows at 34 and 50 (base 13 and 29); back to ROW075 at 20 |
| Taller than all the output (95 and 110 rows), then shrink | a1 | Older rows fill in, except the first: finding 1. Held rows return |
| Width 100 to 24 to 100, and 24x34 | a1 | Same rows held, no blanks |
| Scrolled up 9 rows, small and large grow, shrink | a1 | The small grow leaves the top alone; the large one fills; the shrink returns |
| Wheel view: grow, wheel down, wheel up, shrink | a1, a2 | Closes at the bottom of the tall window. See the note on unchanged behaviour |
| Search, select, then grow | a1 | The search hit is right; a grow with a selection ends copy mode, as on base |
| Live output while held, then shrink and grow | a2 | The view stays put and returns to the held rows |
| Zoom, unzoom, close the neighbour pane | a2 | Fills on zoom and close (base 20 and 18 blank), returns on unzoom |
| History evicted while held | a9 | Finding 3 |
| Click, select, yank in a grown view (OSC 52 bytes recorded) | a5 | The yank is exactly the row clicked, and the held cursor's row |
| Two clients of different sizes, both in copy mode | a7 | Each fills its own height; both return on shrink |
| `border_style = "none"` | a7 | Fills; menu 10 columns; prompt spaces shown |
| Copy menu at columns 88, 89, 90, 91, 95, on plain and coloured rows, and on the last selected row | a4 | Always 10 columns. Base drew 11 at column 90. A click in the last drawn column acts |
| Window narrowed with the menu open | a4 | Menu closes, no residue |
| Help at 36 to 100 columns over coloured rows | a4, a9 | Pixel-identical to base |
| Prompt: 3 trailing spaces, erasing them, a wide glyph and an ideographic space, `foo` plus 2 spaces | a3, a5 | Each space has its cells; the padded search finds the padded line |
| Prompt in a right-hand split and at the exact pane width | a3, a8 | Finding 2 at one width |
| `nvim` and `less -R`: help, menu, copy mode, grow, search, exit | a6 | Only the menu and prompt frames differ from base, both as intended |
| `htop`: copy mode, grow, search, help (change only) | a10 | The coloured header still reaches the edge; prompt correct |

The composite and key PNGs were opened at full resolution. The rest were checked by cell dump, capture or byte comparison.

## 5. Findings

**VT**

1. **P3: the oldest row stays hidden when all the output fits.** Print 25 lines, attach at 100x20,
   enter copy mode, grow to 100x40. ROW002 is at the top and 12 rows below ROW025 are blank, though ROW001 exists.
   The cap allows one row for the hint bar even when nothing needs scrolling. `G` stops at the same
   cap, and `gg` shows ROW001. Base showed ROW010 at the top with 20 blank. Repro: a2 (`h-40`), a1 (`a-110`).

**TUI**

2. **P3, new: the prompt can colour one column too many (iTerm2 identity).** When a query ends in a space and
   the prompt exactly fills a pane at the right edge, its colour spills into the omitted border column: at
   100x20, 95 characters plus one space colours columns 1 to 99 instead of 1 to 98. One character more or
   fewer is right. This is the menu's old fault, at one prompt width. Repro: a3 (`pf-plain`), a8 (`rs-45`).
3. **P3, new: a shrink does not return to the held rows once history has been evicted.** With
   `[scrollback] pane_bytes = 400000` and history full: copy mode at 100x20 shows ROW004985, grow to
   100x34, let the pane print 100 lines, shrink to 100x20. It shows ROW004972; base shows ROW004985. The eviction
   re-anchors the hold to the capped top. The rows shown are real and none is blank, but `attach.md` promises
   the return "unless you moved in between". Reproduced twice. Repro: a9 (`v-20b`).

**Unchanged from base, not a finding against this change:** a wheel view opened in a tall window that
then shrinks closes where it began, so it jumps from ROW058 to the live bottom at ROW075. Repro: a2 (`e-d2`).

## 6. Unreached, and residual risk

- Real iTerm2, Ghostty and Rex windows: the Mac was locked. iTerm2 was tested by identity only, so how the app
  itself reflows a menu row during a live drag is not proven.
- A selection drag across a resize, pictures in copy mode, and the shared browser view, as the PR declares.
- `btop`, `lazygit`, `vicaya` and `vivecaka` with popups or copy mode; neutrality covers only their snapshots.
- A daemon restart while in copy mode, and config hot reload. The diff reads no config.

None is required by the PR's own criteria.

## 7. Cleanup

Every run killed its sessions and stopped its own daemon. Afterwards no process of either build, socket or pidfile was left
under the private directories. The `htop` run passed `.shux/scripts/no_leak_guard.sh` with exit 0.
