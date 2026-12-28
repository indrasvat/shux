# Design council

Round 1 of 5, on the design before any code. Reviewers: Claude Opus and Antigravity (Gemini). Verdict of both: go with changes. The council command reported Antigravity as failed; its review came from a separate consult on the same text.

Changes made because of it:

- The preview uses the size the *driving* client's layout gives a pane. Another client keeps its own view.
- A click on a preview focuses the pane and is not sent on. It has no cells to select.
- A preview is made from the presented screen, so an open synchronized update does not leak.
- It carries its own cursor, colours and images, not only cells.
- The pane task reads sizes before output and keeps only the newest. Before, a busy pane could put its own resize off again and again.
- The 10 ms gap between slow rewraps stays, so several deep panes do not lock out typing.
- The 64 ms output wait was removed outright, after measuring it, in place of a rule for when to use it.

Declined: rewrapping on the first size of a burst. Both reviewers showed it would stall typing with several long histories.
