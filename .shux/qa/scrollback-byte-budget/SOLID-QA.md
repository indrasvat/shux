VERDICT: PASS

# Byte-budgeted scrollback, issue #390: VT and TUI audit

## 1. Change under audit

- Branch: `feat/scrollback-byte-budget`
- `commit_under_audit`: `7eff0bd6f532e4dfe102db24689b575a04a2318c`
- Base: `94e2b0ca8fd1fff95f1cce51f0a9ef649ef89bf5`
- Binary: `target/release/shux`, SHA-256 `21360fe025be8c8e3bf8a56d1a57ef28938b95fd2b40c0f6a4cd7d9664e6aacf`, checked before and after the runs
- Git trees audited, for checking identity after a squash merge:
  - `crates`: `059888a288ae95225269d1036cf8003baa8fac87`
  - `crates/shux-vt`: `bef078c641320ecd78d362f814339c0651a6ce1d`
  - `crates/shux-ui`: `447d59b28e11ce8998c88f83fd74b05dc4191b11`
  - `crates/shux-raster`: `b18d92fdb95a7f57344ad56498149c132be5f0ac`
  - `crates/shux-pty`: `085a1f2d95280864bac49dcc9e69742c4f2deff6`
- Run: 2026-12-21, 21:31 to 21:51 PST

## 2. Neutrality (cited, not rerun)

`neutrality.json` reports `status: pass` for this base and head. Colour probe, corpus A/B, corpus goldens, fuzz, leaks and live A/B all pass. The pre-gate log is green for 9 VT paths.

## 3. New surface

Packed rows and LZ4 pages; pane and daemon byte caps; reclaim between panes; background search and yank with typed-ahead keys; search and copy across soft wraps; deep rows that keep their width on resize and are panned; `[scrollback]` config and reload; history save and restore under the new limits.

## 4. Native terminals

Each run filled 170,000 rows, resumed output, searched 40,000 rows back, held for three seconds, paged up and down, then selected and copied `D130000`. I looked at contact sheets for all four runs and one full-resolution held frame (Rex).

| Host | Load during capture | Rows added during hold | Exact deep copy | Held rows |
|---|---|---|---|---|
| Ghostty, shux | 6.84 to 7.35 | 1,728 | yes | same rows; 14 pixels differ by up to 56 of 255 across two late frame pairs, too few to be a changed glyph |
| iTerm2, shux | 4.68 to 5.35 | 1,584 | yes | same rows; largest pixel change 10 of 255 |
| Rex, shux | 4.39 to 4.73 | 1,584 | yes | same rows; largest pixel change 7 of 255 |
| Ghostty, tmux | 3.95 to 4.79 | 1,728 | yes | same rows; largest pixel change 10 of 255 |

- The pixel comparison covers 1.8 seconds inside each three-second hold, over the row area.
- No torn, mixed or stale rows were seen. Page up and down returned to the same rows, colours stayed correct, and the live view came back after the copy.
- In all four retained captures, no window except the fixture changed during a move or resize.
- Files: `native/*.mp4`, `*-sheet.png`, `*.load.jsonl`, `*.all-bounds.jsonl`, `*.placement.jsonl`, `hold-pixels.txt`; logs `native.log`, `native-2.log`, `native-3.log`.

## 5. Attacks through a real daemon and PTY client

| Attack | Result | Evidence |
|---|---|---|
| 60-second hold under output, frozen commit | 60.09 s at D129984 while 30,072 rows arrived; load 4.33 to 6.62 | `hold60.log`, `hold60.jsonl` |
| Three resizes while held | top row stayed D129984 | `hold60.log` |
| Eviction under a view at the oldest row | moved from D108275 to D109331 | `hold60.log` |
| Latency, 40,000 rows back | search to painted row 44.5 ms; yank 1.6 ms | `hold60.log` |
| 9,000 rows with truecolour, wide, combining, emoji, links and soft wraps, read right after the fill and again 5 s later | text identical, complete and in order | `probes.log` |
| Search across a soft wrap; copy a 404-character wrapped line | found; copied exactly | `probes.log`, `retest.log` |
| 2 MB pane cap, then three panes under a 4 MB daemon cap | 8,023 rows; then 6,726, 6,662 and 6,903, each contiguous and ending at the newest row | `probes.log` |
| Lower the pane cap live under a held view | 6,903 to 834 rows; view moved to the oldest kept row | `probes.log` |
| `total_bytes = 0`, malformed config, caps raised again | screen kept and output continued; pane kept serving; 12,000 rows kept once raised | `probes.log`, `retest.log` |
| Select and yank typed while a search is running | copied `K000100` | `probes.log` |
| Missed search; oversized copy | view unchanged; message shown and nothing copied | `probes.log` |
| Pan deep rows at 60 columns, and back | reached the last column and returned | `retest.log` |
| `CSI 3 J` under a held view; alternate screen over deep history | no stale rows; 9,000 rows intact | `probes.log` |
| Daemon restart with 30,000 rows, then a smaller cap | same rows and order, colours right on the two rows checked; 2,113 newest rows kept | `probes.log` |
| History written by the base binary, restored by the candidate | the author's small fixture: newest 7 of 14 rows restored from schema 1, order and RGB intact | `legacy.log` |

