//! Shared pane I/O state — the bridge between the RPC handlers and the
//! per-pane PTY read loops.
//!
//! One `PaneIoState` lives behind a `tokio::sync::Mutex` for the whole daemon:
//! write channels, resize channels, VTs, lens revisions and checkpoints, and
//! the recorders attached to each pane. Every mutation of a pane's I/O goes
//! through it, which is why the lens checkpoint FIFO and its invalidation
//! marker live here rather than beside the RPC method that writes them.

use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt as _;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::pane_input::{InputPermit, PaneWriter};
use crate::pane_record::Recordings;

/// A pane-resize message sent through `PaneIoState::resizers`.
///
/// Carries the requested `PtySize` and an optional one-shot ack that the
/// per-pane PTY task fires after applying TIOCSWINSZ + `vt.resize()`.
/// Synchronous callers (`pane.set_size` RPC) pass `Some(tx)` and await it
/// so the RPC only returns once `vt.grid().cols/rows` actually reflect the
/// new size; fire-and-forget producers (attach-client layout fan-out)
/// pass `None`.
pub struct ResizeRequest {
    pub size: shux_pty::handle::PtySize,
    pub ack: Option<tokio::sync::oneshot::Sender<()>>,
}

/// Lens ContentRevision publication payload (PRD §4, LENS-R-003). Published on
/// a per-pane `tokio::sync::watch` channel once per Class-A batch so late
/// subscribers (`pane.wait_settled`, P3) always read the current value — no
/// lost-edge races (a `watch`, deliberately NOT a `Notify`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneRevision {
    pub content_revision: u64,
    pub last_mutation_ns: u64,
}

/// A client's last input to a pane, and the early frames its answer is owed.
pub(crate) struct AwaitedAnswer {
    client: Arc<Notify>,
    pane: shux_core::model::PaneId,
    pub(crate) until: Instant,
    frames: u8,
    /// The pane changed since this client was last drawn.
    answered: bool,
}

/// A stored atomic clone of a pane's visible grid at one ContentRevision
/// (lens PRD §7 LENS-R-030/031). Created by `pane.glance{checkpoint:true}`
/// and `pane.checkpoint`; consumed by `pane.diff_since` (P4), which diffs a
/// fresh clone of the current grid against `grid`/`cursor` here. Resize and
/// alt-screen switches free these and record an invalidation marker
/// (LENS-R-032, `PaneIoState::invalidations`).
pub(crate) struct PaneCheckpoint {
    revision: u64,
    grid: shux_vt::Grid,
    /// (row, col, visible) at capture time — the §5.1 clone's cursor, not
    /// re-derived later.
    cursor: (usize, usize, bool),
    /// The pane's OSC 10/11/12 dynamic default colors at capture time
    /// (LENS-R-038b, PR #91 codex P2): `Color::Default` cells present
    /// differently when the defaults change, so the diff must resolve
    /// Default against EACH side's respective defaults — the checkpoint
    /// carries its own.
    default_colors: shux_vt::TerminalDefaultColors,
}

/// Where a typed line went: the command it started (after how many others),
/// or the shell's reply when it started none.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Started(usize),
    Rejected(String),
}

/// The first line the shell read whose text on screen holds `command`, its
/// whitespace aside. The screen, not the byte stream: the line editor's
/// colours, redraws and wraps are resolved there. Lines read ahead of it are
/// someone else's.
fn find_the_line(submitted: &[shux_vt::Submitted<'_>], command: &str) -> Option<Line> {
    let squeeze = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
    let want = squeeze(command);
    let holds = |rows: &[String]| squeeze(&rows.concat()).contains(&want);
    submitted.iter().find_map(|s| match *s {
        shux_vt::Submitted::Command { n, line } if holds(line) => Some(Line::Started(n)),
        shux_vt::Submitted::Rejected { rows } if holds(rows) => {
            // The reply is what follows the row the line ends on.
            let ends = (0..rows.len()).find(|&k| holds(&rows[..=k]))?;
            let reply: String = rows[ends + 1..].iter().map(|r| format!("{r}\n")).collect();
            Some(Line::Rejected(reply))
        }
        _ => None,
    })
}

/// What [`PaneIoState::start_command`] decides again before it types.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Guard {
    pub(crate) wanted: crate::run_framing::Wanted,
    pub(crate) multiline: bool,
    pub(crate) pane_is_shell: bool,
}

/// How [`PaneIoState::start_command`] went.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CommandStart {
    Started(uuid::Uuid),
    /// The pane is held by this command, in this state (`running` or
    /// `timed_out`).
    Busy(uuid::Uuid, String),
    PaneGone,
    /// The pane changed since the framing was chosen: choose again.
    Changed,
}

/// Clipboard event produced by a pane's VT when an app emits OSC 52.
#[derive(Debug, Clone)]
pub(crate) enum ClipboardEvent {
    Write {
        session_id: shux_core::model::SessionId,
        target_client: Option<shux_core::event::ClientId>,
        sequence: std::sync::Arc<[u8]>,
    },
    Oversize {
        session_id: shux_core::model::SessionId,
        target_client: Option<shux_core::event::ClientId>,
    },
}

