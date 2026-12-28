# Implementation review

All five local rounds. The reviewers had no part in the work: Codex (`gpt-6.2-sol`) and Grok, through `dootsabha review`, and one fresh Claude agent for deletions.

## Round 1, `d7d1491` (`a7a4680` before the rebase)

Codex and Grok, 18 findings, and the simplification reviewer beside them. Fixed, each with a test seen failing first unless noted:

- P1, a smaller size cut a full-screen program's kept picture for good. Found by two of the three.
- P1, a window resize ended a search under way, and the keys behind it acted from the old cursor. 0.77.6 does this too.
- P1, turning a pane's history off left its reader's pages charged to every pane.
- P2, a picture moved off its line in a copy taken during a synchronized redraw.
- P2, a new width could put the cursor on another character.
- P2, a resize could hide that there was new output.
- P2, the notice on the last row was cut below 18 columns.
- P2, a client that reads slowly held kept lines while its frame waited (no test: seen in the code).
- P2, opening during a redraw read every hidden row under the lock (no test: seen in the code).

Declined:

- A key taken just as a new size lands acts on the old lines: these are the lines the reader saw, and every row number counts in them.
- Rewrapping again until the size stands still would hold back every frame of a drag.
- A key typed during a search while another client moves focus is dropped, as in 0.77.6. Which pane it was for cannot be known.
- Opening takes one 32 KB page up to 64 rows early. A test holds the bound at one page.
- Freeing a history under a lock: measured, 4 ms at most.
- A wheel turned right after leaving scrolls the program in the pane, which is what the reader is over.

About 170 lines were removed: a second search and copy path, and what only the old view used.

## Round 2, the fixes, `d7d1491..ccacb9f`

Codex and Grok. All fixes closed for Grok. Codex left three partly open and added four. Fixed, tests seen failing first: the cursor also keeps its line when the pane gets shorter; a colour change hidden by a redraw counts as output; the last row falls back to the longest whole hint. Declined: a selection over a full-screen picture stays after a resize, because nothing is rewrapped and it names the same cells.

## Round 3, those fixes, `ccacb9f..b83eb11`

Codex. No P0 or P1 left. Two not fixed: `new output below` can appear a moment early when a resize lands in a redraw that has drawn nothing yet (P2), and a pane exactly 5 columns wide shows no label (P3).

Measuring the most memory one reader can hold then showed a fault no reviewer had named: at 5 columns, kept lines took 229 MB, 344 MB during a rewrap. Fixed in `67e142e`, a test seen failing first: below 20 columns they are cut at the edge instead.

## Round 4, that commit, `b83eb11..67e142e`

Codex. Verdict: ship. One P2: the border showed the size of the kept lines, not the pane's own. It also happened to a reader of a full-screen program after any resize. Fixed in `f92160a`, a test seen failing first.

## The terminal gate, `f92160a`: FAIL

It drove the 20-column floor and found it wrong (P1): text past the edge was missing on screen and from what was copied. Replaced in `d16a95e`: lines wrap at every width, and the rows are counted first. Past 1.5 million, copy mode closes with a message. Tests seen failing first cover widths 1 to 40 and four wide ones, narrow and wide again, and both sides of the limit.

## Round 5, that commit, `f92160a..d16a95e`

Codex, 12 findings. No lost or repeated text. Two faults around copy mode closing by itself were reproduced, each with a test seen failing first, and fixed in `501cfc0`:

- P1, it closed for a width the pane had already left again.
- P1, the key that found the new size went to the program, and so did those typed right behind it.

Not fixed:

- Keys typed while a search still runs are dropped when copy mode closes, as when another client moves the focus. It did not happen in a test.
- The count can include blank rows below the cursor: at most one screen above the real number.
- A width of zero hangs the count; a pane is never given one.
- A long search word on one line of millions of characters is slow in a narrow pane, as at any width before.
- Browser guests see no message: they cannot scroll back either.
- The rest are small costs of the count, a fraction of a megabyte.

No sixth round. The terminal gate read both commits (`501cfc0`): nothing serious, but keys typed in another pane were lost for a while after copy mode had closed by itself, and a drag that rested at a narrow width closed it. Both came from copy mode closing by itself, as did the two P1 above.

The next commit took the closing out. Copy mode stays open over a blank pane, and the status bar says why. The one-second rule and the check behind it are gone too; that check took two locks in the order the input task does not, and could have hung the client. The gate read this commit (`4d77777`): PASS, nothing serious. Two small findings are listed in the pull request.
