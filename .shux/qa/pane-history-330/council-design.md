# Design council: #330 saved scrollback

`dootsabha council` on the implementation design, before code. Reviewers: codex
(answered), agy (timed out). One round. Verdict: revise before coding; no P0.

| Finding | Resolution in the implementation |
|---|---|
| P1 A clear could reach disk after it was shown | The PTY reader detects the clear count moving and unlinks the saved copy under the same I/O lock that publishes the cleared frame; a fence (pane, incarnation, clear count) stops a save already under way from putting it back |
| P1 Decoded text could carry terminal controls to attach | History decode refuses control characters in text, graphemes and links, mask runs, overlapping or out-of-row runs, graphemes past 32 scalars and links past the OSC cap |
| P1 A small file could decode into a huge grid | Sizes capped at 1000x1000 and `rows + 5000` lines, as a live pane is |
| P1 Scratch panes could be saved | Only panes the workspace itself saves (admitted, not scratch) |
| P1 Off, discard and close left copies | Off and `workspace = false` delete at start; `--discard`, a close and a clear delete saved, staged and set-aside copies |
| P1 FIFO backlog of saves | One saver task, one pass at a time, no queue; closes and seals never wait behind it |
| P2 Notices stacked across restarts | Notice cells carry their own mark and are never saved |
| P2 Waits matched restored text | `pane wait-for` reads restored and notice cells as blank |
| P2 Default colours and sync output | Live primary grid and live default colours are saved; colours are part of the change key |
| P3 Config validator | `[restore] scrollback` added to the strict validator |
