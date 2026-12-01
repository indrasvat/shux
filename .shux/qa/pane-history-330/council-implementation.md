# Implementation reviews: #330 saved scrollback

Five review rounds, the house budget, all spent.

| Round | Reviewer | Result |
|---|---|---|
| 1 | design council (codex; agy timed out) | see `council-design.md` |
| 2 | three adversarial agents driving real daemons, on disjoint surfaces (format, lifecycle, post-restore UX), plus a cold simplification review | 1 blocker, 6 major, 9 minor; all fixed red-first except one declined (impossible cell shapes in a hand-edited file) |
| 3 | `dootsabha council` on the full diff (codex; agy timed out) | 6 P1, 5 P2; P1-3..6 and two P2s fixed red-first; P1-1 (a staged temp briefly holding erased rows until the next start deletes it unread) and P1-2 (a failed unlink in the daemon's own 0700 directory) recorded |
| 4 | closure review of the round-3 fixes (codex, grok) | 6 P1, 7 P2 on the fixes; idle-prompt cutting reworked and the late #322 notice reverted to its shipped form; the rest declined with reasons |
| 5 | closure re-check (codex; grok timed out) | one wrong result fixed red-first (a prompt drawn over a wrapped row broke the wrap); three P1-labelled items judged P2 and recorded |

Found, not fixed (recorded in the PR):

- A prompt that begins with a carriage return right after a pending wrap, or a
  right prompt drawn with cursor motion, keeps its old prompt line in the saved
  history (as for a shell without integration).
- #322's late "was not resumed" line is ordinary output, as #322 shipped it: a wait
  can match it and a later save keeps it.
- A save stalled on the filesystem holds the clear fence, so a clear in another pane
  waits for it under the I/O lock.
- The stuck-stop unit test can wait forever if the staging write fails before the
  stall hook.
