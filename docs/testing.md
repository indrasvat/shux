# Testing gates and de-flake evidence

[Writing shux tests](../.claude/rules/testing.md) defines the authoring rules.

## The helpers: `shux-testkit`

Add `shux-testkit = { path = "../shux-testkit" }` to the crate's
`[dev-dependencies]`.

| Helper | Use |
|---|---|
| `wait_until(what, \|\| cond)` | Wait for a condition; panics naming `what` after `BUDGET` (30s). |
| `wait_for(what, \|\| Option<T>)` | Same, returning the value the probe found. |
| `poll(budget, probe)` / `poll_until(budget, cond)` | Returns `None`/`false` on timeout, for a caller that must clean up first. |
| `Deadline::start()` + `deadline.run(fut).await` | Read a stream (attach frames, events) until the item you want: one `BUDGET` bounds every read, and each read ends as soon as its item arrives. Scan each item once, not the whole buffer per item. |
| `*_async` variants | In async tests. They yield between probes, so they are safe on a current-thread runtime whose other tasks make the condition true. Never block an async test with a sync helper. Their poll interval is a tokio sleep, so under a paused clock that is held (auto-advance off) they never wake: wait on the blocking pool with a sync helper instead. |

Probes start at a 1 ms interval and back off to 25 ms, so a fast machine
finishes as soon as the condition holds.

## When a sleep is the subject

Some code legitimately sleeps (a backoff, a pacing interval, a grace period),
and a few tests pace *input* to a pane on purpose. Those say why, on the
statement:

```rust
#[expect(clippy::disallowed_methods, reason = "paces input; never synchronises on output")]
std::thread::sleep(Duration::from_millis(100));
```

`expect`, not `allow`: it fails the build once the sleep is gone, so stale
exemptions cannot accumulate. A sleep that must stay **shorter** than some
deadline for the test to pass is never acceptable; only sleeping **past** a
deadline is ordered by the monotonic clock.

## Enforcement

- `make test-shux-leak-guard` exercises the run identity used by guarded targets such as
  `make test` and `make test-stress`. A run gets a private directory and its daemons
  record any writes to the caller's default state directory in that run's journal.
  The guard checks that journal and cleans up processes that carry the run's identity.
  Test panes inherit an empty, read-only marker so protected programs and their
  descendants can still be attributed when the OS hides their environment.
