//! RenderCompositor: orchestrates compose -> diff -> render pipeline.
//!
//! The compositor ties everything together: it takes a grid cell accessor
//! (decoupled from VirtualTerminal via a closure), maps cells into the
//! FrameBuffer, diffs against the previous frame, and renders only
//! changed cells to the terminal via RenderBackend.
//!
//! In this task (009) we support single-pane rendering only. Task 017
//! extends this to multi-pane with borders and layout-aware composition.

use std::collections::HashMap;
use std::io::{self, Write};
use std::time::Instant;

use shux_core::layout::{LayoutNode, Rect, ZoomState};
use shux_core::model::PaneId;

use crate::borders::{BorderColors, BorderStyle, compute_borders};
use crate::buffer::{FrameBuffer, RenderAttrs, RenderCell};
use crate::keyboard::KeyEncoding;
use crate::render::RenderBackend;
use crate::statusbar::StatusBar;
use crate::viewport::{FrameGeometry, FrameInputs, PaneViewport, PresentedPane};

/// Whether the 1-cell outline ring is actually drawn for `content`.
///
/// Suppressed below a 3x3 content area, where the inset would leave a pane with
/// no cells, and when zoomed, so the pane fills the window (matching tmux).
pub(crate) fn borders_visible(content: Rect, style: BorderStyle, zoomed: bool) -> bool {
    !zoomed && style != BorderStyle::None && content.width >= 3 && content.height >= 3
}

/// The rect pane layout is computed against, inset by the outline ring when one
/// is drawn.
///
/// Shared with the daemon's attach loop, which hit-tests mouse events against
/// this same rect: two copies of this rule skew clicks by a cell under
/// `border_style = "none"`, and that style hot-reloads.
pub fn pane_viewport(content: Rect, style: BorderStyle, zoomed: bool) -> Rect {
    if borders_visible(content, style, zoomed) {
        Rect::new(
            content.x + 1,
            content.y + 1,
            content.width - 2,
            content.height - 2,
        )
    } else {
        content
    }
}

/// Statistics from the last render pass, used for performance monitoring
/// against the PRD section 14.1 budget (p50 <= 8ms).
#[derive(Debug, Clone)]
pub struct RenderStats {
    /// How many cells were dirty (differed from previous frame).
    pub dirty_cells: usize,
    /// Total number of cells in the frame.
    pub total_cells: usize,
    /// Time spent composing the VirtualTerminal grid into the FrameBuffer.
    pub compose_time_us: u64,
    /// Time spent diffing current vs previous frame.
    pub diff_time_us: u64,
    /// Time spent rendering dirty cells to the terminal.
    pub render_time_us: u64,
    /// Total frame time (compose + diff + render).
    pub total_time_us: u64,
}

/// Configuration for the RenderCompositor.
#[derive(Debug, Clone)]
pub struct CompositorConfig {
    /// Whether to show a simple border around the single pane.
    /// In single-pane mode this is typically false (the pane fills the
    /// entire terminal). Set to true for testing or when a status bar
    /// reserves space.
    pub show_border: bool,

    /// Number of rows reserved at the bottom for a status bar.
    /// In M0 this is 0 (no status bar). Task 026 will set this to 1.
    pub status_bar_height: u16,

    /// Border style for multi-pane mode. Default `Rounded`.
    pub border_style: BorderStyle,

    /// Border colors for focused/unfocused panes.
    pub border_colors: BorderColors,
}

impl Default for CompositorConfig {
    fn default() -> Self {
        Self {
            show_border: false,
            status_bar_height: 0,
            border_style: BorderStyle::Rounded,
            border_colors: BorderColors::default(),
        }
    }
}

/// Inputs for one multi-pane render cycle.
///
/// The compositor doesn't borrow the SessionGraph directly — that lives in
/// the daemon. The caller assembles a snapshot of layout + per-pane VTs
/// and hands it over.
pub struct MultiPaneFrame<'a> {
    /// Layout tree for the active window.
    pub layout: &'a LayoutNode,
    /// Optional zoom state. If `Some`, the zoomed pane fills the content area.
    pub zoom: Option<&'a ZoomState>,
    /// Pane id currently focused (its border is drawn with the accent color
    /// and the cursor lives inside its rect).
    pub focused: PaneId,
    /// Per-pane virtual terminals keyed by pane id.
    pub vts: &'a HashMap<PaneId, &'a shux_vt::VirtualTerminal>,
    /// What each pane draws on its top border; a missing pane draws nothing.
    pub chrome: Option<&'a HashMap<PaneId, crate::chrome::PaneChrome>>,
    /// Optional status bar (renders into the rows reserved by
    /// `CompositorConfig::status_bar_height`).
    pub status_bar: Option<&'a StatusBar>,
    /// This frame's geometry, prepared by the caller for these `vts` at this
    /// compositor's size; `None` prepares it here, now.
    pub geometry: Option<&'a FrameGeometry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorVisual {
    shape: shux_vt::CursorShape,
    blinking: bool,
    color: Option<shux_vt::Rgb>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorTarget {
    x: u16,
    y: u16,
    visual: CursorVisual,
}

/// The RenderCompositor is responsible for:
/// 1. Reading cells from a VirtualTerminal grid (via a closure)
/// 2. Writing them into a FrameBuffer
/// 3. Diffing against the previous frame
/// 4. Rendering only changed cells to the terminal via RenderBackend
///
/// In this task (009) we support single-pane rendering only. Task 017
/// extends this to multi-pane with borders and layout-aware composition.
pub struct RenderCompositor<W: Write> {
    buffer: FrameBuffer,
    backend: RenderBackend<W>,
    config: CompositorConfig,
    last_stats: Option<RenderStats>,
    /// Set to true after resize or other events that require a full redraw.
    force_full_redraw: bool,
    /// Best-known terminal cursor position after the previous render.
    ///
    /// `None` means hidden. The first render starts unknown, so the
    /// compositor still emits an initial hide/show pair as needed.
    terminal_cursor: Option<(u16, u16)>,
    /// Best-known host-terminal cursor shape/color. Tracked separately from
    /// position so cursor-only movement can still emit just `MoveTo`.
    terminal_cursor_visual: Option<CursorVisual>,
    cursor_state_known: bool,
    /// Keep the terminal cursor hidden whatever the focused pane says.
    cursor_hidden: bool,
    /// The keyboard modes to keep the terminal in; `None` leaves them alone.
    keyboard: Option<KeyEncoding>,
    /// The modes it is in, as far as known.
    terminal_keyboard: Option<KeyEncoding>,
    reflows_alternate_screen: bool,
    images: crate::kitty_emit::KittyEmitter,
    /// What each pane showed in the last `render_multi_pane` frame.
    pane_views: HashMap<PaneId, PaneViewport>,
}

impl<W: Write> RenderCompositor<W> {
    pub fn new(width: u16, height: u16, out: W, config: CompositorConfig) -> Self {
        Self {
            buffer: FrameBuffer::new(width, height),
            backend: RenderBackend::new(out),
            config,
            last_stats: None,
            force_full_redraw: true, // First render is always full
            terminal_cursor: None,
            terminal_cursor_visual: None,
            cursor_state_known: false,
            cursor_hidden: false,
            keyboard: None,
            terminal_keyboard: None,
            reflows_alternate_screen: false,
            images: crate::kitty_emit::KittyEmitter::default(),
            pane_views: HashMap::new(),
        }
    }

    /// Handle a terminal resize event. Resizes the internal buffer and
    /// forces a full redraw on the next render pass.
    pub fn resize(&mut self, width: u16, height: u16) {
        self.buffer.resize(width, height);
        self.redraw_after_resize();
        self.terminal_cursor_visual = None;
    }

