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

## Round 4 of 5, `928496b..b5b24d1`

One reviewer from another model family (Gemini, through Antigravity). Verdict: ship, no P0 or P1. The range finishes a frame a resize lands in, and takes back two changes of this branch: output waits again while a drag moves, and size frames are again one display interval apart, both as in 0.77.5.

- P2, two tests of the unfinished frame could pass with the fix taken out, because the client could finish its frame before the new size reached it. Fixed: both now stop the client first and check that part of the frame is unwritten. Without the fix each one fails, three runs of three for the recording.
- P2, a key's answer during the hold can let the next size's frame go out sooner than one display interval. Declined: this code is the same as in 0.77.5, and nothing is drawn wrong.

No P0 or P1. Round 5 reviews the commits made after it.

The terminal gate then found one P3 in 0.77.5 and this branch: a signal could leave a link open in the terminal. Fixed in `a940677` with a test seen failing first, and confirmed by the gate.

## Round 5 of 5, the last, `b5b24d1..a940677`

The same reviewer, on the fix commits only: the two stronger tests and the closed link. The closed link had no finding.

- P1, the recording script could hang for ever: if it failed while the attach client was stopped, its cleanup waited for a client that could not end. Reproduced with the real client by planting such a failure. Fixed with a test seen failing first; the planted failure now ends in 4 seconds with its own error.
- P2, not fixed: if the client dies in the instant before it is stopped, the script fails with a message about its cleanup and not about the client. The run is red either way.
