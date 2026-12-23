VERDICT: PASS

The second delta re-audit found no P0, P1 or P2. The change does what it says, and nothing that reached a program untouched before is changed now. One P3 is new to this report (N6), but not to this change. This one report covers both the VT and the TUI gate. Earlier audits are kept below, newest first.

**Before merge:** the `neutrality.json` I read is for `cd848d97`, before the rebase. The rebase brought in #418, which changes `compositor.rs`, so the author's new run on this HEAD has to pass.

# Second delta re-audit

## E1. Change under audit

- **`commit_under_audit`:** `07752af3a8e5fd1ddc5b56ec8f56d91decfeacb2` (HEAD), as `git diff 0d4eb01..HEAD`: `07752af` in `is_typed_in`, and `1a997bf`, which only changes a test and which I read but did not run.
- **Binary:** a copy of `target/debug/shux` 0.76.3, not rebuilt. Compared with the build of the last audit (`9c64c4c`) and with v0.76.2.
- **Method:** the compiled kitty and Ghostty encoders and the four typists of the first delta (D2 below), through a real attach. Independent sweeps ran at the same time.
- **Time:** about 13 minutes.

## E2. Default leader

16 program modes, with the terminal in the modes the program asked for. 1,199,484 keys sent, 1,720,332 compared.

| Build | Keys changed on the way to the program |
|---|---|
| `9c64c4c` | 6,552 |
| HEAD | 1,752 |

- **Changed now but not before:** 0. The 1,752 are all among the 6,552, with the same bytes.
- **Against v0.76.2, which I asked for each of the 1,752:** 1,312 are the same, 240 keep an Alt that v0.76.2 dropped, and 200 are Alt+Shift+letter with Caps Lock in kitty on Linux, where v0.76.2 sent the small letter. None is worse.
- **The author's 1,304:** confirmed for the 12 modes of the first delta without Ctrl+Space. It splits into 952 the same, 192 that keep Alt, and 160 with Caps Lock. One correction: only 120 of the 160 arrive as a capital. The other 40 are over modifyOtherKeys 2 and arrive as `ESC[27;4;65~`, the form that program asked for.
- **Less certain:** 1,072 of the 1,752 (760 of the 1,304) are Shift rows in Ghostty on Linux. They depend on my reading of GTK and may not happen in Ghostty. They match v0.76.2 either way.
- **Left out of the sweep:** 3,060 key events that are the leader, or could be taken for it. I tried the main ones live: Ctrl+2, Ctrl+Shift+2 and the keypad 2 arm the leader or arrive exactly as a bare terminal sends them.

## E3. Leader `ctrl-;` and the binding

3,067,272 compared in 16 modes. Every byte is the same as on `9c64c4c`, so this change does not reach these keys, over modifyOtherKeys 2 or anything else. Live, over a program that asked for nothing, Ctrl-\, Ctrl-], Ctrl-_, Ctrl-^ and Ctrl-@ arrive as `1c`, `1d`, `1f`, `1e` and `00`, in kitty and in Ghostty.

## E4. Focus switches with a key in flight

The leader, `o`, the key and a letter were sent in one write, from a kitty 1 or kitty 31 pane to a program that asked for nothing, for ten keys and all four typists (`flight.py`).

| Key | Default leader | `ctrl-;` leader |
|---|---|---|
| Ctrl-C, Ctrl-D, Ctrl-Z | control byte | control byte |
| Ctrl-\, Ctrl-4, Ctrl-] and Ctrl-/ | escape sequence, as decided | control byte |
| Ctrl-Shift-6 | escape sequence from kitty 1, `1e` from kitty 31 | `1e` |
| Ctrl-C on a Russian layout | `ESC[1089;5u` from kitty 1 (N6), `03` from kitty 31 | `03` |

All 160 keys arrived once, in the right pane, with the letter after them.

## E5. Findings