/// Shared state for pane I/O operations (PTY writes, VT state, command tracking).
///
/// This is the bridge between the RPC handlers and the per-pane PTY read loops.
/// Each pane gets a write channel; the read loop is a separate tokio task.
pub struct PaneIoState {
    /// Per-pane write channels: send bytes to the pane's PTY read/write task.
    pub writers: HashMap<shux_core::model::PaneId, PaneWriter>,
    /// Per-pane terminal-reply channels (focus reports, etc.). Queued through
    /// `PendingWrites::push` so they wait for any open bracketed paste to end
    /// and never mark user-typed input.
    pub(crate) replies: HashMap<shux_core::model::PaneId, mpsc::Sender<Vec<u8>>>,
    /// Last focus state (`(incarnation, gained)`) sent to each pane whose app
    /// enabled DEC mode 1004.
    pub(crate) last_focus_sent: HashMap<shux_core::model::PaneId, (u64, bool)>,
    /// Wakes the size reconciler when a full queue that held back a focus
    /// report has room again.
    pub(crate) focus_retry: std::sync::Arc<tokio::sync::Notify>,
    /// Last writable attach client that sent input to each pane (recorded in
    /// `send_input` before `permit.send` so OSC 52 replies route to that client).
    pub(crate) last_input_client: HashMap<shux_core::model::PaneId, shux_core::event::ClientId>,
    /// Broadcast channel delivering validated OSC 52 writes from pane VTs to
    /// the targeted attach client.
    pub(crate) clipboard_tx: tokio::sync::broadcast::Sender<ClipboardEvent>,
    /// Active `[clipboard]` config, kept in sync on startup and hot-reload.
    pub(crate) clipboard_config: shux_core::config::ClipboardConfig,
    /// Per-pane resize channels: send `ResizeRequest` to trigger
    /// TIOCSWINSZ + VT resize. Use `ResizeRequest { ack: None }` for
    /// fire-and-forget; `ack: Some(tx)` for synchronous RPCs that must
    /// see the new dimensions on return.
    pub resizers: HashMap<shux_core::model::PaneId, mpsc::Sender<ResizeRequest>>,
    /// When a pane with a deep history takes the size it was sent.
    pub resize_hold: crate::pane_spawn::ResizeHold,
    /// The size last sent to each pane's resizer, queued, held or applied.
    pub requested_sizes: HashMap<shux_core::model::PaneId, shux_pty::handle::PtySize>,
    /// Per pane and client, the last mouse release that client sent the
    /// pane's program: written once this resolves. That client's takeover
    /// resize waits on it, so the program reads the release first.
    pub mouse_release_written: HashMap<
        (shux_core::model::PaneId, shux_core::event::ClientId),
        tokio::sync::oneshot::Receiver<()>,
    >,
    /// Each session's last sizing: its driver's cols, rows and border style.
    /// A pane spawned into the session starts at its rect from this.
    pub layout_basis: HashMap<shux_core::model::SessionId, (u16, u16, String)>,
    /// Sessions restored with a pane larger than 80x24: a terminal may have
    /// sized them, so the split ratios leave them alone.
    pub kept_sizes: std::collections::HashSet<shux_core::model::SessionId>,
    /// Per-pane cancellation tokens. These are child tokens of the daemon
    /// shutdown token, so daemon shutdown still cancels every pane, while
    /// explicit pane/window/session kills can target only the affected panes.
    pub shutdowns: HashMap<shux_core::model::PaneId, tokio_util::sync::CancellationToken>,
    /// Per-pane completion receivers used by daemon shutdown to wait until
    /// PTY tasks have actually signalled and reaped their children.
    pub pty_done: HashMap<shux_core::model::PaneId, oneshot::Receiver<()>>,
    /// Lens scratch panes, set before their spawn. Their PTY task ends the
    /// group SIGTERM-first (LENS-R-042), also sweeps it when the program
    /// exits by itself, then takes the sender and publishes whether the
    /// group was confirmed empty once the leader was reaped.
    pub scratch_ends: HashMap<shux_core::model::PaneId, tokio::sync::watch::Sender<Option<bool>>>,
    /// Which PTY task currently owns each pane. A pane spawned again while
    /// its previous task is still winding down belongs to the newer task; the
    /// older one must not touch its VT, handles or exit status.
    pub incarnations: HashMap<shux_core::model::PaneId, u64>,
    /// Bumped whenever a pane's shell reports a boundary that moves its state
    /// (OSC 133 `A`, `C`, `D`): `pane.wait_command` and `pane.run_command`
    /// wake on it.
    pub boundaries_moved: tokio::sync::watch::Sender<u64>,
    /// Panes whose last spawn failed and that have never run a program.
    pub failed_spawns: std::collections::HashSet<shux_core::model::PaneId>,
    /// Completion waiters for PTY tasks that were already explicitly torn
    /// down by pane/window/session kill. Daemon shutdown drains these too so
    /// it cannot exit while an earlier teardown is still in its reap/escalate
    /// path.
    pub teardown_waiters: Vec<tokio::task::JoinHandle<()>>,
    /// Per-pane VirtualTerminal instances for capturing output.
    pub vts: HashMap<shux_core::model::PaneId, shux_vt::VirtualTerminal>,
    /// Per live PTY, whether output it sent has not reached the VT: the sweep
    /// releases a synchronized-output window on time only when none has. A pane
    /// without one has no output to come.
    pub sync_gates: HashMap<shux_core::model::PaneId, shux_pty::PtyOutputProbe>,
    /// Per-pane lens ContentRevision publishers (PRD §4, LENS-R-003). The
    /// single-writer PTY task publishes `(content_revision, last_mutation_ns)`
    /// here once per Class-A batch; `pane.wait_settled` (P3) subscribes. Same
    /// lifetime as `vts` (created with the pane, removed only on destroy).
    pub revisions: HashMap<shux_core::model::PaneId, watch::Sender<PaneRevision>>,
    /// Per-pane lens checkpoint FIFO (PRD §7, LENS-R-030/031). Writers:
    /// `pane.glance{checkpoint:true}` and `pane.checkpoint`. Same lifetime
    /// as `vts`: cleared on pane teardown.
    pub(crate) checkpoints:
        HashMap<shux_core::model::PaneId, std::collections::VecDeque<PaneCheckpoint>>,
    /// Per-pane lens checkpoint invalidation marker (PRD §7.1, LENS-R-032/033;
    /// DEC-4). The POST-mutation `content_revision` at which a resize or
    /// alt-screen switch freed every checkpoint of the pane. `pane.diff_since`
    /// reports `RESIZE_INVALIDATED (-32011)` for any `since_revision ≤` this
    /// marker that no longer has a live checkpoint. Monotonic (revisions only
    /// increase). Same lifetime as `vts`: cleared on pane teardown.
    pub(crate) invalidations: HashMap<shux_core::model::PaneId, u64>,
    /// Command execution engine for marker-based completion detection.
    pub cmd_engine: shux_pty::CommandEngine,
    /// Wakes every attach render loop: bumped after each PTY read, resize,
    /// teardown and visible client action.
    pub render_pulse: RenderPulse,
    /// Woken when a pane's status records or commands move, so the attention
    /// board looks again even when no bus event says so.
    pub attention_wake: std::sync::Arc<tokio::sync::Notify>,
    /// PR 2c — data-plane publisher. The per-pane PTY task forwards
    /// sampled PTY chunks here via `publish_pane_output`. `None` in
    /// test harnesses that don't wire an event bus. Cheap to clone
    /// (Arc internally).
    pub event_bus: Option<shux_core::bus::EventBus>,
    /// Every attached client, for `client.list` / `client.detach`.
    pub clients: crate::clients::ClientRegistry,
    /// Lossless pane-output recordings. The PTY read task awaits these sends
    /// before sampled publishing, so this path is byte-exact and
    /// intentionally applies backpressure.
    pub(crate) recordings: Recordings,
    /// Per-pane PTY child PID (== pgid; children are session leaders, see
    /// `shux-pty::handle::PtyHandle::terminate`). `lens.run` (P5) reads this
    /// to populate the scratch registry's `pgid` field (LENS-R-044) without
    /// needing its own handle to the spawned `PtyHandle`. Same lifetime as
    /// `vts`: cleared on pane teardown.
    pub pty_pids: HashMap<shux_core::model::PaneId, u32>,
    /// OSC 7501 status slot and publisher per pane. Same lifetime as `vts`.
    pub(crate) status: HashMap<shux_core::model::PaneId, crate::program_status::StatusChannel>,
    /// `[program_status] enabled`, applied to every VT under this lock.
    pub(crate) program_status_enabled: bool,
    /// Panes whose process exited: their final status is sent and no later
    /// change (a config reload) may follow it. Cleared by the next spawn.
    pub(crate) status_sealed: std::collections::HashSet<shux_core::model::PaneId>,
    /// Panes whose program a bracketed paste has started reaching and not yet
    /// ended. Any other input to the pane, from any client or RPC, ends the
    /// paste before it reaches the program. Changed only together with a send
    /// to the pane's writer, under this lock, so it follows the channel's
    /// order: take room in the channel first, then this lock.
    pub(crate) open_pastes: HashMap<shux_core::model::PaneId, OpenPaste>,
    /// The clients waiting to see a pane answer their input, one entry each.
    pub(crate) awaited: Vec<AwaitedAnswer>,
    /// Saves the workspace across restarts (#329); a no-op where nothing is saved.
    pub(crate) persist: crate::workspace::Persist,
    /// The parent of every pane's own token while the workspace is saved: it
    /// outlives root, so a stopping daemon saves its panes' last directories
    /// before it ends them. Otherwise panes hang off the spawner's token.
    pub(crate) pane_lifetime: tokio_util::sync::CancellationToken,
    /// A line drawn into a pane's next VT (never sent to its program).
    pub(crate) pending_notices: HashMap<shux_core::model::PaneId, String>,
    /// Saved scrollback laid into a restored pane's next VT, above its notice.
    pub(crate) pending_histories: crate::pane_history::Pending,
    /// What the scrollback saver last wrote; shared with the final save.
    pub(crate) history_saver: std::sync::Arc<tokio::sync::Mutex<crate::pane_history::Saver>>,
    pub(crate) history_budget: shux_vt::HistoryBudget,
    /// Restored panes whose shell the restore has yet to start: no one else
    /// starts one there (an attach would, in the wrong directory).
    pub(crate) awaiting_restore: std::collections::HashSet<shux_core::model::PaneId>,
    /// Raised once every restored pane's shell has started or failed.
    pub(crate) restore_ready: tokio::sync::watch::Receiver<bool>,
    /// OSC 7577 state per pane incarnation: its token and what it reported.
    pub(crate) resume: HashMap<shux_core::model::PaneId, crate::program_resume::PaneResume>,
    /// Panes whose shell a restore is handing a resumed program to:
    /// automation waits (`await_handoff`); a person attached may still type.
    pub(crate) handoffs: std::collections::HashSet<shux_core::model::PaneId>,
    /// Bumped when a handoff ends.
    pub(crate) handoff_ended: tokio::sync::watch::Sender<u64>,
    /// How the last restore went for each pane whose program it could have
    /// resumed: kept for `pane status`, where no shell redraw can erase it.
    pub(crate) restore_outcomes: HashMap<shux_core::model::PaneId, crate::resume_restore::Outcome>,
    /// Panes a restore started with their program as the first process: the
    /// pane's recorded command is empty (a shell), but its leader is not one.
    /// Cleared when the pane's PTY is replaced.
    pub(crate) resumed_leaders: std::collections::HashSet<shux_core::model::PaneId>,
}

/// A generation counter every attach render loop watches. A bump wakes every
/// subscriber; one that lands while a loop renders leaves that loop's receiver
/// marked changed, so its next wait returns at once. Bumps that land together
/// coalesce into one frame.
#[derive(Clone, Debug, Default)]
pub struct RenderPulse(watch::Sender<u64>);

impl RenderPulse {
    pub fn bump(&self) {
        self.0.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// Once per render loop, before its first wait: a receiver starts at the
    /// current generation.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.subscribe()
    }
}

/// A bracketed paste whose end has not reached the pane's program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OpenPaste {
    /// The incarnation it was opened for.
    pub(crate) program: u64,
    /// The attach client that opened it.
    pub(crate) client: u64,
    /// Which of that client's pastes it is.
    pub(crate) paste: u64,
}

pub(crate) const PASTE_START: &[u8] = b"\x1b[200~";
pub(crate) const PASTE_END: &[u8] = b"\x1b[201~";

impl Default for PaneIoState {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneIoState {
    /// Give a writer room between PTY batches, or reclaim pages after a limit change.
    pub(crate) fn reclaim_history_pages(&mut self, target: usize, max_pages: usize) {
        let mut changed = false;
        let mut pinned = Vec::new();
        for _ in 0..max_pages {
            if self.history_budget.used() <= target {
                break;
            }
            let Some((pane, vt)) = self
                .vts
                .iter_mut()
                .filter(|(pane, vt)| {
                    !pinned.contains(*pane) && vt.primary_grid().scrollback_len() > 0
                })
                .max_by_key(|(_, vt)| vt.primary_grid().scrollback_bytes())
            else {
                break;
            };
            if vt.release_history_page() {
                changed = true;
            } else {
                pinned.push(*pane);
            }
        }
        if changed {
            self.render_pulse.bump();
        }
    }

