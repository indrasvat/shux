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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shux_core::model::PaneId;
use shux_vt::{HistoryKey, PaneHistory};

use crate::workspace_store::Store;

/// Every pane's saved scrollback together stays under this.
pub(crate) const CAP: u64 = 32 << 20;
/// A pane's scrollback is saved at most this often.
const SAVE_EVERY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Fence {
    /// The clear count each pane's file must be newer than.
    cleared: HashMap<PaneId, u64>,
    /// Closed panes: never written again.
    gone: HashSet<PaneId>,
    /// What each file on disk holds, in bytes.
    sizes: HashMap<PaneId, u64>,
}

/// The saved scrollback files of one daemon's store.
pub(crate) struct Files {
    /// Weak: the state lock goes with the writer, at the final save.
    store: std::sync::Weak<Store>,
    fence: Mutex<Fence>,
    /// [`CAP`], lowered by tests.
    cap: std::sync::atomic::AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Files {
    pub(crate) fn new(store: &Arc<Store>) -> Self {
        let sizes = store
            .history_files()
            .map(|files| files.into_iter().collect())
            .unwrap_or_default();
        Self {
            store: Arc::downgrade(store),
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

    /// `pane`'s program cleared its scrollback: the saved copy goes now,
    /// before the cleared screen is shown. Called under the I/O lock; one
    /// unlink, no sync.
    pub(crate) fn forget_cleared(&self, pane: PaneId, clears: u64) {
        let mut fence = lock(&self.fence);
        fence.cleared.insert(pane, clears);
        fence.sizes.remove(&pane);
        if let Err(e) = self.store().and_then(|s| s.unlink_history(pane)) {
            tracing::error!(%pane, "scrollback: could not delete it after a clear: {e}");
        }
    }

    /// Closed panes: their files go before the close is acknowledged.
    pub(crate) fn forget_closed(&self, panes: &[PaneId]) {
        if panes.is_empty() {
            return;
        }
        let mut fence = lock(&self.fence);
        for pane in panes {
            fence.gone.insert(*pane);
            fence.cleared.remove(pane);
            fence.sizes.remove(pane);
            // Left behind, the next start deletes it: its pane is not in the
            // workspace that close saved.
            if let Err(e) = self.store().and_then(|s| s.unlink_history(*pane)) {
                tracing::warn!(%pane, "scrollback: could not delete a closed pane's: {e}");
            }
        }
        drop(fence);
        if let Err(e) = self.store().and_then(|s| s.sync_dir()) {
            tracing::warn!("scrollback: {e}");
        }
    }

    /// Delete every saved scrollback, as `[restore] scrollback = false` asks.
    pub(crate) fn purge(&self) -> std::io::Result<()> {
        let mut fence = lock(&self.fence);
        fence.sizes.clear();
        self.store()?.discard_history()
    }

    /// Set aside a file that could not be restored; `reason` names why.
    pub(crate) fn quarantine(&self, pane: PaneId, reason: &str) {
        lock(&self.fence).sizes.remove(&pane);
        match self
            .store()
            .and_then(|s| s.quarantine_history(pane, reason))
        {
            Ok(to) => tracing::warn!(%pane, "scrollback: {reason}; set aside as {}", to.display()),
            Err(e) => {
                tracing::error!(%pane, "scrollback: {reason}, and could not set it aside: {e}")
            }
        }
    }

    /// Write one pane's scrollback, within `budget` bytes. `Ok(false)`: a
    /// clear or a close overtook it, and nothing was written.
    fn save(
        &self,
        pane: PaneId,
        history: &PaneHistory,
        key: HistoryKey,
        budget: u64,
    ) -> std::io::Result<bool> {
        let overtaken = |fence: &Fence| {
            fence.gone.contains(&pane)
                || fence.cleared.get(&pane).is_some_and(|c| *c > key.clears())
        };
        if overtaken(&lock(&self.fence)) {
            return Ok(false);
        }
        let bytes = history.encode(&pane.to_string(), budget as usize);
        let store = self.store()?;
        let staged = store.stage_history(pane, &bytes)?;
        #[cfg(test)]
        test_hooks::stall();
        let mut fence = lock(&self.fence);
        if overtaken(&fence) {
            let _ = std::fs::remove_file(&staged);
            return Ok(false);
        }
        store.commit_history(&staged, pane)?;
        fence.sizes.insert(pane, bytes.len() as u64);
        drop(fence);
        store.sync_dir()?;
        Ok(true)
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

/// The saver's memory of what it last wrote, per pane.
#[derive(Default)]
pub(crate) struct Saver {
    saved: HashMap<PaneId, HistoryKey>,
    purged: bool,
}

impl Saver {
    /// Whether the last pass found saving turned off.
    pub(crate) fn is_off(&self) -> bool {
        self.purged
    }
}

/// One pass: save every eligible pane whose scrollback changed since its last
/// save. Never holds the I/O lock across encoding or file I/O.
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
    let eligible = persist.saved_panes(&graph.snapshot());
    saver.saved.retain(|p, _| eligible.contains(p));
    for pane in files.over_share(eligible.len()) {
        saver.saved.remove(&pane);
    }
    let changed: Vec<(PaneId, PaneHistory, HistoryKey)> = {
        let state = io_state.lock().await;
        eligible
            .iter()
            .filter_map(|pane| {
                let vt = state.vts.get(pane)?;
                let key = vt.history_key();
                (saver.saved.get(pane) != Some(&key))
                    .then(|| (*pane, PaneHistory::from_vt(vt), key))
            })
            .collect()
    };
    for (pane, history, key) in changed {
        let budget = files.budget(pane, eligible.len());
        let f = Arc::clone(&files);
        match tokio::task::spawn_blocking(move || f.save(pane, &history, key, budget)).await {
            Ok(Ok(_)) => {
                saver.saved.insert(pane, key);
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
    let mut tick = tokio::time::interval(SAVE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
        let scrollback = config.current().restore.scrollback;
        save_changed(&saver, &io_state, &graph, scrollback).await;
    }
}

/// Decode a restored pane's saved scrollback. `Err` is the reason it was set
/// aside, fit to show in the pane.
pub(crate) async fn decode(
    files: Option<Arc<Files>>,
    pane: PaneId,
    saved: Result<Vec<u8>, String>,
) -> Result<Arc<PaneHistory>, String> {
    let bytes = saved?;
    let decoded =
        tokio::task::spawn_blocking(move || PaneHistory::decode(&bytes, &pane.to_string()))
            .await
            .map_err(|e| e.to_string())?;
    decoded.map(Arc::new).map_err(|e| {
        if let Some(files) = &files {
            files.quarantine(pane, e.reason());
        }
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
    let set_aside = |pane: PaneId, reason: &str| {
        match store.quarantine_history(pane, reason) {
            Ok(to) => tracing::warn!(%pane, "scrollback: {reason}; set aside as {}", to.display()),
            Err(e) => {
                tracing::error!(%pane, "scrollback: {reason}, and could not set it aside: {e}")
            }
        }
        Err(reason.to_owned())
    };
    for (pane, size) in files {
        if !panes.contains(&pane) {
            if let Err(e) = store.unlink_history(pane) {
                tracing::warn!(%pane, "scrollback: could not delete an orphan: {e}");
            }
            continue;
        }
        let read = if total + size > CAP {
            set_aside(pane, "over-cap")
        } else {
            match store.read_history(pane, CAP - total) {
                Ok(Some(bytes)) => {
                    total += bytes.len() as u64;
                    Ok(bytes)
                }
                Ok(None) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    set_aside(pane, "over-cap")
                }
                Err(_) => set_aside(pane, "unreadable"),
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
