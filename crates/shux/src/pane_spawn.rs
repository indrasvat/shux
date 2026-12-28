//! Spawning a pane's PTY, and the per-pane task that owns it.
//!
//! Every pane in the daemon is created through
//! [`spawn_pane_pty_with_recorder`] — one funnel, so `[shell]` config, the
//! recorder arm-at-spawn path and the PTY task's shutdown discipline cannot
//! drift apart between call sites. The task itself is the single writer for a
//! pane's VT: reads feed the VT and the command engine, writes and resizes
//! arrive on their own channels, and teardown reaps the child.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc, oneshot, watch};

use crate::pane_input::{PaneInput, PaneInputRx};
use crate::pane_io::{PASTE_END, PASTE_START, PaneIoState, PaneRevision, ResizeRequest};
use crate::pane_record::{
    Prepared, finish_pane_recorders, tee_pane_recorders, tee_pane_resize_recorders,
};

/// How long a process group shux is ending gets between SIGHUP and SIGKILL.
const TEARDOWN_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
/// Time for a process to exit on its own after closing its terminal.
const TERMINAL_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PtyTaskExit {
    Natural,
    RequestedTeardown,
}

struct PtyTaskControl {
    /// See [`PaneIoState::incarnations`].
    incarnation: u64,
    write_rx: PaneInputRx,
    reply_rx: mpsc::Receiver<Vec<u8>>,
    resize_rx: mpsc::Receiver<ResizeRequest>,
    shutdown: tokio_util::sync::CancellationToken,
    done_tx: oneshot::Sender<()>,
    input: shux_pty::PtyInputWriter,
    /// Marked handled once each batch is parsed. See [`PaneIoState::sync_gates`].
    probe: Option<shux_pty::PtyOutputProbe>,
}

/// What a chunk of input does to a shell's prompt: whether it submits a
/// line (a CR or LF outside a bracketed paste), and whether keys that submit
/// nothing follow the last submission. Focus and mouse reports, which a
/// terminal sends on its own, are neither. `scan` carries a paste, and a
/// marker cut across chunks, from one chunk to the next.
fn classify_input(bytes: &[u8], scan: &mut InputScan) -> (bool, bool) {
    const START: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";
    let joined = [std::mem::take(&mut scan.held).as_slice(), bytes].concat();
    let (mut submits, mut edits) = (false, false);
    let mut i = 0;
    while i < joined.len() {
        let rest = &joined[i..];
        if rest.len() < START.len() && (START.starts_with(rest) || END.starts_with(rest)) {
            scan.held = rest.to_vec();
            break;
        }
        if rest.starts_with(START) || rest.starts_with(END) {
            scan.in_paste = rest.starts_with(START);
            i += START.len();
            continue;
        }
        if !scan.in_paste
            && let Some(n) = report_len(rest)
        {
            i += n;
            continue;
        }
        if !scan.in_paste && matches!(joined[i], b'\r' | b'\n') {
            submits = true;
            edits = false;
        } else {
            edits = true;
        }
        i += 1;
    }
    (submits, edits)
}

/// A focus or mouse report at the start of `rest`: its length.
fn report_len(rest: &[u8]) -> Option<usize> {
    if rest.starts_with(b"\x1b[I") || rest.starts_with(b"\x1b[O") {
        return Some(3);
    }
    if let Some(body) = rest.strip_prefix(b"\x1b[<") {
        let end = body.iter().position(|&b| b == b'M' || b == b'm')?;
        return body[..end]
            .iter()
            .all(|&b| b.is_ascii_digit() || b == b';')
            .then_some(3 + end + 1);
    }
    (rest.starts_with(b"\x1b[M") && rest.len() >= 6).then_some(6)
}

#[derive(Default)]
struct InputScan {
    in_paste: bool,
    /// A possible paste marker cut at the end of the last chunk.
    held: Vec<u8>,
}

/// Everything bound for the program's input, in order: terminal replies
/// (DA1, DSR, OSC 7501 probes) and user input. Replies go between input
/// chunks, never inside one or inside a bracketed paste. A reply that does
/// not fit is dropped whole; input only by an interrupt key. It is bounded where
/// it is sent: each chunk holds its pane's budget until it is written.
#[derive(Default)]
struct PtyInputQueue {
    replies: std::collections::VecDeque<u8>,
    input: std::collections::VecDeque<PaneInput>,
    /// Bytes of `input.front()` already written.
    written: usize,
    /// The input written so far left the program inside a bracketed paste.
    in_paste: bool,
}

impl PtyInputQueue {
    /// Replies stop queueing early: a program that ignores them gets none.
    const CAP: usize = 4096;
    /// Queue capacity kept once the queue drains after a flood of chunks.
    const KEEP: usize = 64;

    fn push(&mut self, reply: &[u8]) -> bool {
        if self.replies.len() + reply.len() > Self::CAP {
            return false;
        }
        self.replies.extend(reply);
        true
    }

    fn push_input(&mut self, data: PaneInput) {
        if !data.bytes.is_empty() {
            self.input.push_back(data);
        }
    }

    /// Writes what the program has room for now, up to [`Self::CAP`] bytes.
    #[cfg(target_os = "macos")]
    fn write_ready(&mut self, input: &mut shux_pty::PtyInputWriter) {
        let mut sent = 0;
        while !self.is_empty() && sent < Self::CAP {
            // An error is left for the next write to report.
            let n = input.try_write(self.next()).unwrap_or(0);
            if n == 0 {
                break;
            }
            self.consume(n);
            sent += n;
        }
    }

    /// Nothing to write now: replies held for a paste's end wait for input.
    fn is_empty(&self) -> bool {
        self.input.is_empty() && (self.in_paste || self.replies.is_empty())
    }

    fn replying(&self) -> bool {
        self.written == 0 && !self.in_paste && !self.replies.is_empty()
    }

    /// The bytes to write next.
    fn next(&mut self) -> &[u8] {
        if self.replying() {
            self.replies.make_contiguous()
        } else {
            self.input.front().map_or(&[], |c| &c.bytes[self.written..])
        }
    }

    /// `n` bytes of [`Self::next`] were written.
    fn consume(&mut self, n: usize) {
        if self.replying() {
            self.replies.drain(..n);
            return;
        }
        self.written += n;
        let Some(front) = self.input.front_mut() else {
            return;
        };
        front.wrote(n);
        if front.bytes.len() == self.written {
            if let Some(chunk) = self.input.pop_front() {
                let chunk = &chunk.bytes;
                let last = |marker: &[u8]| chunk.windows(marker.len()).rposition(|w| w == marker);
                match (last(PASTE_START), last(PASTE_END)) {
                    (Some(start), end) if end.is_none_or(|end| start > end) => self.in_paste = true,
                    (_, Some(_)) => self.in_paste = false,
                    _ => {}
                }
            }
            self.written = 0;
            if self.input.is_empty() {
                self.input.shrink_to(Self::KEEP);
            }
        }
    }
}

/// PTY bytes staged for the next sampled `pane.output` publish: at most one
/// chunk per [`Self::INTERVAL`], so a noisy pane cannot saturate the data
/// plane, and staged bytes are published once the interval passes even when
/// the pane writes nothing more.
struct StagedOutput {
    bytes: Vec<u8>,
    /// Bytes were dropped past [`Self::MAX`]; published as `sampled`.
    dropped_any: bool,
    /// The earliest the next chunk may go out.
    due: tokio::time::Instant,
    /// Learned from the first read; `None` until then or with no bus.
    bus: Option<shux_core::bus::EventBus>,
}

impl StagedOutput {
    const INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
    const MAX: usize = 64 * 1024;

    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            dropped_any: false,
            due: tokio::time::Instant::now(),
            bus: None,
        }
    }

    /// Stage `data`, dropping the oldest staged bytes past [`Self::MAX`].
    fn stage(&mut self, data: &[u8]) {
        let overflow = (self.bytes.len() + data.len()).saturating_sub(Self::MAX);
        if overflow > 0 {
            self.bytes.drain(..overflow.min(self.bytes.len()));
            self.dropped_any = true;
        }
        self.bytes.extend_from_slice(data);
    }

    /// When the staged bytes are due, or `None` with nothing to publish.
    fn due_at(&self) -> Option<tokio::time::Instant> {
        (self.bus.is_some() && !self.bytes.is_empty()).then_some(self.due)
    }

    /// Publish the staged bytes as one chunk. They stay staged, for the next
    /// interval, while the pane has no window or session to attribute them to.
    fn publish(
        &mut self,
        graph: &shux_core::graph::GraphHandle,
        pane_id: shux_core::model::PaneId,
    ) {
        use base64::Engine;
        let Some(bus) = &self.bus else { return };
        if self.bytes.is_empty() {
            return;
        }
        self.due = tokio::time::Instant::now() + Self::INTERVAL;
        let snap = graph.snapshot();
        let Some(wid) = snap.panes.get(&pane_id).map(|p| p.window_id) else {
            return;
        };
        let Some(sid) = snap.windows.get(&wid).map(|w| w.session_id) else {
            return;
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(std::mem::take(&mut self.bytes));
        bus.publish_pane_output(pane_id, wid, sid, b64, self.dropped_any);
        self.dropped_any = false;
    }
}

fn publish_commands_ended(
    bus: &shux_core::bus::EventBus,
    graph: &shux_core::graph::GraphHandle,
    pane_id: shux_core::model::PaneId,
    ended: Vec<(shux_vt::CommandRecord, Option<String>)>,
) {
    if ended.is_empty() {
        return;
    }
    let snap = graph.snapshot();
    let Some(window_id) = snap.panes.get(&pane_id).map(|p| p.window_id) else {
        return;
    };
    let Some(session_id) = snap.windows.get(&window_id).map(|w| w.session_id) else {
        return;
    };
    for (c, command) in ended {
        bus.publish(shux_core::event::EventData::PaneCommandEnded {
            pane_id,
            window_id,
            session_id,
            exit_code: c.exit_code,
            command,
            ended_by: c.ended_by.as_str().to_owned(),
        });
    }
}

/// How a pane whose history is slow to rewrap takes a new size: once no newer
/// one has come for `settle`, so a drag costs it one rewrap, not one per step.
pub struct ResizeHold {
    pub(crate) settle: std::time::Duration,
    /// A rewrap expected to take longer than this waits.
    pub(crate) slow: std::time::Duration,
    /// Between two panes' rewraps.
    gap: std::time::Duration,
    /// No held size is applied before this.
    next: Option<tokio::time::Instant>,
}

impl Default for ResizeHold {
    fn default() -> Self {
        Self {
            settle: crate::timeouts::REWRAP_SETTLE,
            slow: crate::timeouts::REWRAP_SLOW,
            gap: crate::timeouts::REWRAP_GAP,
            next: None,
        }
    }
}

/// How long the pane's last rewrap took, and how much history it read.
#[derive(Default)]
struct LastRewrap(Option<(std::time::Duration, usize)>);

impl LastRewrap {
    /// Below this a measurement is mostly noise.
    const MEASURED: usize = 1_000_000;
    /// For a pane not measured yet: what dense text takes.
    const NANOS_PER_BYTE: f64 = 0.4;

    fn is_slow(
        &self,
        state: &PaneIoState,
        pane_id: shux_core::model::PaneId,
        size: shux_pty::handle::PtySize,
    ) -> bool {
        let Some(grid) = state.vts.get(&pane_id).map(|vt| vt.primary_grid()) else {
            return false;
        };
        let rate = self.0.map_or(Self::NANOS_PER_BYTE, |(took, bytes)| {
            took.as_nanos() as f64 / bytes as f64
        });
        // Only a new width rewraps.
        grid.cols() != usize::from(size.cols)
            && rate * grid.scrollback_bytes() as f64 > state.resize_hold.slow.as_nanos() as f64
    }

    fn measure(
        &mut self,
        vt: &mut shux_vt::VirtualTerminal,
        resize: impl FnOnce(&mut shux_vt::VirtualTerminal),
    ) {
        let primary = vt.primary_grid();
        let (width, bytes) = (primary.cols(), primary.scrollback_bytes());
        let started = std::time::Instant::now();
        resize(vt);
        if bytes >= Self::MEASURED && vt.primary_grid().cols() != width {
            self.0 = Some((started.elapsed(), bytes));
        }
    }
}

/// Give the program and the grid `size` in one hold of the state, and wake the
/// render loops. `hidden` is whether the history behind a full-screen program
/// goes along. Returns whether the pane's dimensions changed.
fn resize_pane(
    handle: &mut shux_pty::handle::PtyHandle,
    state: &mut PaneIoState,
    pane_id: shux_core::model::PaneId,
    incarnation: u64,
    size: shux_pty::handle::PtySize,
    hidden: bool,
    last_rewrap: &mut LastRewrap,
) -> bool {
    if let Err(e) = handle.resize(size) {
        tracing::warn!(%pane_id, error = %e, "PTY resize failed");
    }
    let mut dims_changed = false;
    if state.is_current(pane_id, incarnation)
        && let Some(vt) = state.vts.get_mut(&pane_id)
    {
        // Only a dims change is a Class-A "pane resize" (LENS-R-032); a
        // same-size resize keeps checkpoints.
        let before = (vt.grid().rows(), vt.grid().cols());
        let (rows, cols) = (size.rows as usize, size.cols as usize);
        last_rewrap.measure(vt, |vt| {
            // A program that already has the size is not told of it, so the
            // margins it set must stay.
            if before != (rows, cols) {
                vt.resize_shown(rows, cols);
            }
            if hidden {
                vt.resize_hidden();
            }
        });
        dims_changed = (vt.grid().rows(), vt.grid().cols()) != before;
        let rev = PaneRevision {
            content_revision: vt.content_revision(),
            last_mutation_ns: vt.last_mutation_ns(),
        };
        // LENS-R-003: resize is Class-A — publish the bumped revision.
        state.publish_revision(pane_id, rev);
        // LENS-R-032/DEC-4: a REAL resize invalidates every checkpoint of
        // this pane, marked at the POST-resize revision (LENS-R-033), so a
        // synchronous `pane.set_size` caller that immediately diffs an older
        // checkpoint gets RESIZE_INVALIDATED.
        if dims_changed {
            state.invalidate_checkpoints(pane_id, rev.content_revision);
        }
    }
    state.render_pulse.bump();
    dims_changed
}

