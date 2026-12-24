VERDICT: PASS

# SOLID VT and TUI QA: split ratios in a never-attached session (#253)

No P0 or P1. One P2 and two P3 remain, all limits of the restart rule added in
the last commit.

## Change under audit

- Issue: #253. In a session no client has attached to, `pane split --ratio` and
  a template's `ratio` give panes real PTY sizes.
- Scope: `split-ratio`. Base `b956fef52868`.
- `commit_under_audit`: `20dd84134c9c`

## Neutrality

`.shux/qa/split-ratio/neutrality.json`: status `pass`, base `b956fef52868`,
head `20dd84134c9c`, clean tree. No failed case in any layer.

| Layer | Cases |
|---|---|
| colour-probe | 9 |
| corpus-ab | 19 |
| corpus-goldens | 19 |
| live-ab | 15 |
| fuzz (15 s per target) | 1 |
| leaks | 2 |

The diff draws nothing new; it does change `crates/shux-core/src/layout.rs`, a VT path in the guard (sentence corrected by the author). `make check` passed on this head (run by
the author, not by this gate).

## Surface

- Unattended pane sizing from split ratios, capped at a 500x140 window, on
  `pane split` and `state apply`, for the split window only.
- Spawn-time size of the new pane.
- After a daemon restart, a session restored with any pane above 80x24 is left
  alone by the ratios.
- `--ratio` help, user docs and the shux skill.

## Earlier audits

Hashes are from before the branch was rebased.

**First audit, `580dc78`: PASS with three P2.** Held: 0.3 and 0.8 in both
directions, detached and attached; attach after detached sizing; terminal resize
including tiny sizes; detach; templates and nested splits; zoom; pinned panes;
invalid ratios; failed spawn rollback; a pane not reading input; synchronized
output and alt screen; a split racing an attach; `border_style = "none"`;
malformed config; a read-only viewer; `vim` and `htop` detached and attached; no
pixel difference between live attach and `window snapshot`. The three P2:
`stty size` and `window snapshot` disagreed above the size cap; snapshots
exceeded the pixel cap at extreme ratios; a restart resized a restored pane.

**Second audit, `0a44cb9` (now `192e93b`): PASS.** All three P2 were fixed. One
P3: the docs did not say that a window too full for its ratios goes back to
80x24 everywhere.

## This delta: `192e93b..20dd841`

Driven through the real daemon with private runtime and state directories.

| Attack | Result |
|---|---|
| Terminal-sized panes, uneven split, restart, plain split as the first call after `daemon stop` | Held: 57x138 and 57x59 unchanged (rows x cols) |
| Same, made uneven by `pane resize` after a 0.5 split | Held |
| Quiet panes sized by a terminal, then SIGTERM or `kill -9` of the daemon | Held |
| Same with both panes on the alternate screen | Held |
| Attached-then-split pane at 80x24, restart | Sizes identical before and after |
| Never-attached 80x24 session, restart, split 0.3 | Ratios still apply |
| Split in one window while another has an old uneven ratio | Only the split window changed |
| Template with two uneven windows | Both sized |
| 0.3 and 0.8 in both directions; the earlier cap reproductions | Held, snapshots fit (502x143 at most) |
| 5 stacked, then 6 stacked and 7 side by side | Capped, then every pane 80x24, as documented |
| 11-pane tree with extreme ratios | Tiles exactly, no size labels or gaps |
| Read-only viewer only, split 0.3 | Ratios apply: 80 and 185 cols |
| Split in both windows while attached; live attach against `window snapshot` | Sizes follow the terminal for new panes; 0 changed pixels |

The earlier P3 is fixed: the user docs and the skill now describe the fallback.

## Findings

Set-up for the reproductions, from the checkout root:

```bash
T=$(mktemp -d /tmp/q.XXXXXX)
export XDG_RUNTIME_DIR=$T/r XDG_STATE_HOME=$T/s; unset SHUX_SOCKET
S=target/debug/shux
first(){ $S --format json pane list -s "$1" ${2:+-w "$2"} | jq -r '.[0].id'; }
```

### P2: after a restart, a new window in a session the ratios had grown ignores ratios

```bash
$S session create g -d
$S pane split -s g -p "$(first g)" -d vertical -r 0.3      # 80 and 185 cols
$S daemon stop
$S window create -s g -n fresh
$S pane split -s g -p "$(first g fresh)" -d vertical -r 0.3
# stty size in "fresh": 24x80 and 24x80
```

No client ever attached. The session is kept because the ratios themselves grew
a pane above 80x24, and the rule is per session, so a new window with no sizes
to protect is affected too. It stays so across later restarts. The docs state
the rule ("a session restored with any pane larger than 80x24 keeps its
sizes"), so this is a documented limit, but it is wider than the shrink it
guards against needs. Recording the kept windows instead of the session would
narrow it.

### P3: with scrollback restore off, a restart keeps no sizes

With `[restore] scrollback = false`, size two panes from a 200x60 terminal
(57x138 and 57x59) and restart: both come back at 80x24, and a plain split then
sizes them by the ratio. Saved sizes travel with the saved history. Restored
panes hold fresh shells, and they were already at 80x24, so nothing running
shrinks. The docs sentence "A daemon restart keeps this" does not hold in this
configuration.

### P3: a small terminal's sizes are not kept

A 100x22 client leaves panes of 19x68 and 19x29, none above 80x24. After a
restart, a plain split grows them (19x68 became 49x186). This matches the
documented condition, and panes only grow.

## Not counted

#432 (an even split stays uneven after the grown pane's neighbour is killed) is
already filed.

## Unreached and residual risk

- Linux, `session save` and `session restore`, agent resume after a restart, and
  `state apply` adding a window to a restored session.
- `vim` and `htop` were not re-run for this delta, which changes no rendering.
- Leaks were checked by process tree from each daemon pidfile, not with
  `no_leak_guard.sh`.

## Cleanup

All sessions killed and both private daemons stopped. All 104 tracked processes
were gone and none still named the private temp directory. The temp directory
itself was left behind because a safety hook refused the recursive delete.
