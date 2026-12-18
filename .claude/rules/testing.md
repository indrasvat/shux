---
paths:
  - "crates/*/tests/**"
  - "crates/shux-testkit/**"
  - "**/fixtures/**"
  - ".shux/scripts/**"
  - "lint/ast-grep/**"
---

# Writing shux tests

This rule also applies to unit tests inside `src/` and the modules they load.
See [Testing gates and de-flake evidence](../../docs/testing.md) for enforcement.

Agents start a loaded run or repeated suite only when their orchestrator directs
it. Use the [guarded entry points](../../docs/testing.md#loaded-and-repeated-runs),
which share one machine lock with pre-push and refuse immediately on contention.
New runners must take the same lock before starting the workload.

## Adding a test

A test costs every later run of the suite and of the flake gate, so it has to
catch something. Before adding one, name the defect it catches that no
existing test does.

Put unit tests in `#[cfg(test)]` modules and integration tests in `tests/`.
Use `proptest` for invariants over generated inputs.

| The change | Add | It must prove |
|---|---|---|
| Bug fix | one regression test, at the lowest layer where the bug reproduces | red on the unfixed tree, for the bug's reason (quote the failure in the commit) |
| New pure logic (parser, layout, graph, styling) | unit tests in the module's `cfg(test)` | each fails with the logic it covers broken, or kills a mutant the suite let survive (`cargo mutants -f <file>`) |
| New RPC or CLI surface | a route test through `rpc::test_harness`, plus one real-daemon test of the user-visible path | the real-daemon test drives `CARGO_BIN_EXE_shux`; the route test drives the production router |
| A race, lifecycle or process behaviour | one real-daemon test, in an existing binary | the race is forced (a gate, a FIFO, a held process), never hoped for |
| A resource bound | one exact-count test (allocations, rows, frames) | fails with the bound removed; counts, never wall time |
| A refactor with no behaviour change | none | the existing tests pass unchanged |

Rejected in review:
- a test of a copy of production code: widen access or test in-crate instead;
- a second test of an assertion an existing test already makes (grep first,
  then extend or strengthen the existing one);
- a test that checks only an exit status, `--help` text, that a file exists,
  or that a call does not panic;
- a loop inside a test for confidence: repetition is the flake gate's job;
- a test that waits out a real production timeout a `cfg(test)` seam could drive;
- a test added to raise coverage. Codecov's patch figure is informational.

Run the unchanged regression test on the unfixed tree. Read its failure and
confirm it identifies the intended defect. For a defect in a test itself,
use the before/after de-flake procedure below.

## Synchronization and assertions

- Wait for a condition with [shux-testkit](../../docs/testing.md#the-helpers-shux-testkit). A deadline bounds failure only. Never sleep, spin, add a retry, or extend a timeout or `BUDGET` to make a test pass.
- Wait for the event under test. A held lock, a pidfile, a pending signal, or text midway through a frame does not prove the next operation happened. Unchanged output can mean a stream already closed. If the event has no observable acknowledgement, expose it through a test latch.
- Before reading a new child's argv, memory, or file descriptors through `/proc`, `ps`, or another process probe, wait for the expected executable state or a readiness event emitted by the child after exec. A PID from `spawn` only identifies the child.
- Assert the kernel, protocol, or application guarantee. Allow a buffered write or an in-flight frame when the contract permits it. An exact count belongs where the contract promises one.
- Keep fixture work small and fixed. Match input size to the invariant. Prepare large inputs before arming a deadline and avoid CPU-heavy shell transforms in the wait.
- A test that cannot run yet may carry `#[ignore = "<why>: see #N"]` for an open issue. Existing fixture generators carry `generator:` reasons. Intermittent failures need a root-cause fix.

## Which wait to use

| You are waiting for | Do this | Not this |
|---|---|---|
| A condition you can query (pidfile exists, socket accepts, RPC state, process gone) | `wait_until("daemon pidfile", \|\| pidfile.exists())` | a hand-rolled `loop { check; sleep(50ms) }` |
| A program to be ready before you act | Wait for a marker it prints **after** the state holds, spelled so the shell's echo of the typed command cannot contain it (`printf 'RE%sDY\n' ''`), and not one that lands mid-output | `sleep(500ms)` "head start" |
| Something **not** to happen | Fence it: after the action, do a later action ordered behind it (a sentinel through the same pipe, an RPC serialised after it), wait for the sentinel, then assert absence | `sleep(300ms); assert!(nothing_arrived)` |
| A timeout/deadline in the code under test | Drive the clock: `#[tokio::test(start_paused = true)]` + `tokio::time::advance` for tokio time, or a `cfg(test)` clock seam (see `test_clock` in `shux-vt`) | sleeping past the deadline |
| A process to exit | Poll `kill(pid, None)` / `try_wait()` with `wait_until`, or `shux_testkit::terminate` (an exited, unreaped child counts as gone) | `sleep(1s)` then check |
| Real I/O under `start_paused = true` | Keep the clock paused only around the timer you drive; auto-advance jumps to the next pending timer whenever the runtime idles, so a `timeout` around a socket read fires before the peer answers | relying on a paused clock while a real process or socket does the work |

## Fixing a load-sensitive test, by shape

| Shape | Correct fix | Never |
|---|---|---|
| Wall-clock bound: `elapsed() < X`, `waited_ms` in a range, `total_time_us < N` | Assert the outcome and its order. Where the code under test has a deadline, drive the clock: `#[tokio::test(start_paused = true)]` with `tokio::time::advance`, or `test_clock`. A cost belongs in a bench, or in the `wall-clock` nextest group measured in thread CPU time. | widen the bound |
| Absence by timeout: `timeout(SHORT, rx.recv()).await.is_err()` | Fence it: wait for a later action ordered behind the one under test, then assert absence. A queue filled before the call returned is drained with `try_recv()` until empty. | a longer timeout |
| Load-sensitive settle: a background pump racing a quiet window | Make the churn something the test controls, and emit each frame as one write (DEC 2026 synchronized output in a fixture). The e2e asserts only what load cannot change. | retries |
| Real-process race: job control, `ps` seeing a zombie or a fork | Turn job control off in a test shell (`set +m`), wait on the process's own signal, hold a process open while the test needs it, count from shux's own records or one process per command (`count_command_roots`). | `#[ignore]` forever |
| Scheduling assumption: "still pending on its first poll" | A `cfg(test)` latch the test holds makes the state certain. | hoping |
| A real clock the setup must beat (`max_runtime_ms: 5000`) | Hold the code under test at a `cfg(test)` pause point until the state the test checks is in place. | a longer clock |

## Daemon and shell fixtures

- Drive `CARGO_BIN_EXE_shux` with a short isolated `XDG_RUNTIME_DIR` and no inherited socket override. Daemon-backed captures include truecolor, indexed and basic color probes.
- Disable shell job control with `set +m` in interactive fixtures. Make any ready marker impossible to find in the input the shell echoes. Require the content before waiting for it to settle.
- Use pidfiles or captured child handles for teardown. A process-table check uses a per-run unique needle. Never use `pgrep -f` or `pkill -f`. Verify zero leaks.

## Before reporting done

- Run `make check`.
- Point each new wait at a never-true condition once, read its failure, then revert the probe.
- Show the old test failing and the new test passing for a de-flake under the [same CPU load](../../docs/testing.md#proving-a-de-flake).
- A deletion needs a [test-inventory trailer](../../docs/testing.md#test-inventory).