    /// Get the usable area for the pane content (excluding borders and
    /// status bar).
    ///
    /// Returns `(x, y, width, height)` describing the content rectangle.
    pub fn content_area(&self) -> (u16, u16, u16, u16) {
        let border_offset = if self.config.show_border { 1 } else { 0 };
        let x = border_offset;
        let y = border_offset;
        let w = self.buffer.width().saturating_sub(border_offset * 2);
        let h = self
            .buffer
            .height()
            .saturating_sub(border_offset * 2)
            .saturating_sub(self.config.status_bar_height);
        (x, y, w, h)
    }

    /// Compose a single pane's grid into the frame buffer and render.
    ///
    /// `grid_cell_fn` is a callback that returns the RenderCell at a given
    /// (col, row) position in the virtual terminal grid. This decouples
    /// the compositor from the VirtualTerminal type (which lives in
    /// shux-vt).
    ///
    /// `cursor_pos` is the cursor position within the pane (col, row),
    /// or None if the cursor should be hidden.
    pub fn render_frame<F>(
        &mut self,
        grid_cell_fn: F,
        grid_width: u16,
        grid_height: u16,
        cursor_pos: Option<(u16, u16)>,
    ) -> io::Result<RenderStats>
    where
        F: Fn(u16, u16) -> RenderCell,
    {
        let frame_start = Instant::now();

        // --- Phase 1: Compose ---
        let compose_start = Instant::now();

        self.buffer.clear_current();

        // Draw border if configured
        if self.config.show_border {
            self.compose_border();
        }

        // Map VT grid cells into the frame buffer
        let (content_x, content_y, content_w, content_h) = self.content_area();

        for row in 0..content_h.min(grid_height) {
            for col in 0..content_w.min(grid_width) {
                let cell = grid_cell_fn(col, row);
                self.buffer.set_cell(content_x + col, content_y + row, cell);
            }
        }

        let compose_time = compose_start.elapsed();

        // --- Phase 2: Diff ---
        let diff_start = Instant::now();

        let dirty = if self.force_full_redraw {
            self.buffer.invalidate();
            self.force_full_redraw = false;
            self.buffer.diff()
        } else {
            self.buffer.diff()
        };

        let dirty_count = dirty.len();
        let diff_time = diff_start.elapsed();

        // --- Phase 3: Render ---
        let render_start = Instant::now();

        let target_cursor = cursor_pos.and_then(|(cx, cy)| {
            let screen_x = content_x + cx;
            let screen_y = content_y + cy;
            (screen_x < self.buffer.width() && screen_y < self.buffer.height())
                .then_some((screen_x, screen_y))
        });
        let target_cursor = target_cursor.map(|(x, y)| CursorTarget {
            x,
            y,
            visual: CursorVisual {
                shape: shux_vt::CursorShape::Block,
                blinking: false,
                color: None,
            },
        });
        self.backend.begin_frame();
        self.render_dirty_and_cursor(&dirty, target_cursor, false, None)?;
        self.backend.end_frame()?;

        let render_time = render_start.elapsed();

        // --- Swap buffers ---
        self.buffer.swap();

        let total_time = frame_start.elapsed();

        let stats = RenderStats {
            dirty_cells: dirty_count,
            total_cells: (self.buffer.width() as usize) * (self.buffer.height() as usize),
            compose_time_us: compose_time.as_micros() as u64,
            diff_time_us: diff_time.as_micros() as u64,
            render_time_us: render_time.as_micros() as u64,
            total_time_us: total_time.as_micros() as u64,
        };

        self.last_stats = Some(stats.clone());
        Ok(stats)
    }

    /// Draw a simple Unicode box border around the content area.
    /// Uses single-line box-drawing characters: top-left, top-right,
    /// bottom-left, bottom-right, horizontal, vertical.
    fn compose_border(&mut self) {
        let w = self.buffer.width();
        let h = self
            .buffer
            .height()
            .saturating_sub(self.config.status_bar_height);

        if w < 2 || h < 2 {
            return;
        }

        let border_cell = |ch: char| RenderCell {
            ch,
            fg: None, // Use default terminal color; task 024 adds theme tokens
            bg: None,
            attrs: RenderAttrs::default(),
            extended: None,
            wide_continuation: false,
        };

        // Corners
        self.buffer.set_cell(0, 0, border_cell('\u{250C}')); // box light down and right
        self.buffer.set_cell(w - 1, 0, border_cell('\u{2510}')); // box light down and left
        self.buffer.set_cell(0, h - 1, border_cell('\u{2514}')); // box light up and right
        self.buffer.set_cell(w - 1, h - 1, border_cell('\u{2518}')); // box light up and left

        // Top and bottom borders
        for col in 1..(w - 1) {
            self.buffer.set_cell(col, 0, border_cell('\u{2500}')); // horizontal
            self.buffer.set_cell(col, h - 1, border_cell('\u{2500}'));
        }

        // Left and right borders
        for row in 1..(h - 1) {
            self.buffer.set_cell(0, row, border_cell('\u{2502}')); // vertical
            self.buffer.set_cell(w - 1, row, border_cell('\u{2502}'));
        }
    }

    /// Turn image re-transmit on for this attach. Off unless the client says
    /// its terminal can draw them.
    pub fn set_graphics(&mut self, enabled: bool) {
        self.images.set_enabled(enabled);
    }

    /// The size in pixels of one of the client's own cells, if it reported
    /// one: a picture placed partway into a cell is offset in those pixels.
    pub fn set_cell_pixels(&mut self, cell: Option<(u16, u16)>) {
        self.images.set_cell_pixels(cell);
    }

    /// Cells and colours only; see `AttachHello::plain`. Images are the
    /// caller's: `set_graphics(graphics && !plain)`.
    pub fn set_plain(&mut self, plain: bool) {
        self.backend.set_plain(plain);
    }

    /// Hide the terminal cursor from the next frame on, for an overlay that
    /// draws its own (copy mode) or covers the focused pane (help).
    pub fn set_cursor_hidden(&mut self, hidden: bool) {
        self.cursor_hidden = hidden;
    }

    /// Keep the terminal in these keyboard modes from the next frame on.
    pub fn set_keyboard(&mut self, keyboard: Option<KeyEncoding>) {
        self.keyboard = keyboard;
    }

    /// Force a full redraw on the next render pass. Call this after
    /// events that may have corrupted the terminal state (e.g., a
    /// child process writing directly to the terminal).
    pub fn force_redraw(&mut self) {
        self.force_full_redraw = true;
    }

    /// The terminal may have discarded a full frame, including image data.
    pub fn redraw_after_drop(&mut self) {
        self.redraw_after_resize();
        self.images.invalidate();
    }

    /// Repaint the screen and image placements while reusing cached pixels.
    pub fn redraw_after_resize(&mut self) {
        self.force_redraw();
        self.cursor_state_known = false;
        self.terminal_keyboard = None;
    }

    /// The last composed frame added or deleted data in the host image cache.
    pub fn image_cache_changed(&self) -> bool {
        self.images.cache_changed()
    }

