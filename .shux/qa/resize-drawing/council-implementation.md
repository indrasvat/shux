# Implementation review

Reviewers were fresh agents with no part in the work. Codex and Antigravity were not available for this change. Grok got one run of 20 minutes in round 2 and gave no answer, so a fresh Claude Opus reviewer took its place, and all later reviewers were Claude Opus.

## Round 2 of 5, `14971af..946b17a` before the rebase

Four adversarial reviewers on separate surfaces (preview and mouse; sizes and the alternate screen; bytes sent out; whole diff), the simplification reviewer and a deletion pass. No P0. Fixed, each with a test seen failing first:

- A cursor saved by a full-screen program lost its pending wrap when the hidden history caught up.
- A cursor saved on the shell's screen was restored at its old column.
- The hidden screen was fitted with the program's wrap mode.
- Sizes that end where they began reset the program's scroll margins.
- A screen filled by one endless line made previews so slow that a 120 Hz drag showed no frame (P1).
- Frames in a drag waited 16.7 ms and were then dropped as old. 0.77.5 did this too.
- A frame cut inside a hyperlink left the link open. 0.77.5 did this too.
- The "Copy" row stayed hard to read with some themes.

## Round 3 of 5, `8d32ab9..96ddd34`

Two reviewers: terminal state and preview; client, frame timing and bytes.

- Terminal state and preview: no findings. 20,000 random previews equalled the real resize; 4,000 random runs of late catch-up equalled an immediate resize; eight reintroduced defects each failed a shipped test.
- Client: one P2. Text on a mid-tone accent colour was picked by RGB sums and could have a contrast of 2.1. Fixed in `f4d1b1d` with a test seen failing first.

No P0 or P1, so there was no closure round.
