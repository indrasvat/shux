//! Each pane's scrollback, saved beside the workspace and laid back above its
//! restored shell (#330).
//!
//! One saver task copies the panes whose primary screen changed (row `Arc`s,
//! under the I/O lock), then encodes and writes each off it. Two events
//! overtake it: a clear (ED 3, RIS) unlinks the pane's file before anyone can
//! see the cleared screen, and a close unlinks the closed panes' files before
//! the close is acknowledged. The [`Fence`] keeps a save that was already
//! under way from putting either back.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shux_core::model::PaneId;
use shux_vt::{HistoryKey, PaneHistory};

use crate::workspace_store::{self, Store};

/// Every pane's saved scrollback together stays under this.
pub(crate) const CAP: u64 = 32 << 20;
/// A pane's scrollback is saved at most this often.
const SAVE_EVERY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Fence {
    /// The last clear of each pane: its terminal's incarnation and clear
    /// count. A save of an older terminal, or of fewer clears, is overtaken.
    cleared: HashMap<PaneId, (u64, u64)>,
    /// Closed panes not yet gone from the graph: never written again.
    gone: HashSet<PaneId>,
    /// What each file on disk holds, in bytes.
    sizes: HashMap<PaneId, u64>,
}

/// The saved scrollback files of one daemon's store.
pub(crate) struct Files {
    /// Weak: the state lock goes with the writer, at the final save.
    store: std::sync::Weak<Store>,
    /// The store's directory: forgetting needs no lock, and must work even
    /// while panes end after the final save.
    dir: PathBuf,
    fence: Mutex<Fence>,
    /// [`CAP`], lowered by tests.
    cap: std::sync::atomic::AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One snapshot of a pane to save, and what it was taken from.
struct Taken {
    pane: PaneId,
    incarnation: u64,
    history: PaneHistory,
    key: HistoryKey,
}

impl Files {
    pub(crate) fn new(store: &Arc<Store>) -> Self {
        let sizes = store
            .history_files()
            .map(|files| files.into_iter().collect())
            .unwrap_or_default();
        Self {
            store: Arc::downgrade(store),
            dir: store.dir().to_path_buf(),
            fence: Mutex::new(Fence {
                sizes,
                ..Default::default()
            }),
            cap: std::sync::atomic::AtomicU64::new(CAP),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_cap(&self, cap: u64) {
        self.cap.store(cap, std::sync::atomic::Ordering::Relaxed);
    }

    fn cap(&self) -> u64 {
        self.cap.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn store(&self) -> std::io::Result<Arc<Store>> {
        self.store
            .upgrade()
            .ok_or_else(|| std::io::Error::other("the workspace is no longer saved"))
    }

    /// `pane`'s program cleared its scrollback: every saved copy goes now,
    /// before the cleared screen is shown. Called under the I/O lock.
    pub(crate) fn forget_cleared(&self, pane: PaneId, incarnation: u64, clears: u64) {
        let mut fence = lock(&self.fence);
        fence.cleared.insert(pane, (incarnation, clears));
        fence.sizes.remove(&pane);
        if let Err(e) = workspace_store::forget_history(&self.dir, pane) {
            tracing::error!(%pane, "scrollback: could not delete it after a clear: {e}");
        }
    }

    /// Closed panes: every saved copy goes before the close is acknowledged.
    pub(crate) fn forget_closed(&self, panes: &[PaneId]) {
        let mut fence = lock(&self.fence);
        for pane in panes {
            fence.gone.insert(*pane);
            fence.cleared.remove(pane);
            fence.sizes.remove(pane);
            // Left behind, the next start deletes it: its pane is not in the
            // workspace that close saved.
            if let Err(e) = workspace_store::forget_history(&self.dir, *pane) {
                tracing::warn!(%pane, "scrollback: could not delete a closed pane's: {e}");
            }
        }
        drop(fence);
        // Off the io lock: durable across a power cut too.
        if let Err(e) = std::fs::File::open(&self.dir).and_then(|d| d.sync_all()) {
            tracing::warn!("scrollback: {e}");
        }
    }

    /// Delete every saved scrollback, as `[restore] scrollback = false` asks.
    /// Runs within a saver pass, so no save is under way.
    fn purge(&self) -> std::io::Result<()> {
        lock(&self.fence).sizes.clear();
        self.store()?.discard_history()
    }

    /// Set aside a file that could not be restored.
    pub(crate) fn quarantine(&self, pane: PaneId, why: &shux_vt::HistoryError) {
        lock(&self.fence).sizes.remove(&pane);
        if let Ok(store) = self.store() {
            set_aside(&store, pane, why.reason(), why);
        }
    }

    /// Write one pane's scrollback, within `budget` bytes, and say whether
    /// lines had to be left out. `Ok(None)`: a clear or a close overtook it,
    /// and nothing was written.
    fn save(&self, t: &Taken, budget: u64) -> std::io::Result<Option<bool>> {
        let overtaken = |fence: &Fence| {
            fence.gone.contains(&t.pane)
                || fence
                    .cleared
                    .get(&t.pane)
                    .is_some_and(|c| *c > (t.incarnation, t.key.clears()))
        };
        if overtaken(&lock(&self.fence)) {
            return Ok(None);
        }
        let (bytes, trimmed) = t
            .history
            .encode_within(&t.pane.to_string(), budget as usize);
        let store = self.store()?;
        let staged = store.stage_history(t.pane, &bytes)?;
        #[cfg(test)]
        test_hooks::stall();
        let mut fence = lock(&self.fence);
        if overtaken(&fence) {
            let _ = std::fs::remove_file(&staged);
            return Ok(None);
        }
        store.commit_history(&staged, t.pane)?;
        fence.sizes.insert(t.pane, bytes.len() as u64);
        drop(fence);
        store.sync_dir()?;
        Ok(Some(trimmed))
    }

    /// Bytes `pane` may use now: an equal share of the cap, and never more
    /// than the other files leave free.
    fn budget(&self, pane: PaneId, panes: usize) -> u64 {
        let fence = lock(&self.fence);
        let others: u64 = fence
            .sizes
            .iter()
            .filter(|(p, _)| **p != pane)
            .map(|(_, s)| s)
            .sum();
        (self.cap() / panes.max(1) as u64).min(self.cap().saturating_sub(others))
    }

    /// Panes whose file is over the share they would get now.
    fn over_share(&self, panes: usize) -> Vec<PaneId> {
        let share = self.cap() / panes.max(1) as u64;
        lock(&self.fence)
            .sizes
            .iter()
            .filter(|(_, s)| **s > share)
            .map(|(p, _)| *p)
            .collect()
    }
}

/// After a batch of `pane`'s output: a clear in it (the clear count moved)
/// forgets the saved copy, under the same I/O lock that shows the batch.
pub(crate) fn note_clears(
    state: &crate::pane_io::PaneIoState,
    pane: PaneId,
    incarnation: u64,
    before: u64,
    after: u64,
) {
    if after != before
        && let Some(files) = state.persist.history_files()
    {
        files.forget_cleared(pane, incarnation, after);
    }
}

/// Set `pane`'s file aside as `reason`, saying in the log why (`detail`).
fn set_aside(store: &Store, pane: PaneId, reason: &str, detail: &dyn std::fmt::Display) {
    match store.quarantine_history(pane, reason) {
        Ok(to) => tracing::warn!(%pane, "scrollback: {detail}; set aside as {}", to.display()),
        Err(e) => tracing::error!(%pane, "scrollback: {detail}; could not set it aside: {e}"),
    }
}

/// The saver's memory of what it last wrote, per pane, and the config that
/// says whether to save at all.
#[derive(Default)]
pub(crate) struct Saver {
    saved: HashMap<PaneId, (u64, HistoryKey)>,
    /// Panes saved short of their rows, and the budget they had then: saved
    /// again once theirs grows.
    short: HashMap<PaneId, u64>,
    purged: bool,
    config: Option<shux_core::config::ConfigHandle>,
}

impl Saver {
    pub(crate) fn set_config(&mut self, config: shux_core::config::ConfigHandle) {
        self.config = Some(config);
    }

    /// `[restore] scrollback` as configured now.
    pub(crate) fn wanted(&self) -> bool {
        self.config
            .as_ref()
            .is_none_or(|c| c.current().restore.scrollback)
    }
}

/// One pass: save every eligible pane whose scrollback changed since its last
/// save, or delete everything when `scrollback` is off. Never holds the I/O
/// lock across encoding or file I/O.
pub(crate) async fn save_changed(
    saver: &tokio::sync::Mutex<Saver>,
    io_state: &Arc<tokio::sync::Mutex<crate::pane_io::PaneIoState>>,
    graph: &shux_core::graph::GraphHandle,
    scrollback: bool,
) {
    let mut saver = saver.lock().await;
    let persist = io_state.lock().await.persist.clone();
    let Some(files) = persist.history_files() else {
        return;
    };
    if !scrollback {
        if !saver.purged {
            let files = Arc::clone(&files);
            match tokio::task::spawn_blocking(move || files.purge()).await {
                Ok(Ok(())) => saver.purged = true,
                Ok(Err(e)) => tracing::warn!("scrollback: could not delete what was saved: {e}"),
                Err(e) => tracing::warn!("scrollback: {e}"),
            }
            saver.saved.clear();
        }
        return;
    }
    saver.purged = false;
    let snapshot = graph.snapshot();
    // A close still in flight keeps its pane in the graph: its mark stays.
    lock(&files.fence)
        .gone
        .retain(|p| snapshot.panes.contains_key(p));
    let eligible = persist.saved_panes(&snapshot);
    saver.saved.retain(|p, _| eligible.contains(p));
    saver.short.retain(|p, _| eligible.contains(p));
    for pane in files.over_share(eligible.len()) {
        saver.saved.remove(&pane);
    }
    let grown: Vec<PaneId> = saver
        .short
        .iter()
        .filter(|(p, had)| files.budget(**p, eligible.len()) > **had)
        .map(|(p, _)| *p)
        .collect();
    for pane in grown {
        saver.saved.remove(&pane);
    }
    for &pane in &eligible {
        let t = {
            let state = io_state.lock().await;
            let (Some(vt), Some(&incarnation)) =
                (state.vts.get(&pane), state.incarnations.get(&pane))
            else {
                continue;
            };
            let key = vt.history_key();
            if saver.saved.get(&pane) == Some(&(incarnation, key)) {
                continue;
            }
            Taken {
                pane,
                incarnation,
                history: PaneHistory::from_vt(vt),
                key,
            }
        };
        let budget = files.budget(t.pane, eligible.len());
        let f = Arc::clone(&files);
        let (pane, mark) = (t.pane, (t.incarnation, t.key));
        match tokio::task::spawn_blocking(move || f.save(&t, budget)).await {
            Ok(Ok(trimmed)) => {
                saver.saved.insert(pane, mark);
                if trimmed == Some(true) {
                    saver.short.insert(pane, budget);
                } else {
                    saver.short.remove(&pane);
                }
            }
            Ok(Err(e)) => tracing::warn!(%pane, "scrollback: could not save: {e}"),
            Err(e) => tracing::warn!(%pane, "scrollback: {e}"),
        }
    }
}

/// Save on a fixed cadence until cancelled.
pub(crate) async fn run_saver(
    saver: Arc<tokio::sync::Mutex<Saver>>,
    io_state: Arc<tokio::sync::Mutex<crate::pane_io::PaneIoState>>,
    graph: shux_core::graph::GraphHandle,
    config: shux_core::config::ConfigHandle,
    cancel: tokio_util::sync::CancellationToken,
) {
    saver.lock().await.set_config(config);
    let mut tick = tokio::time::interval(SAVE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        let wanted = saver.lock().await.wanted();
        save_changed(&saver, &io_state, &graph, wanted).await;
    }
}

/// Keep compression off the pane output and rendering tasks.
pub(crate) async fn compress_pages(
    io_state: Arc<tokio::sync::Mutex<crate::pane_io::PaneIoState>>,
    config: shux_core::config::ConfigHandle,
    cancel: tokio_util::sync::CancellationToken,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        let pages = {
            let limits = config.current().scrollback;
            let mut state = io_state.lock().await;
            let budget = state.history_budget.clone();
            budget.set_limit(limits.total_bytes);
            let mut changed = false;
            for vt in state.vts.values_mut() {
                let before = vt.primary_grid().scrollback_len();
                vt.set_history_limit(limits.pane_bytes);
                changed |= before != vt.primary_grid().scrollback_len();
            }
            let mut pressured = budget.take_pressure();
            while pressured || budget.used() > limits.total_bytes {
                let Some(vt) = state
                    .vts
                    .values_mut()
                    .max_by_key(|vt| vt.primary_grid().scrollback_len())
                else {
                    break;
                };
                if !vt.release_history_page() {
                    break;
                }
                changed = true;
                pressured = false;
            }
            if changed {
                state.render_pulse.bump();
            }
            state
                .vts
                .values()
                .flat_map(|vt| vt.history_compression(8))
                .take(64)
                .collect::<Vec<_>>()
        };
        if !pages.is_empty() {
            let result = tokio::task::spawn_blocking(move || {
                for page in pages {
                    page.run();
                }
            })
            .await;
            if let Err(error) = result {
                tracing::warn!(%error, "scrollback compression task failed");
            }
        }
    }
}

/// Decode a restored pane's saved scrollback. `Err` is the reason it was set
/// aside, fit to show in the pane.
pub(crate) async fn decode(
    files: Arc<Files>,
    pane: PaneId,
    saved: Result<Vec<u8>, String>,
) -> Result<Arc<PaneHistory>, String> {
    let bytes = saved?;
    let limit = crate::pane_spawn::daemon_scrollback_config().pane_bytes;
    let decoded = tokio::task::spawn_blocking(move || {
        PaneHistory::decode_with_limit(&bytes, &pane.to_string(), limit)
    })
    .await
    .map_err(|e| e.to_string())?;
    decoded.map(Arc::new).map_err(|e| {
        files.quarantine(pane, &e);
        e.reason().to_owned()
    })
}

/// Read the saved scrollback of each of `panes` from `store`, delete the
/// rest. Files over what is left of the cap, or unreadable, are set aside.
pub(crate) fn load(
    store: &Store,
    panes: &HashSet<PaneId>,
) -> HashMap<PaneId, Result<Vec<u8>, String>> {
    if let Err(e) = store.remove_staged_history() {
        tracing::warn!("scrollback: could not delete half-written files: {e}");
    }
    let files = match store.history_files() {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("scrollback: cannot list the saved files: {e}");
            return HashMap::new();
        }
    };
    let mut out = HashMap::new();
    let mut total = 0u64;
    let refuse = |pane: PaneId, reason: &str, detail: &dyn std::fmt::Display| {
        set_aside(store, pane, reason, detail);
        Err(reason.to_owned())
    };
    for (pane, size) in files {
        if !panes.contains(&pane) {
            if let Err(e) = workspace_store::forget_history(store.dir(), pane) {
                tracing::warn!(%pane, "scrollback: could not delete an orphan: {e}");
            }
            continue;
        }
        let read = if total + size > CAP {
            refuse(
                pane,
                "over-cap",
                &format_args!("{size} bytes, over the cap"),
            )
        } else {
            match store.read_history(pane, CAP - total) {
                Ok(Some(bytes)) => {
                    total += bytes.len() as u64;
                    Ok(bytes)
                }
                Ok(None) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    refuse(pane, "over-cap", &e)
                }
                Err(e) => refuse(pane, "unreadable", &e),
            }
        };
        out.insert(pane, read);
    }
    out
}

/// Where restored panes' saved scrollback waits to be laid into their new
/// terminals.
pub(crate) type Pending = HashMap<PaneId, Arc<PaneHistory>>;

/// Hold a save between staging its file and putting it in place, so a test
/// can act while it is in flight. nextest's process-per-test isolates it.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::sync::{Arc, Condvar, Mutex};

    #[derive(Default)]
    pub(crate) struct Stall {
        state: Mutex<(bool, bool)>,
        cv: Condvar,
    }

    impl Stall {
        /// Block until a save has reached the stall.
        pub(crate) fn wait_reached(&self) {
            let mut s = self.state.lock().unwrap();
            while !s.0 {
                s = self.cv.wait(s).unwrap();
            }
        }

        pub(crate) fn release(&self) {
            self.state.lock().unwrap().1 = true;
            self.cv.notify_all();
        }
    }

    static ARMED: Mutex<Option<Arc<Stall>>> = Mutex::new(None);

    pub(crate) fn arm() -> Arc<Stall> {
        let s = Arc::new(Stall::default());
        *ARMED.lock().unwrap() = Some(s.clone());
        s
    }

    pub(crate) fn stall() {
        let Some(s) = ARMED.lock().unwrap().take() else {
            return;
        };
        let mut st = s.state.lock().unwrap();
        st.0 = true;
        s.cv.notify_all();
        while !st.1 {
            st = s.cv.wait(st).unwrap();
        }
    }
}