- **N5:** fixed for the keypad chords and for Cmd+Ctrl with a digit or symbol. What remains is decided: Cmd+Ctrl with a letter or Space in Ghostty is still rewritten, and so is Alt+Shift+letter with Caps Lock in kitty on Linux. Both as in E2.
- **N6 (P3, not from this change): a late Ctrl-C on a Cyrillic layout can miss the shell.** With the default leader, leave a kitty 1 program and press Ctrl+C before the terminal has switched modes. The shell reads `ESC[1089;5u`. In that mode the terminal does not name the US key, so shux cannot tell it is Ctrl-C. It is the same on `9c64c4c`. A second press works. The PR's list of keys that can arrive as a sequence should include it. Reproduce with `flight.py`.
- **N1 to N4:** decided, unchanged.

## E6. Unreached

- Late keys with the default leader over programs with a protocol. I repeated only the switch to a program that asked for nothing.
- Everything listed in D6.

## E7. Cleanup

All nine daemons printed `gone`, and none of their pids is alive. There are no pidfiles or sockets under my runtime directory and no process matches it. Everything ran under `no_leak_guard.sh`.

---

# First delta re-audit, at `9c64c4c`: PASS

F1 is fixed. I compared about 4.4 million keys, typed by kitty's and Ghostty's own compiled encoders through a real attach, and found no P0 or P1 in the new translation. There is one P2 and four P3s.

## D1. Change under audit

- **Issue and branch:** #410, PR 2, `feat/keys-pass-through`.
- **`commit_under_audit`:** `9c64c4ca7b832bc3d25e5516e5a5c6e3ed5d2bd0` (HEAD), as `git diff 4412f0c..HEAD` plus F1 to F4.
- **Binary:** a copy of `target/debug/shux`, not rebuilt. Compared with the v0.76.2 release binary.
- **Time:** about 19 minutes.
- **Not repeated:** the diff changes only `crates/shux-ui/src/keyboard.rs`, tests and docs, so the kept results for mode tracking, restore on exit, long pastes, mixed versions and pixels still hold.
- **Neutrality:** cited, not re-run: `pass`, base `caf9425e`, head `cd848d97`. No path in `VT_PATHS` changed since.

## D2. Where the expected bytes come from

They come from the terminals' own code, not from `tests/terminal_model` or `wanted()`.

- **kitty `95e51d83`:** `key_encoding.c` compiled unchanged, with stub headers, a small UTF-8 codec, and `is_modifier_key` copied from `keys.c`.
- **Ghostty `d8983371`:** `key_encode.zig`, `key.zig`, `key_mods.zig`, `function_keys.zig` and `kitty.zig` compiled with the win32 and imgui code stubbed out. Option acts as Alt. A second build turns the macOS conditions off, for Linux.
- **By hand:** the events fed to them (text, shifted key, US key, consumed modifiers). I wrote these from `k_cocoa_window.m`, `k_xkb_glfw.c`, and Ghostty's `NSEvent+Extension.swift` and GTK `surface.zig` (both from its main branch). They are the part most likely to be wrong.

So there are four typists: kitty and Ghostty, each as on macOS and on Linux. Each key is typed in the modes shux has set, goes through a real attach, and is compared with what the same encoder types in the modes the program asked for.

## D3. The sweep

136 keys (US, Russian, Greek, German, F1 to F25, Print, Pause, Menu, keypad, media and modifier keys), every combination of Shift, Alt, Ctrl and Super with Caps Lock, Num Lock, both or neither, some Hyper and Meta in kitty, and press, repeat and release. 16 program modes with the binding, 12 without.

| Run | Keys sent | Compared | Differ from the bare terminal |
|---|---|---|---|
| Leader `ctrl-;` and binding `ctrl-shift-enter`; terminal ahead by flags 5 and 7 (`sweep.py bind`) | 2,484,272 | 3,067,272 | 306,852 |
| Default leader; terminal in the modes asked for, and still in flags 7 (`sweep.py plain`) | 1,934,968 | 2,396,784 | 127,745 |

"Compared" also counts keys the terminal does not type at all.