    pub fn new() -> Self {
        Self {
            writers: HashMap::new(),
            replies: HashMap::new(),
            last_focus_sent: HashMap::new(),
            focus_retry: Default::default(),
            last_input_client: HashMap::new(),
            clipboard_tx: tokio::sync::broadcast::channel(16).0,
            clipboard_config: shux_core::config::ClipboardConfig::default(),
            resizers: HashMap::new(),
            resize_hold: Default::default(),
            requested_sizes: HashMap::new(),
            layout_basis: HashMap::new(),
            kept_sizes: Default::default(),
            mouse_release_written: HashMap::new(),
            shutdowns: HashMap::new(),
            pty_done: HashMap::new(),
            scratch_ends: HashMap::new(),
            incarnations: HashMap::new(),
            boundaries_moved: tokio::sync::watch::Sender::new(0),
            failed_spawns: Default::default(),
            teardown_waiters: Vec::new(),
            vts: HashMap::new(),
            sync_gates: HashMap::new(),
            revisions: HashMap::new(),
            checkpoints: HashMap::new(),
            invalidations: HashMap::new(),
            cmd_engine: shux_pty::CommandEngine::new(),
            render_pulse: RenderPulse::default(),
            attention_wake: Default::default(),
            event_bus: None,
            recordings: Recordings::new(tokio_util::sync::CancellationToken::new()),
            pty_pids: HashMap::new(),
            status: HashMap::new(),
            program_status_enabled: true,
            status_sealed: Default::default(),
            open_pastes: HashMap::new(),
            awaited: Vec::new(),
            clients: Default::default(),
            persist: crate::workspace::Persist::disabled("not a daemon"),
            pane_lifetime: tokio_util::sync::CancellationToken::new(),
            pending_notices: HashMap::new(),
            pending_histories: HashMap::new(),
            history_saver: Default::default(),
            history_budget: shux_vt::HistoryBudget::new(
                shux_core::config::ScrollbackConfig::default().total_bytes,
            ),
            awaiting_restore: Default::default(),
            restore_ready: tokio::sync::watch::channel(true).1,
            resume: HashMap::new(),
            handoffs: Default::default(),
            handoff_ended: tokio::sync::watch::Sender::new(0),
            restore_outcomes: HashMap::new(),
            resumed_leaders: Default::default(),
        }
    }

    pub fn with_event_bus(mut self, bus: shux_core::bus::EventBus) -> Self {
        self.event_bus = Some(bus);
        self
    }

    /// Recordings that know when daemon shutdown (`root`) has begun.
    pub(crate) fn with_shutdown(mut self, root: tokio_util::sync::CancellationToken) -> Self {
        self.recordings = Recordings::new(root);
        self
    }

    /// Save the workspace through `persist`. Panes then outlive root until
    /// [`Self::end_panes`], so the last save sees them alive.
    pub(crate) fn with_persist(mut self, persist: crate::workspace::Persist) -> Self {
        self.persist = persist;
        self
    }

    /// Panes with a program or a screen here that `snap` no longer has: what
    /// a kill must end, whatever it saw before (a pane a zoom hides, a split
    /// made while the kill was being saved).
    pub(crate) fn panes_gone_from(
        &self,
        snap: &shux_core::graph::SessionGraphSnapshot,
    ) -> Vec<shux_core::model::PaneId> {
        let mut gone: Vec<_> = self
            .shutdowns
            .keys()
            .chain(self.writers.keys())
            .chain(self.vts.keys())
            .filter(|p| !snap.panes.contains_key(p))
            .copied()
            .collect();
        gone.sort_by_key(|p| p.0);
        gone.dedup();
        gone
    }

    pub(crate) fn end_panes(&self) {
        self.pane_lifetime.cancel();
    }

    pub fn teardown_panes(
        &mut self,
        pane_ids: &[shux_core::model::PaneId],
        remove_vts: bool,
    ) -> RenderPulse {
        let (pulse, done) = self.teardown_panes_collecting(pane_ids, remove_vts);
        self.track_teardown_waiters(done);
        pulse
    }

    fn track_teardown_waiters(&mut self, done: Vec<oneshot::Receiver<()>>) {
        self.teardown_waiters.retain(|waiter| !waiter.is_finished());
        self.teardown_waiters.extend(done.into_iter().map(|rx| {
            tokio::spawn(async move {
                let _ = rx.await;
            })
        }));
    }

    /// The PTY task that owns `pane_id` now, and whether its program asked
    /// for bracketed paste.
    pub(crate) fn paste_target(&self, pane_id: shux_core::model::PaneId) -> (u64, bool) {
        let program = self.incarnations.get(&pane_id).copied().unwrap_or_default();
        let wants = self
            .vts
            .get(&pane_id)
            .is_some_and(|vt| vt.modes().bracketed_paste);
        (program, wants)
    }

    /// The paste open in the program running in `pane_id` now, if that
    /// program is still in paste mode.
    pub(crate) fn open_paste(&self, pane_id: shux_core::model::PaneId) -> Option<OpenPaste> {
        let (program, wants) = self.paste_target(pane_id);
        self.open_pastes
            .get(&pane_id)
            .copied()
            .filter(|open| wants && open.program == program)
    }

    /// Whether `permit` is room in the writer `pane_id` has now, not in one
    /// since replaced.
    pub(crate) fn is_current_writer(
        &self,
        pane_id: shux_core::model::PaneId,
        permit: &InputPermit,
    ) -> bool {
        self.writers
            .get(&pane_id)
            .is_some_and(|tx| permit.is_for(tx))
    }

    /// Sends `bytes` to `pane_id` through `permit`, ending an open paste
    /// first so they cannot land inside it. `false` when the pane is gone.
    pub(crate) fn send_outside_paste(
        &mut self,
        pane_id: shux_core::model::PaneId,
        permit: InputPermit,
        bytes: Vec<u8>,
    ) -> bool {
        if self.is_current_writer(pane_id, &permit) && self.open_paste(pane_id).is_some() {
            self.open_pastes.remove(&pane_id);
            permit.send([PASTE_END, &bytes].concat())
        } else {
            permit.send(bytes)
        }
    }

    /// Track `prepared` as `pane_id`'s running command and queue its line
    /// through `permit`, both under this one lock. `completion_tx` is taken
    /// only when the command is tracked. Its timeout counts from
    /// `requested_at`, so time spent waiting for the permit is not given twice.
    pub(crate) fn start_command(
        &mut self,
        pane_id: shux_core::model::PaneId,
        permit: InputPermit,
        prepared: shux_pty::PreparedCommand,
        (requested_at, timeout): (std::time::Instant, std::time::Duration),
        completion_tx: &mut Option<tokio::sync::oneshot::Sender<shux_pty::CommandResult>>,
        guard: Option<Guard>,
    ) -> CommandStart {
        if !self.is_current_writer(pane_id, &permit) {
            return CommandStart::PaneGone;
        }
        if let Some(running) = self.cmd_engine.holder(pane_id.0) {
            let state = self.cmd_engine.get_status(running).map(|r| r.state);
            return CommandStart::Busy(running, state.unwrap_or_else(|| "running".into()));
        }
        // Decided again in the hold that queues the line, so nothing reaches
        // the pane between the decision and the line.
        if let Some(guard) = guard {
            let Some(front) = self.front(pane_id, guard.pane_is_shell) else {
                return CommandStart::PaneGone;
            };
            let choice = crate::run_framing::choose(guard.wanted, &front, guard.multiline);
            if choice != crate::run_framing::Choice::Use(prepared.boundaries()) {
                return CommandStart::Changed;
            }
        }
        let mut prepared = prepared;
        if prepared.boundaries() == shux_pty::Boundaries::Osc133 {
            if !self.vts.contains_key(&pane_id) {
                return CommandStart::PaneGone;
            }
            prepared.anchor(shux_pty::Osc133Anchor {
                floor: shux_vt::program_status_as_of(),
            });
        }
        let left = timeout.saturating_sub(requested_at.elapsed());
        match self
            .cmd_engine
            .register(pane_id.0, prepared, left, completion_tx.take())
        {
            Err(running) => {
                let state = self.cmd_engine.get_status(running).map(|r| r.state);
                CommandStart::Busy(running, state.unwrap_or_else(|| "running".into()))
            }
            Ok((id, line)) => {
                if self.send_outside_paste(pane_id, permit, line.into_bytes()) {
                    CommandStart::Started(id)
                } else {
                    // The PTY task stopped reading before its `forget_pane`.
                    self.forget_command(pane_id);
                    CommandStart::PaneGone
                }
            }
        }
    }

    /// What reads the pane's input now, for [`crate::run_framing::choose`].
    pub(crate) fn front(
        &self,
        pane_id: shux_core::model::PaneId,
        pane_is_shell: bool,
    ) -> Option<crate::run_framing::Front> {
        let vt = self.vts.get(&pane_id)?;
        let queued = self.writers.get(&pane_id).is_some_and(|w| w.queued() > 0);
        let program = self.sync_gates.get(&pane_id).and_then(|p| p.foreground());
        Some(crate::run_framing::Front {
            shell: vt.shell_state(),
            input_pending: vt.line_pending() || queued,
            input_present: vt.input_present(),
            program,
            foreground_is_shell: program
                .is_some_and(|p| p.leader || crate::run_framing::group_is_a_shell(p.group)),
            no_line_editor: vt.prompt_editor() == Some(shux_vt::LineEditor::None),
            bracketed_paste: vt.modes().bracketed_paste,
            full_screen: vt.is_alternate_screen(),
            // `env … bash`, `bash -c 'exec bash'`: the argv hides the shell.
            pane_is_shell: (pane_is_shell && !self.resumed_leaders.contains(&pane_id))
                || program.is_some_and(|p| crate::run_framing::group_is_a_shell(p.group)),
        })
    }