    fn render_dirty_and_cursor(
        &mut self,
        dirty: &[crate::buffer::DirtyCell],
        target_cursor: Option<CursorTarget>,
        full_redraw: bool,
        erase_below: Option<u16>,
    ) -> io::Result<()> {
        let cursor_unknown = !self.cursor_state_known;
        let cursor_visible = self.terminal_cursor.is_some();
        let must_hide = cursor_unknown
            || (!dirty.is_empty() && cursor_visible)
            || (target_cursor.is_none() && cursor_visible);

        if must_hide {
            self.backend.hide_cursor()?;
            self.terminal_cursor = None;
            if cursor_unknown {
                self.terminal_cursor_visual = None;
            }
            self.cursor_state_known = true;
        }

        let whole_row_width = self.reflows_alternate_screen.then_some(self.buffer.width());
        let erase_rows = full_redraw && self.reflows_alternate_screen;
        if let Some(row) = erase_below {
            let (body, footer) = dirty.split_at(dirty.partition_point(|cell| cell.row < row));
            self.backend
                .render_cells(body, whole_row_width, erase_rows)?;
            self.backend.erase_below(row)?;
            self.backend
                .render_cells(footer, whole_row_width, erase_rows)?;
        } else {
            self.backend
                .render_cells(dirty, whole_row_width, erase_rows)?;
        }

        if let Some(target) = target_cursor {
            if self.terminal_cursor_visual != Some(target.visual) {
                self.backend
                    .set_cursor_shape(target.visual.shape, target.visual.blinking)?;
                self.backend.set_cursor_color(target.visual.color)?;
                self.terminal_cursor_visual = Some(target.visual);
            }
            if self.terminal_cursor != Some((target.x, target.y)) {
                let was_hidden = self.terminal_cursor.is_none();
                self.backend.set_cursor(target.x, target.y)?;
                if was_hidden {
                    self.backend.show_cursor()?;
                }
                self.terminal_cursor = Some((target.x, target.y));
                self.cursor_state_known = true;
            }
        } else if must_hide || !dirty.is_empty() {
            // A host can scroll its canvas to retain even a hidden cursor
            // on shrink. Keep ours above the rows the host might clip.
            self.backend.set_cursor(0, 0)?;
        }

        Ok(())
    }

    /// Live-swap the border style. Used by the daemon's attach session
    /// when the user's config.toml changes on disk: the next frame uses
    /// the new style without a restart.
    pub fn set_border_style(&mut self, style: BorderStyle) {
        if self.config.border_style != style {
            self.config.border_style = style;
            self.force_full_redraw = true;
        }
    }

    /// Refresh the canvas for scrolling output and keep the right outline empty
    /// for hosts that reflow the previous screen on resize.
    pub fn set_reflows_alternate_screen(&mut self, reflows: bool) {
        self.reflows_alternate_screen = reflows;
    }

    /// Live-swap the border colors. Mirrors `set_border_style` for the
    /// theme engine (`[theme] border_focused / border_unfocused`).
    pub fn set_border_colors(&mut self, colors: BorderColors) {
        if self.config.border_colors != colors {
            self.config.border_colors = colors;
            self.force_full_redraw = true;
        }
    }

    /// Borrow the underlying writer. Useful in tests where we capture
    /// bytes into a `Cursor<Vec<u8>>` and want to assert on them.
    pub fn inner(&self) -> &W {
        self.backend.inner()
    }

    /// Mutably borrow the underlying writer. The daemon's attach loop
    /// uses this with `Vec<u8>` to drain the rendered ANSI bytes after
    /// each frame.
    pub fn inner_mut(&mut self) -> &mut W {
        self.backend.inner_mut()
    }

    /// Render a full multi-pane frame. Replaces the single-pane path of
    /// `render_frame` for any window with more than one pane (or one pane
    /// inside a layout). Honors zoom state and the configured border style.
    pub fn render_multi_pane(&mut self, frame: MultiPaneFrame<'_>) -> io::Result<RenderStats> {
        self.render_multi_pane_with(frame, |_| {}, |_| {})
    }

    /// Lay chrome into the retained grid before diffing or writing anything.
    /// `overlay` restyles pane rows, so a fill it puts at the end of one also
    /// covers an omitted right border. `popups` go on top and stay as drawn.
    pub fn render_multi_pane_with(
        &mut self,
        frame: MultiPaneFrame<'_>,
        overlay: impl FnOnce(&mut FrameBuffer),
        popups: impl FnOnce(&mut FrameBuffer),
    ) -> io::Result<RenderStats> {
        let frame_start = Instant::now();
        let compose_start = Instant::now();

        let prepared;
        let geometry = match frame.geometry {
            Some(geometry) => geometry,
            None => {
                prepared = crate::viewport::prepare_frame(&FrameInputs {
                    layout: frame.layout,
                    zoom: frame.zoom,
                    cols: self.buffer.width(),
                    rows: self.buffer.height(),
                    status_bar_height: self.config.status_bar_height,
                    border_style: self.config.border_style,
                    panes: &PresentedPane::of_vts(frame.vts),
                    now_ns: shux_vt::monotonic_now_ns(),
                });
                &prepared
            }
        };
        let content = geometry.content;
        self.buffer.clear_current();
        let borders_on = geometry.borders_on;
        let pane_rects = &geometry.rects;

        // Each pane's cells, through the viewport the frame prepared for it.
        let mut placements = Vec::new();
        self.pane_views.clear();
        for (pid, rect) in pane_rects {
            if let (Some(vt), Some(view)) = (frame.vts.get(pid), geometry.views.get(pid)) {
                self.pane_views.insert(*pid, *view);
                self.compose_pane(*view, vt, geometry.pane_sizes_pending.contains(pid));
                if self.images.enabled() {
                    let back = geometry.scrolled_back.filter(|(p, _)| p == pid);
                    let back = back.map_or(0, |(_, rows)| rows);
                    placements.extend(crate::kitty_emit::keyed(*pid, view, vt.grid(), back));
                }
            } else {
                // Missing VT: render an "(no output)" placeholder so the
                // pane is visible.
                self.compose_placeholder(*rect, "(no output)");
            }
        }

        // 3. Draw borders unless we're zoomed or borders are disabled.
        // We pass the OUTER content area (not the inset pane viewport) so
        // compute_borders can render the outline ring around all panes
        // while still drawing inter-pane separators in the gaps reserved
        // by `compute_rects`.
        if borders_on {
            let segments =
                compute_borders(pane_rects, frame.focused, content, self.config.border_style);
            for seg in &segments {
                if self.reflows_alternate_screen && seg.x == content.x + content.width - 1 {
                    continue;
                }
                let cell = RenderCell {
                    ch: seg.ch,
                    fg: Some(if seg.focused {
                        self.config.border_colors.focused
                    } else {
                        self.config.border_colors.unfocused
                    }),
                    bg: None,
                    attrs: RenderAttrs::default(),
                    extended: None,
                    wide_continuation: false,
                };
                self.buffer.set_cell(seg.x, seg.y, cell);
            }

            // Pane titles and status badges, on each pane's top border row.
            if let Some(chrome) = frame.chrome {
                for (pid, rect) in pane_rects {
                    let Some(pane_chrome) = chrome.get(pid) else {
                        continue;
                    };
                    let border = if *pid == frame.focused {
                        self.config.border_colors.focused
                    } else {
                        self.config.border_colors.unfocused
                    };
                    let y = rect.y.saturating_sub(1);
                    for glyph in crate::chrome::title_overlay(pane_chrome, *rect, &segments) {
                        let mut chars = glyph.text.chars();
                        let Some(ch) = chars.next() else {
                            continue;
                        };
                        let extended = chars.next().map(|_| {
                            std::sync::Arc::new(shux_vt::ExtendedAttrs {
                                grapheme: Some(glyph.text.clone()),
                                ..Default::default()
                            })
                        });
                        let cell = RenderCell {
                            ch,
                            fg: Some(glyph.color.unwrap_or(border)),
                            bg: None,
                            attrs: RenderAttrs::default(),
                            extended,
                            wide_continuation: false,
                        };
                        self.buffer.set_cell(glyph.x, y, cell);
                        if glyph.width == 2 {
                            self.buffer.set_cell(
                                glyph.x + 1,
                                y,
                                RenderCell {
                                    ch: ' ',
                                    wide_continuation: true,
                                    ..RenderCell::default()
                                },
                            );
                        }
                    }
                }
            }
        }

        // 4. Status bar (bottom rows). The bar is rendered in row 0 of
        // the reserved area; any extra rows above it (when
        // status_bar_height > 1) are blanked so they don't show stale
        // pane content. Multi-row bars are a future task.
        if let Some(bar) = frame.status_bar {
            let bar_top = self
                .buffer
                .height()
                .saturating_sub(self.config.status_bar_height);
            for row_offset in 0..self.config.status_bar_height {
                let row = bar_top + row_offset;
                if row_offset + 1 == self.config.status_bar_height {
                    let cells = bar.render_row(self.buffer.width());
                    for (col, cell) in cells.into_iter().enumerate() {
                        self.buffer.set_cell(col as u16, row, cell);
                    }
                } else {
                    let blank = RenderCell::default();
                    for col in 0..self.buffer.width() {
                        self.buffer.set_cell(col, row, blank.clone());
                    }
                }
            }
        }

        overlay(&mut self.buffer);
        if borders_on && self.reflows_alternate_screen {
            let edge = content.x + content.width - 1;
            for (_, rect) in pane_rects
                .iter()
                .filter(|(_, rect)| rect.x + rect.width == edge)
            {
                for y in rect.y..rect.y + rect.height {
                    // Carry a trailing fill through the blank border column so
                    // iTerm2 remembers it as one EL when it reflows the row.
                    if let Some(padding) = self
                        .buffer
                        .cell(edge - 1, y)
                        .filter(|cell| cell.bg.is_some() && cell.can_erase_as_padding())
                        && self
                            .buffer
                            .cell(edge, y)
                            .is_some_and(|cell| cell == &RenderCell::default())
                    {
                        self.buffer.set_cell(edge, y, padding.clone());
                    }
                }
            }
        }
        popups(&mut self.buffer);
        let compose_time = compose_start.elapsed();

        // 5. Diff + render.
        let diff_start = Instant::now();
        // A host that reflows during a drag can move rows before the PTY
        // reports the new size. Repaint the canvas for output changing
        // multiple pane rows, while a keypress or status tick stays cheap.
        let full_redraw = std::mem::take(&mut self.force_full_redraw)
            || (self.reflows_alternate_screen
                && self.buffer.changes_span_rows(content.y + content.height));
        if full_redraw {
            self.buffer.invalidate();
        }
        let dirty = self.buffer.diff();
        let dirty_count = dirty.len();
        let diff_time = diff_start.elapsed();

        let render_start = Instant::now();

        // The focused pane's cursor, where its viewport drew its cell.
        let target_cursor = frame
            .vts
            .get(&frame.focused)
            .zip(geometry.views.get(&frame.focused))
            .and_then(|(vt, view)| {
                let (x, y) = view.cursor_cell(vt.cursor())?;
                (x < self.buffer.width() && y < self.buffer.height()).then(|| CursorTarget {
                    x,
                    y,
                    visual: CursorVisual {
                        shape: vt.cursor().shape,
                        blinking: vt.cursor().blinking,
                        color: vt.default_colors().cursor,
                    },
                })
            });
        let target_cursor = target_cursor.filter(|_| !self.cursor_hidden);
        self.backend.begin_frame();
        if let Some(keyboard) = self.keyboard
            && self.terminal_keyboard != self.keyboard
        {
            self.backend
                .set_keyboard(keyboard, self.terminal_keyboard)?;
            self.terminal_keyboard = self.keyboard;
        }
        // iTerm2 can expose more rows before it sends the new PTY size.
        // Clear those rows before drawing the footer inside this update.
        let erase_below = (full_redraw
            && self.reflows_alternate_screen
            && self.config.status_bar_height > 0
            && frame.status_bar.is_some())
        .then(|| self.buffer.height().saturating_sub(1));
        self.render_dirty_and_cursor(&dirty, target_cursor, full_redraw, erase_below)?;
        // Pictures go out AFTER the cells: a terminal that treats an image as a
        // cell attachment erases the slice under any later text write.
        if self
            .images
            .emit(self.backend.frame_writer(), &placements, full_redraw)?
        {
            // Picture placement moves the cursor; restore its frame position.
            let (x, y) = target_cursor.map_or((0, 0), |target| (target.x, target.y));
            self.backend.set_cursor(x, y)?;
        }
        self.backend.end_frame()?;

        let render_time = render_start.elapsed();
        self.buffer.swap();
        let total_time = frame_start.elapsed();

        let stats = RenderStats {
            dirty_cells: dirty_count,
            total_cells: (self.buffer.width() as usize) * (self.buffer.height() as usize),
            compose_time_us: compose_time.as_micros() as u64,
            diff_time_us: diff_time.as_micros() as u64,
            render_time_us: render_time.as_micros() as u64,
            total_time_us: total_time.as_micros() as u64,
        };
        self.last_stats = Some(stats.clone());
        Ok(stats)
    }

