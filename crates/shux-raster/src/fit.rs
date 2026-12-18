use fontdue::{Font, Metrics};

pub(crate) const SNAPSHOT_FONT_SIZE: f32 = 14.0;
pub(crate) const MISSING_GLYPH: u32 = u32::MAX;

/// Fit a fallback glyph inside the primary font's cell box.
///
/// Keep the original size when it fits. Otherwise rerasterize at the
/// tighter scale, with a 6pt floor for very small cells.
pub(crate) fn fit_and_rasterize(
    font: &Font,
    ch: char,
    primary_size: f32,
    box_w: u32,
    box_h: u32,
) -> (Metrics, Vec<u8>) {
    let (probe_metrics, probe_bitmap) = font.rasterize(ch, primary_size);
    if probe_metrics.width <= box_w as usize && probe_metrics.height <= box_h as usize {
        return (probe_metrics, probe_bitmap);
    }
    let scale_w = box_w as f32 / probe_metrics.width.max(1) as f32;
    let scale_h = box_h as f32 / probe_metrics.height.max(1) as f32;
    let scale = scale_w.min(scale_h).min(1.0);
    let fit_size = (primary_size * scale).max(6.0);
    font.rasterize(ch, fit_size)
}