    pub(crate) fn end_handoff(&mut self, pane: shux_core::model::PaneId) {
        if self.handoffs.remove(&pane) {
            self.handoff_ended.send_modify(|n| *n += 1);
        }
    }

    /// Answer an OSC 133 command from what the pane's terminal reports.
    /// Called after each batch of the pane's output.
    pub(crate) fn settle_osc133(&mut self, pane_id: shux_core::model::PaneId) {
        let Some((id, anchor, started)) = self.cmd_engine.osc133_holder(pane_id.0) else {
            return;
        };
        let Some(vt) = self.vts.get(&pane_id) else {
            return;
        };
        let skip = match started {
            Some(skip) => skip,
            None => {
                let command = self.cmd_engine.command_text(id).unwrap_or_default();
                match vt
                    .submitted_after(anchor.floor)
                    .map(|s| find_the_line(&s, command))
                {
                    None => {
                        self.cmd_engine.osc133_end(id, shux_pty::Osc133End::Overrun);
                        return;
                    }
                    Some(None) => return,
                    Some(Some(Line::Started(skip))) => {
                        self.cmd_engine.osc133_started(id, skip);
                        skip
                    }
                    Some(Some(Line::Rejected(stdout))) => {
                        self.cmd_engine
                            .osc133_end(id, shux_pty::Osc133End::NotRun { stdout });
                        return;
                    }
                }
            }
        };
        let end = match vt.nth_command_after(anchor.floor, skip) {
            shux_vt::NthCommand::Ended(c) => {
                // Kept: this runs on the batch that ended it.
                let out = vt.command_output(c.started);
                shux_pty::Osc133End::Ended {
                    exit_code: c.exit_code,
                    ended_by: c.ended_by.as_str(),
                    output: out.map(|o| o.bytes.to_vec()).unwrap_or_default(),
                    truncated: out.is_some_and(|o| o.truncated),
                }
            }
            shux_vt::NthCommand::Overrun => shux_pty::Osc133End::Overrun,
            shux_vt::NthCommand::Running | shux_vt::NthCommand::Pending => return,
        };
        self.cmd_engine.osc133_end(id, end);
    }

    /// Copy what a started OSC 133 command has written so far from the
    /// terminal into the engine, before its result is frozen.
    fn osc133_output_so_far(&mut self, id: uuid::Uuid) {
        let Some(pane) = self.cmd_engine.get_pane(id) else {
            return;
        };
        let pane_id = shux_core::model::PaneId::from_uuid(pane);
        let Some((holder, anchor, Some(skip))) = self.cmd_engine.osc133_holder(pane) else {
            return;
        };
        let Some(vt) = self.vts.get(&pane_id).filter(|_| holder == id) else {
            return;
        };
        if vt.nth_command_after(anchor.floor, skip) != shux_vt::NthCommand::Running {
            return;
        }
        if let Some(out) = vt.running_command_output(anchor.floor) {
            let (raw, truncated) = (out.bytes.to_vec(), out.truncated);
            self.cmd_engine.osc133_output_so_far(id, &raw, truncated);
        }
    }

    fn reads_hidden_input(&self, pane: uuid::Uuid) -> bool {
        self.sync_gates
            .get(&shux_core::model::PaneId::from_uuid(pane))
            .and_then(|p| p.foreground())
            .is_some_and(|f| f.hidden_input)
    }

    /// Time out commands past their timeout, with the output so far, noting
    /// one whose terminal reads with echo off.
    pub(crate) fn check_command_timeouts(&mut self) -> Vec<(uuid::Uuid, shux_pty::CommandResult)> {
        for id in self.cmd_engine.due() {
            if self
                .cmd_engine
                .get_pane(id)
                .is_some_and(|pane| self.reads_hidden_input(pane))
            {
                self.cmd_engine.note_hidden_input(id);
            }
            self.osc133_output_so_far(id);
        }
        let timed_out = self.cmd_engine.check_timeouts();
        // A line that timed out before it started holds its pane until the
        // shell is ready at an empty prompt again: then it will never start.
        let held: Vec<_> = self.cmd_engine.unstarted_holders();
        for (id, pane) in held {
            let pane_id = shux_core::model::PaneId::from_uuid(pane);
            let ready = self.front(pane_id, true).is_some_and(|f| {
                crate::run_framing::choose(crate::run_framing::Wanted::Osc133, &f, false)
                    == crate::run_framing::Choice::Use(shux_pty::Boundaries::Osc133)
            });
            if ready {
                self.cmd_engine.release_unstarted(id);
            }
        }
        timed_out
    }

    /// `command_id`'s result, or while it runs its phase: `awaiting_input`
    /// while its terminal reads with echo off.
    pub(crate) fn command_status(&self, command_id: uuid::Uuid) -> Option<shux_pty::CommandResult> {
        let mut status = self.cmd_engine.get_status(command_id)?;
        let hidden = self
            .cmd_engine
            .get_pane(command_id)
            .is_some_and(|pane| self.reads_hidden_input(pane));
        if status.phase.as_deref() == Some("executing") && hidden {
            status.phase = Some("awaiting_input".into());
        }
        Some(status)
    }

    /// Cancel `command_id` if it holds its pane, freezing what it has written
    /// so far. `None` when it holds none: it has ended, or is unknown.
    pub(crate) fn cancel_command(&mut self, command_id: uuid::Uuid) -> Option<uuid::Uuid> {
        self.osc133_output_so_far(command_id);
        self.cmd_engine.cancel_command(command_id)
    }

    /// The pane is going: answer its command with what it wrote so far.
    pub(crate) fn forget_command(&mut self, pane_id: shux_core::model::PaneId) {
        if let Some(id) = self.cmd_engine.holder(pane_id.0) {
            self.osc133_output_so_far(id);
        }
        self.cmd_engine.forget_pane(pane_id.0);
    }

    /// [`Self::send_outside_paste`] without waiting for room, taking it from
    /// `lane`. `None` when the pane has no writer.
    pub(crate) fn try_send_outside_paste(
        &mut self,
        pane_id: shux_core::model::PaneId,
        bytes: Vec<u8>,
        lane: crate::pane_input::Lane,
    ) -> Option<Result<(), mpsc::error::TrySendError<()>>> {
        let permit = self
            .writers
            .get(&pane_id)?
            .try_reserve_in(bytes.len(), lane);
        Some(permit.and_then(|permit| {
            if self.send_outside_paste(pane_id, permit, bytes) {
                Ok(())
            } else {
                Err(mpsc::error::TrySendError::Closed(()))
            }
        }))
    }

    /// Whether `incarnation` is still the PTY task that owns `pane_id`.
    pub fn is_current(&self, pane_id: shux_core::model::PaneId, incarnation: u64) -> bool {
        self.incarnations.get(&pane_id) == Some(&incarnation)
    }

    pub fn teardown_panes_collecting(
        &mut self,
        pane_ids: &[shux_core::model::PaneId],
        remove_vts: bool,
    ) -> (RenderPulse, Vec<oneshot::Receiver<()>>) {
        let mut done = Vec::new();
        for pane_id in pane_ids {
            if let Some(token) = self.shutdowns.remove(pane_id) {
                token.cancel();
            }
            self.writers.remove(pane_id);
            self.replies.remove(pane_id);
            self.last_focus_sent.remove(pane_id);
            self.last_input_client.remove(pane_id);
            // A command still running in the pane is answered now, not at
            // its timeout.
            self.forget_command(*pane_id);
            self.sync_gates.remove(pane_id);
            self.resizers.remove(pane_id);
            self.requested_sizes.remove(pane_id);
            self.mouse_release_written.retain(|(p, _), _| p != pane_id);
            self.clients.unpin(*pane_id);
            if let Some(rx) = self.pty_done.remove(pane_id) {
                done.push(rx);
            }
            if remove_vts {
                self.vts.remove(pane_id);
                // The revision publisher has the same lifetime as the VT;
                // dropping the sender closes the watch for any settle waiter.
                self.revisions.remove(pane_id);
                self.checkpoints.remove(pane_id);
                self.invalidations.remove(pane_id);
                self.pty_pids.remove(pane_id);
                self.incarnations.remove(pane_id);
                self.failed_spawns.remove(pane_id);
                if let Some(channel) = self.status.remove(pane_id) {
                    self.teardown_waiters.push(channel.stop());
                }
                self.status_sealed.remove(pane_id);
                self.open_pastes.remove(pane_id);
                self.resume.remove(pane_id);
                self.end_handoff(*pane_id);
                self.restore_outcomes.remove(pane_id);
                self.resumed_leaders.remove(pane_id);
            }
        }
        (self.render_pulse.clone(), done)
    }