    /// Compose a single pane's VT grid into the framebuffer through `view`.
    fn compose_pane(
        &mut self,
        view: PaneViewport,
        vt: &shux_vt::VirtualTerminal,
        size_pending: bool,
    ) {
        let rect = view.rect;
        let grid = vt.grid();
        let defaults = vt.default_colors();
        let (shown_rows, shown_cols) = (view.shown_rows(), view.shown_cols());
        let surplus = RenderCell {
            bg: if size_pending {
                crate::vt_convert::vt_color_to_crossterm_with_default(
                    shux_vt::Color::Default,
                    defaults.bg,
                )
            } else {
                Some(self.config.border_colors.surplus)
            },
            ..RenderCell::default()
        };
        for r in 0..usize::from(rect.height) {
            let row = (r < shown_rows).then(|| grid.visible_row(view.row_offset + r));
            for c in 0..usize::from(rect.width) {
                let rcell = match row {
                    Some(row) if c < shown_cols => RenderCell::from_vt_cell_with_defaults(
                        &view.shown_cell(row, view.col_offset + c),
                        defaults,
                    ),
                    _ => surplus.clone(),
                };
                self.buffer
                    .set_cell(rect.x + c as u16, rect.y + r as u16, rcell);
            }
        }
    }

    /// Render a placeholder string centered in the rect. Used when a pane
    /// has no VT (shouldn't happen in practice, but fail-soft is nicer
    /// than panicking during a render cycle).
    fn compose_placeholder(&mut self, rect: Rect, text: &str) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let text_chars: Vec<char> = text.chars().collect();
        let col = rect
            .x
            .saturating_add(((rect.width as usize).saturating_sub(text_chars.len())) as u16 / 2);
        let row = rect.y + rect.height / 2;
        for (i, ch) in text_chars.iter().take(usize::from(rect.width)).enumerate() {
            self.buffer.set_cell(
                col + i as u16,
                row,
                RenderCell {
                    ch: *ch,
                    fg: None,
                    bg: None,
                    attrs: RenderAttrs {
                        dim: true,
                        ..Default::default()
                    },
                    extended: None,
                    wide_continuation: false,
                },
            );
        }
    }

    /// What each pane showed in the last `render_multi_pane` frame, so input
    /// can name the cell the client sees rather than one drawn since.
    pub fn pane_views(&self) -> &HashMap<PaneId, PaneViewport> {
        &self.pane_views
    }

    /// Get statistics from the last render pass.
    pub fn last_stats(&self) -> Option<&RenderStats> {
        self.last_stats.as_ref()
    }

    /// Clear the screen and reset internal state. Call during
    /// initialization or when restoring the terminal.
    pub fn clear(&mut self) -> io::Result<()> {
        self.backend.clear_screen()?;
        self.force_full_redraw = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Cursor;

    use super::*;
    use crate::buffer::RenderCell;
    use shux_vt::VirtualTerminal;

    /// Helper: create a compositor backed by a `Cursor<Vec<u8>>` sink.
    /// The Cursor wrapper is owned by the compositor, so there are no
    /// borrow conflicts when calling `render_frame` multiple times.
    fn make_compositor(
        width: u16,
        height: u16,
        config: CompositorConfig,
    ) -> RenderCompositor<Cursor<Vec<u8>>> {
        RenderCompositor::new(width, height, Cursor::new(Vec::new()), config)
    }

    #[test]
    fn test_compositor_single_pane_render() {
        let mut output = Vec::new();
        let config = CompositorConfig::default();
        let mut compositor = RenderCompositor::new(80, 24, &mut output, config);

        // Render a simple grid with "Hello" in the first row
        let stats = compositor
            .render_frame(
                |col, _row| {
                    let chars = ['H', 'e', 'l', 'l', 'o'];
                    if (col as usize) < chars.len() {
                        RenderCell::text(chars[col as usize])
                    } else {
                        RenderCell::default()
                    }
                },
                80,
                24,
                Some((5, 0)),
            )
            .unwrap();

        // First render should touch at least some cells
        assert!(stats.dirty_cells > 0);

        // Output should contain the characters
        let output_str = String::from_utf8_lossy(&output);
        assert!(output_str.contains('H'));
        assert!(output_str.contains('e'));
        assert!(output_str.contains('o'));
    }

    #[test]
    fn test_compositor_incremental_render() {
        let mut compositor = make_compositor(10, 5, CompositorConfig::default());

        // First render: "Hello" on row 0 only
        compositor
            .render_frame(
                |col, row| {
                    if row == 0 {
                        let chars = ['H', 'e', 'l', 'l', 'o'];
                        if (col as usize) < chars.len() {
                            RenderCell::text(chars[col as usize])
                        } else {
                            RenderCell::default()
                        }
                    } else {
                        RenderCell::default()
                    }
                },
                10,
                5,
                None,
            )
            .unwrap();

        // Second render: "Hxllo" on row 0 only (only col 1 changed)
        let stats = compositor
            .render_frame(
                |col, row| {
                    if row == 0 {
                        let chars = ['H', 'x', 'l', 'l', 'o'];
                        if (col as usize) < chars.len() {
                            RenderCell::text(chars[col as usize])
                        } else {
                            RenderCell::default()
                        }
                    } else {
                        RenderCell::default()
                    }
                },
                10,
                5,
                None,
            )
            .unwrap();

        // Only 1 cell should be dirty (the 'x' replacing 'e' at row 0, col 1)
        assert_eq!(stats.dirty_cells, 1);
    }

    #[test]
    fn test_compositor_resize() {
        let mut compositor = make_compositor(10, 5, CompositorConfig::default());

        // Initial render
        compositor
            .render_frame(|_, _| RenderCell::text('A'), 10, 5, None)
            .unwrap();

        // Resize
        compositor.resize(20, 10);

        // Render after resize should be a full redraw
        let stats = compositor
            .render_frame(|_, _| RenderCell::text('B'), 20, 10, None)
            .unwrap();

        // All cells should be dirty (full redraw after resize)
        assert_eq!(stats.dirty_cells, 20 * 10);
    }

    #[test]
    fn test_compositor_with_border() {
        let config = CompositorConfig {
            show_border: true,
            status_bar_height: 0,
            ..Default::default()
        };
        let compositor = make_compositor(10, 5, config);

        let (x, y, w, h) = compositor.content_area();
        // With border: content starts at (1,1), width and height reduced by 2
        assert_eq!(x, 1);
        assert_eq!(y, 1);
        assert_eq!(w, 8);
        assert_eq!(h, 3);
    }

    #[test]
    fn test_compositor_with_status_bar() {
        let config = CompositorConfig {
            show_border: false,
            status_bar_height: 1,
            ..Default::default()
        };
        let compositor = make_compositor(80, 24, config);

        let (x, y, w, h) = compositor.content_area();
        assert_eq!(x, 0);
        assert_eq!(y, 0);
        assert_eq!(w, 80);
        assert_eq!(h, 23); // 24 - 1 for status bar
    }

    #[test]
    fn test_compositor_with_border_and_status_bar() {
        let config = CompositorConfig {
            show_border: true,
            status_bar_height: 1,
            ..Default::default()
        };
        let compositor = make_compositor(80, 24, config);

        let (x, y, w, h) = compositor.content_area();
        assert_eq!(x, 1);
        assert_eq!(y, 1);
        assert_eq!(w, 78); // 80 - 2 for borders
        assert_eq!(h, 21); // 24 - 2 borders - 1 status bar
    }

    #[test]
    fn test_render_stats_reported() {
        let mut compositor = make_compositor(10, 5, CompositorConfig::default());

        assert!(compositor.last_stats().is_none());

        compositor
            .render_frame(|_, _| RenderCell::default(), 10, 5, None)
            .unwrap();

        let stats = compositor.last_stats().unwrap();
        assert_eq!(stats.total_cells, 50);
    }

    #[test]
    fn test_force_redraw() {
        let mut compositor = make_compositor(10, 5, CompositorConfig::default());

        // Initial render (full redraw forced automatically)
        compositor
            .render_frame(|_, _| RenderCell::text('A'), 10, 5, None)
            .unwrap();

        // Second render -- identical content, should have 0 dirty cells
        let stats = compositor
            .render_frame(|_, _| RenderCell::text('A'), 10, 5, None)
            .unwrap();
        assert_eq!(stats.dirty_cells, 0);

        // Force redraw
        compositor.force_redraw();

        // Third render -- same content but force redraw means all dirty
        let stats = compositor
            .render_frame(|_, _| RenderCell::text('A'), 10, 5, None)
            .unwrap();
        assert_eq!(stats.dirty_cells, 10 * 5);
    }

    #[test]
    fn test_compositor_clear() {
        let mut output = Vec::new();
        let config = CompositorConfig::default();
        let mut compositor = RenderCompositor::new(10, 5, &mut output, config);

        compositor.clear().unwrap();
        assert!(!output.is_empty());
    }

    #[test]
    fn test_compositor_border_rendering() {
        let mut output = Vec::new();
        let config = CompositorConfig {
            show_border: true,
            status_bar_height: 0,
            ..Default::default()
        };
        let mut compositor = RenderCompositor::new(10, 5, &mut output, config);

        let stats = compositor
            .render_frame(|_, _| RenderCell::text('X'), 8, 3, None)
            .unwrap();

        // All cells should be dirty on first render
        assert_eq!(stats.dirty_cells, 10 * 5);

        // Output should contain box-drawing characters
        let output_str = String::from_utf8_lossy(&output);
        assert!(output_str.contains('\u{250C}')); // top-left corner
        assert!(output_str.contains('\u{2510}')); // top-right corner
        assert!(output_str.contains('\u{2514}')); // bottom-left corner
        assert!(output_str.contains('\u{2518}')); // bottom-right corner
        assert!(output_str.contains('\u{2500}')); // horizontal
        assert!(output_str.contains('\u{2502}')); // vertical
        // Content character should also be present
        assert!(output_str.contains('X'));
    }

    #[test]
    fn attach_omits_only_the_rightmost_border() {
        const WIDTH: usize = 24;
        const HEIGHT: usize = 6;
        let left = PaneId::new();
        let right = PaneId::new();
        let layout = LayoutNode::split(
            shux_core::layout::Direction::Vertical,
            0.5,
            LayoutNode::Leaf { pane: left },
            LayoutNode::Leaf { pane: right },
        );
        let vts = HashMap::new();
        let draw = |omit| {
            let mut compositor =
                RenderCompositor::new(WIDTH as u16, HEIGHT as u16, Vec::new(), Default::default());
            compositor.set_reflows_alternate_screen(omit);
            compositor
                .render_multi_pane(MultiPaneFrame {
                    layout: &layout,
                    zoom: None,
                    focused: left,
                    vts: &vts,
                    chrome: None,
                    status_bar: None,
                    geometry: None,
                })
                .unwrap();
            let mut screen = VirtualTerminal::new(HEIGHT, WIDTH);
            screen.process(compositor.inner());
            screen
        };
        let regular = draw(false);
        let omit = draw(true);
        for row in 0..HEIGHT {
            let regular = regular.grid().visible_row(row);
            let omit = omit.grid().visible_row(row);
            assert_ne!(regular.get(WIDTH - 1).unwrap().ch, ' ');
            assert_eq!(
                omit.get(WIDTH - 1).unwrap().ch,
                ' ',
                "right border row {row}"
            );
            for col in 0..WIDTH - 1 {
                assert_eq!(omit.get(col), regular.get(col), "cell {col},{row}");
            }
        }
    }

    #[test]
    fn reflowing_terminal_erases_colored_pane_padding_through_the_open_right_edge() {
        const WIDTH: u16 = 36;
        const HEIGHT: u16 = 6;
        let right = PaneId::new();
        let left = PaneId::new();

        for split in [false, true] {
            let leaf = LayoutNode::Leaf { pane: right };
            let layout = if split {
                LayoutNode::split(
                    shux_core::layout::Direction::Vertical,
                    0.5,
                    LayoutNode::Leaf { pane: left },
                    leaf,
                )
            } else {
                leaf
            };
            let config = CompositorConfig::default();
            let content = Rect::new(0, 0, WIDTH, HEIGHT);
            let rects = layout.compute_rects(pane_viewport(content, config.border_style, false));
            let vts: HashMap<_, _> = rects
                .iter()
                .map(|&(pane, rect)| {
                    let width = usize::from(rect.width);
                    let mut vt = VirtualTerminal::new(usize::from(rect.height), width);
                    let (color, title) = if pane == right {
                        (24, "right")
                    } else {
                        (52, "left")
                    };
                    let reversed = " ".repeat(width - "reverse".len());
                    vt.process(
                        format!(
                            "\x1b[1;1H\x1b[48;5;{color}m{title}\x1b[K\x1b[2;1H界\x1b[K\x1b[m\
                             \x1b[3;1H\x1b[7mreverse{reversed}\x1b[m\x1b[4;1Hselected"
                        )
                        .as_bytes(),
                    );
                    (pane, vt)
                })
                .collect();
            let panes = vts.iter().map(|(&pane, vt)| (pane, vt)).collect();
            let mut compositor = RenderCompositor::new(WIDTH, HEIGHT, Vec::new(), config);
            compositor.set_reflows_alternate_screen(true);
            compositor
                .render_multi_pane_with(
                    MultiPaneFrame {
                        layout: &layout,
                        zoom: None,
                        focused: right,
                        vts: &panes,
                        chrome: None,
                        status_bar: None,
                        geometry: None,
                    },
                    |buffer| {
                        for &(pane, rect) in &rects {
                            let view = PaneViewport::of(rect, &vts[&pane], 0);
                            let selection = crate::copy_mode::Selection {
                                anchor: Some((0, 3)),
                                cursor: (rect.width - 1, 3),
                            };
                            crate::copy_mode::compose_selection_overlay(
                                buffer,
                                &view,
                                &selection,
                                &shux_core::theme::Theme::DEFAULT,
                            );
                        }
                    },
                    |_| {},
                )
                .unwrap();
            let output = String::from_utf8_lossy(compositor.inner());
            assert!(
                output.contains("right\x1b[K"),
                "colored row ends with ECH and a separate default erase: {output:?}"
            );
            assert!(
                output.contains("selected\x1b[K"),
                "right-edge selection must erase its colored padding: {output:?}"
            );
            let mut screen = VirtualTerminal::new(usize::from(HEIGHT), usize::from(WIDTH));
            screen.process(compositor.inner());
            let grid = screen.grid();
            for &(pane, rect) in &rects {
                let x = usize::from(rect.x);
                let y = usize::from(rect.y);
                let last = x + usize::from(rect.width) - 1;
                assert_eq!(
                    grid.visible_row(y)[x].ch,
                    if pane == right { 'r' } else { 'l' }
                );
                assert_eq!(
                    grid.visible_row(y)[last].style.bg,
                    shux_vt::Color::Indexed(if pane == right { 24 } else { 52 })
                );
                assert_eq!(grid.visible_row(y + 1)[x].ch, '界');
                assert!(grid.visible_row(y + 1)[x + 1].is_wide_continuation());
                assert!(
                    grid.visible_row(y + 2)[last]
                        .style
                        .flags
                        .contains(shux_vt::CellFlags::INVERSE)
                );
                let selection = grid.visible_row(y + 3);
                assert_eq!(selection[x].ch, 's');
                assert_eq!(selection[last].style.bg, selection[x].style.bg);
                if pane == right {
                    let gutter = [0, 1, 2, 3].map(|row| &grid.visible_row(y + row)[last + 1]);
                    assert!(gutter.iter().all(|cell| cell.ch == ' '));
                    assert_eq!(
                        gutter.map(|cell| cell.style.bg),
                        [
                            shux_vt::Color::Indexed(24),
                            shux_vt::Color::Indexed(24),
                            shux_vt::Color::Default,
                            selection[x].style.bg,
                        ]
                    );
                }
            }
        }
    }

    #[test]
    fn reflowing_terminal_full_paint_clears_the_footer_on_a_host_that_already_grew() {
        let pane = PaneId::new();
        let layout = LayoutNode::leaf(pane);
        let mut bar = StatusBar::new();
        bar.left
            .push(crate::statusbar::StatusSegment::plain("current footer"));
        bar.bg = Some(crossterm::style::Color::Blue);
        let config = CompositorConfig {
            status_bar_height: 1,
            ..Default::default()
        };
        let mut compositor = RenderCompositor::new(28, 8, Vec::new(), config);
        compositor.set_reflows_alternate_screen(true);
        let mut host = VirtualTerminal::new(12, 28);
        host.process(b"\x1b[11;1H\x1b[44mold footer\x1b[K\x1b[m");
        let panes = HashMap::new();
        let frame = || MultiPaneFrame {
            layout: &layout,
            zoom: None,
            focused: pane,
            vts: &panes,
            chrome: None,
            status_bar: Some(&bar),
            geometry: None,
        };
        compositor.render_multi_pane(frame()).unwrap();

        let paint = compositor.inner();
        let wire = String::from_utf8_lossy(paint);
        let erase = wire
            .find("\x1b[J")
            .expect("full paint must erase below its footer");
        let footer = wire.find("footer").unwrap();
        assert!(wire.find("\x1b[?2026h").unwrap() < erase && erase < footer);
        assert_eq!(wire.matches("\x1b[?2026h").count(), 1);
        assert_eq!(wire.matches("\x1b[?2026l").count(), 1);
        host.process(paint);
        let text = host.capture_text(None);
        assert!(text.contains("current footer"));
        assert!(!text.contains("old footer"));
        assert_eq!(
            host.grid().visible_row(10)[0].style.bg,
            shux_vt::Color::Default
        );

        let painted = paint.len();
        compositor.render_multi_pane(frame()).unwrap();
        assert_eq!(compositor.inner().len(), painted, "idle paint wrote bytes");
    }

    #[test]
    fn reflowing_terminal_repaints_multiple_changed_rows_without_repainting_single_rows() {
        let pane = PaneId::new();
        let layout = LayoutNode::Leaf { pane };
        let mut compositor = RenderCompositor::new(30, 5, Vec::new(), Default::default());
        compositor.set_reflows_alternate_screen(true);
        let mut vt = VirtualTerminal::new(3, 28);
        let render = |compositor: &mut RenderCompositor<Vec<u8>>, vt: &VirtualTerminal| {
            compositor
                .render_multi_pane(MultiPaneFrame {
                    layout: &layout,
                    zoom: None,
                    focused: pane,
                    vts: &HashMap::from([(pane, vt)]),
                    chrome: None,
                    status_bar: None,
                    geometry: None,
                })
                .unwrap();
        };
        vt.process(b"build-0001\r\nsecond-0001\r\nother-row");
        render(&mut compositor, &vt);
        let offset = compositor.inner().len();

        vt.process(b"\x1b[1;10H2\x1b[3;10H");
        render(&mut compositor, &vt);
        let update = String::from_utf8_lossy(&compositor.inner()[offset..]);
        assert!(!update.is_empty());
        assert!(
            !update.contains("other-row"),
            "one changed row repainted the canvas: {update:?}"
        );
        assert!(!update.contains("\x1b[2K"), "{update:?}");

        let offset = compositor.inner().len();
        vt.process(b"\x1b[1;10H3\x1b[2;11H2\x1b[3;10H");
        render(&mut compositor, &vt);
        let update = String::from_utf8_lossy(&compositor.inner()[offset..]);
        assert!(
            update.contains("build-0003\x1b["),
            "sparse row update: {update:?}"
        );
        assert!(
            update.contains("\x1b[K"),
            "stale row tail must be erased: {update:?}"
        );
        assert!(
            update.contains("other-row"),
            "unchanged row may have moved on the host: {update:?}"
        );
        for row in 1..=5 {
            let (_, painted) = update.split_once(&format!("\x1b[{row};1H")).unwrap();
            let erase = painted.find("\x1b[2K").expect("a row not erased");
            assert!(
                painted[..erase]
                    .split('\x1b')
                    .all(|seq| seq.is_empty() || seq.ends_with('m')),
                "row {row} was written before it was erased: {painted:?}"
            );
        }

        let offset = compositor.inner().len();
        render(&mut compositor, &vt);
        assert_eq!(compositor.inner().len(), offset);
    }

    #[test]
    fn test_compositor_cursor_hidden_when_none() {
        let mut output = Vec::new();
        let config = CompositorConfig::default();
        let mut compositor = RenderCompositor::new(10, 5, &mut output, config);

        // Render with no cursor
        compositor
            .render_frame(|_, _| RenderCell::default(), 10, 5, None)
            .unwrap();

        // The output should contain Hide cursor but not Show cursor
        // (since cursor_pos is None)
        let output_str = String::from_utf8_lossy(&output);
        // crossterm Hide = CSI ?25l, Show = CSI ?25h
        assert!(output_str.contains("\x1b[?25l")); // Hide
        assert!(!output_str.contains("\x1b[?25h")); // No Show
        let mut host = VirtualTerminal::new(5, 10);
        host.process(&output);
        assert_eq!(
            (host.cursor().row, host.cursor().col),
            (0, 0),
            "a hidden host cursor at the bottom displaces rows on shrink",
        );
    }

    #[test]
    fn test_compositor_cursor_shown_when_some() {
        let mut output = Vec::new();
        let config = CompositorConfig::default();
        let mut compositor = RenderCompositor::new(10, 5, &mut output, config);

        // Render with cursor at (3, 2)
        compositor
            .render_frame(|_, _| RenderCell::default(), 10, 5, Some((3, 2)))
            .unwrap();

        let output_str = String::from_utf8_lossy(&output);
        // Should contain both Hide and Show
        assert!(output_str.contains("\x1b[?25l")); // Hide (during render)
        assert!(output_str.contains("\x1b[?25h")); // Show (after render)
    }

    #[test]
    fn test_compositor_does_not_churn_cursor_when_idle() {
        for cursor in [Some((3, 2)), None] {
            let mut compositor =
                RenderCompositor::new(10, 5, Vec::new(), CompositorConfig::default());

            compositor
                .render_frame(|_, _| RenderCell::default(), 10, 5, cursor)
                .unwrap();
            compositor.inner_mut().clear();

            let stats = compositor
                .render_frame(|_, _| RenderCell::default(), 10, 5, cursor)
                .unwrap();

            assert_eq!(stats.dirty_cells, 0);
            assert!(
                compositor.inner().is_empty(),
                "idle render emitted cursor traffic: {:?}",
                String::from_utf8_lossy(compositor.inner())
            );
        }
    }

    #[test]
    fn test_compositor_moves_cursor_without_hide_show_when_only_cursor_changes() {
        let mut compositor = RenderCompositor::new(10, 5, Vec::new(), CompositorConfig::default());

        compositor
            .render_frame(|_, _| RenderCell::default(), 10, 5, Some((3, 2)))
            .unwrap();
        compositor.inner_mut().clear();

        let stats = compositor
            .render_frame(|_, _| RenderCell::default(), 10, 5, Some((4, 2)))
            .unwrap();
        let output = String::from_utf8_lossy(compositor.inner());

        assert_eq!(stats.dirty_cells, 0);
        assert!(
            output.contains("\x1b[3;5H"),
            "missing cursor move: {output:?}"
        );
        assert!(!output.contains("\x1b[?25l"), "unexpected hide: {output:?}");
        assert!(!output.contains("\x1b[?25h"), "unexpected show: {output:?}");
    }

    #[test]
    fn test_multi_pane_cursor_shape_and_color_are_emitted() {
        let pid = PaneId::new();
        let layout = LayoutNode::Leaf { pane: pid };
        let mut vt = VirtualTerminal::new(3, 10);
        vt.process(b"\x1b[3 q\x1b]12;#00ff80\x1b\\A");
        let mut vts = HashMap::new();
        vts.insert(pid, &vt);
        let frame = MultiPaneFrame {
            layout: &layout,
            zoom: None,
            focused: pid,
            vts: &vts,
            chrome: None,
            status_bar: None,
            geometry: None,
        };
        let mut compositor = RenderCompositor::new(10, 3, Vec::new(), CompositorConfig::default());

        compositor.render_multi_pane(frame).unwrap();

        let output = String::from_utf8_lossy(compositor.inner());
        assert!(
            output.contains("\x1b[3 q"),
            "missing blinking underline cursor shape: {output:?}"
        );
        assert!(
            output.contains("\x1b]12;#00ff80\x1b\\"),
            "missing cursor color: {output:?}"
        );

        // Switching from blinking (3) to steady (4) updates the host cursor.
        vt.process(b"\x1b[4 q");
        let mut vts2 = HashMap::new();
        vts2.insert(pid, &vt);
        compositor.inner_mut().clear();
        compositor
            .render_multi_pane(MultiPaneFrame {
                layout: &layout,
                zoom: None,
                focused: pid,
                vts: &vts2,
                chrome: None,
                status_bar: None,
                geometry: None,
            })
            .unwrap();
        let output2 = String::from_utf8_lossy(compositor.inner());
        assert!(
            output2.contains("\x1b[4 q"),
            "missing steady underline transition: {output2:?}"
        );
    }

    #[test]
    fn keyboard_modes_go_out_when_they_change_and_again_when_a_frame_may_be_lost() {
        let mut compositor = RenderCompositor::new(10, 3, Vec::new(), CompositorConfig::default());
        let (pid, vt) = (PaneId::new(), VirtualTerminal::new(3, 10));
        let sent = |compositor: &mut RenderCompositor<Vec<u8>>| {
            compositor.inner_mut().clear();
            compositor
                .render_multi_pane(MultiPaneFrame {
                    layout: &LayoutNode::Leaf { pane: pid },
                    zoom: None,
                    focused: pid,
                    vts: &HashMap::from([(pid, &vt)]),
                    chrome: None,
                    status_bar: None,
                    geometry: None,
                })
                .unwrap();
            let out = String::from_utf8_lossy(compositor.inner()).into_owned();
            let modes = [
                "\x1b[?1l",
                "\x1b[?1h",
                "\x1b>",
                "\x1b[>4;0m\x1b[m",
                "\x1b[=0;1u",
                "\x1b[=5;1u",
            ];
            let found: Vec<_> = modes.into_iter().filter(|m| out.contains(m)).collect();
            found
        };
        assert_eq!(sent(&mut compositor), [""; 0], "nobody asked");
        let legacy = KeyEncoding::default();
        compositor.set_keyboard(Some(legacy));
        let all = ["\x1b[?1l", "\x1b>", "\x1b[>4;0m\x1b[m", "\x1b[=0;1u"];
        assert_eq!(sent(&mut compositor), all);
        assert_eq!(sent(&mut compositor), [""; 0]);
        compositor.set_keyboard(Some(KeyEncoding { kitty: 5, ..legacy }));
        assert_eq!(sent(&mut compositor), ["\x1b[=5;1u"]);
        compositor.set_keyboard(Some(KeyEncoding {
            application_cursor: true,
            ..legacy
        }));
        assert_eq!(sent(&mut compositor), ["\x1b[?1h", "\x1b[=0;1u"]);
        compositor.set_keyboard(Some(legacy));
        compositor.redraw_after_drop();
        assert_eq!(sent(&mut compositor), all);
    }

    #[test]
    fn test_multi_pane_attach_preserves_vt_cell_colors_when_no_color_is_set() {
        crossterm::style::Colored::set_ansi_color_disabled(true);

        let pid = PaneId::new();
        let layout = LayoutNode::Leaf { pane: pid };
        let mut vt = VirtualTerminal::new(3, 12);
        vt.process(
            b"\x1b[38;2;10;20;30;48;2;40;50;60mT\x1b[0m\
              \x1b[38;5;196mI\x1b[0m\
              \x1b[31mB",
        );
        let mut vts = HashMap::new();
        vts.insert(pid, &vt);
        let frame = MultiPaneFrame {
            layout: &layout,
            zoom: None,
            focused: pid,
            vts: &vts,
            chrome: None,
            status_bar: None,
            geometry: None,
        };
        let mut compositor = RenderCompositor::new(
            12,
            3,
            Vec::new(),
            CompositorConfig {
                border_style: BorderStyle::None,
                ..CompositorConfig::default()
            },
        );

        compositor.render_multi_pane(frame).unwrap();
        crossterm::style::Colored::set_ansi_color_disabled(false);

        let output = String::from_utf8_lossy(compositor.inner());
        assert!(
            output.contains("\x1b[38;2;10;20;30m"),
            "attach output stripped truecolor fg: {output:?}"
        );
        assert!(
            output.contains("\x1b[48;2;40;50;60m"),
            "attach output stripped truecolor bg: {output:?}"
        );
        assert!(
            output.contains("\x1b[38;5;196m"),
            "attach output stripped 256-color fg: {output:?}"
        );
        assert!(
            output.contains("\x1b[38;5;1m"),
            "attach output stripped indexed basic fg: {output:?}"
        );
    }

    #[test]
    fn test_multi_pane_hidden_cursor_is_not_shown() {
        let pid = PaneId::new();
        let layout = LayoutNode::Leaf { pane: pid };
        let mut vt = VirtualTerminal::new(3, 10);
        vt.process(b"\x1b[?25lA");
        let mut vts = HashMap::new();
        vts.insert(pid, &vt);
        let frame = MultiPaneFrame {
            layout: &layout,
            zoom: None,
            focused: pid,
            vts: &vts,
            chrome: None,
            status_bar: None,
            geometry: None,
        };
        let mut compositor = RenderCompositor::new(10, 3, Vec::new(), CompositorConfig::default());

        compositor.render_multi_pane(frame).unwrap();

        let output = String::from_utf8_lossy(compositor.inner());
        assert!(
            output.contains("\x1b[?25l"),
            "initial render should hide host cursor: {output:?}"
        );
        assert!(
            !output.contains("\x1b[?25h"),
            "hidden VT cursor must not be shown by attach: {output:?}"
        );
    }

    #[test]
    fn test_compositor_grid_smaller_than_content_area() {
        // When the grid is smaller than the content area, only the
        // grid portion should be filled; the rest stays blank.
        let mut compositor = make_compositor(20, 10, CompositorConfig::default());

        // Grid is only 5x3
        let stats = compositor
            .render_frame(|_, _| RenderCell::text('Z'), 5, 3, None)
            .unwrap();

        // First frame is always full redraw, so all 200 cells are dirty
        assert_eq!(stats.dirty_cells, 200);

        // Second render: grid content unchanged, blank area unchanged
        let stats = compositor
            .render_frame(|_, _| RenderCell::text('Z'), 5, 3, None)
            .unwrap();
        assert_eq!(stats.dirty_cells, 0);
    }

    /// issue #108 (attach path): a pane whose grid is taller than its layout
    /// rect must render its top content in a live `render_multi_pane` frame,
    /// not just the bottom-anchored (blank) tail. Red before the fix.
    #[test]
    fn test_multi_pane_oversized_pane_renders_top_content() {
        let pid = PaneId::new();
        let layout = LayoutNode::Leaf { pane: pid };
        // 60-row grid, top content, composited into a 36-row buffer.
        let mut vt = VirtualTerminal::new(60, 200);
        vt.process(b"OVERSIZE-MARKER\r\nrow2\r\n");
        let mut vts = HashMap::new();
        vts.insert(pid, &vt);
        let frame = MultiPaneFrame {
            layout: &layout,
            zoom: None,
            focused: pid,
            vts: &vts,
            chrome: None,
            status_bar: None,
            geometry: None,
        };
        // No border / status bar so the pane rect is the whole 200x36 buffer:
        // isolates compose_pane's vertical clipping.
        let mut compositor = RenderCompositor::new(
            200,
            36,
            Vec::new(),
            CompositorConfig {
                border_style: BorderStyle::None,
                ..CompositorConfig::default()
            },
        );
        compositor.render_multi_pane(frame).unwrap();

        // The diff renderer emits each cell preceded by a cursor-move escape,
        // so glyphs aren't a contiguous substring — strip CSI/OSC and read the
        // painted characters back.
        let painted = strip_ansi(&String::from_utf8_lossy(compositor.inner()));
        assert!(
            painted.contains("OVERSIZE-MARKER"),
            "attach dropped the oversized pane's top content: painted={painted:?}"
        );
        assert!(
            painted.contains("row2"),
            "attach dropped the oversized pane's second row: painted={painted:?}"
        );
    }

    /// Strip ANSI escape sequences (CSI `\x1b[...<final>` and OSC
    /// `\x1b]...\x07`/`\x1b\\`) so a test can read the glyphs a diff render
    /// actually painted.
    fn strip_ansi(s: &str) -> String {
        let bytes: Vec<char> = s.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == '\u{1b}' {
                i += 1;
                match bytes.get(i) {
                    Some('[') => {
                        // CSI: params until a final byte in 0x40..=0x7E.
                        i += 1;
                        while i < bytes.len() && !('\u{40}'..='\u{7e}').contains(&bytes[i]) {
                            i += 1;
                        }
                        i += 1; // consume the final byte
                    }
                    Some(']') => {
                        // OSC: until BEL or ST (ESC \).
                        i += 1;
                        while i < bytes.len() && bytes[i] != '\u{07}' {
                            if bytes[i] == '\u{1b}' && bytes.get(i + 1) == Some(&'\\') {
                                i += 1;
                                break;
                            }
                            i += 1;
                        }
                        i += 1;
                    }
                    _ => i += 1,
                }
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        out
    }

    #[test]
    fn test_performance_80x24_under_budget() {
        // Bounded by work, not time: a first frame draws each cell once, in
        // a bounded number of bytes. Unchanged frames: `test_force_redraw`.
        let mut compositor = make_compositor(80, 24, CompositorConfig::default());
        let cell = |col: u16, row: u16| {
            let ch = (b'A' + ((col + row) % 26) as u8) as char;
            RenderCell::text(ch)
        };

        let stats = compositor.render_frame(cell, 80, 24, Some((0, 0))).unwrap();
        assert_eq!(
            stats.dirty_cells, stats.total_cells,
            "a first frame draws every cell"
        );
        // ~8.5 B/cell today (CUP + glyph): one more escape per cell exceeds it.
        let bytes = compositor.inner().get_ref().len();
        assert!(
            bytes <= stats.total_cells * 10,
            "a full 80x24 frame wrote {bytes} bytes for {} cells",
            stats.total_cells
        );
    }
}