- **kitty on macOS, with the binding:** no difference in any mode except modifyOtherKeys 2, where the program reads the form it asked for. kitty on Linux adds only Alt+Shift+letter with Caps Lock on.
- **Ghostty, with the binding:** no difference on macOS for kitty 1, 3, 5 and 8. Elsewhere 231,376 of 236,788 differences are the exact bytes kitty types, as `wanted()` says. The other 5,412 are Menu (N3 below), the keypad comma, and letters with Shift and Caps Lock on Linux.
- **Control bytes:** Ctrl-C on a Cyrillic layout reaches a shell as `0x03`. On v0.76.2 it types `с`.
- **Releases nobody asked for:** one case. With the default leader, over a program that asked for kitty 2 alone, a keypad Enter release typed just after the leader goes up gets through.
- **Against v0.76.2 with the same binding:** 12,496 keys were wrong in kitty over a program that asked for nothing. Now none are.

## D4. Live attacks

| Attack | Script | Result |
|---|---|---|
| F1: vim with `TERM=xterm-256color`, tmux with `extended-keys on`, and `sh`, in all four typists, against v0.76.2 | `live.py f1` | The binding fires, the leader arms and `c` opens a window, 12 of 12. Outer modes are kitty 5, modifyOtherKeys 2 |
| Leader and binding with Caps Lock, Num Lock, both; keypad Enter; German `;` | `live.py layout` | All fire |
| Leader let go before the key, after it, and held with repeats, over none, kitty 31 and modifyOtherKeys 2 | `held.py` | Same as v0.76.2, nothing leaks |
| Keys typed right after the leader is cancelled, over six modes | `live.py leader` | Correct. With the default leader, modes and bytes are the bare terminal's |
| 30 focus switches for each pair of: a program that asked for nothing, as a shell does; kitty 1; modifyOtherKeys 2. Keys in flight on both sides | `live.py focus`, `focus3.py` | 60 of 60 per pane in all four typists. Only the forms already decided differ, in the modifyOtherKeys 2 pane |
| Hot reload while attached: add the binding, break the file, remove it, add `ctrl-i`, remove it, over three modes | `live.py reload` | Modes and bindings follow at once; a broken file keeps the old keys |
| vim, vim as xterm, Neovim, less, htop, Claude Code 2.1.357, kitty and Ghostty on macOS | `progs.py` | Binding, leader, Ctrl+H, Ctrl+Shift+H in Neovim, Shift+Enter in Claude Code, keypad, Caps Lock, function keys and arrows work; detach restores the terminal |

I opened both Claude Code snapshots at full size. Shift+Enter made a second line, and Caps Lock and Backspace worked.

## D5. Findings

Scripts are in `.shux/out/keys-pass-through/qa2/` (gitignored). They expect to run from `/tmp/kqhs`, as `/tmp/kqhs/go.sh <script>`.

### F1: fixed

It no longer reproduces in vim or tmux, in either terminal. F2, F3 and F4 are unchanged and listed in the PR.

### N1 (P2): in kitty, such a leader stops Ctrl-C on a Cyrillic or Greek layout in vim and tmux

The program must have asked for modifyOtherKeys 2 only. The key arrives as `ESC[27;5;1089~`, and vim and tmux type `с`. Bare kitty sends `0x03`. The same goes for every Ctrl+letter.

Reproduce with `/tmp/kqhs/go.sh cyr.py`, or in kitty: set `prefix = "ctrl-;"`, run `env TERM=xterm-256color vim --clean` in a pane, press `i`, switch to a Russian layout and press Ctrl+C. Insert mode stays on and `с` is typed.

| Terminal and leader | vim, tmux |
|---|---|
| kitty, default leader | works |
| kitty, `ctrl-;`, this PR | types `с` |
| kitty, `ctrl-;`, v0.76.2 | types `с` |
| Ghostty, either leader, this PR | types `с`, as Ghostty does by itself |

- **Why not P1:** it is not a regression, bare Ghostty does the same, and it needs a non-default leader. Claude Code and shells are not affected.
- **Likely fix, not tried:** in `Sequence::modified`, use the US key for Ctrl with a character outside ASCII when the terminal named one.

### N2 (P3): stray keys type garbage at a shell prompt in Ghostty with such a leader

Cmd+J leaves `06;9u` and Print leaves `7361u` in zsh (`progs.py`). Bare Ghostty types nothing for them; bare kitty types the same sequence. v0.76.2 types `j` for Cmd+J and nothing for Print. F13 to F25 also arrive in kitty's form, which few programs read, but v0.76.2 dropped them. `wanted()` names both.