    /// Choose which attached client should receive an OSC 52 write emitted by
    /// `pane_id` in `session_id`: the last writable non-plain client that sent
    /// input to `pane_id`, falling back to the session's clipboard-capable driver.
    pub(crate) fn clipboard_target(
        &self,
        session_id: shux_core::model::SessionId,
        pane_id: shux_core::model::PaneId,
    ) -> Option<shux_core::event::ClientId> {
        self.last_input_client
            .get(&pane_id)
            .copied()
            .filter(|&cid| self.clients.is_clipboard_capable(session_id, cid))
            .or_else(|| self.clients.clipboard_driver_for(session_id))
    }

    /// Reconcile DEC mode 1004 focus events for every pane in `session_id`.
    ///
    /// Desired state for a pane is `session_focused && active_pane == Some(pane_id)`.
    /// - If a pane does not have mode 1004 enabled, clear its recorded state.
    /// - If mode 1004 was just enabled while focused, record focused without
    ///   sending a spurious `\x1b[I`; if enabled while unfocused, send `\x1b[O`.
    /// - Otherwise, emit `\x1b[I` / `\x1b[O` through the pane's reply queue
    ///   whenever the desired state transitions.
    pub(crate) fn reconcile_session_focus(
        &mut self,
        snap: &shux_core::graph::SessionGraphSnapshot,
        session_id: shux_core::model::SessionId,
    ) {
        let Some(sess) = snap.sessions.get(&session_id) else {
            return;
        };
        let active_pane = snap.windows.get(&sess.active_window).map(|w| w.active_pane);
        let session_focused = self.clients.session_focused(session_id);

        for &win_id in &sess.windows {
            let Some(win) = snap.windows.get(&win_id) else {
                continue;
            };
            for pane_id in win.layout.tree.pane_ids() {
                let Some(vt) = self.vts.get(&pane_id) else {
                    self.last_focus_sent.remove(&pane_id);
                    continue;
                };
                if !vt.modes().focus_events {
                    self.last_focus_sent.remove(&pane_id);
                    continue;
                }
                let incarnation = self.incarnations.get(&pane_id).copied().unwrap_or(0);
                let desired = session_focused && active_pane == Some(pane_id);
                let prev = self
                    .last_focus_sent
                    .get(&pane_id)
                    .copied()
                    .filter(|&(inc, _)| inc == incarnation)
                    .map(|(_, gained)| gained);

                let emit = match prev {
                    None => (!desired).then_some(b"\x1b[O".as_slice()),
                    Some(old) if old != desired => Some(if desired {
                        b"\x1b[I".as_slice()
                    } else {
                        b"\x1b[O".as_slice()
                    }),
                    Some(_) => None,
                };
                if let Some(bytes) = emit
                    && let Some(tx) = self.replies.get(&pane_id)
                    && let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(bytes.to_vec())
                {
                    // Left unrecorded, so a later pass sends what is true then;
                    // one is asked for as soon as the queue has room.
                    let (tx, retry) = (tx.clone(), self.focus_retry.clone());
                    tokio::spawn(async move {
                        if tx.reserve().await.is_ok() {
                            retry.notify_one();
                        }
                    });
                    continue;
                }
                self.last_focus_sent.insert(pane_id, (incarnation, desired));
            }
        }
    }

    /// `client` sent input to `pane_id`: draw the pane's next `frames` changes
    /// for that client at once, if they come soon.
    pub(crate) fn await_answer(
        &mut self,
        pane_id: shux_core::model::PaneId,
        client: &Arc<Notify>,
        frames: u8,
    ) {
        self.awaits_nothing(client);
        self.awaited.push(AwaitedAnswer {
            client: client.clone(),
            pane: pane_id,
            until: Instant::now() + crate::timeouts::INPUT_ANSWER,
            frames,
            answered: false,
        });
    }

    /// `client` left, or no longer shows the pane it sent input to.
    pub(crate) fn awaits_nothing(&mut self, client: &Arc<Notify>) {
        self.awaited.retain(|a| !Arc::ptr_eq(&a.client, client));
    }

    /// What `pane_id` shows changed.
    pub(crate) fn answer(&mut self, pane_id: shux_core::model::PaneId) {
        let now = Instant::now();
        for a in &mut self.awaited {
            if a.pane == pane_id && a.until > now {
                a.answered = true;
                a.client.notify_one();
            }
        }
    }

    /// `client` is being drawn as everything is now, `early` or in its slot,
    /// with the panes that `shows` holds for.
    pub(crate) fn drawing(
        &mut self,
        client: &Arc<Notify>,
        early: bool,
        shows: impl Fn(shux_core::model::PaneId) -> bool,
    ) {
        let _ = client.notified().now_or_never();
        self.awaited.retain_mut(|a| {
            if !Arc::ptr_eq(&a.client, client) {
                return true;
            }
            if std::mem::take(&mut a.answered) && early {
                a.frames -= 1;
            }
            a.frames > 0 && shows(a.pane)
        });
    }

    /// Publish a pane's lens ContentRevision on its watch channel, but only when
    /// `content_revision` advanced (LENS-R-003: once per Class-A batch; Class-B
    /// no-op batches leave the value — and settle waiters — untouched). No-op
    /// when the pane has no publisher (e.g. test-only VT inserts). Returns
    /// whether it advanced.
    pub(crate) fn publish_revision(
        &self,
        pane_id: shux_core::model::PaneId,
        rev: PaneRevision,
    ) -> bool {
        self.revisions.get(&pane_id).is_some_and(|tx| {
            tx.send_if_modified(|cur| {
                if cur.content_revision != rev.content_revision {
                    *cur = rev;
                    true
                } else {
                    false
                }
            })
        })
    }

    /// Store (or dedup) a checkpoint clone (`pane.glance{checkpoint:true}` /
    /// `pane.checkpoint`; lens PRD §7, LENS-R-030/031). `grid`/`cursor` are
    /// the SAME atomic clone the caller already rendered/extracted text from
    /// (LENS-R-010), keyed by the revision read alongside it — not re-read
    /// here.
    ///
    /// Refuses panes with no live VT (codex P2 review major): the glance
    /// handler stores under a SECOND lock acquisition, so the pane can be
    /// torn down between the clone and the store — `entry().or_default()`
    /// would silently resurrect checkpoint state for a dead pane, leaking it
    /// until daemon shutdown (teardown has already run and won't re-run).
    ///
    /// Refuses revisions BELOW the pane's invalidation marker (codex P4
    /// convergence blocker — the same two-lock race, invalidation flavour):
    /// glance clones at revision R, a concurrent resize/alt-switch
    /// invalidates at R+1 (freeing all storage + recording the marker), then
    /// glance's late store would re-insert pre-invalidation content and a
    /// later `diff_since(R)` would silently diff stale-dimension frames
    /// instead of reporting RESIZE_INVALIDATED (violating LENS-R-032/033).
    /// The bound is STRICTLY-LESS-THAN, not ≤: LENS-R-033 pins "a checkpoint
    /// created AFTER the invalidation (revision ≥ marker) is found by rule
    /// (1)" — revision and clone are read in one io-lock critical section
    /// and invalidating events bump the revision inside that same lock, so a
    /// clone keyed at revision == marker depicts the POST-mutation frame
    /// (e.g. `pane.checkpoint` immediately after a resize reads exactly the
    /// marker revision; refusing it would orphan the post-resize frame and
    /// make `diff_since(marker)` wrongly -32011). Only revision < marker
    /// content predates the invalidation. Refusal is the same honest no-op
    /// as the teardown race: `(false, None)` → glance reports
    /// `checkpointed: false`.
    ///
    /// Unique per revision: a checkpoint already stored at `revision` is a
    /// no-op (stores nothing, evicts nothing). Otherwise inserts SORTED by
    /// revision and, past the 4-checkpoint cap, evicts the front — the
    /// LOWEST creation revision. LENS-R-031 orders the FIFO by CREATION
    /// REVISION, not arrival (claude P2 review minor c): two racing glances
    /// can reach their second lock windows out of revision order, and
    /// insertion-order eviction would then evict the newer frame. (DEC-22:
    /// reads never refresh recency.) Returns `(stored_or_present,
    /// evicted_revision)`: the flag is false only when the pane was gone or
    /// the revision predates an invalidation.
    pub(crate) fn store_checkpoint(
        &mut self,
        pane_id: shux_core::model::PaneId,
        revision: u64,
        grid: shux_vt::Grid,
        cursor: (usize, usize, bool),
        default_colors: shux_vt::TerminalDefaultColors,
    ) -> (bool, Option<u64>) {
        const MAX_CHECKPOINTS: usize = 4;
        if !self.vts.contains_key(&pane_id) {
            return (false, None);
        }
        if self
            .invalidations
            .get(&pane_id)
            .is_some_and(|&marker| revision < marker)
        {
            return (false, None);
        }
        let deque = self.checkpoints.entry(pane_id).or_default();
        if deque.iter().any(|c| c.revision == revision) {
            return (true, None);
        }
        // Sorted insert keeps the deque revision-ascending, so the front is
        // always the oldest-by-creation-revision eviction candidate.
        let at = deque
            .iter()
            .position(|c| c.revision > revision)
            .unwrap_or(deque.len());
        deque.insert(
            at,
            PaneCheckpoint {
                revision,
                grid,
                cursor,
                default_colors,
            },
        );
        if deque.len() > MAX_CHECKPOINTS {
            (true, deque.pop_front().map(|evicted| evicted.revision))
        } else {
            (true, None)
        }
    }