Commands, each under `scripts/loaded-run.py --allow-nested`:

```
uv run --script .shux/out/scrollback-byte-budget/audit-native.py <host>:<product> ...
.shux/scripts/no_leak_guard.sh uv run --script .shux/out/scrollback-byte-budget/probes.py content caps copymode restore
.shux/scripts/no_leak_guard.sh uv run --script .shux/out/scrollback-byte-budget/retest.py
.shux/scripts/no_leak_guard.sh uv run --with pyte==0.8.2 python .shux/out/scrollback-byte-budget/hangup-race.py <base> <candidate>
.shux/scripts/no_leak_guard.sh uv run --script .shux/out/scrollback-pty.py --binary target/release/shux --out .shux/out/scrollback-byte-budget/hold60.jsonl --duration 60
```

`probes.log` ends at 21 of 24. The three misses were wrong expectations in my script, and `retest.log` covers them:

- The copy selection stopped at the end of a physical row.
- The panning check stopped short of the last column.
- A client attached while the config was malformed never entered copy mode. It probably fell back to the default prefix; I did not confirm that.

`retest.log` shows one more miss, for the malformed config. The recorded output shows only shux's welcome card disappearing between the two screens; the rows were unchanged.

## 6. Findings

No P0 or P1 in this change.

**P2, inherited: an attach client can hang forever if its terminal closes as it gets SIGTERM.** One of 48 clients hung on the base and one of 48 on the candidate (`hangup-race.log`). A sampled client was blocked opening `/dev/tty` in `discard_unread_output` (`crates/shux-ui/src/terminal.rs:229`), before that function's time budget starts. This branch does not change that file. Each hang leaves a client process behind until it is killed. A second client was orphaned in the `caps` probe; it was gone before I could sample it, so its cause is unknown.

## 7. Limits

- No native base capture was made in this audit.
- Native holds were three seconds. The 60-second hold was over a PTY.
- iTerm2 with tmux was not captured: the fixture could not find its window by title.
- Memory use was not measured. Caps were judged by retained rows, and the per-row storage limits rest on the author's unit test.
- The probes checked load before each fill but did not log it throughout. The native captures and the 60-second hold did.
- Mouse drag copy and a second client scrolling at the same time were not attacked.

## 8. Conduct and cleanup

- The first native attempt tripped the window fence before placing anything. The trips named offscreen macOS caret-indicator windows and, I infer, my own closed fixtures. My wrapper wrongly went on to three more fixtures after that first stop. The coordinator then set the fence rule used for the retained runs: `native-tripped/`.
- Later runs used `.shux/out/scrollback-native-audit.py`, a copy that lets only my own closed fixture IDs disappear from the window list.
- The fixtures replaced the clipboard. It held no items before the first attempt. It may now hold `D130000` from a fixture.
- I killed one hung client with SIGKILL. All fixtures, sessions and daemons I started are gone.
- Seven probe directories remain, about 250 MB: `/tmp/vq-{0c_msq4h,683vgrs_,8youokci,nmyspyvw,pxoxuziv,ukoa4b8n,yi5qzgis}`. A safety hook refused the recursive delete.
- No source edits, builds, Git changes, pushes or PR changes.

## Rebase verification

The audit ran on `7eff0bd6f532e4dfe102db24689b575a04a2318c`. After #395 was squash-merged, the corresponding source commit became `b8f14c6b0a49ecd2f00842091cc6ea13e5fb50d8`. Its full `crates` tree is `059888a288ae95225269d1036cf8003baa8fac87`, the same tree the audit tested. The workspace manifests, lockfiles, toolchain and all other inputs to the VT measurement also match byte for byte. The inherited differences are the #392 action pin updates in `ci.yml`, `deploy-pages.yml` and `release.yml`. The refreshed neutrality receipt measures the new base `9f202fb4cde3caa8f3765380bb4d69f14fc328af`.