### N3 (P3): Menu does nothing in Ghostty with such a leader

Ghostty has no form for Menu once any kitty flag is on, so shux receives nothing. v0.76.2 lost it too. The PR does not say so. Scroll Lock is lost in the same way over programs that asked for kitty 2, 4, 6 or 16 without 1.

### N4 (P3): in kitty, Alt or Ctrl with a keypad digit loses the modifier over modifyOtherKeys 2

With such a leader, Alt+keypad 0 arrives as `0`. Bare kitty and v0.76.2 send `ESC 0`. shux copies Ghostty here.

### N5 (P3, mostly fixed at `07752af`, see E5): with the default leader, a few keys are not passed untouched

872,552 keys were sent in exactly the modes asked for, and 5,304 changed (`ADD=0 /tmp/kqhs/go.sh sweep.py plain kitty,kitty-mac,ghostty,ghostty-gtk`):

- kitty: Ctrl+Shift+keypad 0 types `)`, where bare kitty sends `ESC[48;6u`. The same for Alt+Shift, and for Alt+Shift+letter with Caps Lock on Linux.
- Ghostty: Cmd+Ctrl+C sends `0x03`, where bare Ghostty sends `ESC[99;5u`. The same for other Cmd+Ctrl keys.
- Ghostty on Linux: Shift+letter with Caps Lock types the letter instead of `ESC[97;66u`. This may be my model of GTK rather than Ghostty.

These bytes are also what a late key from another pane looks like, so shux cannot tell them apart.

### Note

`ctrl-;` does not arm on the Russian or German key in the same place (Ctrl+ж, Ctrl+ö), and `;` goes to the program, as in a bare terminal. I did not check this on v0.76.2.

## D6. Unreached and residual risk

- Real kitty and Ghostty windows. Their encoders ran; their keyboard handling did not.
- Input methods, dead keys, and Option typing characters instead of acting as Alt.
- US letters other than `a c h i j m o z`, and the digit 7. They take the same code path.
- Keys that would trigger shux were left out of the sweep and tried live: Ctrl with `;`, Ctrl+Shift+Enter, and Ctrl+Space for the default leader. Ctrl+2 with the default leader was not tried.
- lazygit, btop, `vicaya` and `vivecaka` with such a binding.
- Restoring the terminal after a client panic, and longer fuzzing of `attach_keys`, as before.

## D7. Cleanup

Every daemon printed `gone` with nothing left over. At the end there were no pidfiles or sockets under my runtime directory, no process matched it, and none of the recorded daemon pids was alive. Every script ran under `no_leak_guard.sh`. The user's own daemon and config were not touched.

## D8. Before merge

`evidence-manifest.json` still names `cd848d9` as `commit_under_audit`. Set it to `9c64c4c`, or to the rebased commit once `make vt-neutrality` has run again.

---

# First audit, at `4412f0c`: FAIL

One P1. In kitty, a leader or binding on a key that plain terminals run together goes dead over a program that asked only for modifyOtherKeys 2. The key is typed into the program instead. It works on main. Everything else I attacked held, and nothing leaked. **The delta re-audit above finds this fixed.**

## 1. Change under audit

- **Issue and branch:** #410, PR 2, `feat/keys-pass-through`.
- **`commit_under_audit`:** `4412f0c97190b1a17c59c4520ed1518f8e2d471a` (HEAD). The code last changed in `cd848d9`.
- **Binary:** `target/debug/shux` 0.76.2, not rebuilt. Compared with the v0.76.2 release binary ("main" below).
- **Time:** about 18 minutes.

## 2. Neutrality

Cited from `neutrality.json`, not re-run: status **pass**, base `caf9425e`, head `cd848d97`, not dirty, 54 metrics.

| Layer | Cases | Failed |
|---|---|---|
| colour-probe | 9 | 0 |
| corpus-ab | 19 | 0 |
| corpus-goldens | 19 | 0 |
| live-ab | 15 | 0 |
| fuzz (15 s) | 1 | 0 |
| leaks | 2 | 0 |

The brief says `make check-vt-qa-pregate` passed. I did not see its output.

## 3. New surface

