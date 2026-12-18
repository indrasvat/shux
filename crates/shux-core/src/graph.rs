//! SessionGraph: authoritative state container with lock-free reads (PRD 4.3, 5.4).
//!
//! Single-writer/many-readers pattern:
//! - Writers send `GraphCommand` through mpsc to the graph owner task
//! - Readers load snapshots via `ArcSwap::load()` (lock-free)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::bus::EventBus;
use crate::event::EventData;
use crate::layout::{Direction, NavDirection, Rect};
use crate::model::*;

/// Errors that can occur during graph mutations.
///
/// Variants that carry attacker-controllable free text render it through
/// [`str::escape_debug`]. These fire on input the graph **rejected**, so the
/// value never met [`crate::model::sanitize_title`] or the session-name
/// allowlist — yet the message is printed straight to the operator's
/// terminal by the CLI. Escaping keeps the payload visible (the operator
/// still learns what the template asked for) and inert (issue #104).
#[derive(Debug, Clone, thiserror::Error)]
pub enum GraphError {
    #[error("session not found: {0}")]
    SessionNotFound(SessionId),

    #[error("window not found: {0}")]
    WindowNotFound(WindowId),

    #[error("pane not found: {0}")]
    PaneNotFound(PaneId),

    #[error("session name already exists: {}", .0.escape_debug())]
    SessionNameExists(String),

    #[error("session name is empty")]
    EmptySessionName,

    #[error("session name too long (max 128 characters): {}", .0.escape_debug())]
    SessionNameTooLong(String),

    #[error("session name contains invalid characters: {}", .0.escape_debug())]
    InvalidSessionName(String),

    #[error("version conflict on {resource} {id}: expected {expected}, found {actual}")]
    VersionConflict {
        resource: &'static str,
        id: String,
        expected: Version,
        actual: Version,
    },

    #[error("cannot remove last window from session")]
    LastWindow,

    #[error("cannot remove last pane from window")]
    LastPane,

    #[error("window name already exists in session: {}", .0.escape_debug())]
    WindowNameConflict(String),

    #[error("window name is empty")]
    EmptyWindowName,

    #[error("window name too long (max 128 characters): {}", .0.escape_debug())]
    WindowNameTooLong(String),

    #[error(
        "window name can't be a number: {} (`-w N` selects window number N)",
        .0.escape_debug()
    )]
    NumericWindowName(String),

    #[error(
        "this session's panes already hold {used} bytes of commands and directories, and \
         {adding} more would pass the {budget}-byte limit for one session"
    )]
    SessionPaneBytes {
        used: usize,
        adding: usize,
        budget: usize,
    },

    #[error("a session holds at most {max} panes")]
    SessionPaneLimit { max: usize },

    #[error("window {} out of range (session has {count} windows, numbered from 1)", index + 1)]
    WindowIndexOutOfRange { index: usize, count: usize },

    #[error("cannot swap pane with itself")]
    PaneSwapSelf,

    #[error("panes are not in the same window")]
    PaneCrossWindow,

    #[error("no neighbor pane in direction {0:?}")]
    NoNeighbor(NavDirection),

    #[error("layout operation failed: {0}")]
    LayoutError(String),

    #[error("graph loop shut down")]
    Shutdown,

    /// A close refused because nothing durable could be recorded: done, a
    /// restart would bring the closed thing back.
    #[error("the close could not be saved, so it was not done: {0}")]
    NotDurable(String),

    /// Refused before anything changed: the daemon is retiring.
    #[error("this daemon is retiring and takes no new session, window or pane")]
    Retired,

    /// Refused before anything changed: the panes it would end are not the
    /// ones the caller listed.
    #[error("the panes of {resource} {id} changed since they were listed")]
    PanesChanged { resource: &'static str, id: String },
}

/// The immutable snapshot of all session state.
///
/// Readers access this via `ArcSwap::load()`. Cheaply cloneable (Arc-wrapped).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionGraphSnapshot {
    pub sessions: HashMap<SessionId, Session>,
    pub windows: HashMap<WindowId, Window>,
    pub panes: HashMap<PaneId, Pane>,
    pub version: Version,
    /// Set by [`SessionGraph::retire_when_empty`] while sessions remain: the
    /// step that removes the last one also retires the graph.
    #[serde(skip)]
    pub retire_pending: bool,
    /// The graph refuses every new session: its daemon is leaving.
    #[serde(skip)]
    pub retired: bool,
}

impl SessionGraphSnapshot {
    pub fn find_session_by_name(&self, name: &str) -> Option<&Session> {
        self.sessions.values().find(|s| s.name == name)
    }

    // ── Entity id references (issue #120) ────────────────────────────────
    //
    // Every id shux prints is truncated to 8 characters; these turn that back
    // into a real id. A complete UUID passes straight through without a graph
    // lookup — see `crate::idref` for the full contract. Resolution reads one
    // snapshot, so a reference can never be matched against a graph that is
    // half-way through a mutation.

    /// Resolve a pane reference — full UUID or unambiguous id prefix.
    pub fn resolve_pane_ref(&self, input: &str) -> Result<PaneId, crate::idref::RefError> {
        crate::idref::resolve_ref(
            crate::idref::RefKind::Pane,
            input,
            self.panes.keys().map(|id| id.0),
        )
        .map(PaneId::from_uuid)
    }

    /// Resolve a window reference — full UUID or unambiguous id prefix.
    pub fn resolve_window_ref(&self, input: &str) -> Result<WindowId, crate::idref::RefError> {
        crate::idref::resolve_ref(
            crate::idref::RefKind::Window,
            input,
            self.windows.keys().map(|id| id.0),
        )
        .map(WindowId::from_uuid)
    }

    /// Resolve a session reference — full UUID or unambiguous id prefix.
    ///
    /// Ids only. Session *names* are resolved separately (and first) by
    /// [`Self::find_session_by_name`]; a name is an exact match and always
    /// beats a partial one.
    pub fn resolve_session_ref(&self, input: &str) -> Result<SessionId, crate::idref::RefError> {
        crate::idref::resolve_ref(
            crate::idref::RefKind::Session,
            input,
            self.sessions.keys().map(|id| id.0),
        )
        .map(SessionId::from_uuid)
    }

