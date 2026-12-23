/// How often `shux attention`'s key reader looks for a closed terminal; short,
/// so the screen ends within a second of it.
pub(crate) const ATTENTION_KEY_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// How often background scrollback maintenance checks budgets and cold pages.
pub(crate) const SCROLLBACK_MAINTENANCE_TICK: std::time::Duration =
    std::time::Duration::from_millis(200);

/// How long sizes must stop arriving before a slow history is rewrapped.
pub(crate) const REWRAP_SETTLE: std::time::Duration = std::time::Duration::from_millis(50);
/// A rewrap expected to take longer than this waits for the drag to settle.
pub(crate) const REWRAP_SLOW: std::time::Duration = std::time::Duration::from_millis(4);
/// The space between two waiting panes' rewraps.
pub(crate) const REWRAP_GAP: std::time::Duration = std::time::Duration::from_millis(10);

/// Keeps periodic redraw out of tests driven by explicit render notifications.
#[cfg(test)]
pub(crate) const TEST_RENDER_TICK: std::time::Duration = std::time::Duration::from_secs(3600);