- The client's own tokenizer, which forwards raw keys.
- Kitty flags and modifyOtherKeys kept per pane, with replies to queries.
- The outer terminal kept in the focused pane's modes and restored on exit.
- `for_pane` rewriting of keys typed for other modes.
- Widened modes for a user binding or a held leader.
- Overlays and the close prompt reading kitty-form keys.
- The new `keys` field between client and daemon.
- An unmarked paste now sends Return for a newline.

## 4. Method

A PTY script plays the terminal. It tracks the modes shux sends and types each key as kitty would in those modes. Panes run a byte recorder or real programs. Scripts are in `.shux/out/keys-pass-through/qa/` (gitignored) and run as `/tmp/kqg/go.sh <script>`, which wraps them in `no_leak_guard.sh`. No real terminal window was opened, so "in kitty" means this model.

## 5. VT attacks

| Attack | Script | Result |
|---|---|---|
| Push, pop, set, or, and-not; over-large flags; bad `how`; huge pop; 40 pushes and pops; junk parameters | `s10.py` | Correct flags and replies |
| Aborted push, sequence split across writes, inside synchronized output, full reset, soft reset | `s10.py` | Correct |
| Main and alternate screen stacks; enter, exit, re-enter | `s10.py` | Kept apart |
| modifyOtherKeys 0, 1, 2, invalid level, other resources, queries | `s10.py` | Correct |
| Two clients of different sizes, resize, one leaves | `s10.py` | Both follow the pane; the one that stays keeps its modes |
| Modes after detach, session kill, SIGTERM, SIGHUP, SIGINT, daemon stop, daemon `kill -9`, and the attention screen, starting from kitty flags 0 and 5 | `s2.py` | Kitty flags, cursor keys and keypad restored (F3 covers modifyOtherKeys) |
| Program killed with `kill -9`, directly in a pane and under a shell, then detach | `s2b.py`, `s4.py` | Restored |

`s1.py` and `s2.py` print FAIL lines that are not defects. shux turns autowrap on at exit, which is the terminal default, and the script counted that as a change. `s1.py` also sends a stray release of `k` and a bare Shift, which programs that asked for them correctly received.

## 6. TUI attacks

| Attack | Script | Result |
|---|---|---|
| Close prompt: 46 kinds of key over programs that asked for nothing, kitty 1, 3 and 31, and modifyOtherKeys 2 | `s1.py` | Every one cancels and no press reaches the program (F4 covers some releases) |
| Close prompt: bare Shift, a release, a pasted `y`, then `y` or `Y` | `s1.py` | The first two leave it up, the paste cancels, `y` and `Y` close |
| 24 focus switches with 120 keys in flight, five pairs of panes | `s3.py` | None lost, doubled or misdelivered. One FAIL line is the script not parsing `ESC[27;..~`; the start of the raw log was checked by eye |
| Leader held for 40 repeats, tapped twice, tapped twice in one read, over four modes | `s4.py` | Nothing leaks; two taps send one leader |
| Lock mode and F12 | `s4.py` | Byte for byte, unlocks |
| Help, copy mode with search, attention screen, over four modes | `s4.py` | No leak while open (see the notes) |
| Ctrl+Shift+Enter binding | `s4.py`, `s5.py`, `s11.py` | Fires over a shell, kitty programs and Neovim. **Fails over modifyOtherKeys 2 (F1)** |
| `--read-only`, `--plain`, both | `s6.py` | The pane never sets the modes (F2 covers the leader) |
| v0.76.2 client on this daemon, and this client on a v0.76.2 daemon | `s6.py` | Keys, paste, prompt and detach work |
| Config: `init`, full, malformed TOML, bad key name, empty, full again, all hot-reloaded while attached; reload with the leader held | `s6c.py`, `s9.py` | Applied live; a bad file keeps the old keys |
| 320 kB paste into a program that stopped reading, then Ctrl-C, Ctrl-\ or Ctrl-Z as a byte and as `ESC[..;5u`, leader up and down, with and without a binding | `s7.py` | Interrupted in 11 to 16 ms, paste dropped, next text whole |
| The same with modifyOtherKeys 2 and the leader down, or in a kitty-mode program | `s7.py` | Waits its turn. For such a program it is an escape sequence |
| vim, Neovim, less, htop, btop, lazygit | `s8.py` | Keys work and detach restores; Ctrl+Shift+H differs from Ctrl+H in vim and Neovim |
| Claude Code 2.1.357, throwaway config | `s10.py` | Shift+Enter adds a line; on main it sends the message |