    pub fn session_windows(&self, session_id: &SessionId) -> Vec<&Window> {
        self.sessions
            .get(session_id)
            .map(|s| {
                s.windows
                    .iter()
                    .filter_map(|wid| self.windows.get(wid))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn window_panes(&self, window_id: &WindowId) -> Vec<&Pane> {
        self.panes
            .values()
            .filter(|p| p.window_id == *window_id)
            .collect()
    }

    pub fn session_name_exists(&self, name: &str) -> bool {
        self.sessions.values().any(|s| s.name == name)
    }

    /// Find a window by title within a specific session.
    ///
    /// The query is normalized with [`crate::model::sanitize_title`], the
    /// same rule that normalized the stored titles. Lookup and storage have
    /// to agree: `window.ensure` is idempotent *by name*, so if a caller
    /// passes the raw title from a template while the graph holds the
    /// sanitized form, every `ensure` would miss and stack up another
    /// window with an identical displayed title (issue #104).
    pub fn find_window_by_name(&self, session_id: &SessionId, name: &str) -> Option<&Window> {
        let session = self.sessions.get(session_id)?;
        let name = crate::model::sanitize_title(name);
        session
            .windows
            .iter()
            .filter_map(|wid| self.windows.get(wid))
            .find(|w| w.title == name)
    }

    /// Check if a window name exists in a session.
    pub fn window_name_exists_in_session(&self, session_id: &SessionId, name: &str) -> bool {
        self.find_window_by_name(session_id, name).is_some()
    }

    /// The name a window gets when none is given: the title its first pane
    /// starts with (the program, else the cwd), unique in the session as
    /// `name-2`, `name-3`… A title that is not a valid name becomes `window`.
    pub fn default_window_title(
        &self,
        session_id: &SessionId,
        command: &[String],
        cwd: &std::path::Path,
    ) -> String {
        let pane_title = Pane::with_command(WindowId::new(), cwd, command.to_vec()).title;
        let base = SessionGraph::validate_window_title(&pane_title)
            .unwrap_or_else(|_| "window".to_string());
        std::iter::once(base.clone())
            .chain((2u32..).map(|n| format!("{base}-{n}")))
            .find(|t| !self.window_name_exists_in_session(session_id, t))
            .unwrap_or(base)
    }
}

/// Commands sent to the single-writer graph task via mpsc.
#[derive(Debug)]
pub enum GraphCommand {
    CreateSession {
        name: String,
        cwd: std::path::PathBuf,
        /// Initial-pane command to persist on `Pane.command` (codex P2
        /// #10 followup — previously this was always empty for the
        /// session.create path, only apply_batch persisted it). Empty
        /// vector means "spawn the user's default shell".
        initial_command: Vec<String>,
        /// A lens scratch session, never saved to a workspace.
        scratch: bool,
        reply: tokio::sync::oneshot::Sender<Result<SessionId, GraphError>>,
    },
    DestroySession {
        id: SessionId,
        expected_version: Option<Version>,
        /// Exactly the panes the close may end; `None` checks nothing.
        expected_panes: Option<HashSet<PaneId>>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    RenameSession {
        id: SessionId,
        new_name: String,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    CreateWindow {
        session_id: SessionId,
        title: String,
        cwd: std::path::PathBuf,
        /// Initial-pane command to persist on `Pane.command`. Empty vector
        /// means "spawn the user's default shell" (issue #125 — `window.create`
        /// exec'd the command but recorded nothing, so `pane list` showed a
        /// blank column and the auto-title fell back to the cwd basename).
        initial_command: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Result<WindowId, GraphError>>,
    },
    DestroyWindow {
        id: WindowId,
        expected_version: Option<Version>,
        /// Exactly the panes the close may end; `None` checks nothing.
        expected_panes: Option<HashSet<PaneId>>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    RenameWindow {
        id: WindowId,
        new_title: String,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    FocusWindow {
        id: WindowId,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<Option<WindowId>, GraphError>>,
    },
    ReorderWindow {
        id: WindowId,
        new_index: usize,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    CreatePane {
        window_id: WindowId,
        cwd: std::path::PathBuf,
        command: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Result<PaneId, GraphError>>,
    },
    DestroyPane {
        id: PaneId,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetPaneExitStatus {
        id: PaneId,
        exit_status: i32,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetSessionTag {
        id: SessionId,
        key: String,
        value: String,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetPaneTag {
        id: PaneId,
        key: String,
        value: String,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetSessionTheme {
        id: SessionId,
        theme: Option<ThemeRef>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetPaneTheme {
        id: PaneId,
        theme: Option<ThemeRef>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetPaneTitle {
        id: PaneId,
        title: Option<String>,
        auto: Option<bool>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetPaneOscTitle {
        id: PaneId,
        title: String,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SetPaneProgramStatus {
        id: PaneId,
        status: PaneStatusUpdate,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    ClaimPanePty {
        id: PaneId,
        incarnation: u64,
        reply: tokio::sync::oneshot::Sender<Result<bool, GraphError>>,
    },
    SetPaneExitStatusOwned {
        id: PaneId,
        exit: ProgramExit,
        incarnation: u64,
        final_status: Option<PaneStatusUpdate>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SplitPane {
        target_pane: PaneId,
        direction: Direction,
        ratio: f32,
        /// Command to persist on the new pane. Empty vector means "spawn the
        /// user's default shell" (issue #125 — the same recording gap as
        /// `CreateWindow` above).
        command: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Result<PaneId, GraphError>>,
    },
    FocusPane {
        id: PaneId,
        reply: tokio::sync::oneshot::Sender<Result<Option<PaneId>, GraphError>>,
    },
    FocusPaneDirection {
        window_id: WindowId,
        direction: NavDirection,
        viewport: Rect,
        reply: tokio::sync::oneshot::Sender<Result<Option<PaneId>, GraphError>>,
    },
    ResizePane {
        id: PaneId,
        direction: Direction,
        delta: f32,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    ZoomPane {
        id: PaneId,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<bool, GraphError>>,
    },
    ZoomPaneIfFocused {
        id: PaneId,
        focused: PaneId,
        reply: tokio::sync::oneshot::Sender<Result<bool, GraphError>>,
    },
    DestroyPaneAndEmptyParents {
        id: PaneId,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    SwapPanes {
        a: PaneId,
        b: PaneId,
        expected_version: Option<Version>,
        reply: tokio::sync::oneshot::Sender<Result<(), GraphError>>,
    },
    Snapshot {
        reply: tokio::sync::oneshot::Sender<Arc<SessionGraphSnapshot>>,
    },
    /// Apply a batch of ops atomically (PR 3a).
    ApplyBatch {
        ops: Vec<crate::apply::Op>,
        reply: tokio::sync::oneshot::Sender<
            Result<crate::apply::BatchResult, crate::apply::BatchError>,
        >,
    },
    /// See [`GraphHandle::atomically`].
    Atomically(Transaction),
    /// See [`GraphHandle::seal`].
    Seal {
        reply: tokio::sync::oneshot::Sender<Arc<SessionGraphSnapshot>>,
    },
}

/// Work the graph task runs between two commands.
pub struct Transaction(Box<dyn FnOnce(&SessionGraph) + Send>);

impl std::fmt::Debug for Transaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Transaction")
    }
}

/// One program-status publication for a pane, as its terminal produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneStatusUpdate {
    /// Process-global and monotonic; see `set_pane_program_status`.
    pub generation: u64,
    pub enabled: bool,
    pub summary: Option<shux_program_status::StatusSummary>,
    pub seen: bool,
}

/// A poisoned side map only means a panic mid-insert; the map is still valid.
fn side_map(
    map: &std::sync::Mutex<HashMap<PaneId, u64>>,
) -> std::sync::MutexGuard<'_, HashMap<PaneId, u64>> {
    map.lock().unwrap_or_else(|e| e.into_inner())
}

/// The authoritative session graph (single-writer owner of state).
pub struct SessionGraph {
    state: Arc<ArcSwap<SessionGraphSnapshot>>,
    /// Last accepted program-status generation per pane. Kept outside the
    /// snapshot so recording one costs no snapshot clone.
    status_generations: std::sync::Mutex<HashMap<PaneId, u64>>,
    /// The PTY incarnation that currently owns each pane. An exit reported
    /// by any other incarnation is stale: that task was replaced.
    pty_owners: std::sync::Mutex<HashMap<PaneId, u64>>,
    /// Optional event bus. When set, every successful mutation publishes a
    /// typed event to subscribers. Held as `Option` so legacy unit tests can
    /// continue to call `SessionGraph::new()` without setting up a bus.
    event_bus: Option<EventBus>,
    /// Set by [`Self::retire_if_empty`]: no session is created after it.
    retiring: std::sync::atomic::AtomicBool,
    /// The version of each commit, for the workspace writer. It covers every
    /// change, including the ones that publish no event.
    commits: tokio::sync::watch::Sender<Version>,
}

impl SessionGraph {
    pub fn new() -> (Self, Arc<ArcSwap<SessionGraphSnapshot>>) {
        Self::new_with_event_bus(None)
    }

    /// Construct a SessionGraph with an attached event bus. Every successful
    /// mutation will publish a typed event to the bus AFTER the snapshot is
    /// committed (so subscribers that read state on event arrival observe the
    /// new value).
    pub fn new_with_event_bus(
        event_bus: Option<EventBus>,
    ) -> (Self, Arc<ArcSwap<SessionGraphSnapshot>>) {
        Self::from_snapshot(SessionGraphSnapshot::default(), event_bus)
    }

    /// A graph that starts from `snapshot`: a restored workspace at boot, or
    /// a scratch copy on which a removal is tried before it is made.
    pub fn from_snapshot(
        snapshot: SessionGraphSnapshot,
        event_bus: Option<EventBus>,
    ) -> (Self, Arc<ArcSwap<SessionGraphSnapshot>>) {
        let version = snapshot.version;
        let state = Arc::new(ArcSwap::from(Arc::new(snapshot)));
        let graph = Self {
            state: Arc::clone(&state),
            status_generations: Default::default(),
            pty_owners: Default::default(),
            event_bus,
            retiring: Default::default(),
            commits: tokio::sync::watch::Sender::new(version),
        };
        (graph, state)
    }

    /// Notified with the snapshot version after every commit.
    pub fn subscribe_commits(&self) -> tokio::sync::watch::Receiver<Version> {
        self.commits.subscribe()
    }

    /// With no sessions, refuse every session created from now on and
    /// return `Ok`; otherwise the session count. Run on the graph task, so
    /// no create lands between the check and the refusal.
    pub fn retire_if_empty(&self) -> Result<(), usize> {
        use std::sync::atomic::Ordering;
        if self.retiring.load(Ordering::SeqCst) {
            return Ok(());
        }
        match self.current().sessions.len() {
            0 => {
                self.retire_now();
                Ok(())
            }
            n => Err(n),
        }
    }

    /// [`Self::retire_if_empty`], or, while sessions remain, retire in the
    /// step that removes the last of them: `Err` with the count then.
    pub fn retire_when_empty(&self) -> Result<(), usize> {
        let n = match self.retire_if_empty() {
            Ok(()) => return Ok(()),
            Err(n) => n,
        };
        let current = self.current();
        if !current.retire_pending {
            let mut snapshot = (*current).clone();
            snapshot.retire_pending = true;
            self.commit_snapshot(snapshot);
        }
        Err(n)
    }

    /// [`Self::retire_when_empty`] while sessions remain; an empty graph is
    /// left as it is. `true` when a retirement is now pending.
    pub fn retire_when_empty_if_busy(&self) -> bool {
        if self.retiring.load(std::sync::atomic::Ordering::SeqCst)
            || self.current().sessions.is_empty()
        {
            return false;
        }
        self.retire_when_empty().is_err()
    }

    fn retire_now(&self) {
        self.retiring
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let current = self.current();
        if !current.retired {
            let mut snapshot = (*current).clone();
            snapshot.retired = true;
            self.commit_snapshot(snapshot);
        }
    }

    /// Refuse every session created from now on, as a retirement does,
    /// without marking the graph retired.
    pub fn refuse_new_sessions(&self) {
        self.retiring
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// `Ok` when the panes `of` selects are exactly `expected`.
    pub fn panes_are(
        &self,
        resource: &'static str,
        id: String,
        expected: &HashSet<PaneId>,
        of: impl Fn(&Pane, &SessionGraphSnapshot) -> bool,
    ) -> Result<(), GraphError> {
        let current = self.current();
        let now: HashSet<PaneId> = current
            .panes
            .values()
            .filter(|p| of(p, &current))
            .map(|p| p.id)
            .collect();
        if now == *expected {
            Ok(())
        } else {
            Err(GraphError::PanesChanged { resource, id })
        }
    }

    fn refuse_if_retiring(&self) -> Result<(), GraphError> {
        if self.retiring.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(GraphError::Retired);
        }
        Ok(())
    }

    /// The committed state, as a transaction sees it between its own writes.
    pub fn current(&self) -> Arc<SessionGraphSnapshot> {
        self.state.load_full()
    }

    /// Publish a typed event to the bus, if one is attached.
    ///
    /// Always called AFTER `commit_snapshot` so that subscribers reading
    /// `graph.snapshot()` on event arrival see the post-mutation state.
    fn fire(&self, data: EventData) {
        if let Some(bus) = &self.event_bus {
            bus.publish(data);
        }
    }

    /// Publish a typed event with a correlation ID. Used by `apply_batch` so
    /// every event in a batch shares the same correlation_id for subscriber
    /// attribution. Returns the event seq.
    fn fire_with_correlation(&self, data: EventData, correlation_id: &str) -> u64 {
        if let Some(bus) = &self.event_bus {
            bus.publish_with_correlation(data, Some(correlation_id.to_string()))
        } else {
            0
        }
    }

    /// Apply a batch of operations atomically at the graph level.
    ///
    /// Implementation per Codex P0 #3 (PR 3 plan review):
    ///   1. Clone snapshot once.
    ///   2. Walk ops in order, validating each against the staged snapshot
    ///      (with prior ops' mutations already applied) and appending to a
    ///      collected `Vec<EventData>`. Backrefs to prior op outputs resolved
    ///      via the running outputs vec.
    ///   3. If any op fails, return `Err` with no commit and no events fired.
    ///   4. Commit snapshot ONCE.
    ///   5. Publish all collected events with a shared `correlation_id` so
    ///      subscribers can attribute the burst to this apply.
    ///
    /// Atomicity is GRAPH-LEVEL ONLY. PTY spawning is the daemon's job
    /// after this returns; spawn failures land in `BatchResult::spawn_results`
    /// and do NOT roll back the graph.
    pub fn apply_batch(
        &self,
        ops: Vec<crate::apply::Op>,
    ) -> Result<crate::apply::BatchResult, crate::apply::BatchError> {
        use crate::apply::{BatchError, BatchResult, Op, OpOutput, new_correlation_id};

        if ops.is_empty() {
            return Err(BatchError::Empty);
        }

        let mut snapshot = (*self.current()).clone();
        let mut outputs: Vec<OpOutput> = Vec::with_capacity(ops.len());
        let mut events: Vec<EventData> = Vec::new();

        for (op_index, op) in ops.iter().enumerate() {
            match op {
                Op::CreateSession {
                    name,
                    cwd,
                    initial_command,
                    initial_window_title,
                } => {
                    self.refuse_if_retiring()
                        .map_err(|source| BatchError::OpFailed { op_index, source })?;
                    let resolved_name = match name {
                        Some(n) => n.clone(),
                        None => {
                            // Codex review of PR #10: scan for an unused
                            // session-N candidate, otherwise we collide with
                            // existing sessions when older indices have been
                            // killed and the count no longer maps to a free
                            // suffix. Mirrors main.rs's create_session pattern.
                            let mut idx = snapshot.sessions.len() + 1;
                            loop {
                                let candidate = format!("session-{idx}");
                                if !snapshot.session_name_exists(&candidate) {
                                    break candidate;
                                }
                                idx += 1;
                            }
                        }
                    };
                    let (sid, wid, pid, mut new_events) = stage_create_session(
                        &mut snapshot,
                        resolved_name,
                        cwd.clone(),
                        initial_command.clone(),
                        initial_window_title.clone(),
                    )
                    .map_err(|source| BatchError::OpFailed { op_index, source })?;
                    outputs.push(OpOutput {
                        op_index,
                        session_id: Some(sid),
                        window_id: Some(wid),
                        pane_id: Some(pid),
                    });
                    events.append(&mut new_events);
                }
                Op::CreateWindow {
                    session,
                    title,
                    cwd,
                    initial_command,
                } => {
                    self.refuse_if_retiring()
                        .map_err(|source| BatchError::OpFailed { op_index, source })?;
                    let session_id = resolve_session_ref(session, &outputs, op_index)?;
                    let cwd_resolved = cwd
                        .clone()
                        .or_else(|| {
                            snapshot
                                .panes
                                .values()
                                .find(|p| {
                                    snapshot
                                        .windows
                                        .get(&p.window_id)
                                        .is_some_and(|w| w.session_id == session_id)
                                })
                                .map(|p| p.cwd.clone())
                        })
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    let (wid, pid, mut new_events) = stage_create_window(
                        &mut snapshot,
                        session_id,
                        title.clone(),
                        cwd_resolved,
                        initial_command.clone(),
                    )
                    .map_err(|source| BatchError::OpFailed { op_index, source })?;
                    outputs.push(OpOutput {
                        op_index,
                        session_id: Some(session_id),
                        window_id: Some(wid),
                        pane_id: Some(pid),
                    });
                    events.append(&mut new_events);
                }
                Op::SplitPane {
                    target,
                    direction,
                    ratio,
                    command,
                    cwd,
                } => {
                    self.refuse_if_retiring()
                        .map_err(|source| BatchError::OpFailed { op_index, source })?;
                    let target_pane = resolve_pane_ref(target, &outputs, op_index)?;
                    let (new_pid, wid, sid, mut new_events) = stage_split_pane(
                        &mut snapshot,
                        target_pane,
                        *direction,
                        *ratio,
                        command.clone(),
                        cwd.clone(),
                    )
                    .map_err(|source| BatchError::OpFailed { op_index, source })?;
                    outputs.push(OpOutput {
                        op_index,
                        session_id: Some(sid),
                        window_id: Some(wid),
                        pane_id: Some(new_pid),
                    });
                    events.append(&mut new_events);
                }
            }
        }

        // All ops validated + staged successfully. Commit ONCE, then publish
        // all collected events with the shared correlation_id.
        self.commit_snapshot(snapshot);
        let correlation_id = new_correlation_id();
        let mut last_event_seq = 0u64;
        for ev in events {
            last_event_seq = self.fire_with_correlation(ev, &correlation_id);
        }

        Ok(BatchResult {
            outputs,
            correlation_id,
            last_event_seq,
            spawn_results: Vec::new(),
        })
    }

    /// Atomically swap in a new state snapshot.
    ///
    /// Renamed from `publish` (2026-05-10) to free the verb for `EventBus::publish` —
    /// `SessionGraph` mutations now also publish typed events to the bus, and having
    /// two unrelated `publish` methods on the same type is a recipe for confusion.
    fn commit_snapshot(&self, snapshot: SessionGraphSnapshot) {
        // Per-pane side maps never outlive the pane.
        for map in [&self.pty_owners, &self.status_generations] {
            side_map(map).retain(|pid, _| snapshot.panes.contains_key(pid));
        }
        let version = snapshot.version;
        self.state.store(Arc::new(snapshot));
        self.commits.send_replace(version);
    }

    pub(crate) fn validate_session_name(name: &str) -> Result<(), GraphError> {
        if name.is_empty() {
            return Err(GraphError::EmptySessionName);
        }
        // Count CHARACTERS, not bytes — the message promises characters,
        // and `is_alphanumeric()` below admits non-ASCII scripts, so a
        // 100-character Japanese name is 300 bytes and used to be refused
        // by a limit that claimed it had room.
        if name.chars().count() > 128 {
            return Err(GraphError::SessionNameTooLong(name.to_string()));
        }
        if !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return Err(GraphError::InvalidSessionName(name.to_string()));
        }
        Ok(())
    }

    /// Longest window title the graph will store. A window title is a
    /// **lookup key**, so unlike a pane title it is bounded by rejection
    /// rather than by truncation — see below. Matches the session-name
    /// bound for consistency.
    pub const MAX_WINDOW_TITLE_CHARS: usize = 128;

    /// Normalize a window title at ingress: **sanitize, then validate**.
    ///
    /// Order is load-bearing (issue #104). A title made entirely of control
    /// bytes — `"\u{1b}\u{7}"` — is non-empty as a raw string, so validating
    /// first would wave it through and store the escape sequence. Stripping
    /// first collapses it to `""`, which the existing [`GraphError::
    /// EmptyWindowName`] check then rejects.
    ///
    /// Strip rather than reject the hostile *characters*, matching what
    /// pane titles do ([`crate::model::sanitize_title`]): input that works
    /// today keeps working, and the two entity kinds stay on one rule.
    ///
    /// **Length is the one place windows deliberately diverge from panes.**
    /// A pane title is pure chrome, so it is clamped. A window title is
    /// also a lookup key — `window.ensure` is idempotent *by name* and
    /// `shux window … -w <name>` selects by it — and truncating a lookup
    /// key is not cosmetic: two distinct requested names that differ only
    /// past the cut collapse onto one stored value, so `ensure` hands back
    /// the wrong window and a rename mutates the wrong window, silently.
    /// Over-long titles are therefore **rejected**, loudly, the way
    /// over-long session names already are.
    ///
    /// Every window-title ingress goes through here — `create_window`,
    /// `rename_window`, and the staged `state.apply` paths — so the value
    /// that lands in the graph is also the value used for conflict
    /// detection and published in the lifecycle event.
    /// [`Self::validate_window_title`], callable without a graph.
    ///
    /// The rule is pure — sanitize, reject empty, reject over-long — but it
    /// lived only behind a graph mutation, so `state apply --dry-run` (whose
    /// entire job is "will this apply succeed?") said yes to templates the real
    /// apply rejects (issue #125 follow-up).
    pub fn check_window_title(raw: &str) -> Result<String, GraphError> {
        Self::validate_window_title(raw)
    }

    pub(crate) fn validate_window_title(raw: &str) -> Result<String, GraphError> {
        let cleaned = crate::model::sanitize_title(raw);
        if cleaned.is_empty() {
            return Err(GraphError::EmptyWindowName);
        }
        if cleaned.chars().count() > Self::MAX_WINDOW_TITLE_CHARS {
            return Err(GraphError::WindowNameTooLong(cleaned));
        }
        if crate::model::is_window_number(&cleaned) {
            return Err(GraphError::NumericWindowName(cleaned));
        }
        Ok(cleaned)
    }

    /// Convenience wrapper for `create_session_with_command(name, cwd, vec![])`.
    /// Used for the common case where the initial pane spawns the user's
    /// default shell rather than an explicit command.
    pub fn create_session(
        &self,
        name: String,
        cwd: std::path::PathBuf,
    ) -> Result<SessionId, GraphError> {
        self.create_session_with_command(name, cwd, Vec::new())
    }

    /// Create a session and persist the initial pane's command into the
    /// graph (codex P2 #10 — `apply_batch` already does this; this method
    /// is the parallel fix for `session.create` so `Pane.command` stops
    /// being empty for `shux new --cmd vim` and similar). When `command`
    /// is empty the behavior matches `create_session`.
    pub fn create_session_with_command(
        &self,
        name: String,
        cwd: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<SessionId, GraphError> {
        self.create_session_flagged(name, cwd, command, false)
    }

    pub(crate) fn create_session_flagged(
        &self,
        name: String,
        cwd: std::path::PathBuf,
        command: Vec<String>,
        scratch: bool,
    ) -> Result<SessionId, GraphError> {
        self.refuse_if_retiring()?;
        Self::validate_session_name(&name)?;

        let current = self.current();

        if current.session_name_exists(&name) {
            return Err(GraphError::SessionNameExists(name));
        }
        check_session_capacity(&current, SessionId::new(), &command, &cwd)?;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let pane_id = PaneId::new();
        let window_id = WindowId::new();

        let mut pane = if command.is_empty() {
            Pane::new(window_id, cwd)
        } else {
            Pane::with_command(window_id, cwd, command.clone())
        };
        pane.id = pane_id;

        let title = current.default_window_title(&SessionId::new(), &command, &pane.cwd);
        let mut window = Window::new(SessionId::new(), &title, pane_id);
        window.id = window_id;

        let session_name = name.clone();
        let mut session = Session::new(name, window_id);
        session.scratch = scratch;
        let session_id = session.id;

        window.session_id = session_id;

        snapshot.panes.insert(pane_id, pane);
        snapshot.windows.insert(window_id, window);
        snapshot.sessions.insert(session_id, session);

        self.commit_snapshot(snapshot);
        self.fire(EventData::SessionCreated {
            session_id,
            name: session_name,
        });
        // create_session also implicitly creates the first window + first pane;
        // fire those events too so subscribers tracking pane lifecycle don't
        // miss the implicit ones (only the explicit `create_pane`/`split_pane`
        // would fire otherwise). The PaneCreated event reflects the actual
        // command stored on the Pane (codex P2 #10 followup).
        self.fire(EventData::WindowCreated {
            window_id,
            session_id,
            title,
            index: 1,
        });
        self.fire(EventData::PaneCreated {
            pane_id,
            window_id,
            session_id,
            command,
        });
        info!(%session_id, "Session created");
        Ok(session_id)
    }

    pub fn destroy_session(
        &self,
        id: SessionId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let current = self.current();

        let session = current
            .sessions
            .get(&id)
            .ok_or(GraphError::SessionNotFound(id))?;

        if let Some(ev) = expected_version
            && session.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "session",
                id: id.to_string(),
                expected: ev,
                actual: session.version,
            });
        }

        let killed_name = session.name.clone();

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let window_ids: Vec<WindowId> = session.windows.clone();

        // Capture per-pane (id, window_id, command) tuples BEFORE removal so
        // we can fire PaneExited events with full routing scope after commit.
        // session_id is the destroyed session's id (`id`) — captured by closure.
        let panes_to_kill: Vec<(PaneId, WindowId, Vec<String>)> = snapshot
            .panes
            .values()
            .filter(|p| window_ids.contains(&p.window_id))
            .map(|p| (p.id, p.window_id, p.command.clone()))
            .collect();

        for (pid, _, _) in &panes_to_kill {
            snapshot.panes.remove(pid);
        }
        for wid in &window_ids {
            snapshot.windows.remove(wid);
        }
        snapshot.sessions.remove(&id);
        // A pending retire lands in this same step: no session is created
        // between the last one ending and the refusal of every later one.
        if snapshot.retire_pending && snapshot.sessions.is_empty() {
            snapshot.retired = true;
            self.retiring
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        self.commit_snapshot(snapshot);
        // Fire cascade events innermost-out (panes → windows → session) so
        // subscribers receive teardown events in the same order they would
        // arrive from explicit destroy_pane → destroy_window → destroy_session
        // calls. Each PaneExited carries `exit_status: None` since the pane
        // was forcibly killed (mirrors the explicit destroy_pane semantics).
        for (pid, wid, command) in panes_to_kill.iter() {
            self.fire(EventData::PaneExited {
                pane_id: *pid,
                window_id: *wid,
                session_id: id,
                exit_status: None,
                signal: None,
                by_shux: false,
                command: command.clone(),
            });
        }
        for wid in &window_ids {
            self.fire(EventData::WindowKilled {
                window_id: *wid,
                session_id: id,
            });
        }
        self.fire(EventData::SessionKilled {
            session_id: id,
            name: killed_name,
        });
        let panes_removed = panes_to_kill.len();
        info!(%id, panes_removed, "Session destroyed");
        Ok(())
    }

    pub fn rename_session(
        &self,
        id: SessionId,
        new_name: String,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        Self::validate_session_name(&new_name)?;

        let current = self.current();

        let session = current
            .sessions
            .get(&id)
            .ok_or(GraphError::SessionNotFound(id))?;

        if let Some(ev) = expected_version
            && session.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "session",
                id: id.to_string(),
                expected: ev,
                actual: session.version,
            });
        }

        if current.session_name_exists(&new_name) {
            return Err(GraphError::SessionNameExists(new_name));
        }

        let old_name = session.name.clone();
        let event_new_name = new_name.clone();

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(s) = snapshot.sessions.get_mut(&id) {
            s.name = new_name;
            s.version += 1;
        }

        self.commit_snapshot(snapshot);
        self.fire(EventData::SessionRenamed {
            session_id: id,
            old_name,
            new_name: event_new_name,
        });
        Ok(())
    }

    pub fn create_window(
        &self,
        session_id: SessionId,
        title: String,
        cwd: std::path::PathBuf,
    ) -> Result<WindowId, GraphError> {
        self.create_window_with_command(session_id, title, cwd, Vec::new())
    }

    /// Create a window and persist `command` on its initial pane (issue #125).
    ///
    /// `window.create --cmd` used to exec the command without recording it, so
    /// `pane list` showed an empty command column and the pane's auto-title
    /// fell back to the cwd basename. Mirrors
    /// [`Self::create_session_with_command`]; empty `command` behaves exactly
    /// like [`Self::create_window`].
    pub fn create_window_with_command(
        &self,
        session_id: SessionId,
        title: String,
        cwd: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<WindowId, GraphError> {
        self.refuse_if_retiring()?;
        let title = Self::validate_window_title(&title)?;

        let current = self.current();

        if !current.sessions.contains_key(&session_id) {
            return Err(GraphError::SessionNotFound(session_id));
        }
        if current.window_name_exists_in_session(&session_id, &title) {
            return Err(GraphError::WindowNameConflict(title));
        }
        check_session_capacity(&current, session_id, &command, &cwd)?;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let pane_id = PaneId::new();
        let window_id = WindowId::new();

        let mut pane = if command.is_empty() {
            Pane::new(window_id, cwd)
        } else {
            Pane::with_command(window_id, cwd, command.clone())
        };
        pane.id = pane_id;

        let event_title = title.clone();
        let mut window = Window::new(session_id, title, pane_id);
        window.id = window_id;

        snapshot.panes.insert(pane_id, pane);
        snapshot.windows.insert(window_id, window);

        let mut event_index: u32 = 0;
        if let Some(s) = snapshot.sessions.get_mut(&session_id) {
            s.windows.push(window_id);
            s.active_window = window_id;
            s.version += 1;
            event_index = s.windows.len() as u32;
        }

        self.commit_snapshot(snapshot);
        self.fire(EventData::WindowCreated {
            window_id,
            session_id,
            title: event_title,
            index: event_index,
        });
        // create_window also creates an initial pane — fire PaneCreated too so
        // subscribers see every new pane, not only those born of explicit
        // create_pane/split_pane calls.
        self.fire(EventData::PaneCreated {
            pane_id,
            window_id,
            session_id,
            command,
        });
        info!(%window_id, %session_id, "Window created");
        Ok(window_id)
    }

    pub fn destroy_window(
        &self,
        id: WindowId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let current = self.current();

        let window = current
            .windows
            .get(&id)
            .ok_or(GraphError::WindowNotFound(id))?;

        if let Some(ev) = expected_version
            && window.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "window",
                id: id.to_string(),
                expected: ev,
                actual: window.version,
            });
        }

        let session = current
            .sessions
            .get(&window.session_id)
            .ok_or(GraphError::SessionNotFound(window.session_id))?;

        if session.windows.len() <= 1 {
            return Err(GraphError::LastWindow);
        }

        let killed_session_id = window.session_id;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        // Capture (id, command) for each child pane BEFORE removal so we can
        // fire PaneExited events after commit. Without this cascade, agents
        // tracking pane lifecycle via `events.watch --filter pane.` see panes
        // get created but never see them die when the window is killed
        // (Codex review of PR #9).
        let panes_to_kill: Vec<(PaneId, Vec<String>)> = snapshot
            .panes
            .values()
            .filter(|p| p.window_id == id)
            .map(|p| (p.id, p.command.clone()))
            .collect();

        for (pid, _) in &panes_to_kill {
            snapshot.panes.remove(pid);
        }

        if let Some(s) = snapshot.sessions.get_mut(&killed_session_id) {
            s.windows.retain(|wid| *wid != id);
            if s.active_window == id {
                // Safe: we verified len > 1 above, so at least one window remains
                s.active_window = s.windows[0];
            }
            s.version += 1;
        }

        snapshot.windows.remove(&id);

        self.commit_snapshot(snapshot);
        // Fire pane.exited cascade BEFORE window.killed so subscribers
        // observe teardown in the same order as explicit destroy_pane →
        // destroy_window calls. All panes belong to window `id` (the one
        // being destroyed); session_id is the parent of that window.
        for (pid, command) in panes_to_kill.iter() {
            self.fire(EventData::PaneExited {
                pane_id: *pid,
                window_id: id,
                session_id: killed_session_id,
                exit_status: None,
                signal: None,
                by_shux: false,
                command: command.clone(),
            });
        }
        self.fire(EventData::WindowKilled {
            window_id: id,
            session_id: killed_session_id,
        });
        Ok(())
    }

    pub fn rename_window(
        &self,
        id: WindowId,
        new_title: String,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        // Sanitize BEFORE the empty check, or a title made entirely of
        // control bytes passes `is_empty()` and lands raw (issue #104).
        let new_title = Self::validate_window_title(&new_title)?;

        let current = self.current();

        let window = current
            .windows
            .get(&id)
            .ok_or(GraphError::WindowNotFound(id))?;

        if let Some(ev) = expected_version
            && window.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "window",
                id: id.to_string(),
                expected: ev,
                actual: window.version,
            });
        }

        let session_id = window.session_id;

        // Check for name conflict within the same session
        let session = current
            .sessions
            .get(&session_id)
            .ok_or(GraphError::SessionNotFound(session_id))?;

        for wid in &session.windows {
            if *wid != id
                && let Some(w) = current.windows.get(wid)
                && w.title == new_title
            {
                return Err(GraphError::WindowNameConflict(new_title));
            }
        }

        let old_title = window.title.clone();
        let event_new_title = new_title.clone();

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(w) = snapshot.windows.get_mut(&id) {
            w.title = new_title;
            w.version += 1;
        }

        self.commit_snapshot(snapshot);
        self.fire(EventData::WindowRenamed {
            window_id: id,
            session_id,
            old_title,
            new_title: event_new_title,
        });
        Ok(())
    }

    /// Focus (activate) a window. Returns the previously active window ID.
    pub fn focus_window(
        &self,
        id: WindowId,
        expected_version: Option<Version>,
    ) -> Result<Option<WindowId>, GraphError> {
        let current = self.current();

        let window = current
            .windows
            .get(&id)
            .ok_or(GraphError::WindowNotFound(id))?;

        if let Some(ev) = expected_version
            && window.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "window",
                id: id.to_string(),
                expected: ev,
                actual: window.version,
            });
        }

        let session_id = window.session_id;

        let session = current
            .sessions
            .get(&session_id)
            .ok_or(GraphError::SessionNotFound(session_id))?;

        if !session.windows.contains(&id) {
            return Err(GraphError::WindowNotFound(id));
        }

        let previous = if session.active_window != id {
            Some(session.active_window)
        } else {
            None
        };

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(s) = snapshot.sessions.get_mut(&session_id) {
            s.active_window = id;
            s.version += 1;
        }

        self.commit_snapshot(snapshot);
        info!(%id, %session_id, "Window focused");
        if previous.is_some() {
            self.fire(EventData::WindowActivated {
                window_id: id,
                session_id,
                previous_window_id: previous,
            });
        }
        Ok(previous)
    }

    /// Reorder a window to a new index position within its session.
    pub fn reorder_window(
        &self,
        id: WindowId,
        new_index: usize,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let current = self.current();

        let window = current
            .windows
            .get(&id)
            .ok_or(GraphError::WindowNotFound(id))?;

        if let Some(ev) = expected_version
            && window.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "window",
                id: id.to_string(),
                expected: ev,
                actual: window.version,
            });
        }

        let session_id = window.session_id;

        let session = current
            .sessions
            .get(&session_id)
            .ok_or(GraphError::SessionNotFound(session_id))?;

        let window_count = session.windows.len();
        if new_index >= window_count {
            return Err(GraphError::WindowIndexOutOfRange {
                index: new_index,
                count: window_count,
            });
        }

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(s) = snapshot.sessions.get_mut(&session_id)
            && let Some(current_index) = s.windows.iter().position(|wid| *wid == id)
        {
            s.windows.remove(current_index);
            s.windows.insert(new_index, id);
            s.version += 1;
        }

        self.commit_snapshot(snapshot);
        info!(%id, new_index, "Window reordered");
        Ok(())
    }

