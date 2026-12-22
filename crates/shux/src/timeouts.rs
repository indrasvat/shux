/// Keeps periodic redraw out of tests driven by explicit render notifications.
#[cfg(test)]
pub(crate) const TEST_RENDER_TICK: std::time::Duration = std::time::Duration::from_secs(3600);