## 7. Findings

### F1 (P1, fixed at `9c64c4c`): a leader or binding goes dead over a modifyOtherKeys 2 program in kitty

`KeyEncoding::ambiguous()` in `crates/shux-ui/src/keyboard.rs` treats modifyOtherKeys 2 as enough to tell keys apart, so shux does not turn on the kitty protocol. kitty ignores modifyOtherKeys and types the plain byte.

Reproduce with `/tmp/kqg/go.sh s11.py`, or by hand in kitty:

1. Set `[keys] prefix = "ctrl-;"` and `[keybindings] "ctrl-shift-enter" = "new-window"`.
2. Run `shux session create v -d -- env TERM=xterm-256color vim --clean`, then attach.
3. Press Ctrl+; and then Ctrl+Shift+Enter.

| Program | Build | Outer kitty flags, modifyOtherKeys | Ctrl+Shift+Enter | Ctrl+; |
|---|---|---|---|---|
| vim | main | 3, 0 | opens a window | arms the leader |
| vim | this PR | 0, 2 | types Return | types `;` |
| tmux with `extended-keys on` | main | 3, 0 | opens a window | arms the leader |
| tmux with `extended-keys on` | this PR | 0, 2 | types Return | types `;` |

- **Why P1:** it is a regression with stock vim. The user loses the leader in that pane and the key goes into the program. It also contradicts the PR ("works in every pane") and `docs/configuration.md`, which names kitty as supported.
- **Who is not affected:** the default leader, terminals that honour modifyOtherKeys (sending `ESC[27;6;13~` fires the binding), and vim in a default pane, where `TERM` is `tmux-256color`.
- **Why the tests missed it:** `attach_key_matrix.rs` leaves the bound key out of its rows and never checks that it fires.
- **Likely fix, not tried:** widen whenever the program's kitty flags are 0. `for_pane` already turns widened keys into `ESC[27;..~` for such a program. In kitty that program would then read the form it asked for, not what bare kitty types, so the matrix needs a matching exception.
- **Not checked:** real kitty. That it ignores modifyOtherKeys comes from the author's terminal model and my own knowledge of its source.

### F2 (P3): holding the leader changes the modes of a read-only or plain attach

The outer kitty flags go 0, 7, 0 while the leader is down, in `s6.py`. The brief says they never change. The pane's program has no part in it, and detach restores them.

### F3 (P3): modifyOtherKeys is reset on exit, not restored

A terminal at level 2 before the attach is at 0 afterwards (`s2.py`, start `(0, 2)`). Main never touched it. Shells normally turn it off before running a command.

### F4 (P3): some releases reach the program after a key cancels the close prompt

Menu, volume, play/pause, Print, keypad Begin, and any key with Hyper or Meta. The PR lists this for keys such as Menu and volume up.

### Notes, the same on main

- Up and F5 close the help screen, because their sequences contain ESC.
- The `[copy mode]` label stays for about 1.6 s after `q`. On this branch a key typed in that time goes to the pane; I did not check that part on main.

## 8. Unreached and residual risk

- Restoring the terminal after a client panic. I had no way to cause one from outside.
- Real Ghostty and kitty. The PR also leaves the live Ghostty checks for later.
- Snapshots. I produced no PNGs and rely on the neutrality run for pixels.
- `vicaya`, `vivecaka` and the web preview.
- Longer fuzzing of `attach_keys`.

## 9. Cleanup

Every script stopped its own daemon. Two runs ended early, one hung and one timed out, and I stopped those two daemons through their own runtime directories. At the end no process matched my runtime directories, no pidfile was left in them, and none of the daemon pids was running shux. The user's own daemon and config were not touched.

## 10. For the re-audit

`evidence-manifest.json` still names `cd848d9` as `commit_under_audit`. Set it to the re-audited commit.