/// Per-pane async task that owns the PtyHandle and handles both reads and writes.
///
/// Reads from the PTY and feeds VT + CommandEngine. Receives writes from the
/// channel. Receives resize requests on a separate channel and applies them
/// via TIOCSWINSZ + VT resize.
async fn run_pane_pty_task(
    pane_id: shux_core::model::PaneId,
    mut handle: shux_pty::handle::PtyHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    control: PtyTaskControl,
    graph: shux_core::graph::GraphHandle,
) {
    let PtyTaskControl {
        incarnation,
        mut write_rx,
        mut reply_rx,
        mut resize_rx,
        shutdown,
        done_tx,
        mut input,
        probe,
    } = control;
    let mut buf = vec![0u8; 8192];
    // Track the last OSC title we forwarded to the graph so we only
    // call set_pane_osc_title when it actually changes. bash's
    // PROMPT_COMMAND re-emits OSC 2 on every prompt; without this
    // local diff we'd flood the graph + event bus.
    let mut last_osc_title: Option<String> = None;
    // The status generation attention last heard about.
    let mut status_told = 0;

    let mut staged = StagedOutput::new();
    let mut task_exit = PtyTaskExit::Natural;
    let mut pending = PtyInputQueue::default();
    let mut input_scan = InputScan::default();
    // A size not applied yet, and when it will be: the program and the grid
    // both stay at the old one until then. Under a full-screen program only
    // the hidden history does.
    let mut held_size: Option<(shux_pty::handle::PtySize, tokio::time::Instant)> = None;
    let mut last_rewrap = LastRewrap::default();

    loop {
        let output_due = staged.due_at();
        #[expect(
            clippy::disallowed_methods,
            reason = "staged output is published at most once per sampling interval"
        )]
        let publish_due =
            tokio::time::sleep_until(output_due.unwrap_or_else(tokio::time::Instant::now));
        let held_until = held_size.map_or_else(tokio::time::Instant::now, |(_, until)| until);
        #[expect(
            clippy::disallowed_methods,
            reason = "a deep pane resizes once its size settles"
        )]
        let held_due = tokio::time::sleep_until(held_until);
        tokio::select! {
            biased;

            _ = shutdown.cancelled() => {
                tracing::debug!(%pane_id, "PTY task cancelled");
                task_exit = PtyTaskExit::RequestedTeardown;
                break;
            }
            // Ahead of reads, and due at most once per interval, so it
            // neither starves them nor waits behind a steady stream.
            _ = publish_due, if output_due.is_some() =>
            {
                staged.publish(&graph, pane_id);
            }
            // Ahead of reads, so a busy program cannot put its own size off.
            res = resize_rx.recv() => {
                let Some(mut req) = res else {
                    tracing::debug!(%pane_id, "resizer channel closed");
                    task_exit = PtyTaskExit::RequestedTeardown;
                    break;
                };
                let mut state = io_state.lock().await;
                let mut acks: Vec<_> = req.ack.take().into_iter().collect();
                while let Ok(newer) = resize_rx.try_recv() {
                    req.size = newer.size;
                    acks.extend(newer.ack);
                }
                // A caller waiting for the size gets it now.
                let slow = acks.is_empty() && last_rewrap.is_slow(&state, pane_id, req.size);
                let until = tokio::time::Instant::now() + state.resize_hold.settle;
                held_size = slow.then_some((req.size, until));
                let full_screen = state
                    .vts
                    .get(&pane_id)
                    .is_some_and(|vt| vt.modes().alternate_screen);
                if slow && !full_screen {
                    continue;
                }
                let changed = resize_pane(
                    &mut handle,
                    &mut state,
                    pane_id,
                    incarnation,
                    req.size,
                    !slow,
                    &mut last_rewrap,
                );
                drop(state);
                // Fire the acks AFTER vt + render_pulse so a synchronous
                // caller (pane.set_size RPC) is guaranteed that the next
                // pane.snapshot it issues sees the new dimensions.
                for ack in acks {
                    let _ = ack.send(());
                }
                if changed {
                    tee_pane_resize_recorders(
                        &io_state,
                        pane_id,
                        Some(incarnation),
                        req.size.cols,
                        req.size.rows,
                    )
                    .await;
                }
            }
            () = held_due, if held_size.is_some() => {
                let Some((size, _)) = held_size.take() else {
                    continue;
                };
                let mut state = io_state.lock().await;
                if !resize_rx.is_empty() {
                    continue;
                }
                let now = tokio::time::Instant::now();
                // One deep pane at a time, with room in between for the
                // others' output and a repaint.
                if let Some(until) = state.resize_hold.next.filter(|until| *until > now) {
                    held_size = Some((size, until));
                    continue;
                }
                let changed = resize_pane(
                    &mut handle,
                    &mut state,
                    pane_id,
                    incarnation,
                    size,
                    true,
                    &mut last_rewrap,
                );
                state.resize_hold.next = Some(tokio::time::Instant::now() + state.resize_hold.gap);
                drop(state);
                if changed {
                    tee_pane_resize_recorders(
                        &io_state,
                        pane_id,
                        Some(incarnation),
                        size.cols,
                        size.rows,
                    )
                    .await;
                }
            }
            result = handle.read(&mut buf) => {
                match result {
                    Ok(0) => {
                        tracing::debug!(%pane_id, "PTY read EOF");
                        break;
                    }
                    Ok(n) => {
                        let data = &buf[..n];
                        tee_pane_recorders(&io_state, pane_id, Some(incarnation), data, &shutdown).await;
                        let (pulse, vt_title, bus_opt, terminal_responses, bracketed) = {
                            let mut state = io_state.lock().await;
                            if !state.is_current(pane_id, incarnation) {
                                // Replaced while this read was in flight: these
                                // bytes belong to a process the pane no longer has.
                                task_exit = PtyTaskExit::RequestedTeardown;
                                break;
                            }
                            if let Some(target) = state.history_budget.take_pressure_target() {
                                state.reclaim_history_pages(target, 8);
                            }
                            let boundaries_moved = state.boundaries_moved.clone();
                            let mut commands_ended = Vec::new();
                            let mut marks_moved = false;
                            let mut resume_reports = Vec::new();
                            let mut cleared = None;
                            let mut clipboard_writes = Vec::new();
                            let mut clipboard_oversize = false;
                            let mut focus_mode_changed = false;
                            let mut bell = false;
                            let (vt_title, terminal_responses, rev_state, alt_switched, status) =
                                if let Some(vt) = state.vts.get_mut(&pane_id) {
                                    // LENS-R-032/DEC-4: detect an alt-screen
                                    // switch by comparing the PRESENTED alt flag
                                    // across the batch (same presented source as
                                    // grid()/glance — frozen under DEC 2026 sync,
                                    // so a switch is seen at the presented frame,
                                    // never mid-sync). A net-zero enter+leave in
                                    // one batch leaves the flag equal → no switch,
                                    // matching §4.2's "nets to no bump".
                                    let alt_before = vt.is_alternate_screen();
                                    let focus_before = vt.modes().focus_events;
                                    let marks_before = vt.boundary_marks();
                                    let clears_before = vt.primary_grid().scrollback_clears();
                                    let responses = vt.process_with_responses(data);
                                    let clears = vt.primary_grid().scrollback_clears();
                                    cleared = Some((clears_before, clears));
                                    resume_reports = vt.take_resume_reports();
                                    clipboard_writes = vt.take_clipboard_writes();
                                    clipboard_oversize = vt.take_clipboard_oversize();
                                    bell = vt.take_bell();
                                    focus_mode_changed = vt.modes().focus_events != focus_before;
                                    marks_moved = vt.boundary_marks() != marks_before;
                                    if marks_moved {
                                        commands_ended = vt.take_command_ends();
                                    }
                                    if let Some(probe) = &probe {
                                        probe.mark_handled();
                                    }
                                    let alt_after = vt.is_alternate_screen();
                                    let rev = PaneRevision {
                                        content_revision: vt.content_revision(),
                                        last_mutation_ns: vt.last_mutation_ns(),
                                    };
                                    (
                                        vt.title().map(|s| s.to_string()),
                                        responses,
                                        Some(rev),
                                        alt_before != alt_after,
                                        Some(vt.program_status_publication()),
                                    )
                                } else {
                                    (None, Vec::new(), None, false, None)
                                };
                            // Before the lock goes, so no one sees the cleared
                            // screen while its old copy is still on disk.
                            if let Some((before, after)) = cleared {
                                crate::pane_history::note_clears(
                                    &state, pane_id, incarnation, before, after,
                                );
                            }
                            if let Some(status) = &status
                                && status.generation != status_told
                            {
                                // A record's words can change with no change
                                // the graph's summary shows.
                                status_told = status.generation;
                                state.attention_wake.notify_one();
                            }
                            if let (Some(status), Some(channel)) = (status, state.status.get(&pane_id)) {
                                channel.publish(status);
                            }
                            if !resume_reports.is_empty() {
                                crate::program_resume::on_reports(&mut state, pane_id, resume_reports);
                            }
                            let need_clipboard = (!clipboard_writes.is_empty()
                                || clipboard_oversize)
                                && state.clipboard_config.osc52
                                    == shux_core::config::Osc52Policy::Write;
                            if focus_mode_changed || need_clipboard || bell {
                                let snap = graph.snapshot();
                                if let Some(session_id) = snap
                                    .panes
                                    .get(&pane_id)
                                    .and_then(|p| snap.windows.get(&p.window_id))
                                    .map(|w| w.session_id)
                                {
                                    if bell {
                                        state.clients.ring(session_id);
                                    }
                                    if focus_mode_changed {
                                        state.reconcile_session_focus(&snap, session_id);
                                    }
                                    if need_clipboard
                                        && snap
                                            .sessions
                                            .get(&session_id)
                                            .and_then(|s| snap.windows.get(&s.active_window))
                                            .is_some_and(|w| w.active_pane == pane_id)
                                    {
                                        let target_client =
                                            state.clipboard_target(session_id, pane_id);
                                        for write in clipboard_writes {
                                            let _ = state.clipboard_tx.send(
                                                crate::pane_io::ClipboardEvent::Write {
                                                    session_id,
                                                    target_client,
                                                    sequence: std::sync::Arc::from(
                                                        write.to_sequence(),
                                                    ),
                                                },
                                            );
                                        }
                                        if clipboard_oversize {
                                            let _ = state.clipboard_tx.send(
                                                crate::pane_io::ClipboardEvent::Oversize {
                                                    session_id,
                                                    target_client,
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                            // On the bus before a waiter, woken below, can answer.
                            if let Some(bus) = &state.event_bus {
                                publish_commands_ended(bus, &graph, pane_id, commands_ended);
                            }
                            if marks_moved {
                                boundaries_moved.send_modify(|n| *n += 1);
                            }
                            // LENS-R-003: publish in the same critical section as
                            // the grid mutation, once per Class-A batch.
                            if let Some(rev) = rev_state {
                                if state.publish_revision(pane_id, rev) {
                                    state.answer(pane_id);
                                }
                                // LENS-R-032/DEC-4: an alt-screen switch
                                // invalidates every checkpoint of this pane
                                // (marker at the POST-switch revision,
                                // LENS-R-033).
                                if alt_switched {
                                    state.invalidate_checkpoints(pane_id, rev.content_revision);
                                }
                            }
                            let _completed = state.cmd_engine.process_output(pane_id.0, data);
                            state.settle_osc133(pane_id);
                            let bracketed = state
                                .vts
                                .get(&pane_id)
                                .is_some_and(|vt| vt.modes().bracketed_paste);
                            (
                                state.render_pulse.clone(),
                                vt_title,
                                state.event_bus.clone(),
                                terminal_responses,
                                bracketed,
                            )
                        };

                        // A program out of paste mode is out of any paste.
                        if !bracketed {
                            pending.in_paste = false;
                        }
                        // An unbounded write to a program that never reads
                        // would stop this loop reading output or seeing a cancel.
                        for response in &terminal_responses {
                            if !pending.push(response) {
                                tracing::warn!(%pane_id, "program is not reading its terminal replies; dropping one");
                            }
                        }

                        staged.bus = bus_opt;
                        staged.stage(data);
                        // Wake every attach render loop, outside the lock.
                        pulse.bump();
                        // Forward OSC 0/2 title changes to the graph
                        // (outside the io_state lock). Don't hold the
                        // mutex across the mpsc send — that's the
                        // deadlock pattern from PR #7. Skip empty
                        // titles entirely; some apps clear with OSC 2
                        // and we don't want a blank border title.
                        if vt_title != last_osc_title {
                            if let Some(t) = vt_title.clone()
                                && !t.is_empty()
                                // Re-checked: a replacement during this read
                                // must not leave the old program's title.
                                && io_state.lock().await.is_current(pane_id, incarnation)
                                    && let Err(e) =
                                        graph.set_pane_osc_title(pane_id, t).await
                                    {
                                        tracing::warn!(
                                            %pane_id,
                                            error = %e,
                                            "set_pane_osc_title failed",
                                        );
                                    }
                            last_osc_title = vt_title;
                        }
                    }
                    Err(e) => {
                        tracing::error!(%pane_id, error = %e, "PTY read error");
                        break;
                    }
                }
            }
            res = reply_rx.recv() => {
                if let Some(reply) = res
                    && !pending.push(&reply)
                {
                    tracing::warn!(%pane_id, "program is not reading its terminal replies; dropping focus report");
                }
            }
            // Unconditional: input is bounded where it is sent.
            res = write_rx.recv_input() => {
                let Some(data) = res else {
                    // Sender dropped -- the pane was destroyed.
                    // Exit so we can kill() the child shell.
                    tracing::debug!(%pane_id, "writer channel closed");
                    task_exit = PtyTaskExit::RequestedTeardown;
                    break;
                };
                let (submits, edits) = classify_input(&data.bytes, &mut input_scan);
                if submits || edits {
                    let mut state = io_state.lock().await;
                    if state.is_current(pane_id, incarnation)
                        && let Some(vt) = state.vts.get_mut(&pane_id)
                    {
                        vt.note_input(submits, edits);
                    }
                }
                // Ctrl-C reaches a program that stopped reading a long paste.
                // What is held goes, as what the terminal holds does. In a
                // paste, while the program still takes one, it is text.
                #[cfg(target_os = "macos")]
                if let [key] = data.bytes[..]
                    && input.signals(key)
                    && !(input_scan.in_paste
                        && io_state
                            .lock()
                            .await
                            .vts
                            .get(&pane_id)
                            .is_some_and(|vt| vt.modes().bracketed_paste))
                {
                    pending.write_ready(&mut input);
                    if input.interrupt(key) {
                        pending = PtyInputQueue::default();
                        input_scan = InputScan::default();
                        continue;
                    }
                }
                pending.push_input(data);
            }
            // Waits for room, never blocks the loop: a program that stops
            // reading cannot stop this loop reading output or seeing a cancel.
            res = input.write_some(pending.next()), if !pending.is_empty() => {
                match res {
                    Ok(0) => {
                        tracing::error!(%pane_id, "PTY write took nothing");
                        break;
                    }
                    Ok(n) => pending.consume(n),
                    Err(e) => {
                        tracing::error!(%pane_id, error = %e, "PTY write error");
                        break;
                    }
                }
            }
        }
    }
    // What the program leaves behind is shown at the size last asked for.
    let mut last_size = held_size.map(|(size, _)| size);
    while let Ok(req) = resize_rx.try_recv() {
        last_size = Some(req.size);
    }
    if task_exit == PtyTaskExit::Natural
        && let Some(size) = last_size
    {
        let mut state = io_state.lock().await;
        resize_pane(
            &mut handle,
            &mut state,
            pane_id,
            incarnation,
            size,
            true,
            &mut last_rewrap,
        );
    }
    // Before the reap: senders waiting for room learn now that none will come.
    drop((write_rx, pending));
    // No more output will come: a command still running here is answered now.
    // A replaced task leaves its successor's commands alone.
    {
        let mut state = io_state.lock().await;
        if state.is_current(pane_id, incarnation) {
            state.forget_command(pane_id);
        }
    }
    // A program's last words, staged inside the final interval.
    if task_exit == PtyTaskExit::Natural {
        staged.publish(&graph, pane_id);
    }

    finish_pane_recorders(&io_state, pane_id, Some(incarnation)).await;

    // Reap the child so `pane.exited` carries its real exit. Teardown ends the
    // program's whole process group; so does a program still running 2 s
    // after its terminal closed. One that exits by itself is only reaped,
    // unless it ran in a lens scratch, whose group is swept too.
    let scratch = io_state.lock().await.scratch_ends.remove(&pane_id);
    let first = if scratch.is_some() {
        nix::sys::signal::Signal::SIGTERM
    } else {
        nix::sys::signal::Signal::SIGHUP
    };
    let natural = if task_exit == PtyTaskExit::Natural && scratch.is_none() {
        tokio::time::timeout(TERMINAL_EXIT_GRACE, handle.wait())
            .await
            .ok()
    } else {
        None
    };
    // A scratch whose program exited by itself: its exit is recorded now, and
    // what it left in its group is swept after, while the unreaped zombie
    // still pins the group.
    let mut sweep_after = false;
    let ended = match natural {
        Some(waited) => shux_pty::GroupEnd {
            status: waited
                .inspect_err(|e| tracing::warn!(%pane_id, error = %e, "PTY child wait failed"))
                .ok(),
            sent: Vec::new(),
        },
        None if task_exit == PtyTaskExit::Natural && scratch.is_some() => {
            match handle.wait_exited(TERMINAL_EXIT_GRACE).await {
                Some(status) => {
                    sweep_after = true;
                    shux_pty::GroupEnd {
                        status: Some(status),
                        sent: Vec::new(),
                    }
                }
                None => handle.end_group(first, TEARDOWN_GRACE).await,
            }
        }
        None => handle.end_group(first, TEARDOWN_GRACE).await,
    };
    let pgid = handle.pid();
    let reaped_now = ended.status.is_some();
    let shux_pty::GroupEnd { status: exit, sent } = ended;

    // Every exit fires `pane.exited`, the lens-gate `ExitMonitor` and the reaper
    // key on it. A signal death or a failed wait has no code: `exit_status` is
    // the lens sentinel `-1`, and a signal rides beside it.
    // The graph applies this only if `incarnation` still owns the pane.
    let exit = match exit {
        Some(status) => {
            let signal = std::os::unix::process::ExitStatusExt::signal(&status);
            shux_core::model::ProgramExit {
                status: status.code().unwrap_or(-1),
                signal,
                by_shux: signal.is_some_and(|signal| sent.contains(&signal)),
            }
        }
        None => shux_core::model::ProgramExit::code(-1),
    };
    // The process is gone: end its live records and send the final status
    // with the exit, so status_changed precedes exited. One lock hold decides
    // ownership and reads the terminal; a successor's records are not ours.
    let final_status = {
        let mut guard = io_state.lock().await;
        let state = &mut *guard;
        match state.vts.get_mut(&pane_id) {
            Some(vt) if state.incarnations.get(&pane_id) == Some(&incarnation) => {
                // Sealed in this lock hold: the config walker leaves the pane
                // alone, so nothing can overtake the final status. The writer
                // stays until the exit commits, or attach would read the pane
                // as never spawned and run its command again.
                state.status_sealed.insert(pane_id);
                state.sync_gates.remove(&pane_id);
                vt.note_process_exit();
                let publication = vt.program_status_publication();
                let update = crate::program_status::update(&publication);
                if let Some(channel) = state.status.get(&pane_id) {
                    channel.publish(publication);
                }
                Some(update)
            }
            _ => None,
        }
    };
    if let Err(e) = graph
        .set_pane_exit_status_owned(pane_id, exit, incarnation, final_status)
        .await
    {
        tracing::debug!(%pane_id, error = %e, "set_pane_exit_status failed (pane may already be gone)");
    }
    if let Some(tx) = scratch {
        let reaped = if sweep_after {
            handle
                .end_group(first, TEARDOWN_GRACE)
                .await
                .status
                .is_some()
        } else {
            reaped_now
        };
        let deadline = tokio::time::Instant::now() + crate::patience::peer_patience();
        tx.send_replace(Some(
            reaped && shux_pty::process_group::wait_until_empty(pgid, deadline).await,
        ));
    }

    // Drop only the PTY-bound handles. The VT (grid + scrollback) stays
    // until the pane is explicitly destroyed via pane.kill / window.kill
    // / session.kill — agents and humans alike need pane.capture and
    // pane.snapshot to keep working against the frozen output of a
    // short-lived command. The Pane's exit_status is the "dead" flag;
    // tmux does the same with its `remain-on-exit` model.
    let mut state = io_state.lock().await;
    if state.is_current(pane_id, incarnation) {
        state.writers.remove(&pane_id);
        state.resizers.remove(&pane_id);
        state.requested_sizes.remove(&pane_id);
        state
            .mouse_release_written
            .retain(|(p, _), _| *p != pane_id);
        state.shutdowns.remove(&pane_id);
        state.pty_done.remove(&pane_id);
    }
    let pulse = state.render_pulse.clone();
    drop(state);
    pulse.bump();
    let _ = done_tx.send(());
}

/// The daemon's live user config, published for the pane-spawn path.
///
/// [`spawn_pane_pty_with_recorder`] is the single funnel every pane spawn goes
/// through, but none of its ~10 RPC/attach call sites carries a `ConfigHandle`
/// (of the five method registrars, only `register_pane_io_methods` is handed
/// one). Publishing the daemon's handle once at startup wires `[shell]` into
/// that funnel without threading an eleventh argument through all of them.
/// `ConfigHandle::current()` reads the live `ArcSwap`, so edits to `[shell]`
/// are picked up by the next pane spawn — same hot-reload story as the rest of
/// the file, no daemon restart.
///
/// Unset in any process that is not the daemon (the CLI client, unit and
/// integration tests that call `spawn_pane_pty` directly). Those read
/// `ShellConfig::default()`, which is byte-for-byte the pre-issue-#132
/// behaviour.
static DAEMON_CONFIG: std::sync::OnceLock<shux_core::config::ConfigHandle> =
    std::sync::OnceLock::new();

/// Publish the daemon's config handle. Called once, from daemon startup.
pub(crate) fn publish_daemon_config(handle: shux_core::config::ConfigHandle) {
    let _ = DAEMON_CONFIG.set(handle);
}

/// The live `[shell]` section, or defaults outside the daemon.
pub(crate) fn daemon_shell_config() -> shux_core::config::ShellConfig {
    DAEMON_CONFIG
        .get()
        .map(|h| h.current().shell.clone())
        .unwrap_or_default()
}

pub(crate) fn daemon_scrollback_config() -> shux_core::config::ScrollbackConfig {
    DAEMON_CONFIG
        .get()
        .map(|handle| handle.current().scrollback)
        .unwrap_or_default()
}

/// The name of the shell a pane with no command of its own starts:
/// `[shell].command`, else `$SHELL`, else `sh`.
pub(crate) fn default_shell_name() -> String {
    let program = configured_shell_argv(&daemon_shell_config())
        .and_then(|a| a.into_iter().next())
        .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "sh".to_owned());
    std::path::Path::new(&program)
        .file_name()
        .map_or(program.clone(), |n| n.to_string_lossy().into_owned())
}

/// The live `[resume]` section and whether it came from a config that loaded;
/// outside the daemon there is none, and nothing resumes.
pub(crate) fn daemon_resume_policy() -> (shux_core::config::ResumeConfig, bool) {
    DAEMON_CONFIG
        .get()
        .map_or((Default::default(), false), |h| {
            (h.current().resume.clone(), h.loaded())
        })
}

/// The live outline style, or `None` outside the daemon.
pub(crate) fn daemon_border_style() -> Option<String> {
    DAEMON_CONFIG
        .get()
        .map(|h| h.current().appearance.border_style.clone())
}

/// The configured shell argv, or `None` when `[shell].command` does not name a
/// program.
///
/// One place decides what "configured" means, so the pane shell and the shell
/// that interprets a `--cmd` string cannot disagree about it.
pub(crate) fn configured_shell_argv(shell: &shux_core::config::ShellConfig) -> Option<Vec<String>> {
    let program = shell.command.first()?;
    if program.trim().is_empty() {
        return None;
    }
    Some(shell.command.clone())
}

/// Fold the user's `[shell]` config into one pane's spawn plan (issue #132).
///
/// Returns the argv to exec — empty keeps `PtyConfig::default_shell`'s
/// `$SHELL -l -i` — and the env to inject.
///
/// - `shell.command` is the *default* shell override, so it applies only when
///   the caller asked for no command. An explicit `shux new -- vim a.rs` still
///   runs `vim`, never the configured shell.
/// - A **blank** `command[0]` means "not configured". `command = [""]` and
///   `command = ["   "]` parse and validate — the schema is `Vec<String>` and
///   nothing there knows what a program name is — and treating them as an
///   override execs a blank program, so the default pane dies while `--cmd`
///   still works because `interpreting_shell` filters the same blank and falls
///   back to `$SHELL`. That is exactly the drift this change exists to remove.
///   Blank-means-unset is already the house rule: `default_shell_argv` treats a
///   blank `$SHELL` as unset, and `parse_pane_command` treats a blank `command`
///   string as "no command given".
/// - `shell.env` is layered *under* `extra_env`: `PtyHandle::spawn` applies
///   `config.env` in order and last write wins, so a caller that names a
///   variable explicitly (`lens.run`'s deterministic plan) beats the config.
/// - `env_clear` callers get no `shell.env` at all. That flag exists to give
///   the scratch gate runner a hermetic environment containing *only* its own
///   plan; letting user config leak in would defeat the point.
pub(crate) fn resolve_pane_spawn(
    command: Vec<String>,
    shell: &shux_core::config::ShellConfig,
    extra_env: Vec<(String, String)>,
    env_clear: bool,
) -> (Vec<String>, Vec<(String, String)>) {
    let argv = if command.is_empty() {
        configured_shell_argv(shell).unwrap_or_default()
    } else {
        command
    };

    let mut env = Vec::with_capacity(shell.env.len() + extra_env.len());
    if !env_clear {
        env.extend(shell.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    env.extend(extra_env);

    (argv, env)
}

/// Spawn a PTY process and VT instance for a pane.
///
/// When `command` is empty, spawns the user's default login+interactive
/// shell — `[shell].command` from the config file when set, otherwise
/// `PtyConfig::default_shell`'s `$SHELL -l -i`. When non-empty, runs that
/// argv directly — this is what `shux new -s X -- vim foo.rs` lands on,
/// so the pane runs `vim foo.rs` instead of a shell. The pane lifetime
/// becomes the lifetime of that command (when it exits, the pane EOFs).
///
/// `size`/`extra_env` let `lens.run` (P5, LENS-R-040) request a non-default
/// PTY size and environment additions for a scratch pane; every other
/// caller passes `PtySize::default()` / an empty env, which reproduces the
/// exact pre-P5 behavior byte-for-byte (`config.size` defaults to 80×24,
/// same as the VT construction this replaces). Returns the raw
/// `shux_pty::PtyError` (rather than an `RpcError`) so callers can map it
/// to their own error code — `lens.run` needs `SPAWN_FAILED (-32014)`,
/// every other caller keeps mapping to `internal()`.
#[expect(clippy::too_many_arguments, reason = "independent inputs")]
pub(crate) async fn spawn_pane_pty(
    pane_id: shux_core::model::PaneId,
    cwd: PathBuf,
    command: Vec<String>,
    size: shux_pty::handle::PtySize,
    extra_env: Vec<(String, String)>,
    env_clear: bool,
    io_state: Arc<Mutex<PaneIoState>>,
    shutdown: tokio_util::sync::CancellationToken,
    graph: shux_core::graph::GraphHandle,
) -> Result<(), shux_pty::PtyError> {
    spawn_pane_pty_with_recorder(
        pane_id, cwd, command, size, extra_env, env_clear, io_state, shutdown, graph, None,
    )
    .await
}

/// What a split changes in its window that undoing it must put back. Splitting
/// focuses the new pane and clears any zoom; destroying that pane focuses
/// whichever pane the layout yields first and zooms nothing.
pub(crate) struct SplitUndo {
    window: shux_core::model::WindowId,
    active_pane: shux_core::model::PaneId,
    zoomed_pane: Option<shux_core::model::PaneId>,
}

impl SplitUndo {
    /// Read the window of `pane` before it is split. `None` when the pane is
    /// gone, in which case the split itself fails.
    pub(crate) fn capture(
        snap: &shux_core::graph::SessionGraphSnapshot,
        pane: shux_core::model::PaneId,
    ) -> Option<Self> {
        let window = snap.panes.get(&pane)?.window_id;
        let w = snap.windows.get(&window)?;
        Some(Self {
            window,
            active_pane: w.active_pane,
            zoomed_pane: w.layout.zoom.as_ref().map(|z| z.zoomed_pane),
        })
    }
}

/// Split `pane`, reading in the same step what undoing the split puts back.
pub(crate) async fn split_noting_undo(
    graph: &shux_core::graph::GraphHandle,
    pane: shux_core::model::PaneId,
    direction: shux_core::layout::Direction,
    ratio: f32,
    command: Vec<String>,
) -> Result<(shux_core::model::PaneId, Option<SplitUndo>), shux_core::graph::GraphError> {
    graph
        .atomically(move |g| {
            let prior = SplitUndo::capture(&g.current(), pane);
            g.split_pane_with_command(pane, direction, ratio, command)
                .map(|new_pane| (new_pane, prior))
        })
        .await
        .and_then(|split| split)
}

/// Destroy `new_pane`, a split whose PTY never started, and restore what
/// `prior` recorded. Compare-and-restore, in one step: an operator who changed
/// focus or zoom while the PTY was starting keeps their choice. The prior zoom
/// comes back only with focus back where it was, and an operator's zoom only on
/// the focused pane, so a re-zoom never hides a pane the split left focused.
pub(crate) async fn undo_split(
    graph: &shux_core::graph::GraphHandle,
    new_pane: shux_core::model::PaneId,
    prior: Option<SplitUndo>,
) {
    let _ = graph
        .atomically(move |g| {
            let Some(prior) = prior else {
                let _ = g.destroy_pane(new_pane, None);
                return;
            };
            let window = || {
                g.current()
                    .windows
                    .get(&prior.window)
                    .map(|w| (w.active_pane, w.layout.zoom.as_ref().map(|z| z.zoomed_pane)))
            };
            let (active, zoomed) = window().unzip();
            let focus_is_still_ours = active == Some(new_pane);
            // Destroying any pane unzooms its window, so a zoom the operator
            // chose meanwhile has to be read now and put back too.
            let operator_zoom = zoomed.flatten().filter(|z| *z != new_pane);

            // With the rest of the window killed meanwhile, a window holding
            // only a pane with no PTY is a phantom, so it goes, and its
            // session if empty.
            let _ = g.destroy_pane_and_empty_parents(new_pane);
            let Some((active, _)) = window() else {
                return;
            };
            // `destroy_pane` may already have landed on the prior pane;
            // focusing it again fires a transition out of nowhere.
            if focus_is_still_ours && active != prior.active_pane {
                let _ = g.focus_pane(prior.active_pane);
            }
            let rezoom = match operator_zoom {
                Some(z) => Some((z, z)),
                None => prior.zoomed_pane.map(|z| (z, prior.active_pane)),
            };
            if let Some((z, focused)) = rezoom {
                let _ = g.zoom_pane_if_focused(z, focused);
            }
        })
        .await;
}

/// A window whose PTY is not started yet, with what undoing it must put back.
pub(crate) struct NewWindow {
    pub(crate) session: shux_core::model::SessionId,
    pub(crate) window: shux_core::model::WindowId,
    pub(crate) pane: shux_core::model::PaneId,
    prior_focus: Option<shux_core::model::WindowId>,
}

/// Creating a window focuses it, and destroying one focuses the session's
/// first window, so a failed create has to hand focus back itself. `title`
/// `None` takes the session's default name for what the window runs.
fn create_in(
    g: &shux_core::graph::SessionGraph,
    session: shux_core::model::SessionId,
    title: Option<String>,
    cwd: PathBuf,
    command: Vec<String>,
) -> Result<NewWindow, shux_core::graph::GraphError> {
    let snap = g.current();
    let title = title.unwrap_or_else(|| snap.default_window_title(&session, &command, &cwd));
    let prior_focus = snap.sessions.get(&session).map(|s| s.active_window);
    let window = g.create_window_with_command(session, title, cwd, command)?;
    let pane = g
        .current()
        .windows
        .get(&window)
        .map(|w| w.active_pane)
        .ok_or(shux_core::graph::GraphError::WindowNotFound(window))?;
    Ok(NewWindow {
        session,
        window,
        pane,
        prior_focus,
    })
}

/// Creates a window, reading its name, the focus it takes and its pane in the
/// same step.
pub(crate) async fn create_window_noting_focus(
    graph: &shux_core::graph::GraphHandle,
    session: shux_core::model::SessionId,
    title: Option<String>,
    cwd: PathBuf,
    command: Vec<String>,
) -> Result<NewWindow, shux_core::graph::GraphError> {
    graph
        .atomically(move |g| create_in(g, session, title, cwd, command))
        .await
        .and_then(|created| created)
}

/// Like [`create_window_noting_focus`], unless the session already has a
/// window called `name`, decided in the same step: then `Ok(Err(that window))`.
pub(crate) async fn ensure_window_noting_focus(
    graph: &shux_core::graph::GraphHandle,
    session: shux_core::model::SessionId,
    name: String,
    cwd: PathBuf,
    command: Vec<String>,
) -> Result<Result<NewWindow, shux_core::model::WindowId>, shux_core::graph::GraphError> {
    graph
        .atomically(
            move |g| match g.current().find_window_by_name(&session, &name) {
                Some(w) => Ok(Err(w.id)),
                None => create_in(g, session, Some(name), cwd, command).map(Ok),
            },
        )
        .await
        .and_then(|created| created)
}

/// Destroys the pane of a window whose PTY never started, then the window and
/// the session if that leaves them empty. Focus goes back only if it is still
/// on that window, decided in the same step, so a focus chosen while the PTY
/// was starting stays.
pub(crate) async fn undo_window_create(graph: &shux_core::graph::GraphHandle, created: NewWindow) {
    let _ = graph
        .atomically(move |g| {
            let active = || {
                g.current()
                    .sessions
                    .get(&created.session)
                    .map(|s| s.active_window)
            };
            let focus_is_still_ours = active() == Some(created.window);
            let _ = g.destroy_pane_and_empty_parents(created.pane);
            if focus_is_still_ours
                && let Some(prev) = created.prior_focus
                && active().is_some_and(|now| now != prev)
            {
                let _ = g.focus_window(prev, None);
            }
        })
        .await;
}

/// Like [`spawn_pane_pty`] but arms `cast_recorder` (a pre-opened recorder) BEFORE the read loop
/// starts, so the recording captures the child's very first bytes — alt-screen setup, initial
/// geometry, early output — with no post-spawn race (task 083 cast; council: arm at spawn).
#[expect(clippy::too_many_arguments, reason = "independent inputs")]
pub(crate) async fn spawn_pane_pty_with_recorder(
    pane_id: shux_core::model::PaneId,
    cwd: PathBuf,
    command: Vec<String>,
    size: shux_pty::handle::PtySize,
    extra_env: Vec<(String, String)>,
    env_clear: bool,
    io_state: Arc<Mutex<PaneIoState>>,
    shutdown: tokio_util::sync::CancellationToken,
    graph: shux_core::graph::GraphHandle,
    cast_recorder: Option<Prepared>,
) -> Result<(), shux_pty::PtyError> {
    // One spawn per pane, decided before anything forks. A second spawn
    // waits for one in flight and reports its outcome, or finds the pane
    // already ran and leaves it.
    let ticket = {
        let mut in_flight = spawning();
        match in_flight.get(&pane_id) {
            Some(first) => Err(first.clone()),
            None => {
                let (tx, rx) = tokio::sync::watch::channel(None);
                in_flight.insert(pane_id, rx);
                Ok(SpawnTicket {
                    pane_id,
                    tx,
                    ok: false,
                })
            }
        }
    };
    let mut ticket = match ticket {
        Ok(ticket) => ticket,
        Err(mut first) => {
            let ok = matches!(
                first.wait_for(Option::is_some).await.as_deref(),
                Ok(Some(true))
            );
            return if ok {
                Ok(())
            } else {
                Err(pane_gone(
                    pane_id,
                    &"a concurrent spawn of this pane failed",
                ))
            };
        }
    };
    // Under the ticket, so every earlier spawn has installed. An incarnation
    // outlives the program's exit and goes only with the pane.
    if io_state.lock().await.incarnations.contains_key(&pane_id) {
        ticket.ok = true;
        return Ok(());
    }
    // A pane given no size of its own starts at its rect, not 80x24.
    let default = shux_pty::handle::PtySize::default();
    let size = if (size.cols, size.rows) == (default.cols, default.rows) {
        crate::attach::spawn_size(&graph, &io_state, pane_id)
            .await
            .unwrap_or(size)
    } else {
        size
    };
    let spawned = spawn_pane_pty_unshared(
        pane_id,
        cwd,
        command,
        size,
        extra_env,
        env_clear,
        io_state.clone(),
        shutdown,
        graph,
        cast_recorder,
    )
    .await;
    // Recorded before the ticket goes, so a waiter never sees neither.
    if spawned.is_err() {
        let mut state = io_state.lock().await;
        if !state.incarnations.contains_key(&pane_id) {
            state.failed_spawns.insert(pane_id);
        }
    }
    ticket.ok = spawned.is_ok();
    spawned
}

type SpawnOutcome = tokio::sync::watch::Receiver<Option<bool>>;

/// A spawn of `pane_id` is under way.
pub(crate) fn spawn_in_flight(pane_id: shux_core::model::PaneId) -> bool {
    spawning().contains_key(&pane_id)
}

/// Spawns in flight, by pane. Its own lock, never held across an await:
/// spawns must not queue behind the io lock to learn they are redundant.
fn spawning()
-> std::sync::MutexGuard<'static, std::collections::HashMap<shux_core::model::PaneId, SpawnOutcome>>
{
    static SPAWNING: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<shux_core::model::PaneId, SpawnOutcome>>,
    > = std::sync::LazyLock::new(Default::default);
    SPAWNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The in-flight mark for one spawn. Released however the spawn ends —
/// returned, cancelled or panicked — and publishes its outcome to waiters.
struct SpawnTicket {
    pane_id: shux_core::model::PaneId,
    tx: tokio::sync::watch::Sender<Option<bool>>,
    ok: bool,
}

impl Drop for SpawnTicket {
    fn drop(&mut self) {
        spawning().remove(&self.pane_id);
        let _ = self.tx.send(Some(self.ok));
    }
}

#[expect(clippy::too_many_arguments, reason = "independent inputs")]
async fn spawn_pane_pty_unshared(
    pane_id: shux_core::model::PaneId,
    cwd: PathBuf,
    command: Vec<String>,
    size: shux_pty::handle::PtySize,
    extra_env: Vec<(String, String)>,
    env_clear: bool,
    io_state: Arc<Mutex<PaneIoState>>,
    shutdown: tokio_util::sync::CancellationToken,
    graph: shux_core::graph::GraphHandle,
    cast_recorder: Option<Prepared>,
) -> Result<(), shux_pty::PtyError> {
    let (argv, env) = resolve_pane_spawn(command, &daemon_shell_config(), extra_env, env_clear);
    let mut config = if argv.is_empty() {
        shux_pty::handle::PtyConfig::default_shell(cwd)
    } else {
        shux_pty::handle::PtyConfig::with_command(argv, cwd)
    };
    config.size = size;
    config.env = env;
    if !env_clear {
        // Which pane a program runs in, so a shux call from it can tell its
        // own pane from its target. Ahead of the caller's own entries.
        config
            .env
            .insert(0, ("SHUX_PANE_ID".to_string(), pane_id.to_string()));
    }
    // A fresh OSC 7577 token per incarnation, last so no caller entry overrides
    // it. A cleared environment (lens scratch) gets none: nothing there resumes.
    let token = if env_clear {
        None
    } else {
        let token = crate::program_resume::Token::mint().map_err(shux_pty::PtyError::Spawn)?;
        config.env.push(token.env());
        Some(token)
    };
    config.env_clear = env_clear;
    let mut handle = shux_pty::handle::PtyHandle::spawn(&config)?;
    let input = handle.input_writer()?;
    let pid = handle.pid();

    let (write_tx, write_rx) = crate::pane_input::channel();
    let (reply_tx, reply_rx) = mpsc::channel::<Vec<u8>>(16);
    let (resize_tx, resize_rx) = mpsc::channel::<ResizeRequest>(16);
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let mut vt = shux_vt::VirtualTerminal::new(size.rows as usize, size.cols as usize);
    let probe = handle.output_probe();

    static NEXT_INCARNATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let incarnation = NEXT_INCARNATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut status_flush = None;
    // Before the claim: a claim clears an exited pane's exit and announces a
    // respawn. The check under the io lock below still covers a shutdown that
    // lands in between.
    if shutdown.is_cancelled() {
        discard_child(handle);
        return Err(pane_gone(pane_id, &"the daemon is shutting down"));
    }
    match graph.claim_pane_pty(pane_id, incarnation).await {
        Ok(true) => {}
        // A newer spawn owns the pane; it is the one that runs there.
        Ok(false) => {
            discard_child(handle);
            return Ok(());
        }
        Err(e) => {
            discard_child(handle);
            return Err(pane_gone(pane_id, &e));
        }
    }
    // A restored pane's saved scrollback, laid in before its program's output
    // is read, off the io lock.
    let (budget, history) = {
        let state = io_state.lock().await;
        (
            state.history_budget.clone(),
            state.pending_histories.get(&pane_id).cloned(),
        )
    };
    let scrollback = daemon_scrollback_config();
    vt.set_history_budget(budget);
    vt.set_history_limit(scrollback.pane_bytes);
    if let Some(history) = history {
        let seeded = tokio::task::spawn_blocking(move || {
            vt.seed_history(&history);
            vt
        })
        .await;
        vt = match seeded {
            Ok(vt) => vt,
            Err(e) => {
                discard_child(handle);
                return Err(shux_pty::PtyError::Spawn(std::io::Error::other(e)));
            }
        };
    }
    // LENS-R-003: seed the per-pane revision watch with the VT's initial
    // (content_revision=1, last_mutation_ns=creation time). The initial
    // receiver is dropped; P3 subscribers call `subscribe()` on the stored
    // sender (send_if_modified still updates the retained value with no
    // receivers attached).
    let initial_rev = PaneRevision {
        content_revision: vt.content_revision(),
        last_mutation_ns: vt.last_mutation_ns(),
    };
    let (rev_tx, _rev_rx) = watch::channel(initial_rev);
    let pane_shutdown;
    {
        let mut state = io_state.lock().await;
        // Daemon shutdown cancels this token before it collects the panes to
        // wait for, so an install after that would go unwaited.
        if shutdown.is_cancelled() {
            drop(state);
            discard_child(handle);
            return Err(pane_gone(pane_id, &"the daemon is shutting down"));
        }
        if state
            .incarnations
            .get(&pane_id)
            .is_some_and(|&installed| installed > incarnation)
        {
            drop(state);
            discard_child(handle);
            return Ok(());
        }
        // While the workspace is saved, panes outlive root until the last save.
        pane_shutdown = if state.persist.is_enabled() {
            state.pane_lifetime.child_token()
        } else {
            shutdown.child_token()
        };
        if let Some(old) = state.shutdowns.insert(pane_id, pane_shutdown.clone()) {
            old.cancel();
        }
        vt.set_program_status_enabled(state.program_status_enabled);
        vt.set_osc52_max_bytes(state.clipboard_config.effective_max_bytes());
        let status = vt.program_status_publication();
        let status_generation = status.generation;
        state.incarnations.insert(pane_id, incarnation);
        state.failed_spawns.remove(&pane_id);
        state.writers.insert(pane_id, write_tx);
        state.replies.insert(pane_id, reply_tx);
        match &probe {
            Ok(probe) => {
                state.sync_gates.insert(pane_id, probe.clone());
            }
            Err(e) => {
                // Without a probe the sweep cannot see pending output, and
                // releases on time alone.
                tracing::warn!(%pane_id, error = %e, "no output probe for the sync gate");
                state.sync_gates.remove(&pane_id);
            }
        }
        state.resizers.insert(pane_id, resize_tx);
        state.requested_sizes.remove(&pane_id);
        state
            .mouse_release_written
            .retain(|(p, _), _| *p != pane_id);
        // Now resizable: a pane created from the CLI takes its rect.
        state.clients.touch();
        state.pty_done.insert(pane_id, done_rx);
        state.pending_histories.remove(&pane_id);
        if let Some(notice) = state.pending_notices.remove(&pane_id) {
            vt.print_notice(&notice);
        }
        state.persist.note_process(pane_id, pid);
        state.resumed_leaders.remove(&pane_id);
        match token {
            Some(token) => {
                state
                    .resume
                    .insert(pane_id, crate::program_resume::PaneResume::new(token, pid));
            }
            None => {
                state.resume.remove(&pane_id);
            }
        }
        let replaced = state.vts.insert(pane_id, vt).is_some();
        // `pane.respawned` fired before this terminal replaced the old one.
        state.attention_wake.notify_one();
        state.status_sealed.remove(&pane_id);
        state.revisions.insert(pane_id, rev_tx);
        state.pty_pids.insert(pane_id, pid);
        // The slot outlives a respawn: the new terminal's newer generation
        // clears what the old program reported.
        match state.status.get(&pane_id) {
            Some(channel) => channel.publish(status),
            None => {
                let channel =
                    crate::program_status::StatusChannel::start(pane_id, status, graph.clone());
                state.status.insert(pane_id, channel);
            }
        }
        if replaced {
            status_flush = state
                .status
                .get(&pane_id)
                .map(|c| (c.flusher(), status_generation));
        }
        // Arm the cast recorder in the SAME lock, before the read task spawns, so no output can
        // race ahead of it (task 083).
        if let Some(rec) = cast_recorder
            && let Err(e) = rec.commit(pane_id, Some((size.cols, size.rows)))
        {
            tracing::error!(%pane_id, error = %e, "cast recorder not armed");
        }
    }

    // Best-effort: consumers see the old program's status cleared before the
    // new one can report.
    if let Some((flusher, generation)) = status_flush {
        flusher.flush(generation).await;
    }
    tokio::spawn(run_pane_pty_task(
        pane_id,
        handle,
        io_state.clone(),
        PtyTaskControl {
            incarnation,
            write_rx,
            reply_rx,
            resize_rx,
            shutdown: pane_shutdown,
            done_tx,
            input,
            probe: probe.ok(),
        },
        graph.clone(),
    ));

    // Destruction commits to the graph before it tears down IO: either the
    // pane is still here, or that teardown ran before the install above.
    if !graph.snapshot().panes.contains_key(&pane_id) {
        let mut state = io_state.lock().await;
        if state.is_current(pane_id, incarnation) {
            let (pulse, _done) = state.teardown_panes_collecting(&[pane_id], true);
            drop(state);
            pulse.bump();
        }
        return Err(pane_gone(
            pane_id,
            &"it was destroyed while its PTY started",
        ));
    }
    Ok(())
}

/// Kill and reap the child of a spawn that will not be installed.
fn discard_child(mut handle: shux_pty::handle::PtyHandle) {
    let _ = handle.kill();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(crate::patience::peer_patience(), handle.wait()).await;
    });
}

fn pane_gone(pane_id: shux_core::model::PaneId, why: &dyn std::fmt::Display) -> shux_pty::PtyError {
    shux_pty::PtyError::Spawn(std::io::Error::other(format!(
        "pane {pane_id} cannot take a PTY: {why}"
    )))
}

/// Turn a PTY spawn failure into an error whose hint matches the actual cause.
///
/// `spawn_failed`'s default hint — check `argv[0]` and the cwd — is right for
/// "No such file or directory" and wrong for everything else. `E2BIG` in
/// particular fires when `argv[0]` resolves perfectly and the cwd exists; the
/// command and the environment together are simply larger than `ARG_MAX`, and
/// no ceiling this process could impose would know that number (issue #125
/// follow-up).
pub(crate) fn spawn_failure(e: &shux_pty::PtyError) -> shux_rpc::RpcError {
    shux_rpc::RpcError::spawn_failed_with_hint(&e.to_string(), &spawn_failure_hint(e))
}

/// The same diagnosis as one flat string, for `state.apply`'s per-pane results —
/// `SpawnResult` has room for a message and not for a structured hint.
pub(crate) fn spawn_failure_message(e: &shux_pty::PtyError) -> String {
    format!("{e} — {}", spawn_failure_hint(e))
}

/// The status-bar line for a pane the attach UI could not start: the cause
/// first, since the bar cuts from the right, then the configured
/// `[shell].command` its split and new window ran, when there is one.
pub(crate) fn spawn_failure_notice(e: &shux_pty::PtyError) -> String {
    spawn_failure_notice_for(e, &daemon_shell_config())
}

fn spawn_failure_notice_for(
    e: &shux_pty::PtyError,
    shell: &shux_core::config::ShellConfig,
) -> String {
    let shux_pty::PtyError::Spawn(io) = e else {
        return e.to_string();
    };
    let detail = io.to_string();
    let cause = detail.split(" (os error").next().unwrap_or(&detail);
    match configured_shell_argv(shell) {
        Some(argv) => format!("{cause} ([shell].command `{}`)", argv[0]),
        None => format!("{cause} (starting the shell)"),
    }
}

fn spawn_failure_hint(e: &shux_pty::PtyError) -> String {
    spawn_failure_hint_for(&e.to_string(), &daemon_shell_config())
}

/// [`spawn_failure_hint`] with the config injected, so the diagnosis can be
/// tested without a process-global `OnceLock` that no test can reset.
fn spawn_failure_hint_for(detail: &str, shell: &shux_core::config::ShellConfig) -> String {
    if detail.contains("Argument list too long") {
        "the command's arguments and environment together exceed the kernel's \
         ARG_MAX; shorten the command or the environment"
            .to_string()
    } else if detail.contains("Is a directory") || detail.contains("Permission denied") {
        // A directory as argv[0] reports EACCES on Linux, and no amount of
        // chmod fixes that — so the two share a hint that covers both.
        "argv[0] is not an executable file this user can run (a directory, or \
         a file without the execute bit)"
            .to_string()
    } else {
        // Since issue #132 argv[0] can come from a file the user edited days
        // ago instead of the command line they just typed, and "check argv[0]"
        // does not say where to look. Naming the configured program is a fact,
        // not a diagnosis — it does not claim THIS pane used it, only that a
        // pane with no command of its own would.
        match configured_shell_argv(shell).map(|argv| argv[0].clone()) {
            Some(program) => format!(
                "check argv[0] resolves via PATH and cwd exists — note \
                 [shell].command in your shux config runs `{program}` for any \
                 pane with no command of its own"
            ),
            None => "check argv[0] resolves via PATH and cwd exists".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One read can end more commands than the terminal keeps for waiters:
    /// every end is still announced, in order.
    #[test]
    fn a_read_ending_more_commands_than_kept_announces_every_one() {
        let mut vt = shux_vt::VirtualTerminal::new(24, 80);
        let mut bytes = Vec::new();
        for n in 0..40 {
            bytes.extend(format!("\x1b]133;C;cmdline_url=c{n}\x07\x1b]133;D;{n}\x07").bytes());
        }
        vt.process(&bytes);
        let ended: Vec<_> = vt
            .take_command_ends()
            .into_iter()
            .map(|(c, text)| (c.exit_code, text))
            .collect();
        let want: Vec<_> = (0..40).map(|n| (Some(n), Some(format!("c{n}")))).collect();
        assert_eq!(ended, want);
        assert!(vt.take_command_ends().is_empty(), "announced twice");
    }

    // ── `[shell]` → pane spawn plan (issue #132) ──────────────────────
    //
    // The end-to-end proof lives in `tests/shell_config_e2e.rs`, which reads
    // real pane screens. These pin the branch table itself, including the two
    // precedence rules that are invisible on a screen.

    fn shell_cfg(command: &[&str], env: &[(&str, &str)]) -> shux_core::config::ShellConfig {
        shux_core::config::ShellConfig {
            command: command.iter().map(|s| s.to_string()).collect(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn configured_shell_command_becomes_a_default_panes_argv() {
        let (argv, _) = resolve_pane_spawn(
            Vec::new(),
            &shell_cfg(&["/bin/dash", "-l"], &[]),
            Vec::new(),
            false,
        );
        assert_eq!(argv, owned(&["/bin/dash", "-l"]));
    }

    #[test]
    fn an_empty_configured_command_keeps_the_dollar_shell_default() {
        // Empty argv is the signal `PtyConfig::default_shell` reads as
        // "$SHELL -l -i". Anything else here would hardcode a shell.
        let (argv, _) = resolve_pane_spawn(Vec::new(), &shell_cfg(&[], &[]), Vec::new(), false);
        assert!(argv.is_empty(), "{argv:?}");
    }

    #[test]
    fn a_blank_configured_program_is_not_a_configured_shell() {
        // `[""]` and `["   "]` parse and validate — the schema is `Vec<String>`
        // and nothing there knows what a program name is. Treating them as an
        // override execs a blank program: the default pane dies while `--cmd`
        // keeps working off `$SHELL`, which is the drift this change removes.
        for blank in [vec![""], vec!["   "], vec!["\t"], vec!["", "-l"]] {
            let cfg = shell_cfg(&blank, &[]);
            assert!(configured_shell_argv(&cfg).is_none(), "{blank:?}");
            let (argv, _) = resolve_pane_spawn(Vec::new(), &cfg, Vec::new(), false);
            assert!(argv.is_empty(), "{blank:?} should fall back to $SHELL");
        }
    }

    #[test]
    fn a_blank_argument_after_a_real_program_is_kept() {
        // Only argv[0] names the program. An empty ARGUMENT is legitimate and
        // must survive — the blank rule is about the program, not the argv.
        let cfg = shell_cfg(&["/bin/sh", "", "-l"], &[]);
        assert_eq!(
            configured_shell_argv(&cfg),
            Some(owned(&["/bin/sh", "", "-l"]))
        );
    }

    #[test]
    fn the_status_bar_notice_names_the_program_and_drops_the_errno() {
        let enoent = || shux_pty::PtyError::Spawn(std::io::Error::from_raw_os_error(2));
        assert_eq!(
            spawn_failure_notice_for(&enoent(), &shell_cfg(&["/usr/bin/typo", "-l"], &[])),
            "No such file or directory ([shell].command `/usr/bin/typo`)"
        );
        assert_eq!(
            spawn_failure_notice_for(&enoent(), &shell_cfg(&[], &[])),
            "No such file or directory (starting the shell)"
        );
        // Not a spawn error: no program to blame.
        let open = shux_pty::PtyError::Open(std::io::Error::other("out of ptys"));
        assert_eq!(
            spawn_failure_notice_for(&open, &shell_cfg(&["/usr/bin/typo"], &[])),
            "failed to open PTY: out of ptys"
        );
    }

    /// The status bar cuts a notice from the right, so on a 40-column
    /// client a long path must not push the reason off the end.
    #[test]
    fn a_long_program_path_leaves_the_reason_on_a_narrow_bar() {
        let path = format!("/opt/{}/zsh-custom-build", "nested/".repeat(14));
        let enoent = shux_pty::PtyError::Spawn(std::io::Error::from_raw_os_error(2));
        let notice = format!(
            "split failed: {}",
            spawn_failure_notice_for(&enoent, &shell_cfg(&[&path], &[]))
        );
        let visible: String = notice.chars().take(39).collect();
        assert!(
            visible.contains("No such file or directory"),
            "a 40-column bar shows {visible:?}"
        );
    }

    #[test]
    fn a_blank_configured_program_gets_no_config_note_in_the_hint() {
        // It is not the configured shell, so naming it would be a lie.
        let hint = spawn_failure_hint_for(
            "failed to spawn child process: No such file or directory (os error 2)",
            &shell_cfg(&["   "], &[]),
        );
        assert_eq!(hint, "check argv[0] resolves via PATH and cwd exists");
    }

    #[test]
    fn an_explicit_command_is_never_replaced_by_the_configured_shell() {
        let (argv, _) = resolve_pane_spawn(
            owned(&["nvim", "a.rs"]),
            &shell_cfg(&["/bin/dash", "-l"], &[]),
            Vec::new(),
            false,
        );
        assert_eq!(argv, owned(&["nvim", "a.rs"]));
    }

    #[test]
    fn configured_env_is_injected_into_every_pane() {
        let (_, env) = resolve_pane_spawn(
            Vec::new(),
            &shell_cfg(&[], &[("LC_ALL", "en_US.UTF-8")]),
            Vec::new(),
            false,
        );
        assert_eq!(env, vec![("LC_ALL".to_string(), "en_US.UTF-8".to_string())]);
    }

    #[test]
    fn a_callers_explicit_env_wins_over_the_configured_env() {
        // `PtyHandle::spawn` applies `config.env` in order and the last write
        // wins, so the caller's entry must come SECOND, not merely be present.
        let (_, env) = resolve_pane_spawn(
            Vec::new(),
            &shell_cfg(&[], &[("LC_ALL", "from-config")]),
            vec![("LC_ALL".to_string(), "from-caller".to_string())],
            false,
        );
        assert_eq!(
            env,
            vec![
                ("LC_ALL".to_string(), "from-config".to_string()),
                ("LC_ALL".to_string(), "from-caller".to_string()),
            ]
        );
    }

    #[test]
    fn env_clear_callers_get_no_configured_env_at_all() {
        // `env_clear` exists to give the scratch gate runner an environment
        // containing ONLY its own plan. User config leaking in would defeat it.
        let (_, env) = resolve_pane_spawn(
            Vec::new(),
            &shell_cfg(&[], &[("LC_ALL", "from-config")]),
            vec![("PATH".to_string(), "/usr/bin".to_string())],
            true,
        );
        assert_eq!(env, vec![("PATH".to_string(), "/usr/bin".to_string())]);
    }

    #[test]
    fn a_failed_spawn_names_the_configured_shell_as_a_place_to_look() {
        // argv[0] can now come from a file the user edited days ago. "check
        // argv[0]" alone does not say where to look.
        let hint = spawn_failure_hint_for(
            "failed to spawn child process: No such file or directory (os error 2)",
            &shell_cfg(&["/usr/bin/zsh-typo", "-l"], &[]),
        );
        assert!(hint.contains("[shell].command"), "{hint}");
        assert!(hint.contains("/usr/bin/zsh-typo"), "{hint}");
    }

    #[test]
    fn a_failed_spawn_says_nothing_about_config_when_there_is_none() {
        let hint = spawn_failure_hint_for(
            "failed to spawn child process: No such file or directory (os error 2)",
            &shell_cfg(&[], &[]),
        );
        assert_eq!(hint, "check argv[0] resolves via PATH and cwd exists");
    }

    #[test]
    fn the_argv_too_long_diagnosis_does_not_get_a_config_note() {
        // That failure is about total size, not about which program was named.
        let hint = spawn_failure_hint_for(
            "failed to spawn child process: Argument list too long (os error 7)",
            &shell_cfg(&["/bin/zsh"], &[]),
        );
        assert!(hint.contains("ARG_MAX"), "{hint}");
        assert!(!hint.contains("[shell].command"), "{hint}");
    }

    #[test]
    fn a_process_without_a_published_config_sees_plain_defaults() {
        // Every non-daemon process (the CLI client, these tests) reads this.
        // It must be the pre-issue-#132 behaviour, byte for byte.
        let shell = daemon_shell_config();
        assert!(shell.command.is_empty());
        assert!(shell.env.is_empty());
    }

    /// A pane whose PTY is installed again while its first task still runs
    /// must end up owned by the second task. The first, cancelled, must
    /// neither mark the pane exited nor tear down its successor's handles.
    /// (`spawn_pane_pty` leaves a started pane alone; this drives the install.)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_leaves_its_successor_alone() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("respawn").await;
        let spawn = || {
            spawn_pane_pty_unshared(
                pane,
                "/tmp".into(),
                vec!["sleep".into(), "30".into()],
                shux_pty::handle::PtySize::default(),
                Vec::new(),
                false,
                h.io.clone(),
                h.cancel.clone(),
                h.graph.clone(),
                None,
            )
        };
        spawn().await.unwrap();
        let first_done = h.io.lock().await.pty_done.remove(&pane).unwrap();
        spawn().await.unwrap();
        tokio::time::timeout(shux_testkit::BUDGET, first_done)
            .await
            .expect("the replaced task finishes")
            .ok();

        assert_eq!(
            h.graph.snapshot().panes[&pane].exit_status,
            None,
            "the successor is still running"
        );
        let state = h.io.lock().await;
        assert!(
            state.writers.contains_key(&pane),
            "successor writer removed"
        );
        assert!(
            state.shutdowns.contains_key(&pane),
            "successor shutdown removed"
        );
        drop(state);
        h.stop().await;
    }

    /// A program out of paste mode inside a paste whose end never came has
    /// left the paste: replies to it are no longer held. One that set the
    /// mode again in the same write may have done so before it read the
    /// paste's start, so the paste stays open and is still owed its end.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_program_that_left_paste_mode_gets_its_replies() {
        for (mode, owed) in [(r"\033[?2004l", false), (r"\033[?2004l\033[?2004h", true)] {
            let h = crate::rpc::test_harness::RpcHarness::new();
            let (_s, _w, pane) = h.seed_session("replies").await;
            // The program asks for its cursor only after reading the
            // paste's start, then prints MARK, so the reply's fate is decided
            // before MARK shows. A held reply comes out behind the paste's end.
            let script = format!(
                r#"stty raw -echo; printf '\033[?2004h'; printf 'REA%sDY' ''; IFS= read -r -d '~' _; printf '{mode}\033[6nMA%sRK' ''; IFS= read -r -d R x; case $x in *201~*) echo HELD-REPLY;; *) echo GOT-REPLY;; esac; sleep 30"#
            );
            spawn_pane_pty_unshared(
                pane,
                "/tmp".into(),
                vec!["bash".into(), "-c".into(), script],
                shux_pty::handle::PtySize::default(),
                Vec::new(),
                false,
                h.io.clone(),
                h.cancel.clone(),
                h.graph.clone(),
                None,
            )
            .await
            .unwrap();
            let io = &h.io;
            let screen_shows = |needle: &'static str| {
                shux_testkit::wait_for_async(needle, move || async move {
                    let text = io.lock().await.vts[&pane].capture_text(None);
                    text.contains(needle).then_some(text)
                })
            };
            screen_shows("READY").await;
            let writer = {
                let mut state = h.io.lock().await;
                let program = state.incarnations[&pane];
                state.open_pastes.insert(
                    pane,
                    crate::pane_io::OpenPaste {
                        program,
                        client: 1,
                        paste: 1,
                    },
                );
                state.writers[&pane].clone()
            };
            writer.send(PASTE_START.to_vec()).await.unwrap();
            screen_shows("MARK").await;
            let open = h.io.lock().await.open_paste(pane);
            assert_eq!(open.is_some(), owed, "{mode}: owed an end");
            if owed {
                writer.send(PASTE_END.to_vec()).await.unwrap();
            }
            let text = screen_shows("-REPLY").await;
            let expected = if owed { "HELD-REPLY" } else { "GOT-REPLY" };
            assert!(text.contains(expected), "{mode}: {}", text.trim());
            h.stop().await;
        }
    }

    /// Input held for a program that stopped reading keeps its order, except
    /// that Ctrl-C voids what is before it where the terminal signals on it
    /// (#413).
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn only_ctrl_c_typed_in_line_mode_overtakes_held_input() {
        let lines = "a pasted line\n".repeat(400).into_bytes();
        for (case, mode, pasted, brackets, voided) in [
            ("typed in line mode", "sane", false, "h", true),
            ("typed in raw mode", "raw", false, "h", false),
            ("in a paste", "sane", true, "h", false),
            // As after a paste whose end never came.
            ("after paste mode went off", "sane", true, "l", true),
        ] {
            let h = crate::rpc::test_harness::RpcHarness::new();
            let (_s, _w, pane) = h.seed_session("held").await;
            let dir = tempfile::tempdir().unwrap();
            let gate = shux_testkit::gate(dir.path(), "gate");
            let got = dir.path().join("got");
            let sent = if pasted {
                [
                    [PASTE_START, &lines].concat(),
                    vec![0x03],
                    [b"tail".as_slice(), PASTE_END].concat(),
                ]
            } else {
                [lines.clone(), vec![0x03], b"tail".to_vec()]
            };
            let want = if voided {
                sent[2].clone()
            } else {
                sent.concat()
            };
            // The signal itself is ignored, so the program can go on to read.
            let script = format!(
                "trap '' INT; stty {mode} -echo; printf '\\033[?2004{brackets}REA%sDY' ''; read -r _ < '{}'; \
                 stty raw; head -c {} > '{}'; printf 'DO%sNE' ''; exec cat > /dev/null",
                gate.display(),
                want.len(),
                got.display()
            );
            spawn_pane_pty_unshared(
                pane,
                "/tmp".into(),
                vec!["bash".into(), "-c".into(), script],
                shux_pty::handle::PtySize::default(),
                Vec::new(),
                false,
                h.io.clone(),
                h.cancel.clone(),
                h.graph.clone(),
                None,
            )
            .await
            .unwrap();
            let shows = |text: &'static str| {
                let io = h.io.clone();
                shux_testkit::wait_until_async(text, move || {
                    let io = io.clone();
                    async move { io.lock().await.vts[&pane].capture_text(None).contains(text) }
                })
            };
            shows("READY").await;
            let writer = h.io.lock().await.writers[&pane].clone();
            for chunk in sent {
                writer.send(chunk).await.unwrap();
            }
            // In order: with the last one taken, the Ctrl-C has been handled,
            // in the mode it was typed in.
            shux_testkit::wait_until_async("the pane to take its input", || async {
                writer.queued() == 0
            })
            .await;
            shux_testkit::open_gate(&gate);
            shows("DONE").await;
            assert_eq!(
                String::from_utf8_lossy(&std::fs::read(&got).unwrap()),
                String::from_utf8_lossy(&want),
                "Ctrl-C {case}"
            );
            h.stop().await;
        }
    }

    /// What the program has room for when Ctrl-C arrives is written first, not
    /// dropped with what is held.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn input_the_program_has_room_for_goes_before_an_interrupt_key() {
        let config = shux_pty::PtyConfig::with_command(
            vec![
                "sh".into(),
                "-c".into(),
                "stty raw -echo; echo; exec cat".into(),
            ],
            "/tmp".into(),
        );
        let mut program = shux_pty::PtyHandle::spawn(&config).unwrap();
        let mut input = program.input_writer().unwrap();
        let mut buf = [0; 64];
        assert_ne!(program.read(&mut buf).await.unwrap(), 0, "raw by now");

        let mut q = PtyInputQueue::default();
        q.push_input(b"make ".to_vec().into());
        q.push_input(b"test\r".to_vec().into());
        q.write_ready(&mut input);
        assert!(q.is_empty(), "nothing had to wait");
        let mut got = Vec::new();
        while got.len() < 10 {
            let n = program.read(&mut buf).await.unwrap();
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, b"make test\r");
    }

    /// Two interrupt keys behind a long input that is not read both arrive.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn send_keys_delivers_every_interrupt_key_past_held_input() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("keys").await;
        // Blocked except while it waits: perl leaves a signal that lands just
        // before a sleep until that sleep ends.
        let script = r#"use POSIX; my $keys = POSIX::SigSet->new(SIGINT, SIGTSTP);
            sigprocmask(SIG_BLOCK, $keys);
            $SIG{INT} = sub { syswrite STDOUT, "<int>" };
            $SIG{TSTP} = sub { syswrite STDOUT, "<stop>" };
            syswrite STDOUT, "READY"; sigsuspend(POSIX::SigSet->new) while 1;"#;
        spawn_pane_pty_unshared(
            pane,
            "/tmp".into(),
            vec!["perl".into(), "-e".into(), script.into()],
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            h.cancel.clone(),
            h.graph.clone(),
            None,
        )
        .await
        .unwrap();
        let shows = async |text: &str| {
            shux_testkit::wait_until_async(text, || async {
                h.io.lock().await.vts[&pane]
                    .capture_text(None)
                    .contains(text)
            })
            .await;
        };
        shows("READY").await;
        let long = "a pasted line\n".repeat(400);
        for keys in [
            serde_json::json!({ "pane_id": pane.to_string(), "text": long }),
            serde_json::json!({ "pane_id": pane.to_string(), "data": "Aw==" }),
            serde_json::json!({ "pane_id": pane.to_string(), "data": "Gg==" }),
        ] {
            crate::rpc::test_harness::dispatch_ok(&h.router, "pane.send_keys", keys).await;
        }
        shows("<int>").await;
        shows("<stop>").await;
        h.stop().await;
    }

    /// A program that reads nothing holds senders back once a bounded number
    /// of bytes waits for it, however few messages carry them, and a held
    /// sender goes through once the program reads again (#198).
    #[tokio::test(flavor = "multi_thread")]
    async fn input_for_a_pane_that_reads_nothing_is_bounded_in_bytes() {
        const CHUNK: usize = 1 << 20;
        // The 16 MiB budget plus the kernel's own buffer, with room to spare.
        const BOUND: usize = 32 << 20;
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("backlog").await;
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        let made = std::process::Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo failed");
        // Raw mode: a canonical-mode tty discards input past a full line
        // instead of pushing back, which would drain the queue.
        let script = format!(
            "stty raw -echo; printf 'REA%sDY' ''; read -r _ < '{}'; exec cat > /dev/null",
            gate.display()
        );
        spawn_pane_pty_unshared(
            pane,
            "/tmp".into(),
            vec!["bash".into(), "-c".into(), script],
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            h.cancel.clone(),
            h.graph.clone(),
            None,
        )
        .await
        .unwrap();
        let io = &h.io;
        shux_testkit::wait_for_async("READY", || async {
            io.lock().await.vts[&pane]
                .capture_text(None)
                .contains("READY")
                .then_some(())
        })
        .await;

        let writer = h.io.lock().await.writers[&pane].clone();
        let mut queued = 0;
        loop {
            match writer.try_send(vec![b'x'; CHUNK]) {
                Ok(()) => queued += CHUNK,
                Err(mpsc::error::TrySendError::Full(_)) => break,
                Err(mpsc::error::TrySendError::Closed(_)) => panic!("the pane closed"),
            }
            assert!(
                queued <= BOUND,
                "{} MiB queued for a program that reads nothing, and senders are not held back",
                queued >> 20
            );
        }

        let held = tokio::spawn({
            let writer = writer.clone();
            async move { writer.send(b"last".to_vec()).await }
        });
        std::fs::write(&gate, b"go\n").unwrap();
        tokio::time::timeout(shux_testkit::BUDGET, held)
            .await
            .expect("the held sender goes through once the program reads")
            .unwrap()
            .unwrap();
        h.stop().await;
    }

    /// A recorder the successor armed at spawn belongs to the successor; the
    /// replaced task's exit must not finish it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_does_not_finish_its_successors_recorder() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("respawn-rec").await;
        let dir = tempfile::tempdir().unwrap();
        let spawn = |rec| {
            spawn_pane_pty_unshared(
                pane,
                "/tmp".into(),
                vec!["sleep".into(), "30".into()],
                shux_pty::handle::PtySize::default(),
                Vec::new(),
                false,
                h.io.clone(),
                h.cancel.clone(),
                h.graph.clone(),
                rec,
            )
        };
        spawn(None).await.unwrap();
        let first_done = h.io.lock().await.pty_done.remove(&pane).unwrap();
        let recordings = h.io.lock().await.recordings.clone();
        let rec = recordings
            .prepare(&dir.path().join("s.cast"), true, None)
            .await
            .unwrap();
        let (outcome, _) = recordings.watch(rec.id()).unwrap();
        spawn(Some(rec)).await.unwrap();
        tokio::time::timeout(shux_testkit::BUDGET, first_done)
            .await
            .expect("the replaced task finishes")
            .ok();
        // A predecessor's end is decided under the lock this tee takes, so
        // by the time the fence is admitted, any such end has happened.
        crate::pane_record::tee_pane_recorders(&h.io, pane, None, b"FENCE", &h.cancel).await;
        let cast = dir.path().join("s.cast");
        shux_testkit::wait_until_async("the recorder to reach the fence or stop", || async {
            outcome.borrow().finalized
                || std::fs::read_to_string(&cast).is_ok_and(|c| c.contains("FENCE"))
        })
        .await;
        let now = outcome.borrow().clone();
        assert!(
            now.ended_by.is_none() && !now.finalized,
            "the successor's recording was ended by its predecessor: {now:?}"
        );
        h.stop().await;
    }

    /// A pane killed while recording has no successor: its recording must
    /// finish, or a recorder without a duration waits forever.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_torn_down_with_its_pane_finishes_its_recorder() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("kill-rec").await;
        let dir = tempfile::tempdir().unwrap();
        let recordings = h.io.lock().await.recordings.clone();
        let rec = recordings
            .prepare(&dir.path().join("k.cast"), true, None)
            .await
            .unwrap();
        let (mut outcome, _) = recordings.watch(rec.id()).unwrap();
        spawn_pane_pty_with_recorder(
            pane,
            "/tmp".into(),
            vec!["sleep".into(), "30".into()],
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            h.cancel.clone(),
            h.graph.clone(),
            Some(rec),
        )
        .await
        .unwrap();
        // What pane.kill does: tear the pane down, VT and all.
        let (_pulse, done) = h.io.lock().await.teardown_panes_collecting(&[pane], true);
        for rx in done {
            let _ = tokio::time::timeout(shux_testkit::BUDGET, rx).await;
        }
        let ended = tokio::time::timeout(shux_testkit::BUDGET, outcome.wait_for(|o| o.finalized))
            .await
            .expect("the killed pane's recording never finished")
            .unwrap()
            .clone();
        assert_eq!(
            (ended.status, ended.ended_by),
            (
                crate::pane_record::PaneRecordStatus::Complete,
                Some(crate::pane_record::EndedBy::PaneExit)
            ),
            "a recording on a killed pane ended other than complete"
        );
        h.stop().await;
    }

    /// What a program changes on its screen is told to the clients waiting
    /// for its answer, and output that shows nothing is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn output_answers_the_client_that_typed() {
        use tokio::io::AsyncWriteExt as _;
        let h = crate::rpc::test_harness::RpcHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let gate = shux_testkit::gate(dir.path(), "exit");
        let (_s, pane, _resizer) = deep_pane(&h, &gate, std::time::Duration::MAX).await;
        let client: Arc<tokio::sync::Notify> = Arc::default();
        let answered = || futures::FutureExt::now_or_never(client.notified()).is_some();
        let mut program = tokio::fs::File::options()
            .write(true)
            .open(&gate)
            .await
            .unwrap();
        // A line, then a mode change alone.
        for (output, paste_mode) in [("ready\n\x1b[?2004h", true), ("\x1b[?2004l", false)] {
            program.write_all(output.as_bytes()).await.unwrap();
            program.flush().await.unwrap();
            shux_testkit::wait_until_async("the pane to read the mode change", || async {
                h.io.lock().await.vts[&pane].modes().bracketed_paste == paste_mode
            })
            .await;
            if paste_mode {
                let mut state = h.io.lock().await;
                state.await_answer(pane, &client, 1);
                state.awaited[0].until += shux_testkit::BUDGET;
            }
        }
        assert!(!answered(), "output that shows nothing was an answer");
        program.write_all(b"typed\n").await.unwrap();
        program.flush().await.unwrap();
        shux_testkit::wait_until_async("the line to count as the answer", || async { answered() })
            .await;
        h.stop().await;
    }

    /// A pane running `cat gate`, with some history, whose rewraps count as
    /// slow past `slow`, and its resize queue.
    async fn deep_pane(
        h: &crate::rpc::test_harness::RpcHarness,
        gate: &std::path::Path,
        slow: std::time::Duration,
    ) -> (
        shux_core::model::SessionId,
        shux_core::model::PaneId,
        mpsc::Sender<ResizeRequest>,
    ) {
        let name = format!("deep-{}", slow.as_nanos());
        let (session, _w, pane) = h.seed_session(&name).await;
        spawn_pane_pty_unshared(
            pane,
            "/tmp".into(),
            vec!["cat".into(), gate.display().to_string()],
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            h.cancel.clone(),
            h.graph.clone(),
            None,
        )
        .await
        .unwrap();
        let mut state = h.io.lock().await;
        state.resize_hold.slow = slow;
        let vt = state.vts.get_mut(&pane).unwrap();
        for n in 0..200 {
            vt.process(format!("{n} {}界界界\r\n", "history ".repeat(n % 30)).as_bytes());
        }
        (session, pane, state.resizers[&pane].clone())
    }

    /// Until the pane's task has read every size sent to it. It spins because a
    /// timed wait would advance a paused clock.
    async fn sizes_read(resizer: &mpsc::Sender<ResizeRequest>) {
        while resizer.capacity() < resizer.max_capacity() {
            tokio::task::yield_now().await;
        }
    }

    /// A drag costs a pane with a slow history one rewrap, a caller waiting for
    /// its size gets it at once, and a program that ends leaves the last one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deep_pane_takes_only_the_size_a_drag_ends_on() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let gate = shux_testkit::gate(dir.path(), "exit");
        let (_s, pane, resizer) = deep_pane(&h, &gate, std::time::Duration::ZERO).await;
        let ask = |cols, ack| {
            let size = shux_pty::handle::PtySize::new(cols, 24);
            resizer.try_send(ResizeRequest { size, ack }).unwrap();
        };
        let shown = || async {
            let state = h.io.lock().await;
            let vt = &state.vts[&pane];
            (vt.grid().cols(), vt.content_revision())
        };

        let before = shown().await.1;
        // timeout-allow: An hour, so no size settles by itself during the test.
        h.io.lock().await.resize_hold.settle = std::time::Duration::from_secs(3600);
        for cols in [70, 60, 50] {
            ask(cols, None);
        }
        let (ack, applied) = oneshot::channel();
        ask(40, Some(ack));
        tokio::time::timeout(shux_testkit::BUDGET, applied)
            .await
            .expect("held back")
            .unwrap();
        assert_eq!(
            shown().await,
            (40, before + 1),
            "one resize for the whole drag"
        );

        ask(30, None);
        shux_testkit::open_gate_async(&gate).await;
        shux_testkit::wait_until_async("the program's end", || async {
            !h.io.lock().await.resizers.contains_key(&pane)
        })
        .await;
        assert_eq!(shown().await.0, 30, "the last size went with the program");
        h.stop().await;
    }

    /// A full-screen program takes each size of a drag at once. Only the history
    /// it hides waits, and catching that up leaves the program's margins alone.
    /// The clock is paused, so nothing settles until the test itself waits.
    #[tokio::test(start_paused = true)]
    async fn a_full_screen_program_takes_every_size_at_once() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let gate = shux_testkit::gate(dir.path(), "exit");
        let (_s, pane, resizer) = deep_pane(&h, &gate, std::time::Duration::ZERO).await;
        let program = |output: &'static [u8]| {
            let io = h.io.clone();
            async move { io.lock().await.vts.get_mut(&pane).unwrap().process(output) }
        };
        let widths = || async {
            let state = h.io.lock().await;
            let vt = &state.vts[&pane];
            (vt.grid().cols(), vt.primary_grid().cols())
        };
        program(b"\x1b[?1049h").await;
        let hidden = widths().await.1;
        for cols in [70, 60, 50] {
            let size = shux_pty::handle::PtySize::new(cols, 24);
            resizer.try_send(ResizeRequest { size, ack: None }).unwrap();
            sizes_read(&resizer).await;
            assert_eq!(widths().await, (usize::from(cols), hidden));
        }
        program(b"\x1b[3;9r").await;
        shux_testkit::wait_until_async("the hidden history to catch up", || async {
            widths().await == (50, 50)
        })
        .await;
        let state = h.io.lock().await;
        let margins = state.vts[&pane].scroll_region();
        assert_eq!((margins.top, margins.bottom), (2, 8), "margins were reset");

        // There and back while the pane's task is held up: its program is not
        // told, so it cannot set its margins again.
        let ask = |cols, ack| {
            let size = shux_pty::handle::PtySize::new(cols, 24);
            resizer.try_send(ResizeRequest { size, ack }).unwrap();
        };
        ask(60, None);
        sizes_read(&resizer).await;
        let (ack, applied) = oneshot::channel();
        ask(50, Some(ack));
        drop(state);
        applied.await.unwrap();
        let state = h.io.lock().await;
        let margins = state.vts[&pane].scroll_region();
        assert_eq!((margins.top, margins.bottom), (2, 8), "margins were reset");
        drop(state);
        h.stop().await;
    }

    /// A size asked for goes ahead of output not read yet, however much of it
    /// there is, and a drag's older sizes are skipped.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_pane_reads_its_newest_size_before_more_output() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let gate = shux_testkit::gate(dir.path(), "print");
        let wrote = dir.path().join("wrote");
        let (_s, _w, pane) = h.seed_session("busy").await;
        // The column a cursor moved past the edge lands on tells the width the
        // output was read at.
        let script = format!(
            "cat '{}'; printf '\\033[1;500HX'; : >'{}'; exec cat",
            gate.display(),
            wrote.display()
        );
        spawn_pane_pty_unshared(
            pane,
            "/tmp".into(),
            vec!["/bin/sh".into(), "-c".into(), script],
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            h.cancel.clone(),
            h.graph.clone(),
            None,
        )
        .await
        .unwrap();
        let before = {
            // Held, so the pane's task takes the first size and stops there
            // while the output and the other sizes queue up behind it.
            let state = h.io.lock().await;
            let resizer = state.resizers[&pane].clone();
            let ask = |cols| {
                let size = shux_pty::handle::PtySize::new(cols, 24);
                resizer.try_send(ResizeRequest { size, ack: None }).unwrap();
            };
            ask(90);
            sizes_read(&resizer).await;
            shux_testkit::open_gate_async(&gate).await;
            shux_testkit::wait_until_async("the output", || async { wrote.exists() }).await;
            ask(100);
            ask(120);
            state.vts[&pane].content_revision()
        };
        shux_testkit::wait_until_async("the mark", || async {
            h.io.lock().await.vts[&pane]
                .capture_text(None)
                .contains('X')
        })
        .await;
        let state = h.io.lock().await;
        let vt = &state.vts[&pane];
        assert_eq!(
            vt.grid().visible_row(0)[119].ch,
            'X',
            "read at an old width"
        );
        assert_eq!(
            vt.content_revision() - before,
            2,
            "one resize, then the output"
        );
        drop(state);
        h.stop().await;
    }

    /// Whatever happens to its session while a size waits, the pane ends at the
    /// size the session gives it. The clock is paused, so nothing settles until
    /// the test itself waits.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_pane_always_gets_its_final_size() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let gate = shux_testkit::gate(dir.path(), "exit");
        let (session, pane, resizer) = deep_pane(&h, &gate, std::time::Duration::ZERO).await;
        let clients = h.io.lock().await.clients.clone();
        let attach = |cols, last_input| {
            clients.register(
                crate::clients::ClientInfo {
                    id: shux_core::event::ClientId::new(),
                    session_id: session,
                    cols,
                    rows: 31,
                    attached_at: std::time::SystemTime::now(),
                    votes: true,
                    last_input,
                },
                tokio_util::sync::CancellationToken::new(),
            )
        };
        let shown = || async { h.io.lock().await.vts[&pane].grid().cols() };
        let size = || async {
            crate::attach::reconcile_session(&h.graph, &h.io, &h.config, session).await;
            sizes_read(&resizer).await;
        };
        // Size the pane for a client this wide, and leave that waiting.
        let wait_at = |client: shux_core::event::ClientId, cols| {
            clients.set_size(client, cols, 31);
            async move {
                let before = shown().await;
                size().await;
                assert_eq!(shown().await, before, "{cols} columns did not wait");
            }
        };
        let ends_at = |what, cols| async move {
            shux_testkit::wait_until_async(what, || async { shown().await == cols }).await;
            // The paused clock moves only once every task is idle, so each
            // earlier deadline has fired and been acted on by then.
            // timeout-allow: Paused-clock time, longer than every hold deadline.
            let past = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
            shux_testkit::wait_until_async("every deadline to pass", || async {
                tokio::time::Instant::now() >= past
            })
            .await;
            size().await;
            assert_eq!(shown().await, cols, "{what}");
        };

        let first = attach(100, None);
        wait_at(first.id(), 90).await;
        drop(first);
        size().await;
        ends_at("the size of a client that left", 88).await;

        let first = attach(100, None);
        wait_at(first.id(), 80).await;
        let second = attach(60, Some(tokio::time::Instant::now()));
        size().await;
        ends_at("the size of the client that took over", 58).await;
        drop(second);

        wait_at(first.id(), 101).await;
        h.graph
            .split_pane(pane, shux_core::layout::Direction::Vertical, 0.5)
            .await
            .unwrap();
        size().await;
        ends_at("the size after a split", 49).await;

        wait_at(first.id(), 121).await;
        h.graph.zoom_pane(pane, None).await.unwrap();
        size().await;
        ends_at("the size after a zoom", 121).await;

        wait_at(first.id(), 70).await;
        crate::rpc::test_harness::dispatch_ok(
            &h.router,
            "pane.set_size",
            serde_json::json!({ "pane_id": pane.to_string(), "cols": 33, "rows": 10 }),
        )
        .await;
        assert_eq!(shown().await, 33, "pane.set_size returned before its size");
        ends_at("the size pane.set_size gave it", 33).await;
        h.stop().await;
    }

    /// Guessing wrong about a slow pane moves when it resizes, not what it
    /// ends up showing.
    #[tokio::test(start_paused = true)]
    async fn a_wrong_guess_about_a_slow_pane_changes_nothing_it_shows() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let gate = shux_testkit::gate(dir.path(), "exit");
        let mut ends = Vec::new();
        for slow in [std::time::Duration::ZERO, std::time::Duration::MAX] {
            let (_s, pane, resizer) = deep_pane(&h, &gate, slow).await;
            let start = h.io.lock().await.vts[&pane].content_revision();
            for (cols, rows) in [(61, 20), (23, 9), (90, 40), (37, 12)] {
                let size = shux_pty::handle::PtySize::new(cols, rows);
                resizer.try_send(ResizeRequest { size, ack: None }).unwrap();
                sizes_read(&resizer).await;
            }
            shux_testkit::wait_until_async("the last size", || async {
                h.io.lock().await.vts[&pane].grid().cols() == 37
            })
            .await;
            let state = h.io.lock().await;
            let vt = &state.vts[&pane];
            let rows: Vec<_> = vt
                .grid()
                .lines()
                .map(|row| {
                    let cells: Vec<_> = (0..row.len()).map(|c| row[c].clone()).collect();
                    (row.wrapped, cells)
                })
                .collect();
            let cursor = (vt.cursor().row, vt.cursor().col);
            ends.push((vt.content_revision() - start, rows, cursor));
        }
        let (waited, at_once) = (&ends[0], &ends[1]);
        assert_eq!((waited.0, at_once.0), (1, 4), "resizes each one took");
        assert!(waited.1 == at_once.1, "the rows differ");
        assert_eq!(waited.2, at_once.2, "the cursor");
        h.stop().await;
    }

    #[test]
    fn input_is_classified_by_what_it_does_to_a_prompt() {
        let classify = |chunks: &[&[u8]]| {
            let mut scan = super::InputScan::default();
            chunks
                .iter()
                .map(|c| super::classify_input(c, &mut scan))
                .collect::<Vec<_>>()
        };
        assert_eq!(classify(&[b"echo hi"]), [(false, true)]);
        assert_eq!(classify(&[b"echo hi\r"]), [(true, false)]);
        assert_eq!(
            classify(&[b"a\rb"]),
            [(true, true)],
            "keys after the submission"
        );
        assert_eq!(classify(&[b"\x1b[D\x1b[D"]), [(false, true)], "arrows edit");
        assert_eq!(
            classify(&[b"\x1b[I\x1b[<0;3;4M\x1b[O"]),
            [(false, false)],
            "reports do not"
        );
        assert_eq!(
            classify(&[b"\x1b[200~a\nb\r", b"c\n", b"\x1b[201~\r"]),
            [(false, true), (false, true), (true, false)],
            "a newline inside a paste submits nothing"
        );
        assert_eq!(
            classify(&[b"\x1b[200~x\x1b[20", b"1~\r"]),
            [(false, true), (true, false)],
            "a paste end cut across chunks still ends it"
        );
    }

    /// What a program taking at most `limit` bytes per write receives.
    fn write(q: &mut PtyInputQueue, limit: usize) -> Vec<u8> {
        let mut sent = Vec::new();
        while !q.is_empty() && sent.len() < limit {
            let next = q.next();
            let n = next.len().min(limit - sent.len());
            sent.extend_from_slice(&next[..n]);
            q.consume(n);
        }
        sent
    }

    #[test]
    fn a_reply_the_program_only_partly_took_finishes_before_anything_else() {
        let mut q = PtyInputQueue::default();
        assert!(q.push(b"\x1b[?1;2c"));
        assert!(q.push(b"\x1b[0n"));
        let mut sent = write(&mut q, 4);
        assert_eq!(sent, b"\x1b[?1");
        sent.extend(write(&mut q, usize::MAX));
        assert_eq!(
            sent, b"\x1b[?1;2c\x1b[0n",
            "the tail went first, nothing was lost"
        );
        assert!(q.is_empty());
    }

    #[test]
    fn a_reply_waits_for_the_input_chunk_being_written() {
        let mut q = PtyInputQueue::default();
        q.push_input(b"hello".to_vec().into());
        q.push_input(b"world".to_vec().into());
        let mut sent = write(&mut q, 2);
        assert!(q.push(b"\x1b[0n"));
        sent.extend(write(&mut q, usize::MAX));
        assert_eq!(sent, b"hello\x1b[0nworld", "a reply landed inside a chunk");
    }

    /// A real terminal never answers inside a paste: a reply there is read
    /// as pasted text. It waits for the paste's end, however many chunks the
    /// paste spans.
    #[test]
    fn a_reply_waits_for_the_paste_being_written_to_end() {
        let mut q = PtyInputQueue::default();
        q.push_input(b"k\x1b[200~a".to_vec().into());
        q.push_input(b"b".to_vec().into());
        q.push_input(b"c\x1b[201~".to_vec().into());
        q.push_input(b"d".to_vec().into());
        let mut sent = write(&mut q, 9);
        assert!(q.push(b"\x1b[0n"));
        sent.extend(write(&mut q, usize::MAX));
        assert_eq!(
            String::from_utf8_lossy(&sent),
            "k\x1b[200~abc\x1b[201~\x1b[0nd",
            "a reply landed inside the paste"
        );

        // A paste whose end has not come yet holds the reply, with nothing
        // for the loop to write meanwhile.
        q.push_input(b"\x1b[200~e".to_vec().into());
        let mut sent = write(&mut q, usize::MAX);
        assert!(q.push(b"\x1b[0n"));
        assert!(q.is_empty(), "a held reply left the loop a write to make");
        q.push_input(b"\x1b[201~x".to_vec().into());
        sent.extend(write(&mut q, usize::MAX));
        assert_eq!(sent, b"\x1b[200~e\x1b[201~x\x1b[0n");
    }

    /// The budget comes back as the program reads, before the chunk ends, so
    /// one large chunk does not hold every sender back until its last byte.
    #[tokio::test]
    async fn input_is_never_dropped_only_held_back_past_the_cap() {
        let (tx, mut rx) = crate::pane_input::channel_with(8, 1000);
        tx.try_send(vec![b'p'; 900]).unwrap();
        let mut q = PtyInputQueue::default();
        q.push_input(rx.recv_input().await.unwrap());
        assert!(
            tx.try_send(vec![b'q'; 100]).is_err(),
            "unwritten input fits the budget"
        );
        let sent = write(&mut q, 200);
        tx.try_send(vec![b'q'; 100]).unwrap();
        let rest = write(&mut q, usize::MAX);
        assert_eq!(sent.len() + rest.len(), 900, "input is never dropped");
    }

    #[test]
    fn a_reply_that_does_not_fit_is_dropped_whole() {
        let mut q = PtyInputQueue::default();
        let reply = vec![b'x'; 1000];
        let mut accepted = 0;
        while q.push(&reply) {
            accepted += 1;
        }
        assert_eq!(accepted, PtyInputQueue::CAP / reply.len());
        assert_eq!(
            q.replies.len(),
            accepted * reply.len(),
            "no partial reply queued"
        );
    }

    /// The child of a probe spawn: the pid file its shell writes, and a
    /// needle unique to this run that its argv carries before and after the
    /// `exec`, so `ps` sees it at every stage.
    struct Probe {
        pid_file: std::path::PathBuf,
        needle: String,
    }

    /// A probe plus its argv, so a test can prove the child of a refused
    /// spawn did not survive.
    fn pid_probe(dir: &std::path::Path) -> (Probe, Vec<String>) {
        let pid_file = dir.join("pid");
        let nonce = uuid::Uuid::new_v4().as_u128() % 1_000_000_000;
        let needle = format!("sleep 30.{nonce:09}");
        let cmd = format!("echo $$ > '{}'; exec {needle}", pid_file.display());
        (
            Probe { pid_file, needle },
            vec!["sh".into(), "-c".into(), cmd],
        )
    }

    /// No process of the probe is left, and one that wrote its pid is reaped.
    /// A spawn returns only once its child has exec'd, so a surviving child
    /// is in the process table by the time this runs.
    async fn assert_child_gone(probe: &Probe) {
        let gone = shux_testkit::poll_until_async(shux_testkit::BUDGET, || async {
            let reaped = std::fs::read_to_string(&probe.pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .is_none_or(|pid| {
                    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err()
                });
            reaped && crate::rpc::test_harness::count_procs_containing(&probe.needle) == 0
        })
        .await;
        assert!(gone, "the refused spawn's child is still running");
    }

    async fn spawn_probe(
        h: &crate::rpc::test_harness::RpcHarness,
        pane: shux_core::model::PaneId,
        argv: Vec<String>,
    ) -> Result<(), shux_pty::PtyError> {
        spawn_pane_pty(
            pane,
            "/tmp".into(),
            argv,
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            h.cancel.clone(),
            h.graph.clone(),
        )
        .await
    }

    /// A newer spawn already claimed the pane: the older one must not take
    /// it back, install its handles, or leave its child running.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_that_lost_the_claim_installs_nothing() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("lost-claim").await;
        let dir = tempfile::tempdir().unwrap();
        let (probe, argv) = pid_probe(dir.path());
        let _ = h.graph.claim_pane_pty(pane, u64::MAX).await;
        spawn_probe(&h, pane, argv).await.unwrap();
        assert!(
            !h.io.lock().await.writers.contains_key(&pane),
            "a spawn older than the pane's owner installed its PTY"
        );
        assert_child_gone(&probe).await;
        h.stop().await;
    }

    /// Claims and installs are separate steps, so a newer spawn can install
    /// first. The older one must then leave the pane to it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_older_than_the_installed_one_installs_nothing() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("lost-install").await;
        let dir = tempfile::tempdir().unwrap();
        let (probe, argv) = pid_probe(dir.path());
        h.io.lock().await.incarnations.insert(pane, u64::MAX);
        spawn_probe(&h, pane, argv).await.unwrap();
        let state = h.io.lock().await;
        assert_eq!(state.incarnations.get(&pane), Some(&u64::MAX));
        assert!(
            !state.writers.contains_key(&pane),
            "an older spawn replaced the newer installed PTY"
        );
        drop(state);
        assert_child_gone(&probe).await;
        h.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_for_a_missing_pane_fails() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let dir = tempfile::tempdir().unwrap();
        let (probe, argv) = pid_probe(dir.path());
        let ghost = shux_core::model::PaneId::new();
        assert!(
            spawn_probe(&h, ghost, argv).await.is_err(),
            "a spawn for a pane that does not exist reported success"
        );
        assert!(!h.io.lock().await.writers.contains_key(&ghost));
        assert_child_gone(&probe).await;
        h.stop().await;
    }

    /// A spawn refused because the daemon is stopping must not claim the pane
    /// first: a claim clears an exited pane's exit and announces a respawn
    /// that never happens.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_refused_at_shutdown_leaves_the_exit_alone() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("refused-at-shutdown").await;
        let dir = tempfile::tempdir().unwrap();
        let (probe, argv) = pid_probe(dir.path());
        h.graph.set_pane_exit_status(pane, 0).await.unwrap();
        let stopping = tokio_util::sync::CancellationToken::new();
        stopping.cancel();
        let spawned = spawn_pane_pty(
            pane,
            "/tmp".into(),
            argv,
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            stopping,
            h.graph.clone(),
        )
        .await;
        assert!(spawned.is_err(), "a spawn during shutdown reported success");
        assert_eq!(h.graph.snapshot().panes[&pane].exit_status, Some(0));
        let respawned = h.bus.history(50).into_iter().any(|e| {
            matches!(e.data, shux_core::event::EventData::PaneRespawned { pane_id, .. } if pane_id == pane)
        });
        assert!(!respawned, "announced a respawn that never happened");
        assert_child_gone(&probe).await;
        h.stop().await;
    }

    /// The pane is destroyed after the claim but before the install, and its
    /// IO teardown has already run: the spawn must clean up after itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replaced_pty_task_whose_pane_died_mid_spawn_cleans_up() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (session, _w, pane) = h.seed_session("died-mid-spawn").await;
        let dir = tempfile::tempdir().unwrap();
        let (probe, argv) = pid_probe(dir.path());
        // An exited pane makes the claim observable: it clears the exit.
        h.graph.set_pane_exit_status(pane, 0).await.unwrap();
        let guard = h.io.lock().await;
        let task = {
            let io = h.io.clone();
            let cancel = h.cancel.clone();
            let graph = h.graph.clone();
            tokio::spawn(async move {
                spawn_pane_pty_unshared(
                    pane,
                    "/tmp".into(),
                    argv,
                    shux_pty::handle::PtySize::default(),
                    Vec::new(),
                    false,
                    io,
                    cancel,
                    graph,
                    None,
                )
                .await
            })
        };
        shux_testkit::wait_until_async("the spawn to claim the pane", || async {
            h.graph.snapshot().panes[&pane].exit_status.is_none()
        })
        .await;
        h.graph.destroy_session(session, None).await.unwrap();
        drop(guard);
        let result = task.await.unwrap();
        assert!(
            result.is_err(),
            "spawn for a destroyed pane reported success"
        );
        let state = h.io.lock().await;
        assert!(
            !state.writers.contains_key(&pane)
                && !state.vts.contains_key(&pane)
                && !state.incarnations.contains_key(&pane),
            "a destroyed pane kept its PTY handles"
        );
        drop(state);
        assert_child_gone(&probe).await;
        h.stop().await;
    }

    /// Every byte a pane writes reaches the data plane, including the last
    /// write of a burst when nothing follows it. Each script writes `first`,
    /// then 50 ms later a colour-probed `LAST`, so `LAST` lands inside the
    /// sampling window that `first` opened.
    async fn data_plane_output(script: &str) -> String {
        use base64::Engine;
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, _w, pane) = h.seed_session("data-plane").await;
        let mut sub = h.bus.subscribe_pane_output();
        spawn_pane_pty_unshared(
            pane,
            "/tmp".into(),
            vec!["sh".into(), "-c".into(), script.into()],
            shux_pty::handle::PtySize::default(),
            Vec::new(),
            false,
            h.io.clone(),
            h.cancel.clone(),
            h.graph.clone(),
            None,
        )
        .await
        .unwrap();
        let mut seen = Vec::new();
        let deadline = shux_testkit::Deadline::start();
        while !String::from_utf8_lossy(&seen).contains("LAST") {
            match deadline.run(sub.recv()).await {
                Some(Some(shux_core::bus::PaneOutputSubscriptionEvent::Chunk(c)))
                    if c.pane_id == pane =>
                {
                    seen.extend(
                        base64::engine::general_purpose::STANDARD
                            .decode(&c.bytes)
                            .unwrap(),
                    );
                }
                Some(Some(_)) => {}
                Some(None) | None => break,
            }
        }
        h.stop().await;
        String::from_utf8_lossy(&seen).into_owned()
    }

    const BURST: &str = "printf 'first\\n'; sleep 0.05; \
        printf '\\033[38;2;255;0;128mT\\033[0m \\033[38;5;208mI\\033[0m \\033[31mB\\033[0m LAST\\n'";

    fn assert_burst_delivered(seen: &str) {
        assert!(seen.contains("first"), "{seen:?}");
        assert!(
            seen.contains("LAST"),
            "the last write never reached the data plane: {seen:?}"
        );
        for sgr in ["\x1b[38;2;255;0;128m", "\x1b[38;5;208m", "\x1b[31m"] {
            assert!(seen.contains(sgr), "colour {sgr:?} missing from {seen:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pane_that_goes_quiet_still_publishes_its_last_write() {
        assert_burst_delivered(&data_plane_output(&format!("{BURST}; exec sleep 30")).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pane_that_exits_still_publishes_its_last_write() {
        assert_burst_delivered(&data_plane_output(BURST).await);
    }

    // ── undoing a failed split (issue #152) ───────────────────────────

    use shux_core::layout::Direction;
    use shux_core::model::{PaneId, SessionId, WindowId};

    struct Zoomed {
        gh: shux_core::graph::GraphHandle,
        bus: shux_core::bus::EventBus,
        cancel: tokio_util::sync::CancellationToken,
        window: WindowId,
        a: PaneId,
        b: PaneId,
    }

    /// A window with panes `a` and `b`, `a` zoomed and focused.
    async fn zoomed_window() -> Zoomed {
        let bus = shux_core::bus::EventBus::new();
        let (graph, state) = shux_core::graph::SessionGraph::new_with_event_bus(Some(bus.clone()));
        let (tx, rx) = mpsc::channel(16);
        let cancel = tokio_util::sync::CancellationToken::new();
        tokio::spawn(shux_core::graph::run_graph_loop(graph, rx, cancel.clone()));
        let gh = shux_core::graph::GraphHandle::new(tx, state);
        let session = gh
            .create_session_with_command("s".into(), PathBuf::from("/tmp"), vec!["true".into()])
            .await
            .expect("session");
        let snap = gh.snapshot();
        let window = snap.sessions[&session].active_window;
        let a = snap.windows[&window].active_pane;
        let b = gh.split_pane(a, Direction::Vertical, 0.5).await.expect("b");
        gh.focus_pane(a).await.expect("focus a");
        gh.zoom_pane(a, None).await.expect("zoom a");
        Zoomed {
            gh,
            bus,
            cancel,
            window,
            a,
            b,
        }
    }

    /// `(zoomed pane, focused pane)` of `window`.
    fn zoom_focus(
        gh: &shux_core::graph::GraphHandle,
        window: WindowId,
    ) -> (Option<PaneId>, PaneId) {
        let snap = gh.snapshot();
        let w = &snap.windows[&window];
        (w.layout.zoom.as_ref().map(|z| z.zoomed_pane), w.active_pane)
    }

    #[tokio::test]
    async fn undoing_a_split_restores_zoom_and_focus() {
        let Zoomed {
            gh,
            cancel,
            window,
            a,
            ..
        } = zoomed_window().await;
        let prior = SplitUndo::capture(&gh.snapshot(), a);
        let new = gh
            .split_pane(a, Direction::Vertical, 0.5)
            .await
            .expect("split");
        assert_eq!(
            zoom_focus(&gh, window),
            (None, new),
            "a split unzooms and focuses"
        );

        undo_split(&gh, new, prior).await;
        assert!(!gh.snapshot().panes.contains_key(&new));
        assert_eq!(zoom_focus(&gh, window), (Some(a), a));
        cancel.cancel();
    }

    #[tokio::test]
    async fn undoing_a_split_keeps_a_zoom_the_operator_chose_meanwhile() {
        let Zoomed {
            gh,
            cancel,
            window,
            a,
            b,
            ..
        } = zoomed_window().await;
        let prior = SplitUndo::capture(&gh.snapshot(), a);
        let new = gh
            .split_pane(a, Direction::Vertical, 0.5)
            .await
            .expect("split");
        gh.focus_pane(b).await.expect("focus b");
        gh.zoom_pane(b, None).await.expect("zoom b");

        undo_split(&gh, new, prior).await;
        assert_eq!(zoom_focus(&gh, window), (Some(b), b));
        cancel.cancel();
    }

    /// An operator zooms `b`, then focuses `a`: focusing drops the zoom that
    /// would hide `a`, and the undo puts back only the zoom the split cleared,
    /// on `a`, which hides nothing.
    #[tokio::test]
    async fn undoing_a_split_drops_an_operator_zoom_that_would_hide_focus() {
        let Zoomed {
            gh,
            cancel,
            window,
            a,
            b,
            ..
        } = zoomed_window().await;
        let prior = SplitUndo::capture(&gh.snapshot(), a);
        let new = gh
            .split_pane(a, Direction::Vertical, 0.5)
            .await
            .expect("split");
        gh.zoom_pane(b, None).await.expect("zoom b");
        gh.focus_pane(a).await.expect("focus a");

        undo_split(&gh, new, prior).await;
        assert_eq!(zoom_focus(&gh, window), (Some(a), a));
        cancel.cancel();
    }

    /// Re-zooming `a` here would hide `b`, the pane the operator is typing in.
    #[tokio::test]
    async fn undoing_a_split_never_zooms_away_from_the_focused_pane() {
        let Zoomed {
            gh,
            cancel,
            window,
            a,
            b,
            ..
        } = zoomed_window().await;
        let prior = SplitUndo::capture(&gh.snapshot(), a);
        let new = gh
            .split_pane(a, Direction::Vertical, 0.5)
            .await
            .expect("split");
        gh.focus_pane(b).await.expect("focus b");

        undo_split(&gh, new, prior).await;
        assert_eq!(zoom_focus(&gh, window), (None, b));
        cancel.cancel();
    }

    /// With every other pane killed meanwhile, the split pane is the last in
    /// its window, and a window holding only a pane with no PTY is a phantom.
    #[tokio::test]
    async fn undoing_a_split_whose_siblings_were_killed_leaves_no_phantom() {
        let Zoomed {
            gh,
            cancel,
            window,
            a,
            b,
            ..
        } = zoomed_window().await;
        let prior = SplitUndo::capture(&gh.snapshot(), a);
        let new = gh
            .split_pane(a, Direction::Vertical, 0.5)
            .await
            .expect("split");
        gh.destroy_pane(a, None).await.expect("kill a");
        gh.destroy_pane(b, None).await.expect("kill b");

        undo_split(&gh, new, prior).await;
        let snap = gh.snapshot();
        assert!(!snap.panes.contains_key(&new), "the phantom survived");
        assert!(!snap.windows.contains_key(&window));
        cancel.cancel();
    }

    /// Zoom is a toggle, so re-zooming a window left with one pane announces
    /// an unzoom that never happened.
    #[tokio::test]
    async fn undoing_a_split_does_not_toggle_zoom_on_a_lone_pane() {
        let Zoomed {
            gh,
            bus,
            cancel,
            window,
            a,
            b,
        } = zoomed_window().await;
        let prior = SplitUndo::capture(&gh.snapshot(), a);
        let new = gh
            .split_pane(a, Direction::Vertical, 0.5)
            .await
            .expect("split");
        gh.destroy_pane(b, None).await.expect("kill b");

        let mut events = bus.subscribe_filtered(vec!["pane.zoomed".into()]);
        undo_split(&gh, new, prior).await;
        assert_eq!(zoom_focus(&gh, window), (None, a));
        let stray = events.try_recv();
        assert!(stray.is_none(), "undo fired a zoom event: {stray:?}");
        cancel.cancel();
    }

    // ── a failed create gives focus back to whoever had it ────────────

    /// Queues `cmd` without letting it apply: on a current-thread runtime the
    /// graph task runs only once this task yields.
    async fn queue<F: std::future::Future>(cmd: F) -> std::pin::Pin<Box<F>> {
        let mut cmd = Box::pin(cmd);
        assert!(futures::poll!(cmd.as_mut()).is_pending());
        cmd
    }

    const NO_SUCH_PROGRAM: &str = "shux-no-such-program-for-undo";

    /// A focus queued before a create that then fails lands first, so it is
    /// the focus the create took and the one its undo hands back.
    #[tokio::test]
    async fn a_failed_window_create_hands_focus_back_to_a_focus_that_landed_first() {
        for method in ["window.create", "window.ensure"] {
            let h = crate::rpc::test_harness::RpcHarness::new();
            let (session, wa, _) = h.seed_session("undo-create").await;
            let wb = h
                .graph
                .create_window_with_command(session, "wb".into(), "/tmp".into(), Vec::new())
                .await
                .unwrap();
            h.graph.focus_window(wa, None).await.unwrap();

            let focus = queue(h.graph.focus_window(wb, None)).await;
            crate::rpc::test_harness::dispatch_err(
                &h.router,
                method,
                serde_json::json!({
                    "session_id": session.to_string(),
                    "name": "ghost",
                    "command": [NO_SUCH_PROGRAM],
                }),
            )
            .await;
            focus.await.expect("focus wb");

            let snap = h.graph.snapshot();
            assert_eq!(
                snap.sessions[&session].active_window, wb,
                "{method}: undoing the create reverted a focus that landed before it"
            );
            assert!(snap.find_window_by_name(&session, "ghost").is_none());
            h.stop().await;
        }
    }

    #[tokio::test]
    async fn a_failed_split_hands_focus_back_to_a_focus_that_landed_first() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (_s, window, a) = h.seed_session("undo-split").await;
        let b = h
            .graph
            .split_pane(a, Direction::Vertical, 0.5)
            .await
            .unwrap();
        h.graph.focus_pane(a).await.unwrap();

        let focus = queue(h.graph.focus_pane(b)).await;
        crate::rpc::test_harness::dispatch_err(
            &h.router,
            "pane.split",
            serde_json::json!({ "pane_id": a.to_string(), "command": [NO_SUCH_PROGRAM] }),
        )
        .await;
        focus.await.expect("focus b");

        let snap = h.graph.snapshot();
        assert_eq!(
            snap.windows[&window].active_pane, b,
            "undoing the split reverted a focus that landed before it"
        );
        assert_eq!(snap.windows[&window].layout.tree.pane_count(), 2);
        h.stop().await;
    }

    /// A split under a sized session is born at its rect: its program's
    /// first look at the terminal is not 80x24 followed by a SIGWINCH.
    #[tokio::test]
    async fn a_split_is_born_at_its_rect() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (session, _window, a) = h.seed_session("born").await;
        let border = h.config.current().appearance.border_style.clone();
        h.io.lock()
            .await
            .layout_basis
            .insert(session, (100, 30, border));
        // The client that sized it is still attached.
        let clients = h.io.lock().await.clients.clone();
        let _driver = clients.register(
            crate::clients::ClientInfo {
                id: shux_core::event::ClientId::new(),
                session_id: session,
                cols: 100,
                rows: 30,
                attached_at: std::time::SystemTime::now(),
                votes: true,
                last_input: None,
            },
            tokio_util::sync::CancellationToken::new(),
        );
        let split = crate::rpc::test_harness::dispatch_ok(
            &h.router,
            "pane.split",
            serde_json::json!({
                "pane_id": a.to_string(),
                "direction": "horizontal",
                "command": ["/bin/sh", "-c", "read x"],
            }),
        )
        .await;
        let new: shux_core::model::PaneId = split["pane"]["id"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .expect("new pane id");
        let born = {
            let io = h.io.lock().await;
            let vt = io.vts.get(&new).expect("the split's terminal");
            (vt.grid().cols(), vt.grid().rows())
        };
        assert_ne!(born, (80, 24), "the split was born at 80x24");
        assert!(
            born.0 <= 100 && born.1 < 30,
            "born outside the client: {born:?}"
        );
        h.stop().await;
    }

    /// Review of #190: the last sizing outlives its driver, for snapshots. A
    /// client that reconnects drives before anything resizes, and a pane split
    /// then is born at that client's rect, not at its predecessor's.
    #[tokio::test]
    async fn a_split_after_a_reconnect_is_born_at_the_new_clients_rect() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (session, _window, a) = h.seed_session("reborn").await;
        let border = h.config.current().appearance.border_style.clone();
        h.io.lock()
            .await
            .layout_basis
            .insert(session, (200, 60, border));
        let clients = h.io.lock().await.clients.clone();
        let _back = clients.register(
            crate::clients::ClientInfo {
                id: shux_core::event::ClientId::new(),
                session_id: session,
                cols: 90,
                rows: 24,
                attached_at: std::time::SystemTime::now(),
                votes: true,
                last_input: None,
            },
            tokio_util::sync::CancellationToken::new(),
        );
        let split = crate::rpc::test_harness::dispatch_ok(
            &h.router,
            "pane.split",
            serde_json::json!({
                "pane_id": a.to_string(),
                "direction": "horizontal",
                "command": ["/bin/sh", "-c", "read x"],
            }),
        )
        .await;
        let new: shux_core::model::PaneId = split["pane"]["id"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .expect("new pane id");
        let born = {
            let io = h.io.lock().await;
            let vt = io.vts.get(&new).expect("the split's terminal");
            (vt.grid().cols(), vt.grid().rows())
        };
        assert!(
            born.0 <= 90 && born.1 < 24,
            "born at the departed driver's size: {born:?}"
        );
        h.stop().await;
    }

    /// Window titles in `session`, in order.
    fn titles(h: &crate::rpc::test_harness::RpcHarness, session: SessionId) -> Vec<String> {
        let snap = h.graph.snapshot();
        snap.sessions[&session]
            .windows
            .iter()
            .map(|w| snap.windows[w].title.clone())
            .collect()
    }

    /// A window that lands before `window.ensure` applies is the window it
    /// ensures, not a reason to stack a second one with the same name.
    #[tokio::test]
    async fn window_ensure_reuses_a_window_that_landed_first() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (session, _, _) = h.seed_session("ensure-race").await;
        let dup = queue(h.graph.create_window_with_command(
            session,
            "dup".into(),
            "/tmp".into(),
            Vec::new(),
        ))
        .await;
        let ensured = crate::rpc::test_harness::dispatch_ok(
            &h.router,
            "window.ensure",
            serde_json::json!({
                "session_id": session.to_string(),
                "name": "dup",
                "command": ["true"],
            }),
        )
        .await;
        let dup = dup.await.expect("create dup");

        assert_eq!(titles(&h, session), ["bash", "dup"]);
        assert_eq!(ensured["created"], false);
        assert_eq!(ensured["id"], dup.to_string());
        h.stop().await;
    }

    /// The name `window.create` picks is free when the window is created, not
    /// only when it was picked.
    #[tokio::test]
    async fn window_create_names_around_a_window_that_landed_first() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (session, _, _) = h.seed_session("name-race").await;
        let taken = queue(h.graph.create_window_with_command(
            session,
            "true".into(),
            "/tmp".into(),
            Vec::new(),
        ))
        .await;
        crate::rpc::test_harness::dispatch_ok(
            &h.router,
            "window.create",
            serde_json::json!({ "session_id": session.to_string(), "command": ["true"] }),
        )
        .await;
        taken.await.expect("create `true`");

        let titles = titles(&h, session);
        assert_eq!(titles, ["bash", "true", "true-2"]);
        h.stop().await;
    }

    /// With every other window gone while the PTY was starting, the window
    /// was the session's last, and a session holding only a phantom goes too.
    #[tokio::test]
    async fn undoing_a_session_s_last_window_takes_the_empty_session() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (session, first, _) = h.seed_session("undo-last").await;
        let created = create_window_noting_focus(
            &h.graph,
            session,
            Some("ghost".into()),
            "/tmp".into(),
            Vec::new(),
        )
        .await
        .expect("create ghost");
        let ghost = created.window;
        h.graph
            .destroy_window(first, None)
            .await
            .expect("kill first");

        undo_window_create(&h.graph, created).await;
        let snap = h.graph.snapshot();
        assert!(
            !snap.windows.contains_key(&ghost),
            "the phantom window survived"
        );
        assert!(
            !snap.sessions.contains_key(&session),
            "a session holding only a phantom survived"
        );
        h.stop().await;
    }

    /// A pane split off the new window while its PTY was starting is not the
    /// undo's to take, even when that leaves the window the session's last.
    #[tokio::test]
    async fn undoing_a_window_create_keeps_a_pane_split_off_it_meanwhile() {
        let h = crate::rpc::test_harness::RpcHarness::new();
        let (session, first, _) = h.seed_session("undo-split-off").await;
        let created = create_window_noting_focus(
            &h.graph,
            session,
            Some("ghost".into()),
            "/tmp".into(),
            Vec::new(),
        )
        .await
        .expect("create ghost");
        let (window, phantom) = (created.window, created.pane);
        let kept = h
            .graph
            .split_pane(phantom, Direction::Vertical, 0.5)
            .await
            .expect("split ghost");
        h.graph
            .destroy_window(first, None)
            .await
            .expect("kill first");

        undo_window_create(&h.graph, created).await;
        let snap = h.graph.snapshot();
        assert!(
            !snap.panes.contains_key(&phantom),
            "the phantom pane survived"
        );
        assert!(
            snap.panes.contains_key(&kept),
            "the undo took a pane split off meanwhile"
        );
        assert_eq!(snap.sessions[&session].windows, [window]);
        h.stop().await;
    }
}