    pub fn create_pane(
        &self,
        window_id: WindowId,
        cwd: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<PaneId, GraphError> {
        self.refuse_if_retiring()?;
        let current = self.current();

        if !current.windows.contains_key(&window_id) {
            return Err(GraphError::WindowNotFound(window_id));
        }
        let session = current.windows[&window_id].session_id;
        check_session_capacity(&current, session, &command, &cwd)?;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let event_command = command.clone();
        let pane = if command.is_empty() {
            Pane::new(window_id, cwd)
        } else {
            Pane::with_command(window_id, cwd, command)
        };
        let pane_id = pane.id;

        // Resolve session_id from the (validated, exists) window for event scope.
        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .expect("window verified to exist above");

        snapshot.panes.insert(pane_id, pane);

        self.commit_snapshot(snapshot);
        self.fire(EventData::PaneCreated {
            pane_id,
            window_id,
            session_id,
            command: event_command,
        });
        info!(%pane_id, %window_id, "Pane created");
        Ok(pane_id)
    }

    /// Destroy `id`, then its window if that leaves it empty, then its
    /// session if that leaves it empty. One step, so a pane or window created
    /// meanwhile is never taken with them.
    pub fn destroy_pane_and_empty_parents(&self, id: PaneId) -> Result<(), GraphError> {
        match self.destroy_pane(id, None) {
            Err(GraphError::LastPane) => {}
            other => return other,
        }
        let (current, window_id) = self.find_pane_window(id)?;
        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;
        match self.destroy_window(window_id, None) {
            Err(GraphError::LastWindow) => self.destroy_session(session_id, None),
            other => other,
        }
    }

    pub fn destroy_pane(
        &self,
        id: PaneId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let current = self.current();

        let pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;

        if let Some(ev) = expected_version
            && pane.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "pane",
                id: id.to_string(),
                expected: ev,
                actual: pane.version,
            });
        }

        let window_pane_count = current
            .panes
            .values()
            .filter(|p| p.window_id == pane.window_id)
            .count();

        if window_pane_count <= 1 {
            return Err(GraphError::LastPane);
        }

        let window_id = pane.window_id;
        let killed_command = pane.command.clone();
        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        snapshot.panes.remove(&id);

        let mut unzoomed = None;
        if let Some(w) = snapshot.windows.get_mut(&window_id) {
            unzoomed = zoomed_pane(&w.layout);
            w.layout.remove_pane(id);

            if w.active_pane == id {
                // Pick a remaining pane from the layout tree first, then fallback to HashMap
                let new_active = w.layout.tree.pane_ids().into_iter().next().or_else(|| {
                    snapshot
                        .panes
                        .values()
                        .find(|p| p.window_id == window_id)
                        .map(|p| p.id)
                });
                if let Some(active) = new_active {
                    w.active_pane = active;
                }
            }
            w.version += 1;
        }

        self.commit_snapshot(snapshot);
        self.fire_unzoomed(unzoomed, window_id, session_id);
        // Pane killed via explicit destroy: surface as PaneExited with no exit_status,
        // mirroring how subscribers consume both natural exits and forced kills.
        self.fire(EventData::PaneExited {
            pane_id: id,
            window_id,
            session_id,
            exit_status: None,
            signal: None,
            by_shux: false,
            command: killed_command,
        });
        Ok(())
    }

    /// PTY incarnation `incarnation` now runs this pane, unless a newer one
    /// already claimed it (`Ok(false)`, nothing changes). A pane already
    /// marked exited by a task this one replaced is running again: its exit
    /// is cleared and `PaneRespawned` fires.
    pub fn claim_pane_pty(&self, id: PaneId, incarnation: u64) -> Result<bool, GraphError> {
        let current = self.current();
        let pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;
        {
            let mut owners = side_map(&self.pty_owners);
            if owners.get(&id).is_some_and(|&owner| owner > incarnation) {
                return Ok(false);
            }
            owners.insert(id, incarnation);
        }
        if pane.exit_status.is_none() {
            return Ok(true);
        }
        let window_id = pane.window_id;
        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;
        let command = pane.command.clone();
        let mut snapshot = (*current).clone();
        snapshot.version += 1;
        if let Some(p) = snapshot.panes.get_mut(&id) {
            p.exit_status = None;
            p.exit_signal = None;
            p.exit_by_shux = false;
            p.version += 1;
        }
        self.commit_snapshot(snapshot);
        self.fire(EventData::PaneRespawned {
            pane_id: id,
            window_id,
            session_id,
            command,
        });
        Ok(true)
    }

    /// A PTY task's exit, applied only if `incarnation` still owns the pane.
    /// `final_status` (the terminal's status as the process left it) commits
    /// first under the same check, so `pane.status_changed` precedes
    /// `pane.exited` and a successor's state is never touched.
    pub fn set_pane_exit_status_owned(
        &self,
        id: PaneId,
        exit: ProgramExit,
        incarnation: u64,
        final_status: Option<PaneStatusUpdate>,
    ) -> Result<(), GraphError> {
        if side_map(&self.pty_owners).get(&id) != Some(&incarnation) {
            return Ok(());
        }
        if let Some(status) = final_status {
            self.set_pane_program_status(id, status)?;
        }
        self.set_pane_exit(id, exit)
    }

    pub fn set_pane_exit_status(&self, id: PaneId, exit_status: i32) -> Result<(), GraphError> {
        self.set_pane_exit(id, ProgramExit::code(exit_status))
    }

    fn set_pane_exit(&self, id: PaneId, exit: ProgramExit) -> Result<(), GraphError> {
        let current = self.current();

        let exited_pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;
        let exited_command = exited_pane.command.clone();
        let exited_window_id = exited_pane.window_id;
        let exited_session_id = current
            .windows
            .get(&exited_window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(exited_window_id))?;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(p) = snapshot.panes.get_mut(&id) {
            p.exit_status = Some(exit.status);
            p.exit_signal = exit.signal;
            p.exit_by_shux = exit.by_shux;
            p.version += 1;
        }

        self.commit_snapshot(snapshot);
        self.fire(EventData::PaneExited {
            pane_id: id,
            window_id: exited_window_id,
            session_id: exited_session_id,
            exit_status: Some(exit.status),
            signal: exit.signal,
            by_shux: exit.by_shux,
            command: exited_command,
        });
        Ok(())
    }

    pub fn set_session_tag(
        &self,
        id: SessionId,
        key: String,
        value: String,
    ) -> Result<(), GraphError> {
        let current = self.current();

        if !current.sessions.contains_key(&id) {
            return Err(GraphError::SessionNotFound(id));
        }

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(s) = snapshot.sessions.get_mut(&id) {
            s.tags.insert(key, value);
            s.version += 1;
        }

        self.commit_snapshot(snapshot);
        Ok(())
    }

    pub fn set_pane_tag(&self, id: PaneId, key: String, value: String) -> Result<(), GraphError> {
        let current = self.current();

        if !current.panes.contains_key(&id) {
            return Err(GraphError::PaneNotFound(id));
        }

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(p) = snapshot.panes.get_mut(&id) {
            p.tags.insert(key, value);
            p.version += 1;
        }

        self.commit_snapshot(snapshot);
        Ok(())
    }

    pub fn set_session_theme(
        &self,
        id: SessionId,
        theme: Option<ThemeRef>,
    ) -> Result<(), GraphError> {
        let current = self.current();

        if !current.sessions.contains_key(&id) {
            return Err(GraphError::SessionNotFound(id));
        }

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(s) = snapshot.sessions.get_mut(&id) {
            s.theme = theme;
            s.version += 1;
        }

        self.commit_snapshot(snapshot);
        Ok(())
    }

    pub fn set_pane_theme(&self, id: PaneId, theme: Option<ThemeRef>) -> Result<(), GraphError> {
        let current = self.current();

        if !current.panes.contains_key(&id) {
            return Err(GraphError::PaneNotFound(id));
        }

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        if let Some(p) = snapshot.panes.get_mut(&id) {
            p.theme = theme;
            p.version += 1;
        }

        self.commit_snapshot(snapshot);
        Ok(())
    }

    /// Set or clear the manual title for a pane, and optionally
    /// toggle auto-title resolution. Setting `title = None`
    /// clears the manual override so auto sources (OSC + command)
    /// flow back into the displayed title. `auto = None` leaves
    /// the flag unchanged.
    ///
    /// Fires `PaneTitleChanged` only if the displayed title (the
    /// priority-resolved `Pane.title`) actually changed — silent
    /// no-op when the new manual title matches what was already
    /// being shown via an OSC update of the same string.
    pub fn set_pane_title(
        &self,
        id: PaneId,
        title: Option<String>,
        auto: Option<bool>,
    ) -> Result<(), GraphError> {
        let current = self.current();
        let pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;
        let window_id = pane.window_id;
        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let old_title = pane.title.clone();

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let new_title = if let Some(p) = snapshot.panes.get_mut(&id) {
            if let Some(a) = auto {
                p.set_auto_title(a);
            }
            p.set_manual_title(title);
            p.version += 1;
            p.title.clone()
        } else {
            return Err(GraphError::PaneNotFound(id));
        };

        self.commit_snapshot(snapshot);

        if old_title != new_title {
            self.fire(EventData::PaneTitleChanged {
                pane_id: id,
                window_id,
                session_id,
                old_title,
                new_title,
            });
        }
        Ok(())
    }

    /// Set the OSC-derived title for a pane (called from the per-pane
    /// PTY task when the running app emits an OSC 0/2 sequence). Fires
    /// `PaneTitleChanged` only when the displayed title actually moves
    /// (i.e. no manual override is currently active and the value
    /// differs from before).
    pub fn set_pane_osc_title(&self, id: PaneId, title: String) -> Result<(), GraphError> {
        let current = self.current();
        let pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;
        let window_id = pane.window_id;
        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let old_title = pane.title.clone();

        // Fast path: no change → skip the clone+commit dance. This is
        // important because bash's PROMPT_COMMAND often re-issues the
        // same OSC 2 every prompt, and we don't want to bump versions
        // (and wake the renderer / publish events) for a no-op.
        let already = pane.osc_title.as_deref() == Some(title.as_str());
        let manual_active = pane.manual_title.is_some();
        if already && (manual_active || !pane.auto_title) {
            return Ok(());
        }

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let (changed, new_title) = if let Some(p) = snapshot.panes.get_mut(&id) {
            let changed = p.set_osc_title(title);
            p.version += 1;
            (changed, p.title.clone())
        } else {
            return Err(GraphError::PaneNotFound(id));
        };

        self.commit_snapshot(snapshot);

        if changed {
            self.fire(EventData::PaneTitleChanged {
                pane_id: id,
                window_id,
                session_id,
                old_title,
                new_title,
            });
        }
        Ok(())
    }

    /// Record a pane's OSC 7501 status as published by its terminal.
    ///
    /// Publications carry a process-global generation; one at or below the
    /// last accepted for this pane is stale and ignored, so a summary read
    /// before a disable or a terminal replacement can never come back. The
    /// watermark advances only once the pane is known to be routable, and
    /// before the equality check: an equal publication suppresses the event,
    /// never the watermark. Fires `PaneStatusChanged` when the summary,
    /// `seen` or `enabled` changes.
    pub fn set_pane_program_status(
        &self,
        id: PaneId,
        status: PaneStatusUpdate,
    ) -> Result<(), GraphError> {
        let current = self.current();
        let pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;
        // Sealed: an exit commits the final status first; nothing follows
        // `pane.exited` until a respawn claim clears `exit_status`.
        if pane.exit_status.is_some() {
            return Ok(());
        }
        let window_id = pane.window_id;
        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;
        {
            let mut gens = side_map(&self.status_generations);
            let last = gens.entry(id).or_insert(0);
            if status.generation <= *last {
                return Ok(());
            }
            *last = status.generation;
        }
        if pane.program_status == status.summary
            && pane.program_status_seen == status.seen
            && pane.program_status_enabled == status.enabled
        {
            return Ok(());
        }
        let old = pane.program_status.clone().map(Box::new);

        let mut snapshot = (*current).clone();
        snapshot.version += 1;
        if let Some(p) = snapshot.panes.get_mut(&id) {
            p.program_status = status.summary.clone();
            p.program_status_seen = status.seen;
            p.program_status_enabled = status.enabled;
            p.version += 1;
        }
        self.commit_snapshot(snapshot);
        self.fire(EventData::PaneStatusChanged {
            pane_id: id,
            window_id,
            session_id,
            old,
            new: status.summary.map(Box::new),
            seen: status.seen,
            enabled: status.enabled,
        });
        Ok(())
    }

    /// Helper: find pane and its window_id.
    fn find_pane_window(
        &self,
        pane_id: PaneId,
    ) -> Result<(Arc<SessionGraphSnapshot>, WindowId), GraphError> {
        let current = self.current();
        let pane = current
            .panes
            .get(&pane_id)
            .ok_or(GraphError::PaneNotFound(pane_id))?;
        let window_id = pane.window_id;
        Ok((current, window_id))
    }

    /// Split a pane: create a new pane alongside the target in the layout tree.
    pub fn split_pane(
        &self,
        target_pane: PaneId,
        direction: Direction,
        ratio: f32,
    ) -> Result<PaneId, GraphError> {
        self.split_pane_with_command(target_pane, direction, ratio, Vec::new())
    }

    /// Split and persist `command` on the new pane (issue #125 — `pane.split`
    /// spawned the caller's command but recorded nothing). Empty `command`
    /// behaves exactly like [`Self::split_pane`].
    pub fn split_pane_with_command(
        &self,
        target_pane: PaneId,
        direction: Direction,
        ratio: f32,
        command: Vec<String>,
    ) -> Result<PaneId, GraphError> {
        self.refuse_if_retiring()?;
        let (current, window_id) = self.find_pane_window(target_pane)?;

        let target = current
            .panes
            .get(&target_pane)
            // Safe: find_pane_window just verified it exists
            .unwrap();
        let session = current
            .windows
            .get(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?
            .session_id;
        check_session_capacity(&current, session, &command, &target.cwd)?;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let new_pane = if command.is_empty() {
            Pane::new(window_id, target.cwd.clone())
        } else {
            Pane::with_command(window_id, target.cwd.clone(), command.clone())
        };
        let new_pane_id = new_pane.id;

        let window = snapshot
            .windows
            .get_mut(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let unzoomed = zoomed_pane(&window.layout);
        let ok = window
            .layout
            .split_pane(target_pane, new_pane_id, direction, ratio);
        if !ok {
            return Err(GraphError::LayoutError("split_pane failed".into()));
        }

        window.active_pane = new_pane_id;
        window.version += 1;

        snapshot.panes.insert(new_pane_id, new_pane);

        // Resolve session_id for event scope before commit (window has been
        // borrowed mutably above; re-resolve from the current snapshot).
        let split_session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        self.commit_snapshot(snapshot);
        self.fire_unzoomed(unzoomed, window_id, split_session_id);
        // Split spawns a brand-new pane: surface as PaneCreated so subscribers
        // tracking pane lifecycle see the new id arrive in the same event class
        // they got from `create_pane`.
        self.fire(EventData::PaneCreated {
            pane_id: new_pane_id,
            window_id,
            session_id: split_session_id,
            command,
        });
        info!(%new_pane_id, %target_pane, %window_id, "Pane split");
        Ok(new_pane_id)
    }

    /// Announce a zoom a layout change cleared. Fired after the commit and
    /// before the event the change causes.
    fn fire_unzoomed(&self, unzoomed: Option<PaneId>, window_id: WindowId, session_id: SessionId) {
        if let Some(pane_id) = unzoomed {
            self.fire(unzoom_event(pane_id, window_id, session_id));
        }
    }

    /// Focus a specific pane. Returns the previously active pane (or None if already focused).
    pub fn focus_pane(&self, id: PaneId) -> Result<Option<PaneId>, GraphError> {
        let (current, window_id) = self.find_pane_window(id)?;

        let window = current
            .windows
            .get(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let previous = if window.active_pane != id {
            Some(window.active_pane)
        } else {
            None
        };
        let session_id = window.session_id;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        // Focusing a pane a zoom hides unzooms (tmux does the same): the
        // focused pane is never one the window does not show.
        let mut unzoomed = None;
        if let Some(w) = snapshot.windows.get_mut(&window_id) {
            if let Some(zoomed) = w.layout.zoom.as_ref().map(|z| z.zoomed_pane)
                && zoomed != id
            {
                w.layout.toggle_zoom(zoomed);
                unzoomed = Some(zoomed);
            }
            w.active_pane = id;
            w.version += 1;
        }
        if unzoomed.is_some() {
            for p in snapshot
                .panes
                .values_mut()
                .filter(|p| p.window_id == window_id)
            {
                p.version += 1;
            }
        }

        self.commit_snapshot(snapshot);
        if let Some(zoomed) = unzoomed {
            self.fire(EventData::PaneZoomed {
                pane_id: zoomed,
                window_id,
                session_id,
                zoomed: false,
            });
        }
        self.fire(EventData::PaneFocused {
            pane_id: id,
            window_id,
            session_id,
            previous_pane_id: previous,
        });
        Ok(previous)
    }

    /// Focus the nearest pane in a cardinal direction. Returns the newly focused pane.
    pub fn focus_pane_direction(
        &self,
        window_id: WindowId,
        direction: NavDirection,
        viewport: Rect,
    ) -> Result<Option<PaneId>, GraphError> {
        let current = self.current();

        let window = current
            .windows
            .get(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let current_pane = window.active_pane;
        let neighbor = window
            .layout
            .tree
            .directional_focus(current_pane, direction, viewport);

        match neighbor {
            Some(target) => self.focus_pane(target).map(|_| Some(target)),
            None => Ok(None),
        }
    }

    /// Resize a pane by adjusting the ratio of its nearest ancestor split.
    pub fn resize_pane(
        &self,
        id: PaneId,
        direction: Direction,
        delta: f32,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let (current, window_id) = self.find_pane_window(id)?;

        if let Some(ev) = expected_version {
            let pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;
            if pane.version != ev {
                return Err(GraphError::VersionConflict {
                    resource: "pane",
                    id: id.to_string(),
                    expected: ev,
                    actual: pane.version,
                });
            }
        }

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let window = snapshot
            .windows
            .get_mut(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let unzoomed = zoomed_pane(&window.layout);
        let session_id = window.session_id;
        if let Some(zoom) = window.layout.zoom.take() {
            window.layout.tree = zoom.saved_layout;
        }

        if let Some(new_tree) = window.layout.tree.resize_pane(id, direction, delta) {
            window.layout.tree = new_tree;
            window.version += 1;
            // Bump version on every pane in the affected window — resize
            // mutates the layout that contains them, so the version stamp
            // reflecting "anything visible on this pane changed" must tick.
            // Without this, expected_version checks on a sibling pane after
            // a concurrent resize would silently succeed.
            let pane_ids: Vec<PaneId> = snapshot
                .panes
                .values()
                .filter(|p| p.window_id == window_id)
                .map(|p| p.id)
                .collect();
            for pid in pane_ids {
                if let Some(p) = snapshot.panes.get_mut(&pid) {
                    p.version += 1;
                }
            }
            self.commit_snapshot(snapshot);
            self.fire_unzoomed(unzoomed, window_id, session_id);
            Ok(())
        } else {
            // No matching split direction — not an error, just a no-op
            Ok(())
        }
    }

    /// Toggle zoom on a pane. Returns whether the pane is now zoomed.
    pub fn zoom_pane(
        &self,
        id: PaneId,
        expected_version: Option<Version>,
    ) -> Result<bool, GraphError> {
        let (current, window_id) = self.find_pane_window(id)?;

        if let Some(ev) = expected_version {
            let pane = current.panes.get(&id).ok_or(GraphError::PaneNotFound(id))?;
            if pane.version != ev {
                return Err(GraphError::VersionConflict {
                    resource: "pane",
                    id: id.to_string(),
                    expected: ev,
                    actual: pane.version,
                });
            }
        }

        let session_id = current
            .windows
            .get(&window_id)
            .map(|w| w.session_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let window = snapshot
            .windows
            .get_mut(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let was_zoomed = zoomed_pane(&window.layout);
        window.layout.toggle_zoom(id);
        let now_zoomed = zoomed_pane(&window.layout);
        if was_zoomed == now_zoomed {
            return Ok(now_zoomed.is_some());
        }
        let is_zoomed = now_zoomed.is_some();
        window.version += 1;
        // A zoom shows only `id`, so input goes to it (tmux does the same).
        let previous_focus = (is_zoomed && window.active_pane != id)
            .then(|| std::mem::replace(&mut window.active_pane, id));

        // Same rationale as resize_pane: zoom changes what's visible on
        // every pane in the window (siblings get hidden / restored), so
        // their version stamps must tick too.
        let pane_ids: Vec<PaneId> = snapshot
            .panes
            .values()
            .filter(|p| p.window_id == window_id)
            .map(|p| p.id)
            .collect();
        for pid in pane_ids {
            if let Some(p) = snapshot.panes.get_mut(&pid) {
                p.version += 1;
            }
        }

        self.commit_snapshot(snapshot);
        self.fire_unzoomed(was_zoomed, window_id, session_id);
        if let Some(pane_id) = now_zoomed {
            self.fire(EventData::PaneZoomed {
                pane_id,
                window_id,
                session_id,
                zoomed: true,
            });
        }
        if let Some(previous) = previous_focus {
            self.fire(EventData::PaneFocused {
                pane_id: id,
                window_id,
                session_id,
                previous_pane_id: Some(previous),
            });
        }
        Ok(is_zoomed)
    }

    /// Zoom `id` when `focused` is its window's focused pane and nothing there
    /// is zoomed; otherwise change nothing. Unlike [`Self::zoom_pane`] this
    /// never toggles a zoom off, and focus is checked in the same step as the
    /// zoom. Returns whether the pane was zoomed.
    pub fn zoom_pane_if_focused(&self, id: PaneId, focused: PaneId) -> Result<bool, GraphError> {
        let (current, window_id) = self.find_pane_window(id)?;
        let window = current
            .windows
            .get(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;
        if window.active_pane != focused
            || window.layout.is_zoomed()
            || window.layout.tree.pane_count() < 2
        {
            return Ok(false);
        }
        self.zoom_pane(id, None)
    }

    /// Swap two panes in the layout tree. Both must be in the same window.
    ///
    /// `expected_version` is checked against pane `a` only — clients
    /// performing a swap pick one anchor pane and compare against the
    /// state they last observed for it. The check against `a` proxies for
    /// "no concurrent layout op happened" because any layout op in the
    /// window bumps every pane's version (see resize/zoom_pane).
    pub fn swap_panes(
        &self,
        a: PaneId,
        b: PaneId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        if a == b {
            return Err(GraphError::PaneSwapSelf);
        }

        let current = self.current();

        let pane_a = current.panes.get(&a).ok_or(GraphError::PaneNotFound(a))?;
        let pane_b = current.panes.get(&b).ok_or(GraphError::PaneNotFound(b))?;

        if pane_a.window_id != pane_b.window_id {
            return Err(GraphError::PaneCrossWindow);
        }

        if let Some(ev) = expected_version
            && pane_a.version != ev
        {
            return Err(GraphError::VersionConflict {
                resource: "pane",
                id: a.to_string(),
                expected: ev,
                actual: pane_a.version,
            });
        }

        let window_id = pane_a.window_id;

        let mut snapshot = (*current).clone();
        snapshot.version += 1;

        let window = snapshot
            .windows
            .get_mut(&window_id)
            .ok_or(GraphError::WindowNotFound(window_id))?;

        let unzoomed = zoomed_pane(&window.layout);
        let session_id = window.session_id;
        if let Some(zoom) = window.layout.zoom.take() {
            window.layout.tree = zoom.saved_layout;
        }

        if let Some(new_tree) = window.layout.tree.swap_panes(a, b) {
            window.layout.tree = new_tree;
            window.version += 1;
            // Bump version on every pane in the window (same rationale as
            // resize/zoom — layout op affects sibling visibility too).
            let pane_ids: Vec<PaneId> = snapshot
                .panes
                .values()
                .filter(|p| p.window_id == window_id)
                .map(|p| p.id)
                .collect();
            for pid in pane_ids {
                if let Some(p) = snapshot.panes.get_mut(&pid) {
                    p.version += 1;
                }
            }
            self.commit_snapshot(snapshot);
            self.fire_unzoomed(unzoomed, window_id, session_id);
            Ok(())
        } else {
            Err(GraphError::LayoutError("swap_panes failed".into()))
        }
    }
}

// ── Staged-snapshot helpers (PR 3a, codex P0 #3) ─────────────────────────
//
// These free functions mutate a borrowed snapshot in place and return the
// events that WOULD fire on commit. `apply_batch` collects them across many
// ops and fires after a single commit_snapshot. The legacy public mutation
// methods on SessionGraph still exist; they are NOT yet refactored to call
// these helpers (low-risk follow-up). For now both code paths exist.

/// Stage a CreateSession op against `snapshot`. Returns
/// `(session_id, window_id, pane_id, events)`.
fn stage_create_session(
    snapshot: &mut SessionGraphSnapshot,
    name: String,
    cwd: std::path::PathBuf,
    initial_command: Vec<String>,
    initial_window_title: Option<String>,
) -> Result<(SessionId, WindowId, PaneId, Vec<EventData>), GraphError> {
    SessionGraph::validate_session_name(&name)?;
    if snapshot.session_name_exists(&name) {
        return Err(GraphError::SessionNameExists(name));
    }
    check_session_capacity(snapshot, SessionId::new(), &initial_command, &cwd)?;
    snapshot.version += 1;

    let pane_id = PaneId::new();
    let window_id = WindowId::new();
    // Per codex P2 #10: persist initial_command on the Pane so PaneCreated
    // events tell the truth about what the pane is running. Empty Vec means
    // "default shell at PTY spawn time".
    let mut pane = if initial_command.is_empty() {
        Pane::new(window_id, cwd)
    } else {
        Pane::with_command(window_id, cwd, initial_command.clone())
    };
    pane.id = pane_id;

    // A template supplies this title (`[[windows]][0].title`), so it is as
    // untrusted as any other window title — sanitize then validate.
    //
    // `None` and `Some("")` both mean "unspecified": `title` is a required
    // TOML field, so a template that has nothing to say writes `""`, and
    // that used to apply cleanly. Both take the default. A title that had
    // real content and sanitized away to nothing is a different story —
    // that is the attack case, and it is rejected.
    let title = match initial_window_title {
        Some(raw) if !raw.is_empty() => SessionGraph::validate_window_title(&raw)?,
        _ => snapshot.default_window_title(&SessionId::new(), &initial_command, &pane.cwd),
    };
    let mut window = Window::new(SessionId::new(), &title, pane_id);
    window.id = window_id;

    let session_name = name.clone();
    let session = Session::new(name, window_id);
    let session_id = session.id;
    window.session_id = session_id;

    snapshot.panes.insert(pane_id, pane);
    snapshot.windows.insert(window_id, window);
    snapshot.sessions.insert(session_id, session);

    let events = vec![
        EventData::SessionCreated {
            session_id,
            name: session_name,
        },
        EventData::WindowCreated {
            window_id,
            session_id,
            title,
            index: 1,
        },
        EventData::PaneCreated {
            pane_id,
            window_id,
            session_id,
            command: initial_command,
        },
    ];
    Ok((session_id, window_id, pane_id, events))
}

/// Stage a CreateWindow op against `snapshot`. Returns
/// `(window_id, pane_id, events)`.
fn stage_create_window(
    snapshot: &mut SessionGraphSnapshot,
    session_id: SessionId,
    title: String,
    cwd: std::path::PathBuf,
    initial_command: Vec<String>,
) -> Result<(WindowId, PaneId, Vec<EventData>), GraphError> {
    if !snapshot.sessions.contains_key(&session_id) {
        return Err(GraphError::SessionNotFound(session_id));
    }
    // Sanitize then validate — see `SessionGraph::validate_window_title`.
    let title = SessionGraph::validate_window_title(&title)?;
    if snapshot.window_name_exists_in_session(&session_id, &title) {
        return Err(GraphError::WindowNameConflict(title));
    }
    check_session_capacity(snapshot, session_id, &initial_command, &cwd)?;
    snapshot.version += 1;

    let pane_id = PaneId::new();
    let window_id = WindowId::new();
    let mut pane = if initial_command.is_empty() {
        Pane::new(window_id, cwd)
    } else {
        Pane::with_command(window_id, cwd, initial_command.clone())
    };
    pane.id = pane_id;

    let event_title = title.clone();
    let mut window = Window::new(session_id, title, pane_id);
    window.id = window_id;

    snapshot.panes.insert(pane_id, pane);
    snapshot.windows.insert(window_id, window);

    let mut event_index: u32 = 0;
    if let Some(s) = snapshot.sessions.get_mut(&session_id) {
        s.windows.push(window_id);
        s.active_window = window_id;
        s.version += 1;
        event_index = s.windows.len() as u32;
    }

    let events = vec![
        EventData::WindowCreated {
            window_id,
            session_id,
            title: event_title,
            index: event_index,
        },
        EventData::PaneCreated {
            pane_id,
            window_id,
            session_id,
            command: initial_command,
        },
    ];
    Ok((window_id, pane_id, events))
}

/// Every listing of a session's panes (`pane.list`, `session.export_template`)
/// returns them in one response, which has to fit in one RPC frame (16 MiB). So
/// a session holds at most this many panes, which also bounds layout depth...
pub const MAX_PANES_PER_SESSION: usize = 1024;
/// ...and at most this many bytes of commands and working directories, counted
/// as the listings send them (JSON). A pane's other fields are bounded already.
pub const MAX_SESSION_PANE_BYTES: usize = 4 * 1024 * 1024;

/// Refuse a pane that would take `session` past either bound. A session not yet
/// in `snapshot` holds nothing.
fn check_session_capacity(
    snapshot: &SessionGraphSnapshot,
    session: SessionId,
    command: &[String],
    cwd: &std::path::Path,
) -> Result<(), GraphError> {
    let bytes = |command: &[String], cwd: &std::path::Path| {
        let argv = serde_json::to_string(command).map_or(usize::MAX, |s| s.len());
        let dir = serde_json::to_string(&cwd).map_or(usize::MAX, |s| s.len());
        argv.saturating_add(dir)
    };
    let (count, used) = snapshot
        .panes
        .values()
        .filter(|p| snapshot.windows.get(&p.window_id).map(|w| w.session_id) == Some(session))
        .fold((0usize, 0usize), |(n, b), p| {
            (n + 1, b.saturating_add(bytes(&p.command, &p.cwd)))
        });
    if count >= MAX_PANES_PER_SESSION {
        return Err(GraphError::SessionPaneLimit {
            max: MAX_PANES_PER_SESSION,
        });
    }
    let adding = bytes(command, cwd);
    if used.saturating_add(adding) > MAX_SESSION_PANE_BYTES {
        return Err(GraphError::SessionPaneBytes {
            used,
            adding,
            budget: MAX_SESSION_PANE_BYTES,
        });
    }
    Ok(())
}

fn zoomed_pane(layout: &crate::layout::WindowLayout) -> Option<PaneId> {
    layout.zoom.as_ref().map(|z| z.zoomed_pane)
}

fn unzoom_event(pane_id: PaneId, window_id: WindowId, session_id: SessionId) -> EventData {
    EventData::PaneZoomed {
        pane_id,
        window_id,
        session_id,
        zoomed: false,
    }
}

/// Stage a SplitPane op against `snapshot`. Returns
/// `(new_pane_id, window_id, session_id, events)`. `cwd: None` inherits
/// from the target pane (matches tmux split-window default behavior).
fn stage_split_pane(
    snapshot: &mut SessionGraphSnapshot,
    target_pane: PaneId,
    direction: Direction,
    ratio: f32,
    command: Vec<String>,
    cwd: Option<std::path::PathBuf>,
) -> Result<(PaneId, WindowId, SessionId, Vec<EventData>), GraphError> {
    let target = snapshot
        .panes
        .get(&target_pane)
        .ok_or(GraphError::PaneNotFound(target_pane))?;
    let window_id = target.window_id;
    // Codex review of PR #10: honor a caller-supplied cwd; only inherit from
    // the target pane when no cwd is set on the op.
    let pane_cwd = cwd.unwrap_or_else(|| target.cwd.clone());

    let session_id = snapshot
        .windows
        .get(&window_id)
        .map(|w| w.session_id)
        .ok_or(GraphError::WindowNotFound(window_id))?;

    check_session_capacity(snapshot, session_id, &command, &pane_cwd)?;
    snapshot.version += 1;

    let new_pane = if command.is_empty() {
        Pane::new(window_id, pane_cwd)
    } else {
        Pane::with_command(window_id, pane_cwd, command.clone())
    };
    let new_pane_id = new_pane.id;

    let window = snapshot
        .windows
        .get_mut(&window_id)
        .ok_or(GraphError::WindowNotFound(window_id))?;
    let unzoomed = zoomed_pane(&window.layout);
    let ok = window
        .layout
        .split_pane(target_pane, new_pane_id, direction, ratio);
    if !ok {
        return Err(GraphError::LayoutError("split_pane failed".into()));
    }
    window.active_pane = new_pane_id;
    window.version += 1;

    snapshot.panes.insert(new_pane_id, new_pane);

    let mut events: Vec<EventData> = unzoomed
        .map(|pane_id| unzoom_event(pane_id, window_id, session_id))
        .into_iter()
        .collect();
    events.push(EventData::PaneCreated {
        pane_id: new_pane_id,
        window_id,
        session_id,
        command,
    });
    Ok((new_pane_id, window_id, session_id, events))
}

/// Resolve a SessionRef to a concrete SessionId, looking up backrefs in
/// the running outputs.
fn resolve_session_ref(
    sref: &crate::apply::SessionRef,
    outputs: &[crate::apply::OpOutput],
    op_index: usize,
) -> Result<SessionId, crate::apply::BatchError> {
    use crate::apply::{BatchError, SessionRef};
    match sref {
        SessionRef::Id(id) => Ok(*id),
        SessionRef::BackRef { op_index: ref_op } => {
            let prior = outputs.get(*ref_op).ok_or(BatchError::BackRefOutOfRange {
                op_index,
                ref_op: *ref_op,
                prior: outputs.len(),
            })?;
            prior.session_id.ok_or(BatchError::BackRefWrongType {
                op_index,
                ref_op: *ref_op,
                expected: "session_id",
            })
        }
    }
}

/// Resolve a PaneRef to a concrete PaneId, looking up backrefs in the
/// running outputs.
fn resolve_pane_ref(
    pref: &crate::apply::PaneRef,
    outputs: &[crate::apply::OpOutput],
    op_index: usize,
) -> Result<PaneId, crate::apply::BatchError> {
    use crate::apply::{BatchError, PaneRef};
    match pref {
        PaneRef::Id(id) => Ok(*id),
        PaneRef::BackRef { op_index: ref_op } => {
            let prior = outputs.get(*ref_op).ok_or(BatchError::BackRefOutOfRange {
                op_index,
                ref_op: *ref_op,
                prior: outputs.len(),
            })?;
            prior.pane_id.ok_or(BatchError::BackRefWrongType {
                op_index,
                ref_op: *ref_op,
                expected: "pane_id",
            })
        }
    }
}

/// Run the graph command processing loop (single-writer task).
pub async fn run_graph_loop(
    graph: SessionGraph,
    cmd_rx: mpsc::Receiver<GraphCommand>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    run_graph_loop_durable(graph, cmd_rx, shutdown, None).await;
}

/// Run `close` on the graph, first making its result durable when it is a
/// valid close: tried on a copy, saved as that copy, then committed. One that
/// the graph refuses is never saved; the loop's order is the save order.
async fn durable_close(
    graph: &SessionGraph,
    durability: Option<&Arc<dyn Durability>>,
    close: impl Fn(&SessionGraph) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    if let Some(durability) = durability {
        let (preview, _) = SessionGraph::from_snapshot((*graph.current()).clone(), None);
        close(&preview)?;
        durability
            .close(preview.current())
            .await
            .map_err(GraphError::NotDurable)?;
    }
    close(graph)
}

/// [`run_graph_loop`], with every session, window and pane close made
/// durable by `durability` before it commits. A scratch session is never
/// saved, so its close is not.
pub async fn run_graph_loop_durable(
    graph: SessionGraph,
    mut cmd_rx: mpsc::Receiver<GraphCommand>,
    shutdown: tokio_util::sync::CancellationToken,
    durability: Option<Arc<dyn Durability>>,
) {
    let durability = durability.as_ref();
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(GraphCommand::CreateSession { name, cwd, initial_command, scratch, reply }) => {
                        let _ = reply.send(graph.create_session_flagged(name, cwd, initial_command, scratch));
                    }
                    Some(GraphCommand::DestroySession { id, expected_version, expected_panes, reply }) => {
                        let scratch = graph.current().sessions.get(&id).is_some_and(|s| s.scratch);
                        let durability = durability.filter(|_| !scratch);
                        let out = durable_close(&graph, durability, |g| {
                            if let Some(panes) = &expected_panes {
                                g.panes_are("session", id.to_string(), panes, |p, s| {
                                    s.windows.get(&p.window_id).is_some_and(|w| w.session_id == id)
                                })?;
                            }
                            g.destroy_session(id, expected_version)
                        }).await;
                        let _ = reply.send(out);
                    }
                    Some(GraphCommand::RenameSession { id, new_name, expected_version, reply }) => {
                        let _ = reply.send(graph.rename_session(id, new_name, expected_version));
                    }
                    Some(GraphCommand::CreateWindow { session_id, title, cwd, initial_command, reply }) => {
                        let _ = reply.send(graph.create_window_with_command(session_id, title, cwd, initial_command));
                    }
                    Some(GraphCommand::DestroyWindow { id, expected_version, expected_panes, reply }) => {
                        let out = durable_close(&graph, durability, |g| {
                            if let Some(panes) = &expected_panes {
                                g.panes_are("window", id.to_string(), panes, |p, _| p.window_id == id)?;
                            }
                            g.destroy_window(id, expected_version)
                        }).await;
                        let _ = reply.send(out);
                    }
                    Some(GraphCommand::RenameWindow { id, new_title, expected_version, reply }) => {
                        let _ = reply.send(graph.rename_window(id, new_title, expected_version));
                    }
                    Some(GraphCommand::FocusWindow { id, expected_version, reply }) => {
                        let _ = reply.send(graph.focus_window(id, expected_version));
                    }
                    Some(GraphCommand::ReorderWindow { id, new_index, expected_version, reply }) => {
                        let _ = reply.send(graph.reorder_window(id, new_index, expected_version));
                    }
                    Some(GraphCommand::CreatePane { window_id, cwd, command, reply }) => {
                        let _ = reply.send(graph.create_pane(window_id, cwd, command));
                    }
                    Some(GraphCommand::DestroyPane { id, expected_version, reply }) => {
                        let out = durable_close(&graph, durability, |g| g.destroy_pane(id, expected_version)).await;
                        let _ = reply.send(out);
                    }
                    Some(GraphCommand::SetPaneExitStatus { id, exit_status, reply }) => {
                        let _ = reply.send(graph.set_pane_exit_status(id, exit_status));
                    }
                    Some(GraphCommand::SetSessionTag { id, key, value, reply }) => {
                        let _ = reply.send(graph.set_session_tag(id, key, value));
                    }
                    Some(GraphCommand::SetPaneTag { id, key, value, reply }) => {
                        let _ = reply.send(graph.set_pane_tag(id, key, value));
                    }
                    Some(GraphCommand::SetSessionTheme { id, theme, reply }) => {
                        let _ = reply.send(graph.set_session_theme(id, theme));
                    }
                    Some(GraphCommand::SetPaneTheme { id, theme, reply }) => {
                        let _ = reply.send(graph.set_pane_theme(id, theme));
                    }
                    Some(GraphCommand::SetPaneTitle { id, title, auto, reply }) => {
                        let _ = reply.send(graph.set_pane_title(id, title, auto));
                    }
                    Some(GraphCommand::SetPaneOscTitle { id, title, reply }) => {
                        let _ = reply.send(graph.set_pane_osc_title(id, title));
                    }
                    Some(GraphCommand::SetPaneProgramStatus { id, status, reply }) => {
                        let _ = reply.send(graph.set_pane_program_status(id, status));
                    }
                    Some(GraphCommand::ClaimPanePty { id, incarnation, reply }) => {
                        let _ = reply.send(graph.claim_pane_pty(id, incarnation));
                    }
                    Some(GraphCommand::SetPaneExitStatusOwned { id, exit, incarnation, final_status, reply }) => {
                        let _ = reply.send(graph.set_pane_exit_status_owned(id, exit, incarnation, final_status));
                    }
                    Some(GraphCommand::SplitPane { target_pane, direction, ratio, command, reply }) => {
                        let _ = reply.send(graph.split_pane_with_command(target_pane, direction, ratio, command));
                    }
                    Some(GraphCommand::FocusPane { id, reply }) => {
                        let _ = reply.send(graph.focus_pane(id));
                    }
                    Some(GraphCommand::FocusPaneDirection { window_id, direction, viewport, reply }) => {
                        let _ = reply.send(graph.focus_pane_direction(window_id, direction, viewport));
                    }
                    Some(GraphCommand::ResizePane { id, direction, delta, expected_version, reply }) => {
                        let _ = reply.send(graph.resize_pane(id, direction, delta, expected_version));
                    }
                    Some(GraphCommand::ZoomPane { id, expected_version, reply }) => {
                        let _ = reply.send(graph.zoom_pane(id, expected_version));
                    }
                    Some(GraphCommand::ZoomPaneIfFocused { id, focused, reply }) => {
                        let _ = reply.send(graph.zoom_pane_if_focused(id, focused));
                    }
                    Some(GraphCommand::DestroyPaneAndEmptyParents { id, reply }) => {
                        let out = durable_close(&graph, durability, |g| g.destroy_pane_and_empty_parents(id)).await;
                        let _ = reply.send(out);
                    }
                    Some(GraphCommand::SwapPanes { a, b, expected_version, reply }) => {
                        let _ = reply.send(graph.swap_panes(a, b, expected_version));
                    }
                    Some(GraphCommand::Snapshot { reply }) => {
                        let _ = reply.send(graph.current());
                    }
                    Some(GraphCommand::ApplyBatch { ops, reply }) => {
                        let _ = reply.send(graph.apply_batch(ops));
                    }
                    Some(GraphCommand::Atomically(Transaction(work))) => work(&graph),
                    Some(GraphCommand::Seal { reply }) => {
                        let _ = reply.send(graph.current());
                        info!("Graph sealed: no further mutation is accepted");
                        break;
                    }
                    None => {
                        debug!("All graph command senders dropped, shutting down graph loop");
                        break;
                    }
                }
            }
            _ = shutdown.cancelled() => {
                info!("Graph loop shutting down (cancellation token)");
                break;
            }
        }
    }
}

/// Makes a close durable before it commits: the workspace writer (#329), which
/// must never let a saved workspace bring back what a user closed.
pub trait Durability: Send + Sync {
    /// Make `after` (the graph exactly as a valid close will leave it) durable.
    /// The graph task waits for this, then commits the close; `Err` refuses
    /// it, when nothing durable could be recorded.
    fn close(
        &self,
        after: Arc<SessionGraphSnapshot>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>;
}

/// A cloneable handle for sending commands to the SessionGraph.
#[derive(Clone)]
pub struct GraphHandle {
    cmd_tx: mpsc::Sender<GraphCommand>,
    state: Arc<ArcSwap<SessionGraphSnapshot>>,
}

impl GraphHandle {
    pub fn new(
        cmd_tx: mpsc::Sender<GraphCommand>,
        state: Arc<ArcSwap<SessionGraphSnapshot>>,
    ) -> Self {
        Self { cmd_tx, state }
    }

    /// Read the current snapshot (lock-free, no channel hop).
    pub fn snapshot(&self) -> Arc<SessionGraphSnapshot> {
        self.state.load_full()
    }

    /// Create a session. Initial pane spawns the user's default shell.
    /// Use [`Self::create_session_with_command`] to persist an explicit
    /// command on the initial pane.
    pub async fn create_session(
        &self,
        name: String,
        cwd: std::path::PathBuf,
    ) -> Result<SessionId, GraphError> {
        self.create_session_with_command(name, cwd, Vec::new())
            .await
    }

    /// Create a session and store `command` on the initial pane (codex
    /// P2 #10 followup — parallel fix for the `apply_batch` change so
    /// `Pane.command` is correct regardless of which entrypoint
    /// created the session). When `command` is empty the behavior
    /// matches [`Self::create_session`].
    pub async fn create_session_with_command(
        &self,
        name: String,
        cwd: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<SessionId, GraphError> {
        self.create_session_flagged(name, cwd, command, false).await
    }

    /// Create a lens scratch session: one no saved workspace ever holds.
    pub async fn create_scratch_session(
        &self,
        name: String,
        cwd: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<SessionId, GraphError> {
        self.create_session_flagged(name, cwd, command, true).await
    }

    async fn create_session_flagged(
        &self,
        name: String,
        cwd: std::path::PathBuf,
        command: Vec<String>,
        scratch: bool,
    ) -> Result<SessionId, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::CreateSession {
                name,
                cwd,
                initial_command: command,
                scratch,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    /// Stop the graph taking mutations and return its final state. Every
    /// command already ahead of this one has been applied; every one after it
    /// fails with [`GraphError::Shutdown`]. A daemon seals before it stops its
    /// panes, so what it saves last is the workspace as the user left it.
    pub async fn seal(&self) -> Option<Arc<SessionGraphSnapshot>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::Seal { reply: tx })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn destroy_session(
        &self,
        id: SessionId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        self.destroy_session_exactly(id, expected_version, None)
            .await
    }

    /// [`Self::destroy_session`], refused unless it would end exactly
    /// `expected_panes`, checked in the same step as the close.
    pub async fn destroy_session_exactly(
        &self,
        id: SessionId,
        expected_version: Option<Version>,
        expected_panes: Option<HashSet<PaneId>>,
    ) -> Result<(), GraphError> {
        (async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .send(GraphCommand::DestroySession {
                    id,
                    expected_version,
                    expected_panes,
                    reply: tx,
                })
                .await
                .map_err(|_| GraphError::Shutdown)?;
            rx.await.map_err(|_| GraphError::Shutdown)?
        })
        .await
    }

    pub async fn rename_session(
        &self,
        id: SessionId,
        new_name: String,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::RenameSession {
                id,
                new_name,
                expected_version,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn create_window(
        &self,
        session_id: SessionId,
        title: String,
        cwd: std::path::PathBuf,
    ) -> Result<WindowId, GraphError> {
        self.create_window_with_command(session_id, title, cwd, Vec::new())
            .await
    }

    /// Create a window and persist `command` on its initial pane (issue #125 —
    /// the parallel of [`Self::create_session_with_command`]). When `command`
    /// is empty the behavior matches [`Self::create_window`].
    pub async fn create_window_with_command(
        &self,
        session_id: SessionId,
        title: String,
        cwd: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<WindowId, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::CreateWindow {
                session_id,
                title,
                cwd,
                initial_command: command,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn destroy_window(
        &self,
        id: WindowId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        self.destroy_window_exactly(id, expected_version, None)
            .await
    }

    /// [`Self::destroy_window`], refused unless it would end exactly
    /// `expected_panes`, checked in the same step as the close.
    pub async fn destroy_window_exactly(
        &self,
        id: WindowId,
        expected_version: Option<Version>,
        expected_panes: Option<HashSet<PaneId>>,
    ) -> Result<(), GraphError> {
        (async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .send(GraphCommand::DestroyWindow {
                    id,
                    expected_version,
                    expected_panes,
                    reply: tx,
                })
                .await
                .map_err(|_| GraphError::Shutdown)?;
            rx.await.map_err(|_| GraphError::Shutdown)?
        })
        .await
    }

    pub async fn rename_window(
        &self,
        id: WindowId,
        new_title: String,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::RenameWindow {
                id,
                new_title,
                expected_version,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn focus_window(
        &self,
        id: WindowId,
        expected_version: Option<Version>,
    ) -> Result<Option<WindowId>, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::FocusWindow {
                id,
                expected_version,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn reorder_window(
        &self,
        id: WindowId,
        new_index: usize,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::ReorderWindow {
                id,
                new_index,
                expected_version,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn create_pane(
        &self,
        window_id: WindowId,
        cwd: std::path::PathBuf,
        command: Vec<String>,
    ) -> Result<PaneId, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::CreatePane {
                window_id,
                cwd,
                command,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn destroy_pane(
        &self,
        id: PaneId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        (async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .send(GraphCommand::DestroyPane {
                    id,
                    expected_version,
                    reply: tx,
                })
                .await
                .map_err(|_| GraphError::Shutdown)?;
            rx.await.map_err(|_| GraphError::Shutdown)?
        })
        .await
    }

    pub async fn set_pane_exit_status(
        &self,
        id: PaneId,
        exit_status: i32,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetPaneExitStatus {
                id,
                exit_status,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn set_session_tag(
        &self,
        id: SessionId,
        key: String,
        value: String,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetSessionTag {
                id,
                key,
                value,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn set_pane_tag(
        &self,
        id: PaneId,
        key: String,
        value: String,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetPaneTag {
                id,
                key,
                value,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn set_session_theme(
        &self,
        id: SessionId,
        theme: Option<ThemeRef>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetSessionTheme {
                id,
                theme,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn set_pane_theme(
        &self,
        id: PaneId,
        theme: Option<ThemeRef>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetPaneTheme {
                id,
                theme,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    /// Set or clear the manual title for a pane. `title = None`
    /// clears the manual override; `auto = None` leaves the auto
    /// flag unchanged.
    pub async fn set_pane_title(
        &self,
        id: PaneId,
        title: Option<String>,
        auto: Option<bool>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetPaneTitle {
                id,
                title,
                auto,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    /// Record an OSC 0/2 title update from the running app. The
    /// per-pane PTY task calls this whenever
    /// `VirtualTerminal::title()` changes; the graph fast-paths
    /// no-ops to avoid version churn when bash's PROMPT_COMMAND
    /// re-emits the same OSC 2 every prompt.
    pub async fn set_pane_osc_title(&self, id: PaneId, title: String) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetPaneOscTitle {
                id,
                title,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn claim_pane_pty(&self, id: PaneId, incarnation: u64) -> Result<bool, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::ClaimPanePty {
                id,
                incarnation,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn set_pane_exit_status_owned(
        &self,
        id: PaneId,
        exit: ProgramExit,
        incarnation: u64,
        final_status: Option<PaneStatusUpdate>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetPaneExitStatusOwned {
                id,
                exit,
                incarnation,
                final_status,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn set_pane_program_status(
        &self,
        id: PaneId,
        status: PaneStatusUpdate,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SetPaneProgramStatus {
                id,
                status,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn split_pane(
        &self,
        target_pane: PaneId,
        direction: Direction,
        ratio: f32,
    ) -> Result<PaneId, GraphError> {
        self.split_pane_with_command(target_pane, direction, ratio, Vec::new())
            .await
    }

    /// Split and persist `command` on the new pane (issue #125). When `command`
    /// is empty the behavior matches [`Self::split_pane`].
    pub async fn split_pane_with_command(
        &self,
        target_pane: PaneId,
        direction: Direction,
        ratio: f32,
        command: Vec<String>,
    ) -> Result<PaneId, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SplitPane {
                target_pane,
                direction,
                ratio,
                command,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn focus_pane(&self, id: PaneId) -> Result<Option<PaneId>, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::FocusPane { id, reply: tx })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn focus_pane_direction(
        &self,
        window_id: WindowId,
        direction: NavDirection,
        viewport: Rect,
    ) -> Result<Option<PaneId>, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::FocusPaneDirection {
                window_id,
                direction,
                viewport,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn resize_pane(
        &self,
        id: PaneId,
        direction: Direction,
        delta: f32,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::ResizePane {
                id,
                direction,
                delta,
                expected_version,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    pub async fn zoom_pane(
        &self,
        id: PaneId,
        expected_version: Option<Version>,
    ) -> Result<bool, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::ZoomPane {
                id,
                expected_version,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    /// See [`SessionGraph::zoom_pane_if_focused`].
    pub async fn zoom_pane_if_focused(
        &self,
        id: PaneId,
        focused: PaneId,
    ) -> Result<bool, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::ZoomPaneIfFocused {
                id,
                focused,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    /// See [`SessionGraph::destroy_pane_and_empty_parents`].
    pub async fn destroy_pane_and_empty_parents(&self, id: PaneId) -> Result<(), GraphError> {
        (async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .send(GraphCommand::DestroyPaneAndEmptyParents { id, reply: tx })
                .await
                .map_err(|_| GraphError::Shutdown)?;
            rx.await.map_err(|_| GraphError::Shutdown)?
        })
        .await
    }

    pub async fn swap_panes(
        &self,
        a: PaneId,
        b: PaneId,
        expected_version: Option<Version>,
    ) -> Result<(), GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::SwapPanes {
                a,
                b,
                expected_version,
                reply: tx,
            })
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)?
    }

    /// Runs `f` on the graph task: no other command lands between its reads
    /// and its writes. Each write still commits and publishes on its own.
    pub async fn atomically<R: Send + 'static>(
        &self,
        f: impl FnOnce(&SessionGraph) -> R + Send + 'static,
    ) -> Result<R, GraphError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let work = Transaction(Box::new(move |graph| {
            let _ = tx.send(f(graph));
        }));
        self.cmd_tx
            .send(GraphCommand::Atomically(work))
            .await
            .map_err(|_| GraphError::Shutdown)?;
        rx.await.map_err(|_| GraphError::Shutdown)
    }

    /// Apply a batch of operations atomically through the single-writer task.
    /// Used by `state.apply` RPC.
    pub async fn apply_batch(
        &self,
        ops: Vec<crate::apply::Op>,
    ) -> Result<crate::apply::BatchResult, crate::apply::BatchError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(GraphCommand::ApplyBatch { ops, reply: tx })
            .await
            .map_err(|_| crate::apply::BatchError::OpFailed {
                op_index: 0,
                source: GraphError::Shutdown,
            })?;
        rx.await.map_err(|_| crate::apply::BatchError::OpFailed {
            op_index: 0,
            source: GraphError::Shutdown,
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn home() -> PathBuf {
        PathBuf::from("/home/test")
    }

    /// Records what it is asked to make durable, and what the live graph held
    /// at that moment.
    #[derive(Default)]
    struct Recorder {
        live: std::sync::Mutex<Option<Arc<ArcSwap<SessionGraphSnapshot>>>>,
        seen: std::sync::Mutex<Vec<(usize, usize)>>,
    }

    impl Durability for Recorder {
        fn close(
            &self,
            after: Arc<SessionGraphSnapshot>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>
        {
            let live = self
                .live
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .load()
                .sessions
                .len();
            self.seen.lock().unwrap().push((after.sessions.len(), live));
            Box::pin(async { Ok(()) })
        }
    }

    /// A close is made durable as the graph will be after it, before it
    /// commits; a close the graph refuses is never made durable at all.
    #[tokio::test]
    async fn a_close_is_durable_before_it_commits_and_only_if_valid() {
        let (graph, state) = SessionGraph::new();
        let a = graph.create_session("a".into(), home()).expect("create");
        graph.create_session("b".into(), home()).expect("create");
        let recorder = Arc::new(Recorder::default());
        *recorder.live.lock().unwrap() = Some(state.clone());
        let (tx, rx) = mpsc::channel(4);
        let stop = tokio_util::sync::CancellationToken::new();
        let durability: Arc<dyn Durability> = recorder.clone();
        tokio::spawn(run_graph_loop_durable(
            graph,
            rx,
            stop.clone(),
            Some(durability),
        ));
        let handle = GraphHandle::new(tx, state);

        let stale = handle.snapshot().sessions[&a].version + 1;
        assert!(handle.destroy_session(a, Some(stale)).await.is_err());
        assert!(
            recorder.seen.lock().unwrap().is_empty(),
            "a refused close was saved"
        );

        handle.destroy_session(a, None).await.unwrap();
        // Saved as one session, while the graph still held two.
        assert_eq!(*recorder.seen.lock().unwrap(), [(1, 2)]);
        assert_eq!(handle.snapshot().sessions.len(), 1);
        stop.cancel();
    }

    #[test]
    fn test_create_session() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[&sid].name, "work");
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.panes.len(), 1);
    }

    /// A retire asked for while sessions remain waits for them, through any
    /// number of creates, and lands in the very step that ends the last one.
    #[test]
    fn a_pending_retire_lands_with_the_last_session() {
        let (graph, state) = SessionGraph::new();
        let a = graph.create_session("a".into(), home()).unwrap();
        assert_eq!(graph.retire_when_empty(), Err(1));
        assert!(state.load().retire_pending && !state.load().retired);
        let b = graph
            .create_session("b".into(), home())
            .expect("still serving");
        graph.destroy_session(a, None).unwrap();
        assert!(!state.load().retired, "one session still runs");
        graph.destroy_session(b, None).unwrap();
        assert!(state.load().retired);
        assert!(matches!(
            graph.create_session("late".into(), home()),
            Err(GraphError::Retired)
        ));
        let (idle, idle_state) = SessionGraph::new();
        assert_eq!(idle.retire_when_empty(), Ok(()));
        assert!(idle_state.load().retired && !idle_state.load().retire_pending);
    }

    /// A retired graph takes no session, by either path; one that holds a
    /// session is not retired.
    #[test]
    fn a_retired_graph_refuses_every_new_session() {
        use crate::apply::{BatchError, Op};
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        assert_eq!(graph.retire_if_empty(), Err(1));
        graph.destroy_session(sid, None).unwrap();
        assert_eq!(graph.retire_if_empty(), Ok(()));
        assert_eq!(graph.retire_if_empty(), Ok(()), "retiring is idempotent");

        let created = graph.create_session("late".into(), home());
        assert!(
            matches!(created, Err(GraphError::Retired)),
            "session.create after retiring: {created:?}"
        );
        let applied = graph.apply_batch(vec![Op::CreateSession {
            name: Some("late".into()),
            cwd: home(),
            initial_command: vec![],
            initial_window_title: None,
        }]);
        assert!(
            matches!(
                applied,
                Err(BatchError::OpFailed {
                    source: GraphError::Retired,
                    ..
                })
            ),
            "state.apply after retiring: {applied:?}"
        );
        assert!(graph.current().sessions.is_empty());
    }

    /// A daemon told to stop adds no pane to a session it already holds, by
    /// any path: the stop's confirm listed every pane that ends.
    #[test]
    fn a_stopping_graph_adds_no_window_or_pane() {
        use crate::apply::{BatchError, Op, PaneRef, SessionRef};
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let snap = graph.current();
        let wid = snap.sessions[&sid].windows[0];
        let pid = *snap.panes.keys().next().unwrap();
        graph.refuse_new_sessions();

        let refused = |r: Result<(), GraphError>, what: &str| {
            assert!(matches!(r, Err(GraphError::Retired)), "{what}: {r:?}");
        };
        refused(
            graph.create_window(sid, "w".into(), home()).map(drop),
            "window.create",
        );
        refused(
            graph.create_pane(wid, home(), vec![]).map(drop),
            "pane.create",
        );
        refused(
            graph.split_pane(pid, Direction::Horizontal, 0.5).map(drop),
            "pane.split",
        );
        for op in [
            Op::SplitPane {
                target: PaneRef::Id(pid),
                direction: Direction::Horizontal,
                ratio: 0.5,
                command: vec![],
                cwd: None,
            },
            Op::CreateWindow {
                session: SessionRef::Id(sid),
                title: "w".into(),
                cwd: None,
                initial_command: vec![],
            },
        ] {
            let applied = graph.apply_batch(vec![op]);
            assert!(
                matches!(
                    applied,
                    Err(BatchError::OpFailed {
                        source: GraphError::Retired,
                        ..
                    })
                ),
                "state.apply: {applied:?}"
            );
        }
        assert_eq!(graph.current().panes.len(), 1);
    }

    #[test]
    fn test_duplicate_session_name_rejected() {
        let (graph, _state) = SessionGraph::new();
        graph.create_session("work".into(), home()).unwrap();
        let err = graph.create_session("work".into(), home()).unwrap_err();
        assert!(matches!(err, GraphError::SessionNameExists(name) if name == "work"));
    }

    #[test]
    fn test_create_session_with_command_persists_to_pane() {
        // Codex P2 #10 followup — before this fix the session.create
        // path stored an empty `Pane.command` regardless of what the
        // PTY actually spawned, so `shux new --cmd vim` produced a
        // pane whose auto-title derived from cwd instead of "vim".
        let (graph, state) = SessionGraph::new();
        let sid = graph
            .create_session_with_command("work".into(), home(), vec!["vim".into(), "foo.rs".into()])
            .unwrap();
        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;
        let pane = &snap.panes[&pid];
        assert_eq!(pane.command, vec!["vim".to_string(), "foo.rs".to_string()]);
        // Auto-title derives from the first arg's basename, so the
        // displayed title is now "vim" instead of the cwd basename.
        assert_eq!(pane.title, "vim");
    }

    #[tokio::test]
    async fn test_create_session_pane_created_event_carries_command() {
        // PaneCreated event fired during session.create must reflect
        // the actual command, not Vec::new(). Subscribers using
        // events.watch to track agent panes rely on this.
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus));
        graph
            .create_session_with_command("work".into(), home(), vec!["bash".into()])
            .unwrap();
        // Drain SessionCreated + WindowCreated, find PaneCreated.
        for _ in 0..6 {
            let next = tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
                .await
                .expect("event should arrive")
                .expect("bus not closed");
            if let crate::bus::SubscriptionEvent::Event(e) = next
                && let EventData::PaneCreated { command, .. } = &e.data
            {
                assert_eq!(command, &vec!["bash".to_string()]);
                return;
            }
        }
        panic!("PaneCreated event with non-empty command never arrived");
    }

    #[test]
    fn test_destroy_session_removes_all_entities() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        graph.destroy_session(sid, None).unwrap();

        let snap = state.load();
        assert!(snap.sessions.is_empty());
        assert!(snap.windows.is_empty());
        assert!(snap.panes.is_empty());
    }

    #[test]
    fn test_destroy_nonexistent_session() {
        let (graph, _state) = SessionGraph::new();
        let err = graph.destroy_session(SessionId::new(), None).unwrap_err();
        assert!(matches!(err, GraphError::SessionNotFound(_)));
    }

    #[test]
    fn test_version_conflict() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let err = graph.destroy_session(sid, Some(999)).unwrap_err();
        assert!(matches!(err, GraphError::VersionConflict { .. }));
    }

    #[test]
    fn test_rename_session() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("old".into(), home()).unwrap();

        graph.rename_session(sid, "new".into(), None).unwrap();

        let snap = state.load();
        assert_eq!(snap.sessions[&sid].name, "new");
    }

    #[test]
    fn test_rename_to_existing_name_rejected() {
        let (graph, _state) = SessionGraph::new();
        let sid1 = graph.create_session("alpha".into(), home()).unwrap();
        let _sid2 = graph.create_session("beta".into(), home()).unwrap();

        let err = graph.rename_session(sid1, "beta".into(), None).unwrap_err();
        assert!(matches!(err, GraphError::SessionNameExists(_)));
    }

    #[test]
    fn test_create_window() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let wid = graph.create_window(sid, "editor".into(), home()).unwrap();

        let snap = state.load();
        assert_eq!(snap.sessions[&sid].windows.len(), 2);
        assert_eq!(snap.windows[&wid].title, "editor");
        let panes: Vec<_> = snap.panes.values().filter(|p| p.window_id == wid).collect();
        assert_eq!(panes.len(), 1);
    }

    // ── issue #125: a window's / split's command must be recorded ──────
    //
    // `window.create --cmd` and `pane.split {command}` exec'd the command and
    // recorded nothing, so `pane list` showed a blank column and the pane's
    // auto-title fell back to the cwd basename.

    #[test]
    fn create_window_with_command_persists_it_on_the_initial_pane() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let wid = graph
            .create_window_with_command(
                sid,
                "dev".into(),
                home(),
                vec!["/bin/sh".into(), "-c".into(), "npm run dev".into()],
            )
            .unwrap();

        let snap = state.load();
        let pid = snap.windows[&wid].active_pane;
        assert_eq!(
            snap.panes[&pid].command,
            vec!["/bin/sh".to_string(), "-c".into(), "npm run dev".into()]
        );
        // …and the title names the program, not the shell.
        assert_eq!(snap.panes[&pid].title, "npm");
    }

    #[test]
    fn create_window_without_a_command_is_unchanged() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph
            .create_window_with_command(sid, "plain".into(), home(), Vec::new())
            .unwrap();
        let snap = state.load();
        let pid = snap.windows[&wid].active_pane;
        assert!(snap.panes[&pid].command.is_empty());
    }

    #[test]
    fn split_pane_with_command_persists_it_on_the_new_pane() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let target = state.load().windows[&wid].active_pane;

        let new_pane = graph
            .split_pane_with_command(
                target,
                Direction::Vertical,
                0.5,
                vec!["htop".into(), "-d".into(), "10".into()],
            )
            .unwrap();

        let snap = state.load();
        assert_eq!(
            snap.panes[&new_pane].command,
            vec!["htop".to_string(), "-d".into(), "10".into()]
        );
        assert_eq!(snap.panes[&new_pane].title, "htop");
        // The pane it split from is untouched.
        assert!(snap.panes[&target].command.is_empty());
    }

    #[tokio::test]
    async fn create_window_pane_created_event_carries_the_command() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus));
        let sid = graph.create_session("work".into(), home()).unwrap();
        graph
            .create_window_with_command(sid, "dev".into(), home(), vec!["lazygit".into()])
            .unwrap();

        for _ in 0..8 {
            let next = tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
                .await
                .expect("event should arrive")
                .expect("bus not closed");
            if let crate::bus::SubscriptionEvent::Event(e) = next
                && let EventData::PaneCreated { command, .. } = &e.data
                && !command.is_empty()
            {
                assert_eq!(command, &vec!["lazygit".to_string()]);
                return;
            }
        }
        panic!("PaneCreated from create_window never carried the command");
    }

    #[tokio::test]
    async fn split_pane_pane_created_event_carries_the_command() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let target = state.load().windows[&wid].active_pane;
        graph
            .split_pane_with_command(target, Direction::Vertical, 0.5, vec!["btop".into()])
            .unwrap();

        for _ in 0..8 {
            let next = tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv())
                .await
                .expect("event should arrive")
                .expect("bus not closed");
            if let crate::bus::SubscriptionEvent::Event(e) = next
                && let EventData::PaneCreated { command, .. } = &e.data
                && !command.is_empty()
            {
                assert_eq!(command, &vec!["btop".to_string()]);
                return;
            }
        }
        panic!("PaneCreated from split_pane never carried the command");
    }

    #[test]
    fn test_destroy_last_window_rejected() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];

        let err = graph.destroy_window(wid, None).unwrap_err();
        assert!(matches!(err, GraphError::LastWindow));
    }

    #[test]
    fn test_destroy_window_cascades_panes() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph.create_window(sid, "editor".into(), home()).unwrap();

        let _pid = graph.create_pane(wid, home(), vec![]).unwrap();

        let snap = state.load();
        let pane_count_before = snap.panes.values().filter(|p| p.window_id == wid).count();
        assert_eq!(pane_count_before, 2);

        graph.destroy_window(wid, None).unwrap();

        let snap = state.load();
        let pane_count_after = snap.panes.values().filter(|p| p.window_id == wid).count();
        assert_eq!(pane_count_after, 0);
        assert!(!snap.windows.contains_key(&wid));
    }

    #[test]
    fn test_create_pane() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];

        let pid = graph.create_pane(wid, home(), vec!["vim".into()]).unwrap();

        let snap = state.load();
        assert_eq!(snap.panes[&pid].command, vec!["vim"]);
        assert_eq!(snap.panes[&pid].window_id, wid);
    }

    #[test]
    fn zoom_pane_if_focused_checks_focus_and_never_unzooms() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let a = state.load().windows[&wid].active_pane;
        assert!(
            !graph.zoom_pane_if_focused(a, a).unwrap(),
            "a lone pane zoomed"
        );
        let b = graph.split_pane(a, Direction::Vertical, 0.5).unwrap();
        let zoomed = || {
            state.load().windows[&wid]
                .layout
                .zoom
                .as_ref()
                .map(|z| z.zoomed_pane)
        };

        assert!(
            !graph.zoom_pane_if_focused(a, a).unwrap(),
            "zoomed with focus elsewhere"
        );
        assert_eq!(zoomed(), None);
        assert!(graph.zoom_pane_if_focused(a, b).unwrap());
        assert_eq!(zoomed(), Some(a));
        assert!(!graph.zoom_pane_if_focused(a, b).unwrap(), "toggled off");
        assert_eq!(zoomed(), Some(a));
    }

    #[test]
    fn destroy_pane_and_empty_parents_takes_only_what_it_empties() {
        let (graph, state) = SessionGraph::new();
        let keep = graph.create_session("keep".into(), home()).unwrap();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let w1 = state.load().sessions[&sid].windows[0];
        let a = state.load().windows[&w1].active_pane;
        let b = graph.split_pane(a, Direction::Vertical, 0.5).unwrap();
        let w2 = graph.create_window(sid, "second".into(), home()).unwrap();
        let c = state.load().windows[&w2].active_pane;

        graph.destroy_pane_and_empty_parents(b).unwrap();
        let snap = state.load();
        assert!(!snap.panes.contains_key(&b));
        assert!(
            snap.windows.contains_key(&w1),
            "a window with panes left went"
        );

        graph.destroy_pane_and_empty_parents(a).unwrap();
        let snap = state.load();
        assert!(!snap.windows.contains_key(&w1));
        assert!(
            snap.sessions.contains_key(&sid),
            "a session with windows left went"
        );

        graph.destroy_pane_and_empty_parents(c).unwrap();
        let snap = state.load();
        assert!(!snap.sessions.contains_key(&sid));
        assert!(snap.sessions.contains_key(&keep));
    }

    #[test]
    fn test_destroy_last_pane_rejected() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;

        let err = graph.destroy_pane(pid, None).unwrap_err();
        assert!(matches!(err, GraphError::LastPane));
    }

    /// Mirrors the tmux-style cascade the attach handler performs on
    /// Ctrl+Space x: pane → window → session. The graph keeps its strict
    /// LastPane / LastWindow rejections for programmatic clients, but
    /// the human-interactive kill-pane action chains through them. This
    /// test pins the underlying invariants the cascade relies on:
    /// destroy_pane returns LastPane on the only pane, destroy_window
    /// returns LastWindow on the only window, destroy_session always
    /// succeeds and removes everything.
    ///
    /// Without this test, a future change that (say) made destroy_pane
    /// return a different error on the last pane would silently break
    /// the attach handler's `Err(LastPane) → fall through` match arm
    /// and reintroduce the original silent-no-op bug.
    #[test]
    fn test_kill_pane_cascade_invariants() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;
        drop(snap);

        // Step 1: pane.destroy on the only pane in the window rejects.
        let err = graph.destroy_pane(pid, None).unwrap_err();
        assert!(
            matches!(err, GraphError::LastPane),
            "first cascade step must yield LastPane, got {err:?}"
        );

        // Step 2: window.destroy on the only window in the session rejects.
        let err = graph.destroy_window(wid, None).unwrap_err();
        assert!(
            matches!(err, GraphError::LastWindow),
            "second cascade step must yield LastWindow, got {err:?}"
        );

        // Step 3: session.destroy always succeeds and removes the
        // whole subtree.
        graph.destroy_session(sid, None).unwrap();
        let snap = state.load();
        assert!(!snap.sessions.contains_key(&sid), "session should be gone");
        assert!(!snap.windows.contains_key(&wid), "window cascade missed");
        assert!(!snap.panes.contains_key(&pid), "pane cascade missed");
    }

    /// Cascade with a window that has multiple panes: pane.destroy
    /// succeeds (no cascade needed). Pins the first-arm-success path
    /// of the attach handler's match.
    #[test]
    fn test_kill_pane_multi_pane_window_no_cascade() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid_a = snap.windows[&wid].active_pane;
        drop(snap);
        let pid_b = graph.create_pane(wid, home(), vec![]).unwrap();

        graph.destroy_pane(pid_a, None).unwrap();

        let snap = state.load();
        assert!(snap.sessions.contains_key(&sid), "session must stay");
        assert!(snap.windows.contains_key(&wid), "window must stay");
        assert!(
            !snap.panes.contains_key(&pid_a),
            "killed pane should be gone"
        );
        assert!(snap.panes.contains_key(&pid_b), "sibling pane must stay");
    }

    /// Cascade with a session that has multiple windows: pane.destroy
    /// rejects (LastPane on this window), then window.destroy succeeds
    /// (other windows exist). Pins the middle-arm-success path.
    #[test]
    fn test_kill_pane_last_in_window_cascades_to_window_only() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let snap = state.load();
        let wid_a = snap.sessions[&sid].windows[0];
        let pid_a = snap.windows[&wid_a].active_pane;
        drop(snap);
        let wid_b = graph.create_window(sid, "scratch".into(), home()).unwrap();

        let err = graph.destroy_pane(pid_a, None).unwrap_err();
        assert!(matches!(err, GraphError::LastPane));
        graph.destroy_window(wid_a, None).unwrap();

        let snap = state.load();
        assert!(snap.sessions.contains_key(&sid), "session must stay");
        assert!(!snap.windows.contains_key(&wid_a), "killed window gone");
        assert!(snap.windows.contains_key(&wid_b), "sibling window stays");
        assert!(!snap.panes.contains_key(&pid_a), "pane gone with window");
    }

    #[test]
    fn test_pane_exit_status() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;

        assert!(snap.panes[&pid].is_alive());

        graph.set_pane_exit_status(pid, 0).unwrap();

        let snap = state.load();
        assert!(!snap.panes[&pid].is_alive());
        assert_eq!(snap.panes[&pid].exit_status, Some(0));
    }

    #[test]
    fn test_tags() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        graph
            .set_session_tag(sid, "project".into(), "shux".into())
            .unwrap();

        let snap = state.load();
        assert_eq!(
            snap.sessions[&sid].tags.get("project"),
            Some(&"shux".to_string())
        );
    }

    #[test]
    fn test_pane_tag() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;

        graph
            .set_pane_tag(pid, "role".into(), "editor".into())
            .unwrap();

        let snap = state.load();
        assert_eq!(
            snap.panes[&pid].tags.get("role"),
            Some(&"editor".to_string())
        );
    }

    #[test]
    fn test_pane_theme() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;

        graph
            .set_pane_theme(pid, Some("catppuccin-mocha".into()))
            .unwrap();

        let snap = state.load();
        assert_eq!(snap.panes[&pid].theme, Some("catppuccin-mocha".into()));

        graph.set_pane_theme(pid, None).unwrap();

        let snap = state.load();
        assert_eq!(snap.panes[&pid].theme, None);
    }

    #[test]
    fn test_session_theme() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        graph
            .set_session_theme(sid, Some("dracula".into()))
            .unwrap();

        let snap = state.load();
        assert_eq!(snap.sessions[&sid].theme, Some("dracula".into()));
    }

    #[test]
    fn test_version_increments() {
        let (graph, state) = SessionGraph::new();

        let v0 = state.load().version;
        let _sid = graph.create_session("work".into(), home()).unwrap();
        let v1 = state.load().version;

        assert!(v1 > v0, "Global version should increment on mutation");
    }

    #[test]
    fn test_snapshot_is_independent() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap1 = state.load_full();

        graph.rename_session(sid, "renamed".into(), None).unwrap();

        assert_eq!(snap1.sessions[&sid].name, "work");

        let snap2 = state.load_full();
        assert_eq!(snap2.sessions[&sid].name, "renamed");
    }

    #[test]
    fn test_find_session_by_name() {
        let (graph, state) = SessionGraph::new();
        graph.create_session("alpha".into(), home()).unwrap();
        graph.create_session("beta".into(), home()).unwrap();

        let snap = state.load();
        let found = snap.find_session_by_name("beta");
        assert!(found.is_some());
        assert_eq!(found.unwrap().name, "beta");

        assert!(snap.find_session_by_name("gamma").is_none());
    }

    #[test]
    fn test_session_windows_ordered() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let w2 = graph.create_window(sid, "second".into(), home()).unwrap();
        let w3 = graph.create_window(sid, "third".into(), home()).unwrap();

        let snap = state.load();
        let windows = snap.session_windows(&sid);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[1].id, w2);
        assert_eq!(windows[2].id, w3);
    }

    #[test]
    fn test_destroy_active_window_switches() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let w2 = graph.create_window(sid, "second".into(), home()).unwrap();

        graph.destroy_window(w2, None).unwrap();

        let snap = state.load();
        assert_eq!(snap.sessions[&sid].windows.len(), 1);
    }

    #[tokio::test]
    async fn test_graph_handle_create_session() {
        let (graph, state) = SessionGraph::new();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let token = tokio_util::sync::CancellationToken::new();

        let token_clone = token.clone();
        let handle = tokio::spawn(async move {
            run_graph_loop(graph, cmd_rx, token_clone).await;
        });

        let gh = GraphHandle::new(cmd_tx, state.clone());
        let sid = gh.create_session("test".into(), home()).await.unwrap();

        let snap = gh.snapshot();
        assert_eq!(snap.sessions[&sid].name, "test");

        token.cancel();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_graph_handle_full_lifecycle() {
        let (graph, state) = SessionGraph::new();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let token = tokio_util::sync::CancellationToken::new();

        let token_clone = token.clone();
        let handle = tokio::spawn(async move {
            run_graph_loop(graph, cmd_rx, token_clone).await;
        });

        let gh = GraphHandle::new(cmd_tx, state);

        let sid = gh.create_session("test".into(), home()).await.unwrap();
        let wid = gh.create_window(sid, "win2".into(), home()).await.unwrap();
        let pid = gh
            .create_pane(wid, home(), vec!["bash".into()])
            .await
            .unwrap();

        let snap = gh.snapshot();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.windows.len(), 2);
        assert!(snap.panes.len() >= 3);
        assert_eq!(snap.panes[&pid].command, vec!["bash"]);

        gh.destroy_session(sid, None).await.unwrap();
        let snap = gh.snapshot();
        assert!(snap.sessions.is_empty());

        token.cancel();
        handle.await.unwrap();
    }

    #[test]
    fn test_validate_session_name_empty() {
        let (graph, _state) = SessionGraph::new();
        let err = graph.create_session("".into(), home()).unwrap_err();
        assert!(matches!(err, GraphError::EmptySessionName));
    }

    #[test]
    fn test_validate_session_name_too_long() {
        let (graph, _state) = SessionGraph::new();
        let long_name = "a".repeat(129);
        let err = graph.create_session(long_name, home()).unwrap_err();
        assert!(matches!(err, GraphError::SessionNameTooLong(_)));
    }

    #[test]
    fn test_validate_session_name_invalid_chars() {
        let (graph, _state) = SessionGraph::new();
        let err = graph.create_session("bad name".into(), home()).unwrap_err();
        assert!(matches!(err, GraphError::InvalidSessionName(_)));
    }

    #[test]
    fn test_validate_session_name_valid() {
        let (graph, _state) = SessionGraph::new();
        // These should all succeed
        graph.create_session("alpha".into(), home()).unwrap();
        graph.create_session("my-session".into(), home()).unwrap();
        graph.create_session("test_123".into(), home()).unwrap();
        graph.create_session("v1.0.0".into(), home()).unwrap();
    }

    #[test]
    fn test_validate_rename_name() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("valid".into(), home()).unwrap();

        // Empty name
        let err = graph.rename_session(sid, "".into(), None).unwrap_err();
        assert!(matches!(err, GraphError::EmptySessionName));

        // Spaces
        let err = graph
            .rename_session(sid, "bad name".into(), None)
            .unwrap_err();
        assert!(matches!(err, GraphError::InvalidSessionName(_)));

        // Valid rename
        graph.rename_session(sid, "good-name".into(), None).unwrap();
    }

    #[test]
    fn test_rename_window() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph.create_window(sid, "old".into(), home()).unwrap();

        graph.rename_window(wid, "new-title".into(), None).unwrap();

        let snap = state.load();
        assert_eq!(snap.windows[&wid].title, "new-title");
    }

    #[test]
    fn test_rename_window_conflict() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        // Get default window
        let snap = state.load();
        let default_wid = snap.sessions[&sid].windows[0];

        let wid2 = graph.create_window(sid, "second".into(), home()).unwrap();

        // Rename second window to conflict with default
        let default_title = state.load().windows[&default_wid].title.clone();
        let err = graph.rename_window(wid2, default_title, None).unwrap_err();
        assert!(matches!(err, GraphError::WindowNameConflict(_)));
    }

    #[test]
    fn test_rename_window_empty_name() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];

        let err = graph.rename_window(wid, "".into(), None).unwrap_err();
        assert!(matches!(err, GraphError::EmptyWindowName));
    }

    // ── issue #104: window titles must go through the shared sanitizer ──

    /// A hostile title the operator would otherwise see executed.
    const OSC_PAYLOAD: &str = "\u{1b}]0;PWNED\u{7}deploy";
    /// What `sanitize_title` leaves of it: the control bytes are gone, the
    /// printable OSC syntax is inert text.
    const OSC_SANITIZED: &str = "]0;PWNEDdeploy";

    fn assert_inert(label: &str, s: &str) {
        assert!(
            !s.chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
            "{label} carries a hostile character: {s:?}"
        );
    }

    #[test]
    fn test_create_window_sanitizes_title() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph
            .create_window(sid, OSC_PAYLOAD.into(), home())
            .unwrap();
        let snap = state.load();
        assert_eq!(snap.windows[&wid].title, OSC_SANITIZED);
        assert_inert("create_window stored title", &snap.windows[&wid].title);
    }

    #[test]
    fn test_create_window_rejects_control_only_title() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        // Sanitizes to "" — must be rejected, not stored as garbage.
        let err = graph
            .create_window(sid, "\u{1b}\u{7}".into(), home())
            .unwrap_err();
        assert!(matches!(err, GraphError::EmptyWindowName), "{err:?}");
    }

    #[test]
    fn test_create_window_rejects_empty_title() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let err = graph.create_window(sid, String::new(), home()).unwrap_err();
        assert!(matches!(err, GraphError::EmptyWindowName), "{err:?}");
    }

    /// Drain up to `n` published events into their JSON payloads. Events are
    /// what `events.watch` ships to every subscriber — a hostile title has to
    /// be inert there too, not just in the stored graph.
    async fn drain_event_json(
        sub: &mut crate::bus::Subscription,
        n: usize,
    ) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for _ in 0..n {
            match tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv()).await {
                Ok(Some(crate::bus::SubscriptionEvent::Event(e))) => {
                    out.push(serde_json::to_value(&e).expect("event serializes"));
                }
                _ => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn test_window_events_carry_sanitized_titles() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus.clone()));

        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph
            .create_window(sid, OSC_PAYLOAD.into(), home())
            .unwrap();
        graph
            .rename_window(wid, "\u{1b}]0;RENAMED\u{7}build".into(), None)
            .unwrap();

        let events = drain_event_json(&mut sub, 16).await;
        // `create_session` fires a WindowCreated for its own default window
        // too — select ours by id.
        let wid_s = wid.to_string();
        let created: Vec<_> = events
            .iter()
            .filter(|e| {
                e["data"]["type"] == "WindowCreated" && e["data"]["data"]["window_id"] == wid_s
            })
            .collect();
        let renamed: Vec<_> = events
            .iter()
            .filter(|e| e["data"]["type"] == "WindowRenamed")
            .collect();
        assert_eq!(created.len(), 1, "events: {events:#?}");
        assert_eq!(renamed.len(), 1, "events: {events:#?}");
        assert_eq!(created[0]["data"]["data"]["title"], OSC_SANITIZED);
        assert_eq!(renamed[0]["data"]["data"]["old_title"], OSC_SANITIZED);
        assert_eq!(renamed[0]["data"]["data"]["new_title"], "]0;RENAMEDbuild");

        for e in &events {
            assert_inert("published event payload", &e.to_string());
        }
    }

    #[test]
    fn test_rename_window_sanitizes_title() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph.create_window(sid, "old".into(), home()).unwrap();
        graph.rename_window(wid, OSC_PAYLOAD.into(), None).unwrap();
        let snap = state.load();
        assert_eq!(snap.windows[&wid].title, OSC_SANITIZED);
        assert_inert("rename_window stored title", &snap.windows[&wid].title);
    }

    /// The ordering the issue calls out: strip FIRST, then run the existing
    /// empty check. Checking emptiness on the raw string lets a title made
    /// entirely of control bytes through as "non-empty".
    #[test]
    fn test_rename_window_rejects_title_that_sanitizes_to_empty() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph.create_window(sid, "keepme".into(), home()).unwrap();

        for hostile in ["\u{1b}\u{7}", "\u{9b}", "\u{202e}\u{2028}", "   \t  "] {
            let err = graph.rename_window(wid, hostile.into(), None).unwrap_err();
            assert!(
                matches!(err, GraphError::EmptyWindowName),
                "{hostile:?} → {err:?}"
            );
        }
        assert_eq!(
            state.load().windows[&wid].title,
            "keepme",
            "a rejected rename must not mutate the window"
        );
    }

    /// Conflict detection has to compare the value that will actually be
    /// stored, or two windows end up with the same displayed title.
    #[test]
    fn test_rename_window_conflict_uses_sanitized_title() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        graph.create_window(sid, "deploy".into(), home()).unwrap();
        let w2 = graph.create_window(sid, "other".into(), home()).unwrap();

        // "\u{1b}deploy" sanitizes to "deploy", which is taken.
        let err = graph
            .rename_window(w2, "\u{1b}deploy".into(), None)
            .unwrap_err();
        assert!(matches!(err, GraphError::WindowNameConflict(_)), "{err:?}");
    }

    #[test]
    fn test_apply_batch_create_window_sanitizes_title() {
        use crate::apply::{Op, SessionRef};
        let (graph, state) = SessionGraph::new();
        let res = graph
            .apply_batch(vec![
                Op::CreateSession {
                    name: Some("tpl".into()),
                    cwd: home(),
                    initial_command: vec![],
                    initial_window_title: Some(OSC_PAYLOAD.into()),
                },
                Op::CreateWindow {
                    session: SessionRef::BackRef { op_index: 0 },
                    title: "\u{1b}]0;SECOND\u{7}build".into(),
                    cwd: Some(home()),
                    initial_command: vec![],
                },
            ])
            .unwrap();
        assert_eq!(res.outputs.len(), 2);

        let snap = state.load();
        let mut titles: Vec<_> = snap.windows.values().map(|w| w.title.clone()).collect();
        titles.sort();
        assert_eq!(titles, vec!["]0;PWNEDdeploy", "]0;SECONDbuild"]);
        for t in &titles {
            assert_inert("apply_batch stored title", t);
        }
    }

    #[test]
    fn test_apply_batch_rejects_window_title_that_sanitizes_to_empty() {
        use crate::apply::{Op, SessionRef};
        let (graph, state) = SessionGraph::new();

        let err = graph
            .apply_batch(vec![Op::CreateSession {
                name: Some("tpl".into()),
                cwd: home(),
                initial_command: vec![],
                initial_window_title: Some("\u{1b}\u{7}".into()),
            }])
            .unwrap_err();
        assert!(format!("{err}").contains("window name is empty"), "{err}");

        let err = graph
            .apply_batch(vec![
                Op::CreateSession {
                    name: Some("tpl2".into()),
                    cwd: home(),
                    initial_command: vec![],
                    initial_window_title: None,
                },
                Op::CreateWindow {
                    session: SessionRef::BackRef { op_index: 0 },
                    title: "\u{9b}".into(),
                    cwd: Some(home()),
                    initial_command: vec![],
                },
            ])
            .unwrap_err();
        assert!(format!("{err}").contains("window name is empty"), "{err}");

        // Batches are atomic — neither partial session may survive.
        assert!(
            state.load().sessions.is_empty(),
            "batch was not rolled back"
        );
    }

    /// A window title is a **lookup key** (`window.ensure` is idempotent
    /// by name, `-w <name>` selects by it), so it must never be silently
    /// truncated: two distinct requested names that differ only past the
    /// cut would collapse onto one stored value, and `ensure` would hand
    /// back the wrong window. Distinct long titles stay distinct.
    #[test]
    fn test_long_window_titles_stay_distinct() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let alpha = format!("{}-alpha", "A".repeat(100));
        let beta = format!("{}-beta", "A".repeat(100));

        let w1 = graph.create_window(sid, alpha.clone(), home()).unwrap();
        let w2 = graph.create_window(sid, beta.clone(), home()).unwrap();
        assert_ne!(w1, w2);

        let snap = state.load();
        assert_eq!(snap.windows[&w1].title, alpha);
        assert_eq!(snap.windows[&w2].title, beta);
        // …and each name resolves to its own window.
        assert_eq!(
            snap.find_window_by_name(&sid, &alpha).map(|w| w.id),
            Some(w1)
        );
        assert_eq!(
            snap.find_window_by_name(&sid, &beta).map(|w| w.id),
            Some(w2)
        );
    }

    /// Bounded by rejection rather than by truncation. Loud beats silent
    /// when the value is a lookup key.
    #[test]
    fn test_window_title_over_the_bound_is_rejected() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let max = SessionGraph::MAX_WINDOW_TITLE_CHARS;

        // Exactly at the bound is fine.
        graph.create_window(sid, "o".repeat(max), home()).unwrap();
        // One over is not.
        let err = graph
            .create_window(sid, "o".repeat(max + 1), home())
            .unwrap_err();
        assert!(matches!(err, GraphError::WindowNameTooLong(_)), "{err:?}");
        // The rejection message escapes any payload it quotes.
        let err = graph
            .create_window(sid, format!("\u{1b}{}", "o".repeat(max + 1)), home())
            .unwrap_err();
        assert_inert("WindowNameTooLong display", &err.to_string());
    }

    /// `title` is a required TOML field, so a template with nothing to say
    /// writes `""` — and that used to apply cleanly. It still does: an
    /// absent-or-blank title takes the default. A title that had content
    /// and sanitized away to nothing is the attack case, and is rejected.
    #[test]
    fn test_apply_batch_blank_initial_window_title_falls_back_to_default() {
        use crate::apply::Op;
        let (graph, state) = SessionGraph::new();
        graph
            .apply_batch(vec![Op::CreateSession {
                name: Some("blank".into()),
                cwd: home(),
                initial_command: vec![],
                initial_window_title: Some(String::new()),
            }])
            .unwrap();
        let snap = state.load();
        assert_eq!(snap.windows.values().next().unwrap().title, "test");
    }

    /// `-w N` selects window number N, so a name that is a number
    /// would make `-w N` mean two windows (#142).
    #[test]
    fn a_window_name_cannot_be_a_number() {
        for raw in ["3", "007", "\u{1b}12"] {
            let err = SessionGraph::check_window_title(raw).unwrap_err();
            assert!(
                matches!(err, GraphError::NumericWindowName(_)),
                "{raw:?}: {err:?}"
            );
        }
        for ok in ["v2", "2a", "-1", "1.5"] {
            assert!(SessionGraph::check_window_title(ok).is_ok(), "{ok:?}");
        }
    }

    /// A window nobody named is called after what it runs, unique in its
    /// session, and never a number (#142).
    #[test]
    fn an_unnamed_window_is_called_after_what_it_runs() {
        let (graph, state) = SessionGraph::new();
        let sid = graph
            .create_session_with_command("s".into(), home(), vec!["nvim".into(), "a.rs".into()])
            .unwrap();
        let first = state.load().sessions[&sid].windows[0];
        assert_eq!(state.load().windows[&first].title, "nvim");

        let snap = state.load();
        let cases = [
            (vec!["nvim".to_string()], "/tmp", "nvim-2"),
            (
                vec!["/usr/bin/sleep".to_string(), "9".to_string()],
                "/tmp",
                "sleep",
            ),
            (vec![], "/work/shux", "shux"),
            (vec![], "/work/2026", "window"),
            (vec!["./42".to_string()], "/tmp", "window"),
        ];
        for (command, cwd, want) in cases {
            let got = snap.default_window_title(&sid, &command, std::path::Path::new(cwd));
            assert_eq!(got, want, "{command:?} in {cwd}");
        }
    }

    /// A session's panes are bounded in number and in command and directory
    /// bytes, so no listing of them can outgrow an RPC frame. Bytes are counted
    /// as the listings send them, JSON-escaped (#140).
    #[test]
    fn a_session_refuses_panes_past_its_bounds() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("s".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let a = state.load().windows[&wid].active_pane;
        let quarter = vec!["x".repeat(MAX_SESSION_PANE_BYTES / 4)];
        for _ in 0..3 {
            graph
                .split_pane_with_command(a, Direction::Vertical, 0.5, quarter.clone())
                .unwrap();
        }
        fn refused<T>(r: Result<T, GraphError>) -> bool {
            matches!(r, Err(GraphError::SessionPaneBytes { .. }))
        }
        assert!(refused(graph.split_pane_with_command(
            a,
            Direction::Vertical,
            0.5,
            quarter.clone()
        )));
        assert!(
            refused(graph.create_pane(wid, home(), quarter.clone())),
            "create_pane"
        );
        assert!(
            refused(graph.create_window_with_command(sid, "w".into(), home(), quarter.clone())),
            "another window of the same session"
        );
        let long_cwd = PathBuf::from(format!("/{}", "c".repeat(MAX_SESSION_PANE_BYTES / 4)));
        assert!(
            refused(graph.create_pane(wid, long_cwd, vec![])),
            "a directory counts too"
        );

        // A batch that crosses the bound applies none of its ops.
        let version = state.load().version;
        let split = |command: Vec<String>| crate::apply::Op::SplitPane {
            target: crate::apply::PaneRef::Id(a),
            direction: Direction::Vertical,
            ratio: 0.5,
            command,
            cwd: None,
        };
        assert!(
            graph
                .apply_batch(vec![split(vec!["true".into()]), split(quarter)])
                .is_err()
        );
        assert_eq!(state.load().version, version, "a refused batch committed");

        // A control byte reaches the client as six bytes, so it costs six.
        let escaped = vec!["\u{1}".repeat(MAX_SESSION_PANE_BYTES / 6 + 1)];
        assert!(refused(graph.create_session_with_command(
            "t".into(),
            home(),
            escaped
        )));

        // Pane count: the limit also bounds how deep repeated splits nest.
        let sid = graph.create_session("u".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let mut target = state.load().windows[&wid].active_pane;
        for _ in 1..MAX_PANES_PER_SESSION {
            target = graph.split_pane(target, Direction::Vertical, 0.5).unwrap();
        }
        let err = graph
            .split_pane(target, Direction::Vertical, 0.5)
            .unwrap_err();
        assert!(
            matches!(err, GraphError::SessionPaneLimit { .. }),
            "{err:?}"
        );
    }

    /// Zooming B while A is zoomed takes A's zoom away, so A's `true` is
    /// retracted before B's is announced (#138).
    #[test]
    fn zooming_another_pane_retracts_the_first_zoom() {
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("w".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let a = state.load().windows[&wid].active_pane;
        let b = graph.split_pane(a, Direction::Vertical, 0.5).unwrap();
        assert!(graph.zoom_pane(a, None).unwrap());
        let before = bus.history(1000).len();
        assert!(graph.zoom_pane(b, None).unwrap());
        let after = bus.history(1000).split_off(before);
        let zoomed = |pane: PaneId, on: bool| {
            after.iter().position(|e| {
                matches!(e.data, EventData::PaneZoomed { pane_id, zoomed, .. }
                    if pane_id == pane && zoomed == on)
            })
        };
        let seen: Vec<_> = after.iter().map(|e| e.data.event_type()).collect();
        assert!(
            matches!((zoomed(a, false), zoomed(b, true)), (Some(off), Some(on)) if off < on),
            "{seen:?}"
        );
    }

    /// Zooming the only pane of a window changes nothing, so it says nothing.
    #[test]
    fn zooming_a_lone_pane_publishes_nothing() {
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("w".into(), home()).unwrap();
        let a = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        let before = bus.history(1000).len();
        assert!(!graph.zoom_pane(a, None).unwrap());
        assert_eq!(bus.history(1000).len(), before, "a no-op zoom published");
    }

    /// A window name is a lookup key, so a new window cannot take one in use
    /// — not least a default name like `sleep` (#142).
    #[test]
    fn a_new_window_cannot_take_a_name_already_in_use() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph
            .create_session_with_command("s".into(), home(), vec!["sleep".into()])
            .unwrap();
        let err = graph
            .create_window_with_command(sid, "sleep".into(), home(), vec!["cat".into()])
            .unwrap_err();
        assert!(matches!(err, GraphError::WindowNameConflict(_)), "{err:?}");
        let err = graph
            .apply_batch(vec![crate::apply::Op::CreateWindow {
                session: crate::apply::SessionRef::Id(sid),
                title: "sleep".into(),
                cwd: None,
                initial_command: vec![],
            }])
            .unwrap_err();
        assert!(format!("{err:?}").contains("WindowNameConflict"), "{err:?}");
    }

    /// The bound is in characters, matching what the error message says.
    #[test]
    fn test_session_name_length_is_measured_in_characters() {
        let (graph, _state) = SessionGraph::new();
        // 128 multi-byte characters = 384 bytes, but 128 characters.
        let name: String = "\u{65e5}".repeat(128);
        graph.create_session(name, home()).unwrap();

        let (graph2, _state2) = SessionGraph::new();
        let over: String = "\u{65e5}".repeat(129);
        let err = graph2.create_session(over, home()).unwrap_err();
        assert!(matches!(err, GraphError::SessionNameTooLong(_)), "{err:?}");
    }

    /// Lookup normalizes the same way storage does — otherwise
    /// `window.ensure`, which is idempotent *by name*, misses its own
    /// window and stacks up duplicates with identical displayed titles.
    #[test]
    fn test_find_window_by_name_normalizes_the_query() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph
            .create_window(sid, OSC_PAYLOAD.into(), home())
            .unwrap();

        let snap = state.load();
        // By the raw name a template/script would carry…
        assert_eq!(
            snap.find_window_by_name(&sid, OSC_PAYLOAD).map(|w| w.id),
            Some(wid)
        );
        // …and by the sanitized name the operator actually sees.
        assert_eq!(
            snap.find_window_by_name(&sid, OSC_SANITIZED).map(|w| w.id),
            Some(wid)
        );
        assert!(snap.window_name_exists_in_session(&sid, OSC_PAYLOAD));
        // A genuinely different name still misses.
        assert!(snap.find_window_by_name(&sid, "nope").is_none());
    }

    /// Rejected input never reaches a sanitizer, so the rejection message
    /// itself has to be inert before it is printed to the operator.
    #[test]
    fn test_graph_error_display_escapes_hostile_names() {
        let cases = [
            GraphError::InvalidSessionName(OSC_PAYLOAD.into()),
            GraphError::SessionNameTooLong(OSC_PAYLOAD.into()),
            GraphError::SessionNameExists(OSC_PAYLOAD.into()),
            GraphError::WindowNameConflict(OSC_PAYLOAD.into()),
        ];
        for err in cases {
            let msg = err.to_string();
            assert_inert("GraphError display", &msg);
            assert!(
                msg.contains("\\u{1b}"),
                "payload should be visible-but-escaped: {msg:?}"
            );
        }
    }

    #[test]
    fn test_focus_window() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let w1 = snap.sessions[&sid].windows[0];

        let w2 = graph.create_window(sid, "second".into(), home()).unwrap();

        // Focus back to w1
        let prev = graph.focus_window(w1, None).unwrap();
        assert_eq!(prev, Some(w2));

        let snap = state.load();
        assert_eq!(snap.sessions[&sid].active_window, w1);
    }

    #[test]
    fn test_focus_already_focused_window() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let w1 = snap.sessions[&sid].windows[0];

        // Focus the already active window
        let prev = graph.focus_window(w1, None).unwrap();
        assert_eq!(prev, None);
    }

    #[test]
    fn test_reorder_window() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let w2 = graph.create_window(sid, "second".into(), home()).unwrap();
        let w3 = graph.create_window(sid, "third".into(), home()).unwrap();

        // Move w3 to index 0
        graph.reorder_window(w3, 0, None).unwrap();

        let snap = state.load();
        assert_eq!(snap.sessions[&sid].windows[0], w3);
        assert_eq!(snap.sessions[&sid].windows[2], w2);
    }

    #[test]
    fn test_reorder_window_out_of_range() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();

        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];

        let err = graph.reorder_window(wid, 99, None).unwrap_err();
        assert!(matches!(
            err,
            GraphError::WindowIndexOutOfRange { index: 99, .. }
        ));
    }

    #[test]
    fn test_find_window_by_name() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph.create_window(sid, "editor".into(), home()).unwrap();

        let snap = state.load();
        let found = snap.find_window_by_name(&sid, "editor");
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, wid);

        assert!(snap.find_window_by_name(&sid, "nonexistent").is_none());
    }

    #[test]
    fn test_snapshot_serialization() {
        let (graph, state) = SessionGraph::new();
        graph.create_session("work".into(), home()).unwrap();

        let snap = state.load_full();
        let json = serde_json::to_string_pretty(&*snap).unwrap();
        assert!(json.contains("work"));

        let deserialized: SessionGraphSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.sessions.len(), 1);
    }

    /// Lifecycle event firing — proves that every mutation path that has a
    /// `fire()` call publishes the matching `EventData` variant. This is the
    /// load-bearing contract for the `events.watch` RPC: subscribers MUST
    /// see every mutation. Per Codex review, publishing is a property of
    /// the data layer, not the dispatcher — this test confirms it stays so.
    #[tokio::test]
    async fn test_lifecycle_events_fire() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus.clone()));

        // 1. SessionCreated
        let sid = graph.create_session("alpha".into(), home()).unwrap();

        // 2. SessionRenamed
        graph.rename_session(sid, "beta".into(), None).unwrap();

        // 3. WindowCreated (editor) — also fires PaneCreated for its initial pane
        let wid = graph.create_window(sid, "editor".into(), home()).unwrap();

        // Find a pane in that window so we can act on it.
        let snap = graph.current();
        let pane_in_w = snap
            .panes
            .values()
            .find(|p| p.window_id == wid)
            .map(|p| p.id)
            .unwrap();

        // 4. PaneCreated (split)
        let new_pane = graph
            .split_pane(pane_in_w, Direction::Vertical, 0.5)
            .unwrap();

        // 5. PaneFocused (focus_pane)
        graph.focus_pane(pane_in_w).unwrap();

        // 6. PaneZoomed (zoom_pane)
        graph.zoom_pane(pane_in_w, None).unwrap();

        // 7. PaneExited (set_pane_exit_status)
        graph.set_pane_exit_status(new_pane, 0).unwrap();

        // 8. SessionKilled (destroy_session)
        graph.destroy_session(sid, None).unwrap();

        // Drain everything we published. Order matches publish order
        // because tokio::broadcast preserves it.
        let mut types: Vec<String> = Vec::new();
        for _ in 0..32 {
            match tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv()).await {
                Ok(Some(crate::bus::SubscriptionEvent::Event(e))) => {
                    types.push(e.meta.event_type.clone());
                }
                Ok(Some(crate::bus::SubscriptionEvent::Lagged(_))) => {
                    panic!("subscription lagged in unit test");
                }
                Ok(None) | Err(_) => break,
            }
        }

        // We must observe at least every variant we acted on. Order matters
        // (broadcast preserves publish order), but we assert on the set so
        // additions to other mutation paths don't break this test.
        for expected in &[
            "session.created",
            "session.renamed",
            "window.created",
            "pane.created", // create_window's initial pane
            "pane.created", // split_pane
            "pane.focused",
            "pane.zoomed",
            "pane.exited",
            "session.killed",
        ] {
            assert!(
                types.iter().any(|t| t == expected),
                "expected event {expected:?} to fire; saw {types:?}"
            );
        }

        // Sequence numbers must be strictly monotonically increasing.
        // (We re-subscribe and read history to check this — the bus keeps
        // history internally.)
        let history = bus.history(64);
        let seqs: Vec<u64> = history.iter().map(|e| e.meta.seq).collect();
        for win in seqs.windows(2) {
            assert!(win[0] < win[1], "seqs must be monotonic: {seqs:?}");
        }
    }

    /// Subscribe-first / history-second / dedup race: the contract Codex and
    /// Gemini both flagged as load-bearing. Verify a publish that lands
    /// AFTER `subscribe_filtered` returns but BEFORE `events_from_seq` is
    /// queried still reaches the subscriber. We can't reliably reproduce
    /// the exact race in a unit test, but we can prove the building blocks:
    /// (a) the subscription receives events published while the receiver
    /// is held, and (b) history is consistent with what the subscription
    /// returns, so dedup-by-seq is well-defined.
    #[tokio::test]
    async fn test_event_seq_consistency() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe_filtered(vec!["session.created".into()]);
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus.clone()));

        graph.create_session("a".into(), home()).unwrap();
        graph.create_session("b".into(), home()).unwrap();

        // Pull the two SessionCreated events from the (filtered) subscription.
        // create_session fires 3 events each (SessionCreated, WindowCreated,
        // PaneCreated for the implicit window+pane); the filter excludes the
        // last two so only session.created reaches us.
        let mut sub_seqs = Vec::new();
        for _ in 0..2 {
            if let Ok(Some(crate::bus::SubscriptionEvent::Event(e))) =
                tokio::time::timeout(std::time::Duration::from_millis(200), sub.recv()).await
            {
                sub_seqs.push(e.meta.seq);
            }
        }

        // Pull the same events from history.
        let history_seqs: Vec<u64> = bus
            .history(10)
            .iter()
            .filter(|e| e.event_type() == "session.created")
            .map(|e| e.meta.seq)
            .collect();

        assert_eq!(
            sub_seqs, history_seqs,
            "subscription and history must agree on seq order for session.created"
        );
        assert_eq!(sub_seqs.len(), 2);
        assert!(sub_seqs[1] > sub_seqs[0]);
    }

    /// Codex review of PR #9 caught three cascade bugs: destroying a session
    /// removed child windows + panes from state but only fired SessionKilled
    /// (so subscribers tracking pane lifecycle saw panes get created and
    /// never die); destroying a window had the same gap for child panes;
    /// rename_window mutated state without firing WindowRenamed at all.
    /// This test asserts all three are fixed.
    #[tokio::test]
    async fn test_cascade_kill_and_rename_events() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus.clone()));

        // Build a session with two windows and an extra pane in window 2.
        let sid = graph.create_session("demo".into(), home()).unwrap();
        let w2 = graph.create_window(sid, "editor".into(), home()).unwrap();
        let snap_after_setup = graph.current();
        let pane_in_w2 = snap_after_setup
            .panes
            .values()
            .find(|p| p.window_id == w2)
            .map(|p| p.id)
            .unwrap();
        let extra = graph
            .split_pane(pane_in_w2, Direction::Vertical, 0.5)
            .unwrap();

        // Drain setup.
        while sub.try_recv().is_some() {}

        // 1. rename_window must fire WindowRenamed.
        graph.rename_window(w2, "scratch".into(), None).unwrap();

        // 2. destroy_window must fire PaneExited(*) for each child pane,
        //    THEN WindowKilled. Window 2 has 2 panes (initial + split).
        graph.destroy_window(w2, None).unwrap();

        // 3. destroy_session must cascade: every remaining pane → exited,
        //    every remaining window → killed, then session.killed.
        graph.destroy_session(sid, None).unwrap();

        // Drain the rest.
        let mut after = Vec::new();
        while let Some(crate::bus::SubscriptionEvent::Event(e)) = sub.try_recv() {
            after.push(e.meta.event_type.clone());
        }

        // WindowRenamed for the rename_window call.
        assert!(
            after.iter().any(|t| t == "window.renamed"),
            "rename_window must fire WindowRenamed; saw {after:?}"
        );

        // 2 PaneExited from destroying window 2's two panes.
        let pane_exited_after_window_kill = after
            .iter()
            .take_while(|t| t.as_str() != "window.killed")
            .filter(|t| t.as_str() == "pane.exited")
            .count();
        assert!(
            pane_exited_after_window_kill >= 2,
            "destroy_window must fire 2 pane.exited events before window.killed; saw {after:?}"
        );

        // window.killed for window 2.
        assert!(
            after.iter().any(|t| t == "window.killed"),
            "destroy_window must fire WindowKilled; saw {after:?}"
        );

        // Cascade from destroy_session: remaining panes exited, remaining
        // window killed, then session.killed last. We had 1 surviving window
        // (the implicit one from create_session) with 1 pane, plus the
        // killed-but-still-tracked extra pane was already removed when
        // window 2 died; so session kill cascade: 1 pane.exited + 1
        // window.killed + 1 session.killed.
        assert!(
            after.iter().any(|t| t == "session.killed"),
            "destroy_session must fire SessionKilled; saw {after:?}"
        );
        // Session kill cascade ordering: every pane.exited and window.killed
        // BEFORE the final session.killed.
        let session_killed_pos = after.iter().position(|t| t == "session.killed").unwrap();
        let last_window_killed_pos = after
            .iter()
            .enumerate()
            .rfind(|(_, t)| t.as_str() == "window.killed")
            .map(|(i, _)| i)
            .unwrap();
        assert!(
            last_window_killed_pos < session_killed_pos,
            "all window.killed must precede session.killed; saw {after:?}"
        );

        // Suppress unused-binding warning — the pane id was needed only to
        // verify the split call returned cleanly.
        let _ = extra;
    }

    // ── Optimistic-concurrency tests (PR 3b) ─────────────────────────
    //
    // Every mutation that ticks an entity's `version: Version` must
    // reject a stale `expected_version` with `GraphError::VersionConflict`
    // carrying the right `resource` + `id` for the RPC error mapper to
    // turn into a `-32002` response with bounded current entity metadata.
    //
    // The matrix below covers each freshly version-gated method end to
    // end: stale rejected, current accepted (version then ticks), and the
    // None case (unconditional, for human users not tracking versions).

    #[test]
    fn test_destroy_session_version_conflict_carries_resource_and_id() {
        let (graph, _state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let err = graph.destroy_session(sid, Some(999)).unwrap_err();
        match err {
            GraphError::VersionConflict {
                resource,
                id,
                expected,
                actual,
            } => {
                assert_eq!(resource, "session");
                assert_eq!(id, sid.to_string());
                assert_eq!(expected, 999);
                assert_eq!(actual, 1);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }
    }

    #[test]
    fn test_rename_session_version_conflict() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("old".into(), home()).unwrap();
        let current = state.load().sessions[&sid].version;
        // First rename with the right version succeeds and bumps to current+1.
        graph
            .rename_session(sid, "mid".into(), Some(current))
            .unwrap();
        // Second rename with the OLD version is stale.
        let err = graph
            .rename_session(sid, "new".into(), Some(current))
            .unwrap_err();
        assert!(matches!(err, GraphError::VersionConflict { .. }));
        // State unchanged.
        assert_eq!(state.load().sessions[&sid].name, "mid");
    }

    #[test]
    fn test_rename_window_version_conflict() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = graph.create_window(sid, "old".into(), home()).unwrap();
        let v = state.load().windows[&wid].version;
        let err = graph
            .rename_window(wid, "new".into(), Some(v + 5))
            .unwrap_err();
        match err {
            GraphError::VersionConflict {
                resource,
                id,
                expected,
                actual,
            } => {
                assert_eq!(resource, "window");
                assert_eq!(id, wid.to_string());
                assert_eq!(expected, v + 5);
                assert_eq!(actual, v);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }
        // Title untouched on conflict.
        assert_eq!(state.load().windows[&wid].title, "old");
    }

    #[test]
    fn test_focus_window_version_conflict() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let w2 = graph.create_window(sid, "second".into(), home()).unwrap();
        let v = state.load().windows[&w2].version;
        let err = graph.focus_window(w2, Some(v + 1)).unwrap_err();
        assert!(matches!(
            err,
            GraphError::VersionConflict {
                resource: "window",
                ..
            }
        ));
    }

    #[test]
    fn test_reorder_window_version_conflict() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let _w2 = graph.create_window(sid, "second".into(), home()).unwrap();
        let w3 = graph.create_window(sid, "third".into(), home()).unwrap();
        let v = state.load().windows[&w3].version;
        let err = graph.reorder_window(w3, 0, Some(v + 99)).unwrap_err();
        assert!(matches!(err, GraphError::VersionConflict { .. }));
    }

    #[test]
    fn test_destroy_pane_version_conflict() {
        // Need ≥2 panes per window (destroy_pane refuses LastPane).
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;
        drop(snap);
        let _ = graph
            .split_pane(pid, crate::layout::Direction::Vertical, 0.5)
            .unwrap();
        let v = state.load().panes[&pid].version;
        let err = graph.destroy_pane(pid, Some(v + 1)).unwrap_err();
        match err {
            GraphError::VersionConflict { resource, id, .. } => {
                assert_eq!(resource, "pane");
                assert_eq!(id, pid.to_string());
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }
        // Pane still in the graph since destroy was rejected.
        assert!(state.load().panes.contains_key(&pid));
    }

    fn status(state: shux_program_status::State) -> shux_program_status::StatusSummary {
        shux_program_status::StatusSummary {
            state,
            kind: None,
            progress: None,
            app: Some("claude-code".into()),
            id: None,
            counts: Default::default(),
        }
    }

    fn upd(
        generation: u64,
        summary: Option<shux_program_status::StatusSummary>,
        seen: bool,
    ) -> PaneStatusUpdate {
        PaneStatusUpdate {
            generation,
            enabled: true,
            summary,
            seen,
        }
    }

    #[test]
    fn an_exit_reported_by_a_replaced_pty_incarnation_is_ignored() {
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph.claim_pane_pty(pid, 1).unwrap();
        graph.claim_pane_pty(pid, 2).unwrap();
        graph
            .set_pane_exit_status_owned(pid, ProgramExit::code(-1), 1, None)
            .unwrap();
        assert_eq!(
            state.load().panes[&pid].exit_status,
            None,
            "stale exit applied"
        );
        graph
            .set_pane_exit_status_owned(pid, ProgramExit::code(0), 2, None)
            .unwrap();
        assert_eq!(state.load().panes[&pid].exit_status, Some(0));
    }

    #[test]
    fn claiming_an_exited_pane_brings_it_back() {
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph.claim_pane_pty(pid, 1).unwrap();
        // The old task's exit committed before the new task's claim.
        graph
            .set_pane_exit_status_owned(pid, ProgramExit::code(-1), 1, None)
            .unwrap();
        graph.claim_pane_pty(pid, 2).unwrap();
        assert_eq!(state.load().panes[&pid].exit_status, None);
        let respawned = bus
            .history(50)
            .into_iter()
            .any(|e| matches!(e.data, EventData::PaneRespawned { pane_id, .. } if pane_id == pid));
        assert!(
            respawned,
            "consumers that saw pane.exited must learn it runs again"
        );
    }

    #[test]
    fn a_claim_older_than_the_owner_changes_nothing() {
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        let _ = graph.claim_pane_pty(pid, 2);
        let _ = graph.claim_pane_pty(pid, 1);
        let _ = graph.set_pane_exit_status_owned(pid, ProgramExit::code(0), 2, None);
        assert_eq!(
            state.load().panes[&pid].exit_status,
            Some(0),
            "the live owner's exit was dropped"
        );
        let _ = graph.claim_pane_pty(pid, 1);
        assert_eq!(
            state.load().panes[&pid].exit_status,
            Some(0),
            "an older claim revived an exited pane"
        );
        let respawned = bus
            .history(50)
            .into_iter()
            .any(|e| matches!(e.data, EventData::PaneRespawned { .. }));
        assert!(!respawned, "PaneRespawned fired for a dead pane");
    }

    #[test]
    fn an_exit_from_an_unclaimed_pane_is_ignored() {
        let (graph, state) = SessionGraph::new_with_event_bus(None);
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph
            .set_pane_exit_status_owned(pid, ProgramExit::code(9), 99, None)
            .unwrap();
        assert_eq!(state.load().panes[&pid].exit_status, None);
    }

    #[test]
    fn an_exited_pane_takes_no_further_status() {
        use shux_program_status::State;
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph.claim_pane_pty(pid, 1).unwrap();
        graph
            .set_pane_exit_status_owned(
                pid,
                ProgramExit::code(0),
                1,
                Some(upd(5, Some(status(State::Done)), true)),
            )
            .unwrap();
        // A publication racing the exit (e.g. a config reload) lands after it.
        graph
            .set_pane_program_status(pid, upd(9, None, true))
            .unwrap();
        assert_eq!(
            state.load().panes[&pid]
                .program_status
                .as_ref()
                .map(|s| s.state),
            Some(State::Done),
            "a status after pane.exited replaced the final one"
        );
        let last = bus
            .history(50)
            .into_iter()
            .rev()
            .find_map(|e| match e.data {
                EventData::PaneStatusChanged { pane_id, .. } if pane_id == pid => Some("status"),
                EventData::PaneExited { pane_id, .. } if pane_id == pid => Some("exited"),
                _ => None,
            });
        assert_eq!(last, Some("exited"));
        // A respawn reopens it.
        graph.claim_pane_pty(pid, 2).unwrap();
        graph
            .set_pane_program_status(pid, upd(10, None, true))
            .unwrap();
        assert_eq!(state.load().panes[&pid].program_status, None);
    }

    #[test]
    fn an_owned_exit_commits_its_final_status_first() {
        use shux_program_status::State;
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph.claim_pane_pty(pid, 1).unwrap();
        graph.claim_pane_pty(pid, 2).unwrap();

        graph
            .set_pane_exit_status_owned(
                pid,
                ProgramExit::code(3),
                1,
                Some(upd(5, Some(status(State::Error)), true)),
            )
            .unwrap();
        assert_eq!(
            state.load().panes[&pid].program_status,
            None,
            "stale status applied"
        );
        assert_eq!(state.load().panes[&pid].exit_status, None);

        graph
            .set_pane_exit_status_owned(
                pid,
                ProgramExit::code(0),
                2,
                Some(upd(6, Some(status(State::Done)), true)),
            )
            .unwrap();
        let pane = &state.load().panes[&pid];
        assert_eq!(
            pane.program_status.as_ref().map(|s| s.state),
            Some(State::Done)
        );
        assert_eq!(pane.exit_status, Some(0));
        let order: Vec<&str> = bus
            .history(50)
            .iter()
            .filter_map(|e| match e.data {
                EventData::PaneStatusChanged { pane_id, .. } if pane_id == pid => Some("status"),
                EventData::PaneExited { pane_id, .. } if pane_id == pid => Some("exited"),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["status", "exited"]);
    }

    #[test]
    fn destroying_a_pane_forgets_its_owner_and_generation() {
        let (graph, state) = SessionGraph::new_with_event_bus(None);
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let first = state.load().windows[&wid].active_pane;
        let second = graph.split_pane(first, Direction::Horizontal, 0.5).unwrap();
        for pid in [first, second] {
            let _ = graph.claim_pane_pty(pid, 1);
            graph
                .set_pane_program_status(pid, upd(1, None, true))
                .unwrap();
        }
        graph.destroy_pane(second, None).unwrap();
        let owners = graph.pty_owners.lock().unwrap().clone();
        let gens = graph.status_generations.lock().unwrap().clone();
        assert!(!owners.contains_key(&second), "owner kept: {owners:?}");
        assert!(!gens.contains_key(&second), "generation kept: {gens:?}");
        assert!(owners.contains_key(&first) && gens.contains_key(&first));
    }

    #[test]
    fn disabling_an_empty_pane_is_an_observable_change() {
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph
            .set_pane_program_status(pid, upd(1, None, false))
            .unwrap();
        let off = PaneStatusUpdate {
            generation: 2,
            enabled: false,
            summary: None,
            seen: false,
        };
        graph.set_pane_program_status(pid, off).unwrap();
        assert!(!state.load().panes[&pid].program_status_enabled);
        let last = status_events(&bus).pop().unwrap();
        assert!(
            matches!(last, EventData::PaneStatusChanged { enabled: false, .. }),
            "a waiter must be able to see the disable: {last:?}"
        );
    }

    fn status_events(bus: &crate::bus::EventBus) -> Vec<EventData> {
        bus.history(100)
            .into_iter()
            .map(|e| e.data)
            .filter(|d| matches!(d, EventData::PaneStatusChanged { .. }))
            .collect()
    }

    #[test]
    fn program_status_records_the_summary_and_fires_on_change_only() {
        use shux_program_status::State;
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;

        graph
            .set_pane_program_status(pid, upd(10, Some(status(State::Working)), true))
            .unwrap();
        assert_eq!(
            state.load().panes[&pid].program_status,
            Some(status(State::Working))
        );
        assert!(state.load().panes[&pid].program_status_seen);
        // A newer generation with the same summary (a msg-only change) is
        // accepted silently.
        let version = state.load().version;
        graph
            .set_pane_program_status(pid, upd(11, Some(status(State::Working)), true))
            .unwrap();
        assert_eq!(
            state.load().version,
            version,
            "no commit for an equal summary"
        );
        graph
            .set_pane_program_status(pid, upd(12, Some(status(State::Done)), true))
            .unwrap();

        let events = status_events(&bus);
        assert_eq!(events.len(), 2);
        match &events[1] {
            EventData::PaneStatusChanged { old, new, seen, .. } => {
                assert_eq!(old.as_deref(), Some(&status(State::Working)));
                assert_eq!(new.as_deref(), Some(&status(State::Done)));
                assert!(*seen);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn program_status_ignores_stale_generations() {
        use shux_program_status::State;
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;

        graph
            .set_pane_program_status(pid, upd(20, None, false))
            .unwrap();
        // A summary read before the disable at generation 20 arrives late.
        graph
            .set_pane_program_status(pid, upd(19, Some(status(State::Blocked)), true))
            .unwrap();
        assert_eq!(
            state.load().panes[&pid].program_status,
            None,
            "stale must not resurrect"
        );
        graph
            .set_pane_program_status(pid, upd(20, Some(status(State::Blocked)), true))
            .unwrap();
        assert_eq!(
            state.load().panes[&pid].program_status,
            None,
            "equal generation is stale too"
        );
        graph
            .set_pane_program_status(pid, upd(21, Some(status(State::Blocked)), true))
            .unwrap();
        assert_eq!(
            state.load().panes[&pid].program_status,
            Some(status(State::Blocked))
        );
    }

    #[test]
    fn an_equal_publication_still_moves_the_watermark() {
        use shux_program_status::State;
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph
            .set_pane_program_status(pid, upd(10, Some(status(State::Working)), true))
            .unwrap();
        graph
            .set_pane_program_status(pid, upd(15, Some(status(State::Working)), true))
            .unwrap();
        // Read before generation 15 was taken; arrives after it.
        graph
            .set_pane_program_status(pid, upd(12, Some(status(State::Blocked)), true))
            .unwrap();
        assert_eq!(
            state.load().panes[&pid].program_status,
            Some(status(State::Working))
        );
    }

    #[test]
    fn program_status_for_a_missing_pane_is_not_found() {
        let (graph, _state) = SessionGraph::new();
        let err = graph
            .set_pane_program_status(PaneId::new(), upd(1, None, false))
            .unwrap_err();
        assert!(matches!(err, GraphError::PaneNotFound(_)));
    }

    #[test]
    fn program_status_is_never_serialized_with_the_pane() {
        use shux_program_status::State;
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let pid = state.load().windows[&state.load().sessions[&sid].windows[0]].active_pane;
        graph
            .set_pane_program_status(pid, upd(1, Some(status(State::Blocked)), true))
            .unwrap();
        let json = serde_json::to_string(&**state.load()).unwrap();
        assert!(
            !json.contains("program_status") && !json.contains("claude-code"),
            "{json}"
        );
    }

    #[test]
    fn test_resize_pane_version_conflict_and_bumps_siblings() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let p1 = snap.windows[&wid].active_pane;
        drop(snap);
        let p2 = graph
            .split_pane(p1, crate::layout::Direction::Vertical, 0.5)
            .unwrap();
        let p1_v = state.load().panes[&p1].version;
        let p2_v = state.load().panes[&p2].version;
        // Stale version on p1 must reject.
        let err = graph
            .resize_pane(p1, crate::layout::Direction::Vertical, 0.1, Some(p1_v + 5))
            .unwrap_err();
        assert!(matches!(err, GraphError::VersionConflict { .. }));
        // Current version succeeds AND ticks p2's version too (sibling bump
        // — layout ops affect every pane in the window).
        graph
            .resize_pane(p1, crate::layout::Direction::Vertical, 0.1, Some(p1_v))
            .unwrap();
        let snap = state.load();
        assert_eq!(snap.panes[&p1].version, p1_v + 1);
        assert_eq!(snap.panes[&p2].version, p2_v + 1);
    }

    /// Focusing a pane a zoom hides unzooms, as tmux does: the focused pane is
    /// never one the window does not show.
    #[test]
    fn focusing_a_pane_a_zoom_hides_unzooms() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let a = state.load().windows[&wid].active_pane;
        let b = graph.split_pane(a, Direction::Vertical, 0.5).unwrap();
        assert!(graph.zoom_pane(b, None).unwrap());

        graph.focus_pane(b).unwrap();
        assert!(
            state.load().windows[&wid].layout.is_zoomed(),
            "refocusing the zoomed pane keeps it"
        );
        graph.focus_pane(a).unwrap();
        let snap = state.load();
        assert_eq!(snap.windows[&wid].active_pane, a);
        assert!(!snap.windows[&wid].layout.is_zoomed());
    }

    /// Every mutation that clears a zoom announces it, before the event it
    /// causes, so a subscriber tracking zoom from events never sees a `true`
    /// that is never retracted (#138).
    #[test]
    fn every_mutation_that_clears_a_zoom_publishes_the_unzoom() {
        type Clear = fn(&SessionGraph, PaneId, PaneId);
        let cases: [(&str, Clear, &str); 6] = [
            (
                "split",
                |g, z, _| {
                    g.split_pane(z, Direction::Vertical, 0.5).unwrap();
                },
                "pane.created",
            ),
            (
                "staged split",
                |g, z, _| {
                    g.apply_batch(vec![crate::apply::Op::SplitPane {
                        target: crate::apply::PaneRef::Id(z),
                        direction: Direction::Vertical,
                        ratio: 0.5,
                        command: vec![],
                        cwd: None,
                    }])
                    .unwrap();
                },
                "pane.created",
            ),
            (
                "kill a hidden pane",
                |g, _, o| g.destroy_pane(o, None).unwrap(),
                "pane.exited",
            ),
            (
                "kill the zoomed pane",
                |g, z, _| g.destroy_pane(z, None).unwrap(),
                "pane.exited",
            ),
            (
                "resize",
                |g, z, _| {
                    g.resize_pane(z, Direction::Vertical, 0.1, None).unwrap();
                },
                "",
            ),
            ("swap", |g, z, o| g.swap_panes(z, o, None).unwrap(), ""),
        ];
        let mut failures = Vec::new();
        for (name, clear, then) in cases {
            let bus = crate::bus::EventBus::new();
            let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
            let sid = graph.create_session("work".into(), home()).unwrap();
            let wid = state.load().sessions[&sid].windows[0];
            let a = state.load().windows[&wid].active_pane;
            let b = graph.split_pane(a, Direction::Vertical, 0.5).unwrap();
            assert!(graph.zoom_pane(a, None).unwrap());
            let before = bus.history(1000).len();

            clear(&graph, a, b);
            assert!(
                !state.load().windows[&wid].layout.is_zoomed(),
                "{name}: still zoomed"
            );
            let after: Vec<_> = bus.history(1000).split_off(before);
            let unzoom = after.iter().position(|e| {
                matches!(e.data, EventData::PaneZoomed { pane_id, zoomed: false, .. } if pane_id == a)
            });
            let seen: Vec<_> = after.iter().map(|e| e.data.event_type()).collect();
            match unzoom {
                None => failures.push(format!("{name}: no unzoom, saw {seen:?}")),
                Some(u) if !then.is_empty() && seen.iter().position(|t| *t == then) < Some(u) => {
                    failures.push(format!("{name}: unzoom after {then}, saw {seen:?}"));
                }
                Some(_) => {}
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// While zoomed the layout is the zoomed pane alone, so directional focus
    /// has no hidden pane to land on.
    #[test]
    fn directional_focus_cannot_reach_a_pane_a_zoom_hides() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let a = state.load().windows[&wid].active_pane;
        let b = graph.split_pane(a, Direction::Vertical, 0.5).unwrap();
        assert!(graph.zoom_pane(a, None).unwrap());
        for dir in [
            NavDirection::Left,
            NavDirection::Right,
            NavDirection::Up,
            NavDirection::Down,
        ] {
            let moved = graph
                .focus_pane_direction(wid, dir, Rect::new(0, 0, 80, 24))
                .unwrap();
            assert_eq!(moved, None, "{dir:?} reached {b:?} behind the zoom");
        }
        let snap = state.load();
        assert_eq!(snap.windows[&wid].active_pane, a);
        assert!(snap.windows[&wid].layout.is_zoomed());
    }

    /// A zoom shows one pane; input must go to that pane, not a hidden one.
    #[test]
    fn zooming_a_pane_focuses_it_and_unzooming_leaves_focus_alone() {
        let bus = crate::bus::EventBus::new();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let a = state.load().windows[&wid].active_pane;
        let b = graph.split_pane(a, Direction::Vertical, 0.5).unwrap();
        graph.focus_pane(b).unwrap();

        assert!(graph.zoom_pane(a, None).unwrap());
        assert_eq!(state.load().windows[&wid].active_pane, a);
        assert!(
            bus.history(100).iter().any(|e| matches!(
                e.data,
                EventData::PaneFocused { pane_id, previous_pane_id: Some(p), .. }
                    if pane_id == a && p == b
            )),
            "no PaneFocused for the zoomed pane"
        );

        assert!(!graph.zoom_pane(a, None).unwrap());
        assert_eq!(state.load().windows[&wid].active_pane, a);
    }

    #[test]
    fn test_zoom_pane_version_conflict_and_bumps_siblings() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let p1 = snap.windows[&wid].active_pane;
        drop(snap);
        let p2 = graph
            .split_pane(p1, crate::layout::Direction::Vertical, 0.5)
            .unwrap();
        let p1_v = state.load().panes[&p1].version;
        let p2_v = state.load().panes[&p2].version;
        let err = graph.zoom_pane(p1, Some(p1_v + 10)).unwrap_err();
        assert!(matches!(err, GraphError::VersionConflict { .. }));
        let was_zoomed = graph.zoom_pane(p1, Some(p1_v)).unwrap();
        assert!(was_zoomed);
        let snap = state.load();
        assert_eq!(snap.panes[&p1].version, p1_v + 1);
        assert_eq!(snap.panes[&p2].version, p2_v + 1);
    }

    #[test]
    fn test_swap_panes_version_conflict_checks_first_pane() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let p1 = snap.windows[&wid].active_pane;
        drop(snap);
        let p2 = graph
            .split_pane(p1, crate::layout::Direction::Vertical, 0.5)
            .unwrap();
        let p1_v = state.load().panes[&p1].version;
        // Stale version on p1 (the first pane).
        let err = graph.swap_panes(p1, p2, Some(p1_v + 7)).unwrap_err();
        match err {
            GraphError::VersionConflict { id, .. } => {
                // Conflict points at p1, the anchor.
                assert_eq!(id, p1.to_string());
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }
    }

    #[test]
    fn test_unconditional_mutation_when_expected_version_is_none() {
        // Backward-compat path: human users don't track versions, so passing
        // `None` must always proceed regardless of the entity's current value.
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("a".into(), home()).unwrap();
        graph.rename_session(sid, "b".into(), None).unwrap();
        graph.rename_session(sid, "c".into(), None).unwrap();
        graph.rename_session(sid, "d".into(), None).unwrap();
        assert_eq!(state.load().sessions[&sid].name, "d");
        // Version monotonically bumped through every successful rename.
        assert!(state.load().sessions[&sid].version >= 4);
    }

    // ── PR 4 / task 027: pane title plumbing ─────────────────────────

    #[tokio::test]
    async fn test_set_pane_title_manual_fires_event_with_old_and_new() {
        use std::time::Duration;
        // Wire a real event bus so we can assert exactly which event
        // gets published when the displayed title moves.
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let pid = state.load().windows[&wid].active_pane;

        // Drain the SessionCreated / WindowCreated / PaneCreated events
        // so we only see what set_pane_title fires.
        while sub.try_recv().is_some() {}

        graph
            .set_pane_title(pid, Some("agent-1".into()), None)
            .unwrap();
        let snap = state.load();
        assert_eq!(snap.panes[&pid].title, "agent-1");
        assert_eq!(snap.panes[&pid].manual_title.as_deref(), Some("agent-1"));

        // Event must fire with the right scope.
        let next = tokio::time::timeout(Duration::from_millis(200), sub.recv())
            .await
            .expect("PaneTitleChanged should fire within 200ms")
            .expect("subscription should not be closed");
        let ev = match next {
            crate::bus::SubscriptionEvent::Event(e) => e,
            crate::bus::SubscriptionEvent::Lagged(_) => panic!("unexpected lag"),
        };
        match ev.data {
            EventData::PaneTitleChanged {
                pane_id,
                window_id,
                session_id,
                ref new_title,
                ..
            } => {
                assert_eq!(pane_id, pid);
                assert_eq!(window_id, wid);
                assert_eq!(session_id, sid);
                assert_eq!(new_title, "agent-1");
            }
            other => panic!("expected PaneTitleChanged, got {other:?}"),
        }
    }

    #[test]
    fn test_set_pane_title_clear_lets_osc_flow_through() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let pid = state.load().windows[&wid].active_pane;

        // Pin manual, then push an OSC update underneath it. OSC
        // shouldn't show because manual is active.
        graph
            .set_pane_title(pid, Some("manual".into()), None)
            .unwrap();
        graph.set_pane_osc_title(pid, "osc-value".into()).unwrap();
        assert_eq!(state.load().panes[&pid].title, "manual");

        // Clear the manual title; the OSC value now takes over.
        graph.set_pane_title(pid, None, None).unwrap();
        assert_eq!(state.load().panes[&pid].title, "osc-value");
    }

    #[test]
    fn test_set_pane_osc_title_is_no_op_when_manual_set() {
        let (graph, state) = SessionGraph::new();
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let pid = state.load().windows[&wid].active_pane;

        graph
            .set_pane_title(pid, Some("pinned".into()), None)
            .unwrap();
        let v_before = state.load().panes[&pid].version;

        // OSC arrives but is shadowed by manual. The graph still
        // records osc_title (so a later --clear surfaces it), but the
        // version is allowed to bump since the underlying state did
        // change. What MUST NOT happen is the displayed `title`
        // changing.
        graph.set_pane_osc_title(pid, "from-app".into()).unwrap();
        let snap = state.load();
        assert_eq!(snap.panes[&pid].title, "pinned");
        assert_eq!(snap.panes[&pid].osc_title.as_deref(), Some("from-app"));
        // version tick is fine; PaneTitleChanged event MUST NOT fire
        // (no displayed change). We test the event-not-firing aspect
        // in the next test.
        let _ = v_before;
    }

    #[tokio::test]
    async fn test_set_pane_osc_title_skips_event_when_no_visible_change() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus));
        let sid = graph.create_session("work".into(), home()).unwrap();
        let wid = state.load().sessions[&sid].windows[0];
        let pid = state.load().windows[&wid].active_pane;
        // Pin manual; OSC after this MUST NOT fire PaneTitleChanged.
        graph
            .set_pane_title(pid, Some("locked".into()), None)
            .unwrap();
        while sub.try_recv().is_some() {}
        graph.set_pane_osc_title(pid, "irrelevant".into()).unwrap();
        let fired = sub.try_recv();
        assert!(
            fired.is_none(),
            "no PaneTitleChanged event should fire when title is pinned; got {fired:?}",
        );
    }

    #[test]
    fn test_set_pane_title_unknown_pane_returns_not_found() {
        let (graph, _state) = SessionGraph::new();
        let bogus = PaneId::new();
        let err = graph
            .set_pane_title(bogus, Some("x".into()), None)
            .unwrap_err();
        assert!(matches!(err, GraphError::PaneNotFound(_)));
    }

    // ── apply_batch tests (PR 3a) ─────────────────────────────────────

    use crate::apply::{Op, PaneRef, SessionRef};

    /// Single-op apply: create a session with a custom command. Validates that
    /// PaneCreated event carries the actual command (codex P2 #10 fix) and
    /// every event carries the same correlation_id.
    #[tokio::test]
    async fn test_apply_batch_create_session_with_command() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus.clone()));

        let result = graph
            .apply_batch(vec![Op::CreateSession {
                name: Some("agent-conductor".into()),
                cwd: home(),
                initial_command: vec!["claude".into(), "-p".into(), "refactor auth".into()],
                initial_window_title: None,
            }])
            .expect("apply succeeds");

        assert_eq!(result.outputs.len(), 1);
        assert!(result.outputs[0].session_id.is_some());
        assert!(result.outputs[0].window_id.is_some());
        assert!(result.outputs[0].pane_id.is_some());
        assert!(result.correlation_id.starts_with("apply-"));
        assert!(result.last_event_seq > 0);

        // Drain the bus and verify three events arrive with the shared
        // correlation_id, in the right order.
        let mut events = Vec::new();
        for _ in 0..3 {
            if let Ok(Some(crate::bus::SubscriptionEvent::Event(e))) =
                tokio::time::timeout(std::time::Duration::from_millis(100), sub.recv()).await
            {
                events.push(e);
            }
        }
        assert_eq!(events.len(), 3, "expected 3 events from CreateSession op");
        assert_eq!(events[0].event_type(), "session.created");
        assert_eq!(events[1].event_type(), "window.created");
        assert_eq!(events[2].event_type(), "pane.created");

        for e in &events {
            assert_eq!(
                e.meta.correlation_id.as_deref(),
                Some(result.correlation_id.as_str()),
                "every event in the batch must share the apply correlation_id"
            );
        }

        // Codex P2 #10 verification: PaneCreated event must carry the
        // initial_command, NOT an empty Vec.
        if let EventData::PaneCreated { command, .. } = &events[2].data {
            assert_eq!(
                command.as_slice(),
                ["claude", "-p", "refactor auth"],
                "PaneCreated event must reflect the actual command, not lie about empty"
            );
        } else {
            panic!("third event was not PaneCreated");
        }
    }

    /// Multi-op apply with backrefs: create a session, then a window in
    /// that session, then split the new window's pane. All three resolved
    /// via backrefs to prior op outputs.
    #[tokio::test]
    async fn test_apply_batch_with_backrefs() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus.clone()));

        let result = graph
            .apply_batch(vec![
                Op::CreateSession {
                    name: Some("workspace".into()),
                    cwd: home(),
                    initial_command: vec![],
                    initial_window_title: None,
                },
                Op::CreateWindow {
                    session: SessionRef::BackRef { op_index: 0 },
                    title: "editor".into(),
                    cwd: None,
                    initial_command: vec!["nvim".into()],
                },
                Op::SplitPane {
                    target: PaneRef::BackRef { op_index: 1 },
                    direction: Direction::Vertical,
                    ratio: 0.4,
                    command: vec!["bash".into()],
                    cwd: None,
                },
            ])
            .expect("3-op apply succeeds");

        assert_eq!(result.outputs.len(), 3);
        // Session from op 0 propagates through op 1 + op 2.
        let session_id = result.outputs[0].session_id.unwrap();
        assert_eq!(result.outputs[1].session_id, Some(session_id));
        assert_eq!(result.outputs[2].session_id, Some(session_id));
        // Window from op 1 propagates to op 2 (split inside that window).
        let window_id = result.outputs[1].window_id.unwrap();
        assert_eq!(result.outputs[2].window_id, Some(window_id));

        // Drain all events. Should be:
        //   op 0: session.created, window.created, pane.created  (3)
        //   op 1: window.created, pane.created                   (2)
        //   op 2: pane.created                                   (1)
        // = 6 total, all sharing the same correlation_id.
        let mut events = Vec::new();
        for _ in 0..8 {
            match tokio::time::timeout(std::time::Duration::from_millis(80), sub.recv()).await {
                Ok(Some(crate::bus::SubscriptionEvent::Event(e))) => events.push(e),
                _ => break,
            }
        }
        assert_eq!(events.len(), 6, "expected 6 events; got {events:?}");
        for e in &events {
            assert_eq!(
                e.meta.correlation_id.as_deref(),
                Some(result.correlation_id.as_str())
            );
        }
        // seqs strictly monotonic
        let seqs: Vec<u64> = events.iter().map(|e| e.meta.seq).collect();
        for w in seqs.windows(2) {
            assert!(w[0] < w[1], "seqs must be monotonic: {seqs:?}");
        }
    }

    /// Atomicity: if any op fails, no graph state is committed AND no events
    /// are fired. Codex P0 #3.
    #[tokio::test]
    async fn test_apply_batch_atomicity_rollback_on_failure() {
        let bus = crate::bus::EventBus::new();
        let mut sub = bus.subscribe();
        let (graph, state) = SessionGraph::new_with_event_bus(Some(bus.clone()));

        // Pre-populate one session so the second CreateSession in the batch
        // hits a SessionNameExists error.
        graph.create_session("existing".into(), home()).unwrap();

        // Drain pre-existing events from the create_session call so the assert
        // below cleanly checks "no apply events".
        while sub.try_recv().is_some() {}

        let snap_before = state.load_full();
        let sessions_before = snap_before.sessions.len();

        let result = graph.apply_batch(vec![
            Op::CreateSession {
                name: Some("workspace-a".into()),
                cwd: home(),
                initial_command: vec![],
                initial_window_title: None,
            },
            Op::CreateSession {
                name: Some("existing".into()), // will fail: name conflict
                cwd: home(),
                initial_command: vec![],
                initial_window_title: None,
            },
        ]);

        assert!(result.is_err(), "expected apply to fail on name conflict");
        if let Err(crate::apply::BatchError::OpFailed { op_index, .. }) = result {
            assert_eq!(op_index, 1);
        } else {
            panic!("expected OpFailed error, got {result:?}");
        }

        // No commit on failure: session count must be unchanged, "workspace-a"
        // must NOT exist.
        let snap_after = state.load_full();
        assert_eq!(
            snap_after.sessions.len(),
            sessions_before,
            "no session should have been committed"
        );
        assert!(snap_after.find_session_by_name("workspace-a").is_none());

        let fired = sub.try_recv();
        assert!(
            fired.is_none(),
            "no apply events should fire when batch fails; got {fired:?}"
        );
    }

    /// Empty batch is rejected.
    #[tokio::test]
    async fn test_apply_batch_empty_rejected() {
        let bus = crate::bus::EventBus::new();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus));
        let r = graph.apply_batch(vec![]);
        assert!(matches!(r, Err(crate::apply::BatchError::Empty)));
    }

    /// Backref to a future / out-of-range op index is rejected.
    #[tokio::test]
    async fn test_apply_batch_backref_out_of_range() {
        let bus = crate::bus::EventBus::new();
        let (graph, _state) = SessionGraph::new_with_event_bus(Some(bus));
        let r = graph.apply_batch(vec![Op::CreateWindow {
            session: SessionRef::BackRef { op_index: 5 },
            title: "x".into(),
            cwd: None,
            initial_command: vec![],
        }]);
        assert!(matches!(
            r,
            Err(crate::apply::BatchError::BackRefOutOfRange { .. })
        ));
    }
}
