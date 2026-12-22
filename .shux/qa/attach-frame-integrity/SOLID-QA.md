VERDICT: PASS

I found no P0 or P1 in the audited VT and composed-cell surface. I reproduced one P2 regression in copy mode. The iTerm2 row join in #394 is still unresolved, and this headless audit neither clears nor confirms it.

## 1. Change under audit
- **Issue and branch:** #389, `fix/attach-frame-integrity`.
- **Base:** `82352bb1132838950ec821d1823d9e981ed98ee0`
- **`commit_under_audit`:** `d1c485a0edcaa611c0734525079b6724f031a2a2`
- **Binary:** `shux-iterm-canvas-edge`, built from `6a469f4`. Its SHA256 matches the assigned `5aeaf9ea…bf8dc`.
- **Source since that build:** I checked the diff. It only names a test-only one-hour tick (`#[cfg(test)]`), so the product code is the same.
- **Base binary for A/B:** `shux-main-82352bb-release`. I took its identity from the filename.

## 2. Neutrality (cited, not re-run)
`.shux/qa/attach-frame-integrity/neutrality.json` has `status: pass`, with the base and head above. No layer lists a failure.

| Layer | Entries in report |
|---|---|
| corpus-goldens | 19 |
| corpus-ab | 19 |
| live-ab | 15 |
| colour-probe | 9 |
| leaks | 2 |
| fuzz | 1 |

The pregate log passes: "5 VT path(s) touched; evidence conforming".

## 3. New surface
1. **Column reflow** (`grid.rs`): reuses unwrapped history rows and tracks positions only where needed.
2. **Reflow anchors** (`grid.rs`, `lib.rs`): hold a copy view on its rows through resize, eviction and a synchronized-output freeze.
3. **Alternate-screen resize:** clips at the bottom and never moves rows into history.
4. **Frame composition** (`compositor.rs`, `buffer.rs`): overlays are drawn into the retained grid, with one synchronized update per frame and the hidden cursor parked at 0,0.
5. **iTerm2 path:** omits the right border, carries fill to the edge, repaints fully on multi-row changes, and erases below before drawing the footer.
6. **Blank cells:** sent as erases instead of spaces.
7. **Pending pane size** (`viewport.rs`): size chrome is held back while a resize settles.

## 4. Attacks
**Method:** I ran real isolated daemons and real attach clients under a PTY, replayed through pyte. "Match" means the incrementally updated screen equals a fresh client's full paint in character, background, reverse, underline and visible foreground. The status row is excluded.

| Attack | Result |
|---|---|
| Reflow, base vs head: 7 seeds of wide, emoji, coloured and erased rows over 7–8 random sizes | Captures and styled history rows identical; final snapshot PNG also identical on seeds 1–3 |
| Same with 12,000 lines, over the history cap | Identical: 5,005 styled rows, 0 differ |
| Colour probe through 4 resizes; split; zoom and unzoom; help open and close | Match |
| Alternate screen: overwritten wide-glyph halves, ECH, reverse, hidden cursor | Match; cursor at 0,0 and hidden |
| Static alternate-screen app shrunk and regrown, then exited | Match; primary history returns |
| Alternate screen left and re-entered across a resize | Match |
| Copy view at R039 through 5 resizes, once with output finishing afterwards and 10 resizes with output live | Top row stayed R039 every time |
| Copy view's rows evicted by 70,000 lines, then resized | Moves to retained rows; match after exit |
| Copy mode opened during a synchronized-output freeze, then resized | Top stayed R037 before, during and after |
| Host sizes 1×1, 2×2, 3×3, 4×2, 2×40, 200×1, 5×4, 12×5 | No crash; match after regrowing |
| Config: default, `border_style = "none"`, malformed, hot reload to ascii | Match |
| Two clients with different sizes and identities; pane pinned at 40×10 | Match |
| Pane kill; daemon stop and restart | Match |
| nvim and htop in a split through a 20-step drag | Match; I inspected the window PNG and it is legible and coloured |
| `pane capture` vs attached rows, primary and alternate | Same row labels |
| Idle attach for 2.5 s | 0 bytes |

- **Synchronized updates:** there were no malformed delimiters. No bytes fell outside an update after the first frame in any head run that reported the count.
- **Identities:** the copy and tiny-size attacks ran as both iTerm2 and Ghostty. The other single-client attacks ran as iTerm2 only.
- **Mismatches I explained:** four early comparisons differed because of my probe: the welcome card, a wrong prefix key, a flood still running, and a comparison client with the wrong identity. Each was clean on a corrected rerun.

## 5. Findings
**P0 / P1:** none.

**P2, regression: growing the window in copy mode at the bottom leaves blank rows while history is available.**
- **Reproduce:**
  1. Attach at 100×20 to a pane that has printed 90 rows.
  2. Press `C-Space [`.
  3. Grow the host to 100×34.
- **Head:** the view stays at R075–R090 with 13 blank rows below the prompt. Going from 30 to 45 rows leaves 14, under both iTerm2 and Ghostty identities.
- **Base:** the same steps fill the pane with R061–R090.
- **Impact:** no content is lost. `k` does not fix it, but Page Up does.
- **Likely cause:** `CopyModeState::reshape` (`crates/shux-ui/src/copy_mode.rs:325`) restores the anchored top without limiting it to `max_top`, as the scroll paths do.
- **Where to record it:** it is not in #394, so it belongs in the PR's "Found, not fixed" list if you don't fix it.

**P3:** none new. The cosmetic items in the native recheck and #394 stand as written.

## 6. Unreached items and residual risk
- **iTerm2 row join (#394):** pyte does not reproduce iTerm2's native reflow. It still needs the bare-iTerm2 replay with zero writes. This PASS does not satisfy #389's native-terminal criteria.
- **Kitty images:** I did not attack re-placement after resize. I rely on the repo's tests and the native Ghostty clips.
- **Config:** I did not re-run `shux config init` or feature-maxed. Existing artifacts cover them at `adf8527`, an earlier commit.
- **Not driven:** the web preview, mouse selection during resize, lazygit, btop, vicaya and vivecaka. Neutrality covers the last four by corpus replay.
- **Fuzzing:** I ran no longer fuzz. The audited VT files add no parser code.

## 7. Cleanup
- **Processes:** every daemon and client I started is gone. I did not touch the default daemon.
- **Repository:** no tracked file changed, and I wrote nothing under `.shux/qa/`. The manifest names `SOLID-QA.md`, which still has to be created from this report.
- **Left behind:** scratch logs and probe directories remain in `/tmp`, as `/tmp/vq389*` (40 entries) and six directories: `/tmp/r384vgzjl`, `r3dzo4pa2`, `rbmkn68dt`, `reeohwpjs`, `rfek9jrtb`, `rva1tthlj`. A guard hook refused my script's recursive delete, so I left them. They are safe to remove.
- **Evidence paths:** logs are `/tmp/vq389-[1-5].log`, `/tmp/vq389-c[1-8].log` and `/tmp/vq389-d*.log`. The P2 is in `-c1` (head) and `-c2` (base). The first attach run and reflow seeds 1–3 printed to this session only.
