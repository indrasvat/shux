# Design council

One round, on the design before any code. The coordinator of this work reviewed the written design against the source of tmux, kitty and Ghostty, and approved option A: keep the lines from the moment of opening, as tmux does.

Conditions set there, all met:

- Every way out returns to the live pane, drawn once.
- The kept lines are freed on leaving, detaching, a dropped client and a closed pane.
- The worst memory for one reader is measured on a release build, old and new copy together included.
- A rewrap is off every lock; more than 100 ms would have gone back to design. Measured: 33 ms at most for a full 50 MB history.
- The label has its own test, and the docs say the bottom rows are not live.

Declined: following the live pane and only holding dropped lines (no limit on memory, and a repaint or a clear still changes what is read); joining kept lines to live ones (two line counts that part after a resize).