- `clippy.toml` disallows `std::thread::sleep`, `tokio::time::sleep`,
  `tokio::time::sleep_until` and the `nix`/`libc` sleeps everywhere. `make clippy` (CI's Clippy step) pins
  `CLIPPY_CONF_DIR` to the root: clippy reads the nearest `clippy.toml` and
  does not merge, so a crate-local one would drop the ban. `make check-darwin`
  runs the same lints over macOS-only code.
- `scripts/check-test-sleeps.sh` flags a raw sleep in `crates/*/tests/`, and
  any attribute or Cargo.toml lint entry that waives `clippy::disallowed_methods`
  or a group holding it (`warnings` included), except an `expect` on a
  statement or fn, anywhere in `crates/` or a `Cargo.toml`. It is textual: a waiver built by a macro, or a
  sleep reached through an alias, gets past it and not past clippy.
  `.claude/settings.json` runs it after every edit, so an agent hears
  about it at write time; `make check-test-sleeps` runs its self-test and scans
  the tree, in `make check` and in CI.

- `scripts/check-test-timing.sh` runs the ast-grep rules in `lint/ast-grep/`
  over test code: `crates/*/tests/`, the test-only files in `src/` (those a
  parent declares under a `cfg` naming `test`, found by
  `scripts/test-only-files.sh`; the rules list them, and the scan fails if
  the list drifts), and every item under `cfg(test)`, `cfg(all(test, …))` or
  `cfg(any(test, …))`. They ban the sleeps in disguise that clippy cannot scope
  to tests, because production code uses the same calls legitimately:

  | Rule | Flags |
  |---|---|
  | `test-wall-clock` | arithmetic, a comparison or a duration on a clock read (`Instant::now() + D`, `now - t0`, `now.checked_add`), directly or through the `let` holding it, and any `.elapsed()` |
  | `test-wall-clock-assert` | an assertion comparing a measured duration (`waited_ms`, `elapsed`, `total_time_us`) or a clock read to a bound |
  | `test-timed-wait` | `recv_timeout`, `park_timeout`, `wait_timeout` whose duration argument is not `BUDGET` |
  | `test-absence-by-timeout` | a short wait's expiry read as the outcome (`is_err`, `unwrap_err`, `!is_ok`, `Err(_)`, an `Ok` arm that panics), directly or through its `let` |
  | `test-sleep-then-act` | a fixture script that sleeps, then runs anything (a `done` after it, or nothing, is a hold) |
  | `test-outside-cfg-test` | a test attribute or `proptest!` in `src/` outside `cfg(test)` code, where the rules would not see it |

  A clock read handed on as data (`record(Instant::now())`, a `let` passed to
  the code under test, `duration_since(UNIX_EPOCH)`) is not flagged; the rare
  test that does arithmetic on one says why in a suppression.

  A test on a paused tokio clock or the `test_clock` seam is exempt by
  structure: a real `#[tokio::test(start_paused = true)]`, or a
  `tokio::time::pause();` / `let _c = test_clock::Frozen::new();` statement
  before the code in its block. Where time really is the subject (a bound
  load can only loosen, a slow cleanup under test), suppress the one line,
  with a reason of three words or more directly above. The script checks
  that in text, since ast-grep also honours forms that would hide it
  (trailing, bare, block or file-level comments); only this one passes:

  ```rust
  // why: a lower bound the monotonic clock orders; load only adds to it
  // ast-grep-ignore: test-wall-clock-assert
  assert!(waited >= TIMEOUT_MS);
  ```

  `.claude/settings.json` runs it after every edit; `make check-test-timing`
  runs its self-test and scans the tree, in `make check` and in CI. It fails,
  rather than passing, when ast-grep is missing or not the pinned version,
  when it loads fewer rules than `lint/ast-grep/rules` defines, when it
  scans no file, and when a Rust path it is given cannot be scanned. A file
  is scanned from the checkout that holds it (the nearest `sgconfig.yml`).
  The same target runs the production process-exit rule and its fixtures.
- `[workspace.lints]` in the root `Cargo.toml` is the one lint policy, and
  every crate opts in. A waiver is `#[expect(lint, reason = "...")]`, never
  `#[allow]`: an `expect` fails once the lint it waives stops firing.

Macro arguments are an unparsed token tree to ast-grep, so inside a macro
(`assert!`, `proptest!`, `tokio::select!`, `dbg!`) the rules match text. The flake
gate exercises runtime scheduling. The timing lint scans Rust source, and the
shortcut check also scans shell commands.

## Test ignores

`make check-test-ignores` reads `#[ignore]` and `ignore` inside a
`#[cfg_attr(…)]` wherever they sit, and fails a bare one, a reason with no
issue, and one naming an issue `gh` reports closed or that is a pull request:
an ignore does not outlive its fix.

## Test shortcuts

`make check-test-shortcuts` compares the working tree, including new files,
with its merge base against `origin/main`. Set `BASE_REF` to compare with
another ref or `SHORTCUT_HEAD` to check a commit. The Claude hook checks just
the edited file. Lefthook passes the commit IDs Git is about to push.
`make check` and PR CI both reach it through `make check-test-inventory`.

The check reads nextest's TOML and literal retry flags in shell commands and the
Makefile, compares Rust duration literals at stable call
sites, rejects recognized polling loops and argv-wide process matching, and
requires an open issue for a new ignore using the validator from
`make check-test-ignores`. In CI, the history-aware job checks new reasons
and the authenticated Check job verifies their issue state.
It labels ambiguous shapes as warnings for review. Production Rust outside test
scopes stays outside the wait and duration checks.

## Test inventory

`make check-test-inventory` fails a test that stopped being compiled unless a commit
names it in a `TEST-RETIRE: <binary-id> <test> <reason>` trailer, one per test,
or `TEST-RETIRE: <binary-id> * <reason>` for a binary deleted whole. Both names
are as the guard prints them: `shux::cli_contract`, or `shux` for a package's
unit tests, and the test's name without its module path
(`TEST-RETIRE: shux test_muted_display asserts nothing`).

## The flake gate

On every pull request, CI's `Flake gate` job runs the tests the branch selects
next to twice as many CPU hogs as cores, on ubuntu and macOS (`make flake-gate
BASE=origin/main`). The tests the branch adds or edits run 20 times
(`FLAKE_COUNT`). The rest of what it selects, the tests it reaches only through
a changed helper, module or fixture, run 5 times (`FLAKE_HELPER_COUNT`). An
edited test keeps 20 when its file falls back to a coarser selection, and when
nextest cannot name it (the selection it widens to runs 20). The 5-run tier
catches a flake failing one run in two 97% of the time, one in five 67%, one in
twenty 23% (what that costs on the record: `docs/agents/test-selection.md`). "Changed" is an integration-test
file, a shared helper under `tests/<dir>/` (every binary that declares it, by
`mod` or `#[path]`), a hunk reaching a src file's `cfg(test)` code, a
test-only src file (its module's tests; for a helper with none, the tests of
the modules that name it, and the whole unit-test binary only when none does),
or a fixture a test names. shux-testkit's dependents are
not re-run when it changes.

Within a file it narrows to single tests. When every changed line of its test
code falls inside test functions (`#[test]`, `#[tokio::test]`, a `proptest!`
fn, each with its attributes and doc comments), only those tests run, and a
deleted test runs nothing. One changed line anywhere else in its test code (a
helper, a `use`, a const, a macro, a test renamed or stripped of `#[test]`)
and the gate runs the whole module, or the whole binary for an
integration-test file. Blank and comment-only lines count for nothing. "Test
code" is anything under a `cfg` or `cfg_attr` that names `test`, plus every
test function. The spans come from `lint/ast-grep/test-spans.yml`. A term
that lists no tests (a name worked out wrong, a helper module with no tests
of its own) widens until it does: one test, then its module, then its
package's unit-test binaries. The gate prints why each file fell back.

Every run after the first starts the tests that were slowest in the first
(`scripts/test-stress.sh`), so a long test no longer starts last and stretches
the run. The tests and their count are the same. Why selection stops here, and
what was measured and left out: `docs/agents/test-selection.md`.

Any failed run fails the job, and a run that outlasts the job's time limit fails it too. This replaces
"stress it locally if you remember".

## Proving a de-flake

A timing fix has no "unfixed behaviour" to fail on, so prove the old test
depended on the scheduler and the new one does not: run both under load.

```bash
make test-stress STRESS_FILTER='binary(<binary>)' STRESS_COUNT=200 STRESS_LOAD=16
```

`STRESS_LOAD` starts that many `stress-ng` CPU hogs for the run; without
`stress-ng` installed it refuses rather than running unloaded.

### Contributor rule checks

`make check-claude-rules` runs the source, Git and PR checks. Both pre-push and
CI invoke it through `make check-test-inventory`. The commit hook also checks
the current branch and the proposed commit subject. On the first push, set
`RULES_PR_BODY` to the absolute path of the intended PR description. For later
pushes the hook can read the description from the open PR. CI keeps the refs
from the GitHub event and fetches the current description, including on a
manual rerun after an edit.

- The Rust checks use Clippy for production print, panic, unwrap and unsafe
  diagnostics. The separate pane-lock check covers direct expressions after
  `let guard = io_state.lock().await` and before the guard's explicit drop in the
  same block. Review calls hidden behind helpers and other lock shapes.
- The duration check covers numeric literals in `Duration::new` and
  `Duration::from_*` in crate sources. Put shared timeout constants in
  `crates/shux/src/timeouts.rs` or explain the local choice with
  `// timeout-allow: reason` on or immediately above the call.
- Shell guards whose names contain `check` or `guard` in the two script
  directories start with `set -euo pipefail`. An intentional `|| true` carries
  `# mask-failure: reason`. ShellCheck directives carry an inline reason.
- Newly committed PNGs live in `.shux/goldens/` or a `fixtures/` directory. The
  adjacent `PNG-MANIFEST.tsv` names each file and its durable purpose, separated
  by a tab.
- The skill check watches the CLI, RPC, error and config definitions. When a
  definition changes without affecting the skill, include
  `Skill: no change needed, because …` in the PR description.
- When an integration test changes, the base-test advisory asks for red-first
  evidence. Set `RULES_BASE_TEST=crate::test_name` to run that test once against
  the merge base with this branch's integration test changes. Read the failure
  to confirm its cause.

`lint/claude-rules-baseline.tsv` records existing source exceptions by rule,
path and snippet hash, with one reason per occurrence. Remove an entry when
fixing its source. A changed snippet needs to pass the same rule as new code.

### Attach frame integrity

`make test-frame-integrity` runs the real attach client and tmux under a PTY. It
requires uv, tmux, and vim, and writes replayable timestamped byte logs under
`.shux/out/frame-integrity/`. Set `FRAME_INTEGRITY_BIN` to compare an existing
build. Add `FRAME_INTEGRITY_ARGS=--smoke` to exercise synchronized framing with
a small fixture, or pass `--replay` to check an existing capture.
The gate reports terminal setup and teardown separately from attach drawing.
It checks row continuity, a held scroll view, and a fresh redraw after resize
on both multiplexers. The report includes tmux's unsynchronized bytes and the
copy-view top row before and after resizing. shux must also preserve that row
through the settled resize. It waits for frames, not for fixed times, so it runs
on a busy machine. Its frame rate is the average of the whole run, because a
reader that falls behind sees late frames in a burst; the cap between two frames
is tested on a paused clock in `attach.rs`.

A second shux recording, `shux-resize.jsonl`, jumps, drags and splits a pane that
has a long history and a running log. Every frame must fill the pane with whole
rows, and no full repaint may leave a row that a narrowed iTerm2 window would join
to the next. `FRAME_INTEGRITY_ARGS=--resize-only` runs just this one, with no flood.

### Loaded and repeated runs

Agents start a loaded run or repeat the suite only when their orchestrator
directs it. Use `make test-stress`, `make flake-gate`, or the guarded benchmark
and soak targets. Route new repeated workloads through `scripts/loaded-run.py`
or the `loaded_run` entry point in `scripts/loaded-run.sh`.

These runs and the full pre-push suite share `/tmp/shux-loaded-run.lock` across
worktrees. A competing run exits immediately with the holder's worktree, PID
and elapsed time. The OS releases the lock when its last owner exits.

Local repeated runs refuse when the one-minute load average exceeds the
online core count. On macOS the runner reports and caps stress workers and
nextest jobs at the core count. CI keeps its configured jobs and stress load
and skips the load-average refusal. Stress workers run in a separate process
group, which the runner stops on completion, failure, or interruption.

### The nightly search

The flake gate sees only the tests a branch touches. At 02:00 Pacific
`.github/workflows/nightly-flakes.yml` repeats the whole suite on `main` under
the gate's load, on one Ubuntu and one macOS runner, for 35 minutes at most
(the job is cut off at 45). It is never a required check and never holds up a
PR: it does not start while a PR or main run is queued or running, and stops
when one comes, within about 30 seconds while it searches and about a minute
while a runner is still being set up. The runs it finished still count: about 11
on Ubuntu and 6 on macOS in half an hour.

Each test that failed gets one issue labelled `flaky-tests`, with the failure
text, how often it failed on each runner and a link to the run. While that
issue is open, later nights comment on it. More than 20 failing tests in one
night means `main` or a runner is broken: the job fails, names them and opens
no issue. Every finished run's JUnit report stays with the workflow run for 30
days, so a rare flake's rate can be added up over nights.

To fix one, find the cause and prove it as in [Proving a
de-flake](#proving-a-de-flake), with `Closes #N`. To start a search by hand,
run `gh workflow run nightly-flakes.yml`. A red search did not search: the
tests did not build, no run ended in time, or GitHub did not answer. `make
check-loaded-runs` tests the search itself against a stand-in `gh`.