    /// Invalidate every checkpoint of a pane at the POST-mutation revision of a
    /// resize or alt-screen switch (lens PRD §7.1, DEC-4, LENS-R-032/033).
    /// Frees the stored frames and records the marker (kept monotonic — the
    /// highest invalidating revision wins) so `pane.diff_since` can tell
    /// "predates an invalidation" (`RESIZE_INVALIDATED`) apart from "never
    /// checkpointed / evicted" (`STALE_REVISION`). No-op for panes with no
    /// live VT (teardown already ran); a checkpoint created AFTER this marker
    /// (revision ≥ marker) is still found by the diff's existence-first rule.
    pub(crate) fn invalidate_checkpoints(
        &mut self,
        pane_id: shux_core::model::PaneId,
        at_revision: u64,
    ) {
        if !self.vts.contains_key(&pane_id) {
            return;
        }
        self.checkpoints.remove(&pane_id);
        let marker = self.invalidations.entry(pane_id).or_insert(0);
        *marker = (*marker).max(at_revision);
    }

    /// Live checkpoint revisions for a pane, ascending (the deque is kept
    /// revision-sorted by `store_checkpoint`). Used to populate
    /// `STALE_REVISION`'s `available` list (LENS-R-033).
    pub(crate) fn checkpoint_revisions(&self, pane_id: &shux_core::model::PaneId) -> Vec<u64> {
        self.checkpoints
            .get(pane_id)
            .map(|d| d.iter().map(|c| c.revision).collect())
            .unwrap_or_default()
    }
}

/// A checkpoint's stored clone as returned by `diff_lookup_checkpoint`:
/// (grid, cursor {row, col, visible}, OSC defaults at capture — LENS-R-038b).
pub(crate) type CheckpointClone = (
    shux_vt::Grid,
    (usize, usize, bool),
    shux_vt::TerminalDefaultColors,
);

/// Resolve a `pane.diff_since` `since_revision` against a pane's stored
/// checkpoints and invalidation marker (lens PRD §7.1, LENS-R-033). Existence
/// FIRST, which makes the rule off-by-one-proof:
///   (1) a stored checkpoint whose revision == `since` → return its clone;
///   (2) else `since ≤ last_invalidation` → `RESIZE_INVALIDATED (-32011)`;
///   (3) else → `STALE_REVISION (-32010)` with `{requested, available}`.
/// The pane's existence is checked by the caller BEFORE this (so a missing
/// pane is `PANE_NOT_FOUND`, never a diff error). Returns the checkpoint's
/// `(grid, cursor, default_colors)` clone on a hit (defaults per
/// LENS-R-038b — the diff resolves `Color::Default` against each side's own
/// defaults).
pub(crate) fn diff_lookup_checkpoint(
    state: &PaneIoState,
    pane_id: &shux_core::model::PaneId,
    since: u64,
) -> Result<CheckpointClone, shux_rpc::RpcError> {
    if let Some(cp) = state
        .checkpoints
        .get(pane_id)
        .and_then(|d| d.iter().find(|c| c.revision == since))
    {
        return Ok((cp.grid.clone(), cp.cursor, cp.default_colors));
    }
    if let Some(&marker) = state.invalidations.get(pane_id)
        && since <= marker
    {
        return Err(shux_rpc::RpcError::resize_invalidated(since, marker));
    }
    Err(shux_rpc::RpcError::stale_revision(
        since,
        &state.checkpoint_revisions(pane_id),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shux_core::model::PaneId;

    #[test]
    fn shared_reclaim_moves_capacity_to_a_writer_even_with_a_pinned_archive() {
        let mut state = PaneIoState::new();
        let batch =
            b"\x1b[32mCompiling a dependency in the example workspace\x1b[0m\r\n".repeat(96);
        let idle = shux_core::model::PaneId::new();
        let pinned = shux_core::model::PaneId::new();
        let writer = shux_core::model::PaneId::new();
        for pane in [idle, pinned, writer] {
            let mut vt = shux_vt::VirtualTerminal::new(8, 96);
            vt.set_history_budget(state.history_budget.clone());
            state.vts.insert(pane, vt);
        }
        for _ in 0..9 {
            state.vts.get_mut(&idle).unwrap().process(&batch);
        }
        for _ in 0..12 {
            state.vts.get_mut(&pinned).unwrap().process(&batch);
        }
        let before = state.vts[&idle].primary_grid().scrollback_len();
        let pinned_rows = state.vts[&pinned].primary_grid().scrollback_len();
        let reader = state.vts[&pinned].primary_grid().clone();
        let limit = state.history_budget.used() + 8192;
        state.history_budget.set_limit(limit);
        for _ in 0..18 {
            if let Some(target) = state.history_budget.take_pressure_target() {
                state.reclaim_history_pages(target, 8);
            }
            state.vts.get_mut(&writer).unwrap().process(&batch);
            assert!(state.history_budget.used() <= limit);
        }
        assert!(state.vts[&writer].primary_grid().scrollback_len() > 128);
        assert!(state.vts[&idle].primary_grid().scrollback_len() < before);
        assert_eq!(
            state.vts[&pinned].primary_grid().scrollback_len(),
            pinned_rows
        );
        state.vts.clear();
        assert!(state.history_budget.used() > 0);
        drop(reader);
        assert_eq!(state.history_budget.used(), 0);
    }

    fn numbered(state: &mut PaneIoState, pane: PaneId, lines: std::ops::Range<usize>) {
        let text: String = lines
            .map(|n| format!("{n:05} {}\r\n", "\x1b[32mx\x1b[0my".repeat(32)))
            .collect();
        state.vts.get_mut(&pane).unwrap().process(text.as_bytes());
    }

    /// The number of the oldest line a pane still keeps.
    fn oldest_line(state: &PaneIoState, pane: PaneId) -> usize {
        // Eviction can cut a wrapped line, so look past its tail.
        (0..)
            .map_while(|abs| state.vts[&pane].presented_row(abs))
            .find_map(|row| {
                let text: String = (0..5).map(|col| row[col].ch).collect();
                text.parse().ok()
            })
            .expect("a retained line")
    }

    /// Two panes of history that nearly fill the total, the first of them
    /// being read by a save.
    fn nearly_full(state: &mut PaneIoState) -> [PaneId; 2] {
        let panes = [PaneId::new(), PaneId::new()];
        for pane in panes {
            let mut vt = shux_vt::VirtualTerminal::new(8, 40);
            vt.set_history_budget(state.history_budget.clone());
            state.vts.insert(pane, vt);
            numbered(state, pane, 0..3000);
        }
        panes
    }

    #[test]
    fn a_width_change_during_a_save_loses_no_history() {
        let mut state = PaneIoState::new();
        let [read, other] = nearly_full(&mut state);
        let limit = state.history_budget.used() + 64 * 1024;
        state.history_budget.set_limit(limit);
        let reader = state.vts[&read].primary_grid().clone();
        let other_rows = state.vts[&other].primary_grid().scrollback_len();
        let kept = |state: &PaneIoState, when: &str| {
            assert_eq!(oldest_line(state, read), 0, "{when}");
            assert_eq!(oldest_line(state, other), 0, "{when}");
            let rows = state.vts[&other].primary_grid().scrollback_len();
            assert_eq!(rows, other_rows, "{when}");
        };

        state.vts.get_mut(&read).unwrap().resize(8, 100);
        kept(&state, "after the width change");
        state.reclaim_history_pages(limit, usize::MAX);
        kept(&state, "after maintenance during the save");
        drop(reader);
        state.reclaim_history_pages(limit, usize::MAX);
        kept(&state, "after the save ended");
        assert!(state.history_budget.used() <= limit);
        state.vts.clear();
        assert_eq!(state.history_budget.used(), 0);
    }

    /// A pane whose history is turned off is charged nothing for the lines its
    /// reader keeps.
    #[test]
    fn history_turned_off_under_a_reader_is_not_charged() {
        let mut state = PaneIoState::new();
        let [read, other] = nearly_full(&mut state);
        let reader = state.vts[&read].kept();
        state.vts.remove(&other);
        state.vts.get_mut(&read).unwrap().set_history_limit(0);
        assert_eq!(state.history_budget.used(), 0);
        drop(reader);
    }

    /// Copy mode's lines are outside the budget: reading a pane, at any width,
    /// neither charges anyone nor changes whose history makes room for output.
    /// Pages are cut at other lines, so the pane's own share can differ by one.
    #[test]
    fn a_reader_changes_nothing_about_who_keeps_what() {
        let after_output = |reads: bool| {
            let mut state = PaneIoState::new();
            let [read, other] = nearly_full(&mut state);
            let limit = state.history_budget.used();
            state.history_budget.set_limit(limit);
            let reader = reads.then(|| {
                let kept = state.vts[&read].kept();
                let narrow = kept.kept_at(8, 20, usize::MAX, [(0, 0); 3]);
                assert_eq!(state.history_budget.used(), limit, "reading was charged");
                (kept, narrow)
            });
            for from in (3000..6000).step_by(100) {
                numbered(&mut state, read, from..from + 100);
                if let Some(target) = state.history_budget.take_pressure_target() {
                    state.reclaim_history_pages(target, 8);
                }
            }
            let left = (
                oldest_line(&state, read),
                oldest_line(&state, other),
                state.history_budget.used(),
            );
            state.vts.get_mut(&read).unwrap().process(b"\x1b[3J");
            let cleared = state.history_budget.used();
            drop(reader);
            assert_eq!(
                state.history_budget.used(),
                cleared,
                "charged after a clear"
            );
            state.vts.clear();
            assert_eq!(state.history_budget.used(), 0);
            (left, cleared)
        };
        const PAGE: (usize, usize) = (32 * 1024, 64);
        let ((oldest, others, used), cleared) = after_output(true);
        let ((oldest_alone, others_alone, used_alone), cleared_alone) = after_output(false);
        assert_eq!((others, cleared), (others_alone, cleared_alone));
        assert!(
            used.abs_diff(used_alone) < PAGE.0,
            "{used} for {used_alone}"
        );
        assert!(
            oldest.abs_diff(oldest_alone) < PAGE.1,
            "{oldest} for {oldest_alone}"
        );
    }

    #[test]
    fn output_during_a_save_evicts_only_the_oldest_history() {
        let mut state = PaneIoState::new();
        let [read, other] = nearly_full(&mut state);
        let limit = state.history_budget.used();
        state.history_budget.set_limit(limit);
        let reader = state.vts[&read].primary_grid().clone();

        numbered(&mut state, read, 3000..3100);
        let lost = oldest_line(&state, read);
        assert!(lost < 400, "100 new lines cost {lost} old ones");
        assert_eq!(oldest_line(&state, other), 0);
        drop(reader);
        state.vts.clear();
        assert_eq!(state.history_budget.used(), 0);
    }

    /// The PTY task stops reading after a command reserved room but before it
    /// queued its line: the command must not be left running, its line lost.
    #[tokio::test]
    async fn a_command_whose_pane_ends_before_its_line_is_queued_is_not_left_running() {
        let mut state = PaneIoState::new();
        let pane_id = shux_core::model::PaneId::new();
        let (writer, input) = crate::pane_input::channel();
        state.writers.insert(pane_id, writer.clone());
        let prepared = shux_pty::CommandEngine::prepare("echo hi", &[]);
        let permit = writer.reserve(prepared.line().len()).await.unwrap();
        // What the PTY task does on its way out: stop reading, then answer
        // whatever was running.
        drop(input);
        state.cmd_engine.forget_pane(pane_id.0);

        let timeout = std::time::Duration::from_secs(30);
        let start = state.start_command(
            pane_id,
            permit,
            prepared,
            (std::time::Instant::now(), timeout),
            &mut None,
            None,
        );
        assert_eq!(start, CommandStart::PaneGone);
        let next = shux_pty::CommandEngine::prepare("true", &[]);
        assert!(
            state
                .cmd_engine
                .register(pane_id.0, next, timeout, None)
                .is_ok(),
            "the pane was left busy with a command it never received"
        );
    }

    /// Time spent waiting for room counts against the command's timeout: a
    /// caller asking for 1 s is not given another full second after the wait.
    #[tokio::test]
    async fn waiting_for_room_counts_against_the_timeout() {
        let mut state = PaneIoState::new();
        let pane_id = shux_core::model::PaneId::new();
        let (writer, _input) = crate::pane_input::channel();
        state.writers.insert(pane_id, writer.clone());
        let prepared = shux_pty::CommandEngine::prepare("sleep 60", &[]);
        let permit = writer.reserve(prepared.line().len()).await.unwrap();
        // unwrap: any running machine has been up for more than 2 s.
        // why: an ask instant handed in as data, already past the timeout; time passing only adds to that
        // ast-grep-ignore: test-wall-clock-unit
        let asked = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(2))
            .unwrap();
        let timeout = std::time::Duration::from_secs(1);
        let start =
            state.start_command(pane_id, permit, prepared, (asked, timeout), &mut None, None);
        assert!(matches!(start, CommandStart::Started(_)), "{start:?}");
        assert_eq!(
            state.cmd_engine.check_timeouts().len(),
            1,
            "the command was given its whole timeout again after waiting for room"
        );
    }

    /// The refusal names the holder's state from the same lock that refused,
    /// so it cannot describe a command that finished in between.
    #[tokio::test]
    async fn a_refusal_names_the_holders_state() {
        let mut state = PaneIoState::new();
        let pane_id = shux_core::model::PaneId::new();
        let (writer, _input) = crate::pane_input::channel();
        state.writers.insert(pane_id, writer.clone());
        let now = std::time::Instant::now();
        let start = |state: &mut PaneIoState, timeout| {
            let prepared = shux_pty::CommandEngine::prepare("read -r x", &[]);
            let permit = writer.try_reserve(prepared.line().len()).unwrap();
            state.start_command(pane_id, permit, prepared, (now, timeout), &mut None, None)
        };
        let CommandStart::Started(first) = start(&mut state, std::time::Duration::ZERO) else {
            panic!("the first command did not start");
        };
        let long = std::time::Duration::from_secs(30);
        assert_eq!(
            start(&mut state, long),
            CommandStart::Busy(first, "running".into())
        );
        state.cmd_engine.check_timeouts();
        assert_eq!(
            start(&mut state, long),
            CommandStart::Busy(first, "timed_out".into())
        );
    }

    /// The line is the first one read whose screen text holds it; lines
    /// read ahead of it are skipped, and a rejected one replies.
    #[test]
    fn a_typed_line_is_found_by_what_the_screen_shows() {
        use shux_vt::Submitted;
        let ahead = vec!["$ echo AHEAD-4".to_string()];
        let ours = vec!["$ echo OURS-".to_string(), "6".to_string()];
        let wrapped = vec!["$ printf '\\033[0m'".to_string()];
        let list = [
            Submitted::Command { n: 0, line: &ahead },
            Submitted::Command { n: 1, line: &ours },
        ];
        assert_eq!(
            super::find_the_line(&list, "echo OURS-6"),
            Some(super::Line::Started(1))
        );
        assert_eq!(super::find_the_line(&list[..1], "echo OURS-6"), None);
        let list = [Submitted::Command {
            n: 0,
            line: &wrapped,
        }];
        assert_eq!(
            super::find_the_line(&list, r"printf '\033[0m'"),
            Some(super::Line::Started(0))
        );
        let rejected = vec![
            "$ echo (".to_string(),
            "bash: syntax error near unexpected token `newline'".to_string(),
        ];
        let list = [Submitted::Rejected { rows: &rejected }];
        assert_eq!(
            super::find_the_line(&list, "echo ("),
            Some(super::Line::Rejected(
                "bash: syntax error near unexpected token `newline'\n".into()
            ))
        );
    }

    #[test]
    fn one_bump_reaches_every_subscriber() {
        let pulse = RenderPulse::default();
        let receivers: Vec<_> = (0..3).map(|_| pulse.subscribe()).collect();
        assert!(receivers.iter().all(|rx| !rx.has_changed().unwrap()));
        pulse.bump();
        for (i, rx) in receivers.iter().enumerate() {
            assert!(rx.has_changed().unwrap(), "receiver {i} missed the bump");
        }
    }

    #[test]
    fn a_bump_while_not_waiting_is_kept_and_bumps_coalesce() {
        let pulse = RenderPulse::default();
        let mut rx = pulse.subscribe();
        // Two bumps while the loop renders: one wake, then nothing pending.
        pulse.bump();
        pulse.bump();
        assert!(matches!(rx.changed().now_or_never(), Some(Ok(()))));
        assert!(rx.changed().now_or_never().is_none());
    }

    #[test]
    fn teardown_hands_back_the_pulse_render_loops_watch() {
        let mut state = PaneIoState::new();
        let rx = state.render_pulse.subscribe();
        state
            .teardown_panes(&[shux_core::model::PaneId::new()], true)
            .bump();
        assert!(rx.has_changed().unwrap());
    }

    /// codex P2 review major — checkpoint resurrection: `pane.glance` stores
    /// its checkpoint under a SECOND lock acquisition, so the pane can be
    /// torn down between the clone and the store. store_checkpoint must
    /// refuse VT-less panes instead of `entry().or_default()`-recreating
    /// checkpoint state that teardown already cleared (and will never clear
    /// again).
    #[test]
    fn checkpoint_store_refuses_resurrection_after_teardown() {
        let pane_id = shux_core::model::PaneId::new();
        let mut state = PaneIoState::new();
        let vt = shux_vt::VirtualTerminal::new(24, 80);
        let grid = vt.grid().clone_visible();

        // No VT registered at all → refuse, and do NOT create an entry.
        let (stored, evicted) = state.store_checkpoint(
            pane_id,
            1,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(!stored && evicted.is_none());
        assert!(!state.checkpoints.contains_key(&pane_id));

        // Live VT → stores; same-revision re-store is the LENS-R-030 no-op.
        state.vts.insert(pane_id, vt);
        let (stored, evicted) = state.store_checkpoint(
            pane_id,
            1,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(stored && evicted.is_none());
        let (stored, evicted) = state.store_checkpoint(
            pane_id,
            1,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(stored && evicted.is_none(), "same-revision no-op");
        assert_eq!(state.checkpoints[&pane_id].len(), 1);

        // Teardown clears VT + checkpoints; a late store (the glance race)
        // must refuse and must NOT resurrect the checkpoints entry.
        let _ = state.teardown_panes_collecting(&[pane_id], true);
        assert!(!state.checkpoints.contains_key(&pane_id));
        let (stored, evicted) = state.store_checkpoint(
            pane_id,
            2,
            grid,
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(!stored && evicted.is_none());
        assert!(
            !state.checkpoints.contains_key(&pane_id),
            "dead pane's checkpoint state must not be resurrected"
        );
    }

    /// claude P2 review minors (b)+(c) — LENS-R-031 FIFO eviction, unit level
    /// (the frozen D5 integration test stays red until P4): the cap-4 FIFO
    /// orders by CREATION REVISION, not arrival — two racing glances can
    /// reach their second lock windows out of revision order, and eviction
    /// must still pick the lowest revision.
    #[test]
    fn checkpoint_fifo_evicts_lowest_creation_revision() {
        let pane_id = shux_core::model::PaneId::new();
        let mut state = PaneIoState::new();
        let vt = shux_vt::VirtualTerminal::new(24, 80);
        let grid = vt.grid().clone_visible();
        state.vts.insert(pane_id, vt);

        // (b) Ascending stores: cap 4, the 5th evicts the first.
        for rev in [1_u64, 2, 3, 4] {
            let (stored, evicted) = state.store_checkpoint(
                pane_id,
                rev,
                grid.clone(),
                (0, 0, true),
                shux_vt::TerminalDefaultColors::default(),
            );
            assert!(
                stored && evicted.is_none(),
                "rev {rev} stores without eviction"
            );
        }
        let (stored, evicted) = state.store_checkpoint(
            pane_id,
            5,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(stored);
        assert_eq!(evicted, Some(1), "5th store evicts the FIFO-oldest (rev 1)");

        // (c) Out-of-order arrival (the two-lock race): live revisions are
        // now [2,3,4,5]. Evict 2 and 3 out from under it, then interleave.
        let mut state = PaneIoState::new();
        let vt = shux_vt::VirtualTerminal::new(24, 80);
        state.vts.insert(pane_id, vt);
        for rev in [10_u64, 5, 20, 30] {
            let (stored, evicted) = state.store_checkpoint(
                pane_id,
                rev,
                grid.clone(),
                (0, 0, true),
                shux_vt::TerminalDefaultColors::default(),
            );
            assert!(stored && evicted.is_none());
        }
        // Deque must be revision-ordered despite arrival order, so the next
        // store evicts revision 5 (oldest by CREATION REVISION) — a pure
        // insertion-order FIFO would wrongly evict 10 (the first arrival).
        let (stored, evicted) = state.store_checkpoint(
            pane_id,
            40,
            grid,
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(stored);
        assert_eq!(
            evicted,
            Some(5),
            "eviction is by lowest creation revision, not arrival order"
        );
        let live: Vec<u64> = state.checkpoints[&pane_id]
            .iter()
            .map(|c| c.revision)
            .collect();
        assert_eq!(live, vec![10, 20, 30, 40], "deque stays revision-ascending");
    }

    /// LENS-R-033 existence-first lookup + LENS-R-032 invalidation marker.
    /// Proves the -32011-vs-32010 disambiguation and that a checkpoint created
    /// AFTER an invalidation is still found (rule 1 before rule 2).
    #[test]
    fn diff_lookup_existence_first_and_invalidation_marker() {
        let pane_id = shux_core::model::PaneId::new();
        let mut state = PaneIoState::new();
        let vt = shux_vt::VirtualTerminal::new(24, 80);
        let grid = vt.grid().clone_visible();
        state.vts.insert(pane_id, vt);

        // One checkpoint at revision 5.
        state.store_checkpoint(
            pane_id,
            5,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        // (1) exact hit → Ok clone.
        assert!(diff_lookup_checkpoint(&state, &pane_id, 5).is_ok());
        // (3) no checkpoint, no marker → STALE with available:[5].
        let err = diff_lookup_checkpoint(&state, &pane_id, 6).unwrap_err();
        assert_eq!(err.code, shux_rpc::ErrorCode::StaleRevision.code());
        assert_eq!(
            err.data.as_ref().unwrap()["available"],
            serde_json::json!([5])
        );

        // Invalidate at revision 9 (resize/alt-switch): frees the deque, marks 9.
        state.invalidate_checkpoints(pane_id, 9);
        assert!(
            !state.checkpoints.contains_key(&pane_id) || state.checkpoints[&pane_id].is_empty()
        );
        // (2) since ≤ marker → RESIZE_INVALIDATED.
        let err = diff_lookup_checkpoint(&state, &pane_id, 5).unwrap_err();
        assert_eq!(err.code, shux_rpc::ErrorCode::ResizeInvalidated.code());
        // since > marker but no checkpoint → STALE (available now empty).
        let err = diff_lookup_checkpoint(&state, &pane_id, 12).unwrap_err();
        assert_eq!(err.code, shux_rpc::ErrorCode::StaleRevision.code());
        assert_eq!(
            err.data.as_ref().unwrap()["available"],
            serde_json::json!([])
        );

        // A checkpoint created AFTER the invalidation (rev 10 ≥ marker 9) is
        // found by rule (1) before rule (2) can misfire (LENS-R-033).
        state.store_checkpoint(
            pane_id,
            10,
            grid,
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(diff_lookup_checkpoint(&state, &pane_id, 10).is_ok());
        // The marker still shadows the freed pre-9 revisions.
        assert_eq!(
            diff_lookup_checkpoint(&state, &pane_id, 5)
                .unwrap_err()
                .code,
            shux_rpc::ErrorCode::ResizeInvalidated.code()
        );
    }

    /// Monotonic invalidation marker: a later invalidation never lowers it.
    #[test]
    fn invalidation_marker_is_monotonic() {
        let pane_id = shux_core::model::PaneId::new();
        let mut state = PaneIoState::new();
        state
            .vts
            .insert(pane_id, shux_vt::VirtualTerminal::new(24, 80));
        state.invalidate_checkpoints(pane_id, 9);
        state.invalidate_checkpoints(pane_id, 3); // stale/out-of-order
        assert_eq!(state.invalidations[&pane_id], 9);
    }

    /// codex P4 convergence blocker — checkpoint-resurrection across an
    /// invalidation: glance clones at revision R under lock #1, a concurrent
    /// resize invalidates at R+1, then glance's store under lock #2 arrives
    /// with the PRE-invalidation clone. store_checkpoint must refuse any
    /// revision BELOW the marker (deterministic — the race is replayed here
    /// as direct calls, no timing), so the later diff reports
    /// RESIZE_INVALIDATED instead of silently diffing stale-dimension
    /// frames. Revisions AT the marker stay storable (LENS-R-033: "a
    /// checkpoint created AFTER the invalidation (revision ≥ marker) is
    /// found by rule (1)" — same-lock reads make an ==marker clone the
    /// post-mutation frame).
    #[test]
    fn checkpoint_store_refuses_pre_invalidation_revisions() {
        let pane_id = shux_core::model::PaneId::new();
        let mut state = PaneIoState::new();
        let vt = shux_vt::VirtualTerminal::new(24, 80);
        let grid = vt.grid().clone_visible();
        state.vts.insert(pane_id, vt);

        // Baseline: a checkpoint at 5 stores and is diffable.
        let (stored, _) = state.store_checkpoint(
            pane_id,
            5,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(stored);

        // The invalidating event (resize/alt-switch) lands at revision 7:
        // frees all storage, records the marker.
        state.invalidate_checkpoints(pane_id, 7);

        // The racing glance's LATE store of the pre-invalidation clone at 5
        // must be refused — no checkpoint materializes.
        let (stored, evicted) = state.store_checkpoint(
            pane_id,
            5,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(!stored, "pre-invalidation revision must be refused");
        assert!(evicted.is_none());
        assert!(
            state.checkpoints.get(&pane_id).is_none_or(|d| d.is_empty()),
            "no checkpoint may materialize below the marker"
        );

        // The diff decision path then reports RESIZE_INVALIDATED for 5 —
        // never a stale-dimension diff (the blocker's observable).
        let err = diff_lookup_checkpoint(&state, &pane_id, 5).unwrap_err();
        assert_eq!(
            err.code,
            shux_rpc::ErrorCode::ResizeInvalidated.code(),
            "diff_since(R) after the refused store must be -32011"
        );

        // AT the marker (== 7): the post-mutation frame, storable and
        // diffable — refusing it would orphan the immediately-post-resize
        // pane.checkpoint and make diff_since(7) wrongly -32011.
        let (stored, _) = state.store_checkpoint(
            pane_id,
            7,
            grid.clone(),
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(stored, "revision == marker is the post-mutation frame");
        assert!(diff_lookup_checkpoint(&state, &pane_id, 7).is_ok());

        // Above the marker: normal storage.
        let (stored, _) = state.store_checkpoint(
            pane_id,
            8,
            grid,
            (0, 0, true),
            shux_vt::TerminalDefaultColors::default(),
        );
        assert!(stored);
        assert!(diff_lookup_checkpoint(&state, &pane_id, 8).is_ok());
    }
}
