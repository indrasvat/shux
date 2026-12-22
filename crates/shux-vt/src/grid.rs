use std::borrow::Cow;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut, Index, IndexMut, Range};
use std::sync::{Arc, Mutex, Weak};

use crate::cell::{Cell, Color};
use crate::scrollback::{DEFAULT_HISTORY_BYTES, HistoryBudget, HistoryCompression, Scrollback};

#[cfg(test)]
thread_local! {
    static REGION_SWAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REGION_CLEARS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A half-open dirty cell range on one visible row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyRegion {
    /// Visible row index.
    pub row: usize,
    /// Dirty columns in `start..end` form.
    pub cols: Range<usize>,
}

#[derive(Debug, Clone)]
struct DirtyState {
    enabled: bool,
    full_frame: bool,
    any_dirty: bool,
    last_full_row: Option<usize>,
    full_rows: Vec<bool>,
    rows: Vec<Option<Range<usize>>>,
}

impl DirtyState {
    fn new(rows: usize, enabled: bool) -> Self {
        DirtyState {
            enabled,
            full_frame: false,
            any_dirty: false,
            last_full_row: None,
            full_rows: vec![false; rows],
            rows: vec![None; rows],
        }
    }

    fn is_dirty(&self) -> bool {
        self.enabled && self.any_dirty
    }

    fn resize_rows(&mut self, rows: usize) {
        self.full_rows.resize(rows, false);
        self.rows.resize(rows, None);
    }

    /// Return to the state of `DirtyState::new(rows, enabled)` without giving
    /// the two row vectors back to the allocator. Used when a retired grid is
    /// recycled (issue #106).
    fn reset(&mut self, rows: usize, enabled: bool) {
        self.enabled = enabled;
        self.full_frame = false;
        self.any_dirty = false;
        self.last_full_row = None;
        self.full_rows.clear();
        self.full_rows.resize(rows, false);
        self.rows.clear();
        self.rows.resize(rows, None);
    }

    fn mark_all(&mut self) {
        if !self.enabled {
            return;
        }
        self.last_full_row = None;
        self.full_frame = true;
        self.any_dirty = true;
    }

    fn mark_rows(&mut self, start: usize, end: usize, rows: usize, cols: usize) {
        if !self.enabled || self.full_frame {
            return;
        }
        let end = end.min(rows);
        for row in start.min(rows)..end {
            self.mark_row(row, rows, cols);
        }
    }

    fn mark_row(&mut self, row: usize, rows: usize, cols: usize) {
        if !self.enabled || self.full_frame || row >= rows || cols == 0 {
            return;
        }
        if self.last_full_row == Some(row) {
            return;
        }
        if self.row_is_fully_dirty(row, cols) {
            self.last_full_row = Some(row);
            return;
        }
        self.any_dirty = true;
        self.full_rows[row] = true;
        self.last_full_row = Some(row);
        self.rows[row] = Some(0..cols);
    }

    fn mark_range(&mut self, row: usize, range: Range<usize>, rows: usize, cols: usize) {
        if !self.enabled || self.full_frame || self.row_is_fully_dirty(row, cols) {
            return;
        }
        self.last_full_row = None;
        if row >= rows || cols == 0 {
            return;
        }
        let start = range.start.min(cols);
        let end = range.end.min(cols);
        if start >= end {
            return;
        }
        self.any_dirty = true;
        let slot = &mut self.rows[row];
        match slot {
            Some(existing) => {
                existing.start = existing.start.min(start);
                existing.end = existing.end.max(end);
                if existing.start == 0 && existing.end >= cols {
                    self.full_rows[row] = true;
                }
            }
            None => {
                if start == 0 && end >= cols {
                    self.full_rows[row] = true;
                }
                *slot = Some(start..end);
            }
        }
    }

    fn should_mark_row(&self, row: usize, rows: usize, cols: usize) -> bool {
        self.enabled
            && !self.full_frame
            && row < rows
            && cols > 0
            && !self.row_is_fully_dirty(row, cols)
    }

    fn row_is_fully_dirty(&self, row: usize, _cols: usize) -> bool {
        self.rows
            .get(row)
            .is_some_and(|_| self.full_rows.get(row).copied().unwrap_or(false))
    }

    fn take(&mut self, rows: usize, cols: usize) -> Vec<DirtyRegion> {
        if !self.enabled || !self.any_dirty {
            return Vec::new();
        }

        let regions = if self.full_frame {
            (0..rows)
                .filter(|_| cols > 0)
                .map(|row| DirtyRegion { row, cols: 0..cols })
                .collect()
        } else {
            self.rows
                .iter_mut()
                .enumerate()
                .filter_map(|(row, range)| {
                    range.take().and_then(|cols_range| {
                        let start = cols_range.start.min(cols);
                        let end = cols_range.end.min(cols);
                        (row < rows && start < end).then_some(DirtyRegion {
                            row,
                            cols: start..end,
                        })
                    })
                })
                .collect()
        };

        self.full_frame = false;
        self.any_dirty = false;
        self.last_full_row = None;
        self.full_rows.fill(false);
        self.rows.fill(None);
        regions
    }
}

/// A logical line read for reflow: `cells[..content_len]` is content and the
/// rest is padding. Default blanks after the last attributed cell are not
/// stored.
#[derive(Debug, Default)]
struct LogicalLine {
    cells: Vec<Cell>,
    content_len: usize,
    /// Display width of every cell read so far, unstored default blanks included.
    read_width: usize,
    /// Default blanks read but not stored yet.
    pending_defaults: usize,
    /// More of the line follows, so every cell read is content.
    open: bool,
}

impl LogicalLine {
    fn push_row(&mut self, cells: &[Cell]) {
        self.read_width += display_width(cells);
        let Some(last) = cells.iter().rposition(|cell| !is_default_blank(cell)) else {
            self.pending_defaults += cells.len();
            return;
        };
        self.cells
            .extend(std::iter::repeat_n(Cell::default(), self.pending_defaults));
        let start = self.cells.len();
        self.cells.extend_from_slice(&cells[..=last]);
        self.pending_defaults = cells.len() - last - 1;
        if let Some(idx) = cells[..=last].iter().rposition(|cell| !is_padding(cell)) {
            self.content_len = start + idx + 1;
        }
    }
}

/// A cell an erase could have produced: a plain space whose only attribute is
/// its background.
pub(crate) fn is_padding(cell: &Cell) -> bool {
    cell.ch == ' '
        && cell.width == 1
        && cell.style.fg == Color::Default
        && cell.style.flags == Default::default()
        && cell.extended.is_none()
}

fn is_default_blank(cell: &Cell) -> bool {
    is_padding(cell) && cell.style.bg == Color::Default
}

/// Which rows a canvas row shrink drops from the bottom.
#[derive(Debug, Clone, Copy)]
enum RowTrim {
    /// The alternate screen keeps the top-left corner and has no history.
    Canvas,
    /// Rows without content (by [`is_padding`]) below this absolute row, if any.
    BelowContent(Option<usize>),
}

/// A visible position carried through a resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResizePoint {
    pub row: usize,
    pub col: usize,
    /// The point is just past the glyph at `col`, in the last column: a
    /// deferred wrap.
    pub past_glyph: bool,
    /// The point's row stays on screen: content-free rows below it are kept.
    pub holds_row: bool,
    /// The point is where printing left it, not a position a sequence
    /// addressed: past the new edge it becomes a deferred wrap.
    pub after_print: bool,
}

#[derive(Debug)]
struct ReflowedLineMap {
    range: std::ops::Range<usize>,
    cells: Vec<ReflowedCellPosition>,
    end_row: usize,
    /// Column after the last content cell; equals the width when it fills the row.
    end_col: usize,
    display_width: usize,
    cols: usize,
}

#[derive(Debug)]
struct ReflowedCellPosition {
    offset: usize,
    row: usize,
    col: usize,
    width: usize,
}

/// A single row of terminal cells.
///
/// ## Why the cells sit behind an `Arc` (issue #115)
///
/// A row is the unit shux copies. Cloning a `Grid` — which synchronized
/// output (`CSI ?2026h`), `pane capture` and every snapshot path do — used to
/// deep-copy every cell of every line, scrollback included: 29 MB for a
/// 240x64 pane holding 5000 lines of history, bought by sixteen bytes a pane
/// chooses to emit.
///
/// The cells are shared instead, and copied only when a shared row is written
/// to (`Row::cells_mut` -> `Arc::make_mut`). A grid clone is then a walk of
/// line pointers rather than of cells: proportional to the number of lines,
/// not to their contents. A row that is never written after a clone is never
/// copied at all, and a row that IS written pays exactly one copy of itself —
/// the same bytes the write was always going to touch.
///
/// The uniqueness check `Arc::make_mut` performs on every write is two
/// relaxed atomic loads on the uncontended path, which is the hot path: a row
/// with a refcount of one is mutated in place exactly as before.
#[derive(Debug, Clone)]
pub struct Row {
    /// Cell storage, shared copy-on-write with every clone of this row.
    /// Read through `Deref` (`row.cells.len()`, `row.cells.iter()`); written
    /// only through [`Row::cells_mut`], which unshares first.
    pub(crate) cells: Arc<Vec<Cell>>,
    /// Whether this row soft-wraps into the next row.
    pub wrapped: bool,
}

/// Mutable access to one visible row.
///
/// Dropping the guard marks the whole row dirty. This makes direct cell writes
/// in the parser dirty by construction instead of relying on a parallel mark
/// call that can drift from the actual mutation.
pub struct RowMut<'a> {
    row: &'a mut Row,
    dirty: &'a mut DirtyState,
    row_idx: usize,
    rows: usize,
    cols: usize,
    mark_on_drop: bool,
}

impl Deref for RowMut<'_> {
    type Target = Row;

    fn deref(&self) -> &Self::Target {
        self.row
    }
}

impl DerefMut for RowMut<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.row
    }
}

impl Drop for RowMut<'_> {
    fn drop(&mut self) {
        if self.mark_on_drop {
            self.dirty.mark_row(self.row_idx, self.rows, self.cols);
        }
    }
}

impl Row {
    pub fn new(cols: usize) -> Self {
        Row {
            cells: Arc::new(vec![Cell::default(); cols]),
            wrapped: false,
        }
    }

    pub(crate) fn from_cells(cells: Vec<Cell>) -> Self {
        Row {
            cells: Arc::new(cells),
            wrapped: false,
        }
    }

    /// Unshare and borrow the cells for writing.
    ///
    /// This is the ONLY way to mutate a row's cells, which is what makes the
    /// copy-on-write sharing safe: a row still shared with a frozen
    /// presentation or a snapshot is copied here, before the write lands, so
    /// no reader of the other side can ever see the write.
    #[inline]
    pub(crate) fn cells_mut(&mut self) -> &mut Vec<Cell> {
        Arc::make_mut(&mut self.cells)
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    pub fn get(&self, col: usize) -> Option<&Cell> {
        self.cells.get(col)
    }

    /// Resize the row, filling new cells with the given template.
    pub fn resize(&mut self, cols: usize, template: Cell) {
        self.cells_mut().resize(cols, template);
    }

    /// Return the row to the state of `Row::new(cols)`, keeping the cell
    /// vector's allocation. `clear` + `resize` reuses the existing buffer
    /// whenever it is already wide enough, which it is for every recycled
    /// alternate-screen buffer at an unchanged pane width.
    pub(crate) fn reset_blank(&mut self, cols: usize) {
        let cells = self.cells_mut();
        cells.clear();
        cells.resize(cols, Cell::default());
        self.wrapped = false;
    }

    /// Reset all cells in the row to the given background color.
    pub fn reset(&mut self, bg: Color) {
        for cell in self.cells_mut() {
            cell.reset(bg);
        }
        self.wrapped = false;
    }

    /// Overwrite every cell with the DECALN alignment pattern (issue #117).
    ///
    /// Structurally identical to [`Row::reset`], and deliberately so: it goes
    /// through `cells_mut`, so a row still shared with a frozen presentation or
    /// a snapshot is copied before the write lands, and it clears `wrapped`,
    /// because a screen of independent `E`s is not a soft-wrapped logical line
    /// and must not be reflowed back into one on the next resize.
    ///
    /// Writing a whole `Cell::ALIGNMENT` per cell — rather than assigning
    /// `ch` — is what drops the extended payload and the wide-pair widths that
    /// the previous contents may have carried.
    pub(crate) fn fill_alignment_pattern(&mut self) {
        self.cells_mut().fill(Cell::ALIGNMENT);
        self.wrapped = false;
    }

    pub(crate) fn clear_wide_pair_around(&mut self, col: usize, bg: Color) {
        if col >= self.cells.len() {
            return;
        }

        let cells = self.cells_mut();
        if cells[col].is_wide_continuation() {
            cells[col].reset(bg);
            if col > 0 && cells[col - 1].is_wide() {
                cells[col - 1].reset(bg);
            }
        } else if cells[col].is_wide() {
            cells[col].reset(bg);
            if col + 1 < cells.len() && cells[col + 1].is_wide_continuation() {
                cells[col + 1].reset(bg);
            }
        }
    }

    pub(crate) fn sanitize_wide_pairs(&mut self, bg: Color) {
        let cells = self.cells_mut();
        for col in 0..cells.len() {
            if cells[col].is_wide() {
                let has_tail = col + 1 < cells.len()
                    && cells[col + 1].is_wide_continuation()
                    && cells[col + 1].ch == ' ';
                if !has_tail {
                    cells[col].reset(bg);
                }
            } else if cells[col].is_wide_continuation() {
                let has_head = col > 0 && cells[col - 1].is_wide();
                if !has_head || cells[col].ch != ' ' {
                    cells[col].reset(bg);
                }
            }
        }
    }

    fn erase_chars_expanding_wide_pairs(
        &mut self,
        col: usize,
        count: usize,
        bg: Color,
    ) -> Option<Range<usize>> {
        let len = self.cells.len();
        let mut start = col.min(len);
        let mut end = col.saturating_add(count).min(len);
        if start >= end {
            return None;
        }

        if start > 0 && self.cells[start].is_wide_continuation() && self.cells[start - 1].is_wide()
        {
            start -= 1;
        }
        if end < len
            && end > 0
            && self.cells[end - 1].is_wide()
            && self.cells[end].is_wide_continuation()
        {
            end += 1;
        }

        let cells = self.cells_mut();
        for cell in &mut cells[start..end] {
            cell.reset(bg);
        }
        Some(start..end)
    }

    /// Check if the row is entirely empty (all default spaces).
    pub fn is_blank(&self) -> bool {
        self.cells
            .iter()
            .all(|c| c.ch == ' ' && c.style == Default::default())
    }
}

impl Index<usize> for Row {
    type Output = Cell;

    fn index(&self, col: usize) -> &Cell {
        &self.cells[col]
    }
}

impl IndexMut<usize> for Row {
    fn index_mut(&mut self, col: usize) -> &mut Cell {
        &mut self.cells_mut()[col]
    }
}

/// Configuration for the grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridConfig {
    /// Optional structural row limit for canvas and frozen viewport grids.
    /// The default primary grid keeps history according to its byte budget.
    pub max_scrollback: usize,
    /// Track visible viewport dirtiness. Enabled for production grids; tests and
    /// benchmarks can disable it to measure tracking overhead directly.
    pub track_dirty: bool,
}

impl Default for GridConfig {
    fn default() -> Self {
        GridConfig {
            // The byte budget binds first. Leave room for any allocatable viewport.
            max_scrollback: isize::MAX as usize,
            track_dirty: true,
        }
    }
}

/// Placements one grid may hold.
const MAX_PLACEMENTS: usize = 256;

/// A rectangle in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellRect {
    pub col: usize,
    pub row: usize,
    pub cols: usize,
    pub rows: usize,
}

/// A rectangle of an image's own pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Which part of an image a placement shows, and at what size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageGeometry {
    /// Inside the image, never empty.
    pub crop: PixelRect,
    /// Cells the crop is fitted into with its aspect kept, anchored top-left;
    /// `None` draws it at its own size.
    pub display: Option<(usize, usize)>,
}

impl ImageGeometry {
    /// The whole image at its own size.
    #[cfg(test)]
    pub(crate) fn full(width: u32, height: u32) -> Self {
        Self {
            crop: PixelRect {
                x: 0,
                y: 0,
                w: width,
                h: height,
            },
            display: None,
        }
    }

    /// From a placement's `x,y,w,h` and `c,r` keys: the crop is their
    /// intersection with the image, and a missing `c` or `r` follows the
    /// crop's aspect. `None` when the crop leaves nothing. The display box is
    /// capped at `max` cells, the pane, so a tiny payload cannot ask for an
    /// unbounded bitmap.
    pub(crate) fn resolve(
        (width, height): (u32, u32),
        [x, y, w, h]: [u32; 4],
        (cols, rows): (u32, u32),
        max: (usize, usize),
    ) -> Option<Self> {
        if x >= width || y >= height {
            return None;
        }
        let w = if w == 0 { width - x } else { w.min(width - x) };
        let h = if h == 0 {
            height - y
        } else {
            h.min(height - y)
        };
        let crop = PixelRect { x, y, w, h };
        if w == 0 || h == 0 {
            return None;
        }
        let (dw, dh) = (
            u128::from(crate::DECLARED_CELL_PIXELS.0),
            u128::from(crate::DECLARED_CELL_PIXELS.1),
        );
        // Capped before the aspect arithmetic, which then cannot overflow.
        let cap = |n: u32, max: usize| u128::from(n).min(max.max(1) as u128);
        let (c, r) = (cap(cols, max.0), cap(rows, max.1));
        let (w128, h128) = (u128::from(w), u128::from(h));
        let display = match (c, r) {
            (0, 0) => None,
            (c, 0) => Some((c, (c * dw * h128).div_ceil(w128 * dh))),
            (0, r) => Some(((r * dh * w128).div_ceil(h128 * dw), r)),
            (c, r) => Some((c, r)),
        }
        .map(|(c, r)| {
            (
                (c as usize).clamp(1, max.0.max(1)),
                (r as usize).clamp(1, max.1.max(1)),
            )
        });
        Some(Self { crop, display })
    }

    /// Cells the placement covers: its display box, or the crop at the
    /// declared cell size.
    pub fn cells(&self) -> (usize, usize) {
        let (dw, dh) = crate::DECLARED_CELL_PIXELS;
        self.display.unwrap_or((
            self.crop.w.div_ceil(dw).max(1) as usize,
            self.crop.h.div_ceil(dh).max(1) as usize,
        ))
    }

    /// The drawn size in pixels for cells of `cell_w` x `cell_h`.
    pub fn drawn_px(&self, cell_w: u32, cell_h: u32) -> (u32, u32) {
        let (dw, dh) = crate::DECLARED_CELL_PIXELS;
        let (w, h) = (u64::from(self.crop.w), u64::from(self.crop.h));
        let Some((cols, rows)) = self.display else {
            // The client sized its bitmap against the declared cell box.
            let scale = |px: u64, cell: u32, declared: u32| {
                let px = (px * u64::from(cell) / u64::from(declared.max(1))).max(1);
                u32::try_from(px).unwrap_or(u32::MAX)
            };
            return (scale(w, cell_w, dw), scale(h, cell_h, dh));
        };
        let (bw, bh) = (
            cols as u64 * u64::from(cell_w),
            rows as u64 * u64::from(cell_h),
        );
        // Fit: the tighter of the two scales, so neither side overflows its box.
        if w * bh <= h * bw {
            ((w * bh / h).clamp(1, bw.max(1)) as u32, bh.max(1) as u32)
        } else {
            (bw.max(1) as u32, (h * bw / w).clamp(1, bh.max(1)) as u32)
        }
    }
}

/// One axis of a picture `extent` source pixels long, drawn `dest` px long:
/// the source pixels `first..end` that its part `v0..v1` shows, and how far
/// into that part the first of them begins. A source pixel cut by `v0` that
/// spans a whole drawn pixel or more is left out, so none is drawn narrower
/// than it is, unless nothing would be left, as inside one source pixel.
pub fn visible_span(extent: u32, dest: u64, v0: u64, v1: u64) -> Option<(u32, u32, u64)> {
    let e = u64::from(extent);
    let v1 = v1.min(dest);
    if e == 0 || v0 >= v1 {
        return None;
    }
    let end = v1.saturating_mul(e).div_ceil(dest).min(e);
    let ceil = v0.saturating_mul(e).div_ceil(dest);
    let lead = (ceil.saturating_mul(dest) / e).saturating_sub(v0);
    let (first, lead) = if lead >= 1 && ceil < end {
        (ceil, lead)
    } else {
        (v0.saturating_mul(e) / dest, 0)
    };
    Some((u32::try_from(first).ok()?, u32::try_from(end).ok()?, lead))
}

/// A placement resolved into a composed multi-pane frame.
///
/// Separate from [`Placement`] because a composed frame numbers rows from zero,
/// while any picture taller than its pane anchors above it. The clip is carried
/// rather than inferred: the rasterizer clips to the canvas, which in a
/// composed frame is the whole window rather than one pane.
#[derive(Debug, Clone)]
pub struct ComposedPlacement {
    pub image: std::sync::Arc<crate::graphics::image::StoredImage>,
    /// Composed-frame row of the image's top. Negative means the top is above
    /// `clip`: draw from `clip.row`, skipping that many cell rows of bitmap.
    pub row: i64,
    /// Composed-frame column of the image's left edge. It may lie left of
    /// `clip.col`, below zero even, and is cropped there as `row` is above.
    pub col: i64,
    pub clip: CellRect,
    pub geometry: ImageGeometry,
}

/// A picture placed in this grid, anchored to an absolute line.
///
/// The anchor is `evicted() + index in raw`, so it names the same LINE after
/// any scroll and needs no rebasing across `clone_visible` or a freeze: both
/// advance `evicted` by the history they drop.
#[derive(Debug, Clone)]
pub struct Placement {
    pub image: std::sync::Arc<crate::graphics::image::StoredImage>,
    pub abs_row: u64,
    pub col: usize,
    /// The client's `i=`, or 0 for none. Re-transmitting an id replaces that
    /// image and its placements, so this is the identity `put` matches on.
    pub image_id: u32,
    /// The client's `p=`, or 0 for a placement nothing can address again.
    pub placement_id: u32,
    /// The client's `z=`: drawing ignores it, a z-index delete matches it.
    pub z: i32,
    pub geometry: ImageGeometry,
}

impl Placement {
    fn ends_above(&self, row: u64) -> bool {
        self.abs_row.saturating_add(self.geometry.cells().1 as u64) <= row
    }

    /// Viewport row this placement starts on, NEGATIVE once its anchor has
    /// scrolled above the viewport. Signed rather than `Option`, because an
    /// image taller than the pane is ordinary and most of it is still on
    /// screen when its anchor line is not.
    pub fn viewport_row(&self, grid: &Grid) -> i64 {
        let first_visible = grid.evicted() + grid.scrollback_len() as u64;
        self.abs_row as i64 - first_visible as i64
    }
}

/// Mutable viewport rows, with scrollback addressed before the viewport.
#[derive(Debug)]
pub struct Grid {
    /// Visible rows only, recycled on a full-screen scroll.
    raw: VecDeque<Row>,
    history: Scrollback,
    history_limit: usize,
    notice_start: Option<u64>,
    /// Number of visible rows (terminal height).
    rows: usize,
    /// Number of columns (terminal width).
    cols: usize,
    /// Configuration (max scrollback, etc.).
    config: GridConfig,
    /// Dirty visible viewport state.
    dirty: DirtyState,
    /// Value-INDEPENDENT monotonic write tally (lens ContentRevision substrate,
    /// PRD §4). Bumped on every cell/scroll/erase/clear write regardless of
    /// whether the resulting value changed, so identical repaints still count
    /// (§4.2 "MUST NOT diff to decide"). Deliberately NOT `DirtyState`: it is
    /// never drained/coalesced, so a concurrently attached render client that
    /// drains dirty regions cannot make a lens reader miss a write (§4.4).
    mutations: u64,
    /// Pictures placed in this grid. The pixels sit behind an `Arc`, so a
    /// clone is a refcount bump, not a bitmap copy.
    placements: Vec<Placement>,
    /// Payload bytes the placements hold, to bound what one pane can retain.
    placed_bytes: usize,
    /// Monotonic count of lines that have fallen off the FRONT of `raw` —
    /// scrolled past the scrollback cap, reflowed away, or cleared.
    ///
    /// A frozen presentation (issue #115) holds only the viewport and reads
    /// history straight out of this grid, so it needs to know how far the
    /// history it remembers has shifted underneath it. Never decreases, so the
    /// difference between two readings is the number of lines that went.
    evicted: u64,
    /// Times the scrollback was cleared (ED 3, RIS), so a saved copy of it
    /// can be replaced at once.
    clears: u64,
    reflow_generation: u64,
    reflow_readers: ReflowReaders,
}

type ReflowPositions = [Option<(u64, usize)>; 3];
type HeldPoint = (u64, usize, usize, usize);
type ReflowReaders = Arc<Mutex<Vec<Weak<Mutex<ReflowPositions>>>>>;

/// Positions carried through column reflows for one copy view. Rows include
/// the eviction count. A clone keeps the same positions until it moves.
#[derive(Debug, Clone)]
pub struct ReflowAnchors {
    readers: ReflowReaders,
    source: (u64, [(u64, usize); 3]),
    positions: Arc<Mutex<ReflowPositions>>,
}

impl PartialEq for ReflowAnchors {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.positions, &other.positions)
    }
}

impl Eq for ReflowAnchors {}

impl ReflowAnchors {
    fn new(readers: ReflowReaders, generation: u64, positions: [(u64, usize); 3]) -> Self {
        let anchors = Self {
            readers,
            source: (generation, positions),
            positions: Arc::new(Mutex::new(positions.map(Some))),
        };
        anchors.register();
        anchors
    }

    fn register(&self) {
        let mut readers = self
            .readers
            .lock()
            .expect("reflow reader registry poisoned");
        readers.retain(|reader| reader.strong_count() != 0);
        readers.push(Arc::downgrade(&self.positions));
    }

    pub fn update(&mut self, generation: u64, positions: [(u64, usize); 3]) {
        if self.source != (generation, positions) {
            self.source = (generation, positions);
            self.positions = Arc::new(Mutex::new(positions.map(Some)));
            self.register();
        }
    }

    pub(crate) fn positions(&self) -> ReflowPositions {
        *self
            .positions
            .lock()
            .expect("reflow reader positions poisoned")
    }
}

impl Clone for Grid {
    fn clone(&self) -> Self {
        Grid {
            raw: self.raw.clone(),
            history: self.history.clone(),
            history_limit: self.history_limit,
            notice_start: None,
            rows: self.rows,
            cols: self.cols,
            config: self.config.clone(),
            dirty: DirtyState::new(self.rows, self.config.track_dirty),
            mutations: self.mutations,
            evicted: self.evicted,
            placements: self.placements.clone(),
            placed_bytes: self.placed_bytes,
            clears: self.clears,
            reflow_generation: self.reflow_generation,
            reflow_readers: ReflowReaders::default(),
        }
    }
}

impl Grid {
    /// Pictures placed in this grid.
    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// Add a placement, or replace the one with the same image and nonzero
    /// placement id where it stands. Under slot pressure, reclaim the oldest
    /// placement entirely above the viewport. Keep the separate payload cap.
    pub(crate) fn put(&mut self, p: Placement) -> bool {
        self.prune_evicted_placements();
        let same = |q: &Placement| {
            p.image_id != 0
                && p.placement_id != 0
                && q.image_id == p.image_id
                && q.placement_id == p.placement_id
        };
        if let Some(i) = self.placements.iter().position(same) {
            let rest = self
                .placed_bytes
                .saturating_sub(self.placements[i].image.payload.len());
            if rest + p.image.payload.len() > crate::graphics::image::MAX_IMAGE_BYTES {
                return false;
            }
            self.placed_bytes = rest + p.image.payload.len();
            self.placements[i] = p;
            self.bump_mutations();
            return true;
        }
        let reclaim = if self.placements.len() >= MAX_PLACEMENTS {
            let top = self.evicted.saturating_add(self.history.len() as u64);
            let Some((index, _)) = self
                .placements
                .iter()
                .enumerate()
                .filter(|(_, placed)| placed.ends_above(top))
                .min_by_key(|(_, placed)| placed.abs_row)
            else {
                return false;
            };
            Some(index)
        } else {
            None
        };
        let refund = reclaim.map_or(0, |index| self.placements[index].image.payload.len());
        let bytes = self
            .placed_bytes
            .saturating_sub(refund)
            .saturating_add(p.image.payload.len());
        if bytes > crate::graphics::image::MAX_IMAGE_BYTES {
            return false;
        }
        if let Some(index) = reclaim {
            self.placements.remove(index);
        }
        self.placed_bytes = bytes;
        self.placements.push(p);
        self.bump_mutations();
        true
    }

    /// Drop the placements `gone` picks, recording the change; returns the
    /// image ids it dropped.
    pub(crate) fn unplace_where(&mut self, gone: impl Fn(&Placement) -> bool) -> Vec<u32> {
        let mut freed = 0usize;
        let mut ids = Vec::new();
        self.placements.retain(|q| {
            let drop = gone(q);
            if drop {
                freed += q.image.payload.len();
                ids.push(q.image_id);
            }
            !drop
        });
        self.placed_bytes = self.placed_bytes.saturating_sub(freed);
        if !ids.is_empty() {
            self.bump_mutations();
        }
        ids
    }

    /// Drop an image's placements, or just one when `placement_id` is nonzero.
    pub(crate) fn unplace_image(&mut self, image_id: u32, placement_id: u32) -> Vec<u32> {
        self.unplace_where(|q| {
            q.image_id == image_id && (placement_id == 0 || q.placement_id == placement_id)
        })
    }

    /// Whether any placement shows image `id`.
    pub(crate) fn shows_image(&self, id: u32) -> bool {
        self.placements.iter().any(|q| q.image_id == id)
    }

    /// Drop placements whose last row has fallen off the front of the grid.
    ///
    /// Scrolling advances `evicted` but never removed placements, so a
    /// long-lived pane spent a slot per image forever: after 256 `kitten icat`
    /// runs every further one was refused, none of them displayable. Pruning is
    /// conservative -- a placement goes only once even its bottom row is out of
    /// reach of scrollback.
    fn prune_evicted_placements(&mut self) {
        let evicted = self.evicted;
        let mut freed = 0usize;
        self.placements.retain(|p| {
            let live = !p.ends_above(evicted);
            if !live {
                freed += p.image.payload.len();
            }
            live
        });
        self.placed_bytes = self.placed_bytes.saturating_sub(freed);
    }

    /// Drop every placement, as RIS does.
    pub(crate) fn unplace_all(&mut self) {
        if self.placements.is_empty() {
            return;
        }
        self.placements.clear();
        self.placed_bytes = 0;
        self.bump_mutations();
    }

    /// Lines that have fallen off the front of this grid over its lifetime —
    /// and so the absolute index of `raw[0]`, the coordinate every row here is
    /// numbered from.
    ///
    /// A row's absolute index is `evicted() + its index in raw`, so the first
    /// VISIBLE row sits at `evicted() + scrollback_len()`.
    ///
    /// The invariant every producer of a `Grid` owes: dropping rows off the
    /// front ADVANCES this.
    pub(crate) fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Clone JUST the visible viewport, and its pending repaint state, as a
    /// grid of its own.
    ///
    /// The pending state is the half that is easy to drop. The ordinary clone
    /// hands back a grid nothing is known to be stale in, which is right for a
    /// snapshot that is about to be rendered once and thrown away. A freeze is
    /// the other case: the frozen buffer takes over as the thing a live
    /// renderer is incrementally tracking, so it has to inherit the rows that
    /// renderer has not drawn yet or they are never drawn at all.
    ///
    /// This is what a synchronized-output freeze keeps (issue #115). It
    /// deliberately does NOT keep history, for two reasons that are really the
    /// same reason:
    ///
    /// - **Taking it would cost history.** Copying the whole grid means one
    ///   pointer per retained line — 5,000 of them on a pane that has been
    ///   used — for every window a pane opens, and a pane opens them as fast
    ///   as it can write sixteen bytes.
    /// - **Holding it would cost history twice over.** Every line the frozen
    ///   frame keeps a reference to is a line the live grid can no longer
    ///   recycle as it scrolls, so it must allocate a replacement instead. A
    ///   pane that scrolls its whole history inside one window would pay for a
    ///   copy of all of it.
    ///
    /// Neither applies to the viewport: it is a fixed number of rows, and it
    /// is the only part of the grid the frozen frame actually has to hold
    /// still. History is not part of the presented FRAME — it is read live,
    /// through [`crate::VirtualTerminal::presented_row`], which shifts its
    /// indices by whatever has been evicted since the freeze.
    ///
    /// The scrollback budget is `rows` rather than zero so that a reflow
    /// landing inside a window (a resize) has somewhere to put lines that no
    /// longer fit, exactly as it would in the full grid.
    pub(crate) fn clone_presented_viewport(&self) -> Grid {
        let sb = self.scrollback_len();
        let mut raw = VecDeque::with_capacity(self.rows);
        for row in &self.raw {
            raw.push_back(row.clone());
        }
        Grid {
            raw,
            history: Scrollback::default(),
            history_limit: self.history_limit,
            notice_start: None,
            rows: self.rows,
            cols: self.cols,
            config: GridConfig {
                max_scrollback: self.rows,
                track_dirty: self.config.track_dirty,
            },
            dirty: self.dirty.clone(),
            mutations: self.mutations,
            evicted: self.evicted.saturating_add(sb as u64),
            placements: self.placements.clone(),
            placed_bytes: self.placed_bytes,
            clears: self.clears,
            reflow_generation: self.reflow_generation,
            reflow_readers: ReflowReaders::default(),
        }
    }
}

impl Grid {
    /// Create a new grid with the given dimensions.
    pub fn new(rows: usize, cols: usize, config: GridConfig) -> Self {
        let mut raw = VecDeque::with_capacity(rows);
        for _ in 0..rows {
            raw.push_back(Row::new(cols));
        }
        Grid {
            raw,
            history: Scrollback::default(),
            history_limit: DEFAULT_HISTORY_BYTES,
            notice_start: None,
            rows,
            cols,
            dirty: DirtyState::new(rows, config.track_dirty),
            evicted: 0,
            config,
            mutations: 0,
            placements: Vec::new(),
            placed_bytes: 0,
            clears: 0,
            reflow_generation: 0,
            reflow_readers: ReflowReaders::default(),
        }
    }

    /// Whether this grid is indistinguishable from a freshly built
    /// `Grid::new(rows, cols, config)`.
    ///
    /// `mutations` is the load-bearing half: it advances on every cell write,
    /// scroll, erase and clear, and it is value-INDEPENDENT, so it cannot be
    /// fooled by a write that happened to restore the previous value. A grid
    /// that starts blank and has a tally of zero therefore still IS blank. The
    /// dimensions and line count cover the two restructuring operations that
    /// deliberately do not advance the tally (`resize*` and `clear_scrollback`).
    ///
    /// Used to recycle a retired alternate-screen buffer without re-blanking
    /// it (issue #106): a pane that toggles the alternate screen without
    /// drawing gets the same buffer back untouched.
    ///
    /// The tally argument is about PROVENANCE, not content — it says "nothing
    /// wrote here since this grid was built blank", which is only a blankness
    /// proof for a grid that started blank. [`Grid::clone_visible`] produces a
    /// grid with content and a zero tally and would fail that premise; it
    /// cannot reach the recycling slot, and [`Grid::assert_blank`] is asserted
    /// on every reuse in debug builds so a future path that could is caught by
    /// the test suite rather than by a user.
    pub(crate) fn is_blank_canvas(&self, rows: usize, cols: usize, config: &GridConfig) -> bool {
        self.mutations == 0
            && self.rows == rows
            && self.cols == cols
            && self.raw.len() == rows
            && self.history.len() == 0
            && &self.config == config
    }

    /// Whether every cell really is a default cell on an unwrapped, full-width
    /// row. The direct O(cells) check that [`Grid::is_blank_canvas`] stands in
    /// for; asserted behind `debug_assertions` wherever the cheap check licenses
    /// skipping work, so the tests prove the two agree on every reuse instead
    /// of the invariant being argued in a comment.
    pub(crate) fn is_actually_blank(&self, cols: usize) -> bool {
        self.placements.is_empty()
            && self.history.len() == 0
            && self.raw.iter().all(|row| {
                !row.wrapped && row.len() == cols && row.cells.iter().all(|c| *c == Cell::EMPTY)
            })
    }

    /// Return this grid to the state of `Grid::new(rows, cols, config)`,
    /// reusing the row allocations it already holds.
    ///
    /// The point is the allocator, not the writes: blanking the cells costs
    /// the same as zeroing a fresh grid would, but the malloc/free round trip
    /// per row disappears — and that round trip is what a pane could buy in
    /// bulk with an eight-byte escape sequence (issue #106).
    pub(crate) fn reset_blank(&mut self, rows: usize, cols: usize, config: GridConfig) {
        self.history = Scrollback::default();
        self.notice_start = None;
        self.raw.truncate(rows);
        for row in self.raw.iter_mut() {
            row.reset_blank(cols);
        }
        while self.raw.len() < rows {
            self.raw.push_back(Row::new(cols));
        }
        self.rows = rows;
        self.cols = cols;
        self.dirty.reset(rows, config.track_dirty);
        self.config = config;
        self.mutations = 0;
        // Part of "the state of `Grid::new`": see `evicted`. This function
        // assigns fields rather than building a literal, so the compiler does
        // not check it -- every new field must be reset here by hand, and a
        // recycled alt-screen buffer would otherwise carry placements across.
        self.evicted = 0;
        self.placements.clear();
        self.placed_bytes = 0;
        self.clears = 0;
    }

    /// Monotonic count of cell/scroll/clear write operations on this grid
    /// (lens ContentRevision substrate, PRD §4). Value-independent: identical
    /// repaints still advance it. The VT compares this before/after a
    /// `process()` batch to decide a Class-A bump; it is never drained.
    pub fn mutations(&self) -> u64 {
        self.mutations
    }

    #[inline]
    fn bump_mutations(&mut self) {
        // saturating_add to match the spec's "never wraps" (PRD §4 / PR #87
        // greptile P2) and record_class_a_batch's counter op. u64 exhaustion
        // is unreachable in practice; the batch compare uses !=, so even a
        // saturated tally only ever under-reports, never wraps backwards.
        self.mutations = self.mutations.saturating_add(1);
    }

    /// Number of visible rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Number of columns.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Whether the visible viewport has changed since the last dirty drain.
    pub fn is_dirty(&self) -> bool {
        self.dirty.is_dirty()
    }

    /// Consume and clear dirty regions for the visible viewport.
    ///
    /// Cursor movement is intentionally outside this grid dirty API; renderers
    /// that draw a cursor overlay must track cursor presentation separately.
    pub fn take_dirty_regions(&mut self) -> Vec<DirtyRegion> {
        self.dirty.take(self.rows, self.cols)
    }

    /// Mark the full visible viewport dirty.
    ///
    /// Deliberately does NOT advance the content tally (`mutations()`): this is
    /// generic RENDER invalidation. OSC 10/11/12 dynamic default colors and
    /// their 110/111/112 resets are Class A since the P2 re-adjudication, but
    /// their bump comes from the VT's before/after `default_colors` compare —
    /// never from this call. OSC 4 palette redefinition remains Class B
    /// (adjudicated known limitation); sync-mode leave defers through the
    /// VT's hidden-batch flag. Class-A repaints advance the tally through
    /// their own write calls (RIS via `clear_visible`, repaints via row
    /// writes) or are detected by the VT's alt-flag comparison.
    pub fn mark_all_dirty(&mut self) {
        self.dirty.mark_all();
    }

    /// Number of scrollback lines above the visible area.
    pub fn scrollback_len(&self) -> usize {
        self.history.len()
    }

    pub fn scrollback_bytes(&self) -> usize {
        self.history.logical_bytes()
    }

    pub(crate) fn history_compression(
        &self,
        limit: usize,
    ) -> impl Iterator<Item = HistoryCompression> + '_ {
        self.history.cold_candidates(limit).map(HistoryCompression)
    }

    pub(crate) fn set_history_budget(&mut self, budget: HistoryBudget) {
        self.history.set_budget(budget);
    }

    pub(crate) fn set_history_limit(&mut self, limit: usize) {
        if limit != self.history_limit {
            self.history_limit = limit;
            let dropped = if limit == 0 {
                self.history.take().len()
            } else {
                self.history.trim(limit, self.config.max_scrollback)
            };
            self.evicted = self.evicted.saturating_add(dropped as u64);
        }
    }

    pub(crate) fn release_history_page(&mut self) -> bool {
        let dropped = self.history.release_oldest_page(false);
        self.evicted = self.evicted.saturating_add(dropped as u64);
        dropped != 0
    }

    /// Total number of lines (scrollback + visible).
    pub fn total_lines(&self) -> usize {
        self.history.len().saturating_add(self.raw.len())
    }

    /// Access a visible row (0 = top of visible area).
    pub fn visible_row(&self, row: usize) -> &Row {
        &self.raw[row]
    }

    /// Clone just the visible viewport into a fresh `Grid` with no
    /// scrollback. Intended for `pane.snapshot` — `Clone` on the full
    /// grid would copy the history index under
    /// the daemon's pane-IO mutex even though the rasterizer only ever
    /// reads `visible_row(0..rows)`. Codex review: the cost was paid
    /// even on snapshots later rejected by the pixel-count cap.
    pub fn clone_visible(&self) -> Grid {
        let mut raw = VecDeque::with_capacity(self.rows);
        for r in 0..self.rows {
            raw.push_back(self.visible_row(r).clone());
        }
        Grid {
            raw,
            history: Scrollback::default(),
            history_limit: 0,
            notice_start: None,
            rows: self.rows,
            cols: self.cols,
            // Snapshot grids never need scrollback — the parser isn't
            // going to feed them more rows.
            config: GridConfig {
                max_scrollback: 0,
                track_dirty: self.config.track_dirty,
            },
            dirty: DirtyState::new(self.rows, self.config.track_dirty),
            // A read-only clone for snapshotting; the tally is irrelevant here.
            mutations: 0,
            evicted: self.evicted.saturating_add(self.scrollback_len() as u64),
            placements: self.placements.clone(),
            placed_bytes: self.placed_bytes,
            clears: self.clears,
            reflow_generation: self.reflow_generation,
            reflow_readers: ReflowReaders::default(),
        }
    }

    /// Lens `pane.glance` text extraction (PRD §5, LENS-R-012): the
    /// ANSI-free viewport text of ALL `rows` (fixed count, no scrollback —
    /// callers pass a `clone_visible()` clone so there IS no scrollback to
    /// accidentally include), rows joined by `\n`. Blank cells push a
    /// literal `' '`, so every row comes out PADDED to its full display
    /// width — trailing whitespace is preserved, never trimmed. There is
    /// deliberately no trimming mechanism here: full-width padding IS the
    /// LENS-R-012 byte-stability contract.
    ///
    /// Deliberately distinct from `VirtualTerminal::capture_text`, which is
    /// tuned for "recent visible output" (drops trailing all-blank rows,
    /// `trim_end()`s each row) — glance wants byte-stable, fixed-shape text
    /// so `text.lines().nth(row)` always lines up with grid row `row`.
    pub fn glance_text(&self) -> String {
        (0..self.rows)
            .map(|row_idx| {
                let row = self.visible_row(row_idx);
                let mut line = String::with_capacity(self.cols);
                for cell in row.cells.iter() {
                    if cell.is_wide_continuation() {
                        continue;
                    }
                    cell.push_display_text(&mut line);
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Mutably access a visible row (0 = top of visible area).
    pub fn visible_row_mut(&mut self, row: usize) -> RowMut<'_> {
        self.bump_mutations();
        let mark_on_drop = self.dirty.should_mark_row(row, self.rows, self.cols);
        let row_ref = &mut self.raw[row];
        RowMut {
            row: row_ref,
            dirty: &mut self.dirty,
            row_idx: row,
            rows: self.rows,
            cols: self.cols,
            mark_on_drop,
        }
    }

    fn visible_row_mut_untracked(&mut self, row: usize) -> &mut Row {
        &mut self.raw[row]
    }

    /// Mutably access a visible row after marking that row dirty.
    ///
    /// Parser hot paths use this to keep dirty tracking centralized in `Grid`
    /// without paying a drop-guard cost for every printable cell.
    pub(crate) fn visible_row_mut_marked(&mut self, row: usize) -> &mut Row {
        self.bump_mutations();
        self.dirty.mark_row(row, self.rows, self.cols);
        self.visible_row_mut_untracked(row)
    }

    /// Access a scrollback row (0 = oldest scrollback line).
    pub fn scrollback_row(&self, row: usize) -> Option<Row> {
        let cols = self.history.display_cols(row, self.cols)?;
        let mut row = self.history.row(row)?;
        if row.len() != cols {
            row.resize(cols, Cell::default());
        }
        Some(row)
    }

    /// Access a row by absolute line index across `scrollback + visible`.
    ///
    /// Index 0 is the oldest retained scrollback row. The last index is
    /// the bottom visible row. Copy mode uses this to build a historical
    /// viewport without cloning the whole grid.
    pub fn row(&self, row: usize) -> Option<Cow<'_, Row>> {
        match row.checked_sub(self.scrollback_len()) {
            Some(visible) => self.raw.get(visible).map(Cow::Borrowed),
            None => self.scrollback_row(row).map(Cow::Owned),
        }
    }

    /// A line by its index in [`Grid::lines`], to change its cells' marks.
    /// Not a drawing path: nothing is marked dirty.
    pub(crate) fn row_mut(&mut self, row: usize) -> Option<&mut Row> {
        self.raw.get_mut(row.checked_sub(self.history.len())?)
    }

    pub(crate) fn mark_scrolled_notice(&mut self, from: Option<u64>) {
        self.notice_start = from;
    }

    /// Clamp a caller-supplied scroll region to rows that actually exist.
    ///
    /// `Grid` is the last thing between an escape sequence and the backing
    /// deque, so it does not trust the region it is handed. A region naming
    /// rows the grid does not have used to make `scroll_up` remove nothing and
    /// insert anyway — the deque grew past `scrollback + rows`, or the insert
    /// index was past the end and the pane I/O task panicked (issue #107).
    ///
    /// Returns `None` when there is nothing to scroll: an empty grid, or a
    /// region that is inverted after clamping.
    fn clamp_region(&self, region_top: usize, region_bottom: usize) -> Option<(usize, usize)> {
        let last = self.rows.checked_sub(1)?;
        let bottom = region_bottom.min(last);
        if region_top > bottom {
            return None;
        }
        Some((region_top, bottom))
    }

    /// Blank `raw[idx]` in place, reusing its allocation when it already has
    /// the right width. Equivalent to storing a fresh `Row::new(cols)`:
    /// `Cell::reset(Color::Default)` is exactly `Cell::default()`, and
    /// `Row::reset` clears `wrapped`.
    fn blank_row_at(&mut self, idx: usize) {
        #[cfg(test)]
        REGION_CLEARS.set(REGION_CLEARS.get() + 1);
        let cols = self.cols;
        let row = &mut self.raw[idx];
        if row.len() == cols {
            row.reset(Color::Default);
        } else {
            *row = Row::new(cols);
        }
    }

    /// Reverse `raw[start..end]` in place.
    fn reverse_range(&mut self, start: usize, end: usize) {
        if end <= start {
            return;
        }
        let (mut i, mut j) = (start, end - 1);
        while i < j {
            self.raw.swap(i, j);
            #[cfg(test)]
            REGION_SWAPS.set(REGION_SWAPS.get() + 1);
            i += 1;
            j -= 1;
        }
    }

    /// Rotate `raw[start..end]` left by `n` using three reversals.
    ///
    /// This is the whole point of the bulk API: it touches `end - start` deque
    /// slots once, whatever `n` is. The old per-line `remove` + `insert` pair
    /// shifted up to O(rows) slots *per line*, so scrolling a whole region
    /// cost O(rows^2). Reversal-based rotation also works on a `VecDeque`
    /// without `make_contiguous()`, which would itself be O(scrollback).
    fn rotate_range_left(&mut self, start: usize, end: usize, n: usize) {
        let len = end - start;
        if len == 0 {
            return;
        }
        let n = n % len;
        if n == 0 {
            return;
        }
        self.reverse_range(start, start + n);
        self.reverse_range(start + n, end);
        self.reverse_range(start, end);
    }

    /// Mark the rows a scroll of `[top, bottom]` dirtied.
    fn mark_scrolled(&mut self, region_top: usize, region_bottom: usize) {
        if region_top == 0 && region_bottom == self.rows.saturating_sub(1) {
            self.dirty.mark_all();
        } else {
            self.dirty.mark_rows(
                region_top,
                region_bottom.saturating_add(1),
                self.rows,
                self.cols,
            );
        }
    }

    /// Scroll a region up by `n` lines in one bulk operation.
    ///
    /// `n` is clamped to the region height (issue #102): that is the bound on
    /// work an escape sequence can buy, and it is load-bearing, not an
    /// optimisation.
    ///
    /// For a PARTIAL region the clamp is invisible — scrolling further than
    /// the region's height only shuffles blank rows — so `scroll_up_n(t, b, n)`
    /// is exactly `n` calls to [`Grid::scroll_up`].
    ///
    /// For a FULL-SCREEN region it is deliberately NOT equivalent: `n` separate
    /// one-line scrolls would push `n` lines into scrollback, of which
    /// everything past the screen height is blank. This clamps to the screen
    /// height instead, so a single sequence cannot flush the scrollback buffer
    /// with blanks. `CSI S`/`T`/`L`/`M` already clamp `n` before calling, so no
    /// parser path can observe the difference; a direct `Grid` caller can.
    /// `region_scroll_beyond_screen_height_does_not_flood_scrollback` pins it.
    ///
    /// The mutation tally advances once per line actually scrolled.
    pub fn scroll_up_n(&mut self, region_top: usize, region_bottom: usize, n: usize) {
        let Some((top, bottom)) = self.clamp_region(region_top, region_bottom) else {
            return;
        };
        let height = bottom - top + 1;
        let n = n.min(height);
        if n == 0 {
            return;
        }
        self.mutations = self.mutations.saturating_add(n as u64);
        let full_screen = top == 0 && bottom == self.rows - 1;
        // Rows inside the region move together; links across its edges part.
        // Scrolling the whole screen into history keeps every link.
        if !full_screen {
            self.cut_link_into(top);
        }
        self.raw[bottom].wrapped = false;

        if full_screen {
            for _ in 0..n {
                let mut row = self
                    .raw
                    .pop_front()
                    .expect("scroll clamped to the viewport");
                let absolute = self.evicted + self.history.len() as u64;
                if self.notice_start.is_some_and(|from| absolute >= from) {
                    for cell in row.cells_mut().iter_mut().filter(|c| **c != Cell::EMPTY) {
                        cell.mark_notice();
                    }
                }
                self.archive_row(&row);
                row.reset(Color::Default);
                self.raw.push_back(row);
            }
        } else {
            let (start, end) = (top, bottom + 1);
            self.rotate_range_left(start, end, n);
            for idx in (end - n)..end {
                self.blank_row_at(idx);
            }
        }
        self.mark_scrolled(top, bottom);
    }

    fn archive_row(&mut self, row: &Row) {
        let dropped = self
            .history
            .push(row, self.history_limit, self.config.max_scrollback);
        self.evicted = self.evicted.saturating_add(dropped as u64);
    }

    /// Scroll a region down by `n` lines in one bulk operation.
    ///
    /// The bottom `n` lines of the region are discarded (never retained as
    /// scrollback — scrollback is above the screen, not below it) and `n`
    /// blank lines appear at the top of the region. See [`Grid::scroll_up_n`]
    /// for the clamping and accounting contract.
    pub fn scroll_down_n(&mut self, region_top: usize, region_bottom: usize, n: usize) {
        let Some((top, bottom)) = self.clamp_region(region_top, region_bottom) else {
            return;
        };
        let height = bottom - top + 1;
        let n = n.min(height);
        if n == 0 {
            return;
        }
        self.mutations = self.mutations.saturating_add(n as u64);

        self.cut_link_into(top);
        if n < height {
            // Its continuation is discarded; it lands on the region's bottom.
            self.raw[bottom - n].wrapped = false;
        }
        let (start, end) = (top, bottom + 1);
        // Rotate right by n == rotate left by height - n.
        self.rotate_range_left(start, end, height - n);
        for idx in start..(start + n) {
            self.blank_row_at(idx);
        }
        self.mark_scrolled(top, bottom);
    }

    /// Scroll the visible area up by one line within a scroll region.
    /// The top line of the region moves into scrollback (if region starts at line 0).
    /// A new empty line appears at the bottom of the region.
    pub fn scroll_up(&mut self, region_top: usize, region_bottom: usize) {
        self.scroll_up_n(region_top, region_bottom, 1);
    }

    /// Scroll the visible area down by one line within a scroll region.
    /// A new empty line appears at the top of the region.
    /// The bottom line of the region is discarded.
    pub fn scroll_down(&mut self, region_top: usize, region_bottom: usize) {
        self.scroll_down_n(region_top, region_bottom, 1);
    }

    /// Clear all visible rows (reset to empty with given background).
    pub fn clear_visible(&mut self, bg: Color) {
        self.bump_mutations();
        for row in &mut self.raw {
            row.reset(bg);
        }
        self.cut_history_link();
        self.dirty.mark_rows(0, self.rows, self.rows, self.cols);
    }

    /// Fill the whole visible viewport with the DECALN alignment pattern
    /// (`ESC # 8`, issue #117). History is not part of the page and is left
    /// alone.
    ///
    /// Mirrors [`Grid::clear_visible`] exactly — same row range, same single
    /// tally bump, same full-viewport dirty mark. The tally bump is not
    /// bookkeeping: [`Grid::is_blank_canvas`] reads it to decide whether a
    /// retired alternate-screen buffer can be handed to the next application
    /// as-is, so a fill that did not advance it would leak a screen of `E`
    /// across that boundary.
    pub fn fill_alignment_pattern(&mut self) {
        self.bump_mutations();
        for row in &mut self.raw {
            row.fill_alignment_pattern();
        }
        self.cut_history_link();
        self.dirty.mark_rows(0, self.rows, self.rows, self.cols);
    }

    /// Clear rows from `start_row` to the end of the visible area.
    pub fn clear_below(&mut self, start_row: usize, bg: Color) {
        self.bump_mutations();
        for row in self.raw.iter_mut().skip(start_row) {
            row.reset(bg);
        }
        self.dirty
            .mark_rows(start_row, self.rows, self.rows, self.cols);
    }

    /// Clear rows from the top of the visible area to `end_row` (inclusive).
    pub fn clear_above(&mut self, end_row: usize, bg: Color) {
        self.bump_mutations();
        for row in self.raw.range_mut(..=end_row) {
            row.reset(bg);
        }
        self.cut_history_link();
        self.dirty
            .mark_rows(0, end_row.saturating_add(1), self.rows, self.cols);
    }

    /// Resize the grid. Handles both growing and shrinking.
    ///
    /// On shrink (fewer rows): excess visible lines are kept (the caller
    /// adjusts the cursor; we simply reduce the visible window).
    /// On grow (more rows): lines are pulled back from scrollback if available,
    /// otherwise new blank lines are appended.
    /// Column resize: soft-wrapped logical lines are reflowed.
    pub fn resize(&mut self, new_rows: usize, new_cols: usize) {
        self.resize_with_points(new_rows, new_cols, &mut []);
    }

    /// Resize the grid, carrying `points` through it. A column change reflows
    /// soft-wrapped lines (see [`append_reflowed_line`]). Rows with no content
    /// below every row-holding point give way before a row scrolls off the top.
    pub(crate) fn resize_with_points(
        &mut self,
        new_rows: usize,
        new_cols: usize,
        points: &mut [ResizePoint],
    ) {
        let reclaim = new_rows.saturating_sub(self.rows).min(self.history.len());
        let mixed = (self.history.len() - reclaim..self.history.len())
            .any(|index| self.history.display_cols(index, new_cols) != Some(new_cols))
            || self.raw.iter().any(|row| row.len() != self.cols)
            || (new_rows != self.rows && self.holds_mixed_rows(new_rows, new_cols));
        if (new_cols != self.cols || mixed) && new_cols > 0 && new_rows > 0 {
            self.resize_reflowing_columns(new_rows, new_cols, points);
            return;
        }

        // Points come only from `VirtualTerminal`, which never sizes to zero:
        // here the width is unchanged.
        let sb = self.scrollback_len();
        let floor = points
            .iter()
            .filter(|p| p.holds_row)
            .map(|p| sb + p.row)
            .max();
        let before = self.evicted;
        self.resize_canvas_trimming(new_rows, new_cols, RowTrim::BelowContent(floor));
        let dropped = (self.evicted - before) as usize;
        for point in points.iter_mut() {
            let abs_row = sb + point.row;
            let abs_row = abs_row.checked_sub(dropped);
            let visible = self.scrollback_len()..self.total_lines();
            let on_screen = abs_row.is_some_and(|row| visible.contains(&row));
            (point.row, point.col) = self.visible_cursor_from_abs(abs_row.unwrap_or(0), point.col);
            point.past_glyph &= on_screen;
        }
    }

    /// Whether a held view of `rows` shows history not laid out at `cols`.
    fn holds_mixed_rows(&self, rows: usize, cols: usize) -> bool {
        self.reflow_readers
            .lock()
            .expect("reflow reader registry poisoned")
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|held| held.lock().expect("reflow reader positions poisoned")[0])
            .filter_map(|(top, _)| top.checked_sub(self.evicted))
            .any(|top| {
                (top as usize..self.history.len())
                    .take(rows)
                    .any(|row| self.history.display_cols(row, cols) != Some(cols))
            })
    }

    /// Resize without column reflow. This is used for fixed-canvas alternate
    /// screen buffers where fullscreen apps redraw after SIGWINCH.
    pub fn resize_canvas(&mut self, new_rows: usize, new_cols: usize) {
        self.resize_canvas_trimming(new_rows, new_cols, RowTrim::Canvas);
    }

    fn resize_canvas_trimming(&mut self, new_rows: usize, new_cols: usize, trim: RowTrim) {
        let resized = new_rows != self.rows || new_cols != self.cols;
        if new_cols != self.cols {
            if self.scrollback_len() > 0 {
                let mut old = self.history.take();
                while let Some(mut row) = old.consume_first() {
                    row.resize(new_cols, Cell::default());
                    row.sanitize_wide_pairs(Color::Default);
                    self.archive_row(&row);
                }
            }
            for row in self.raw.iter_mut() {
                row.resize(new_cols, Cell::default());
                row.sanitize_wide_pairs(Color::Default);
            }
            self.cols = new_cols;
        }

        // Handle row resize.
        if new_rows < self.rows {
            // Shrinking: remove excess visible rows from the bottom.
            // The primary screen keeps content as scrollback. In the
            // alternate canvas the new bottom is a clip, not a scroll.
            let excess = self.rows - new_rows;
            let mut removed = 0;
            while removed < excess
                && self.raw.back().is_some_and(|back| match trim {
                    RowTrim::Canvas => true,
                    RowTrim::BelowContent(floor) => {
                        floor.is_none_or(|floor| self.total_lines() - 1 > floor)
                            && !row_has_content(back)
                    }
                })
            {
                self.raw.pop_back();
                removed += 1;
            }
            for _ in removed..excess {
                let row = self.raw.pop_front().expect("resize within the viewport");
                self.archive_row(&row);
            }
        } else if new_rows > self.rows {
            // Growing: pull lines from scrollback or add empty lines.
            let lines_needed = new_rows - self.rows;
            let from_scrollback = if matches!(trim, RowTrim::Canvas) {
                0
            } else {
                lines_needed.min(self.scrollback_len())
            };
            for _ in 0..from_scrollback {
                let mut row = self.history.pop().expect("retained history row");
                row.resize(self.cols, Cell::default());
                self.raw.push_front(row);
            }
            let new_lines = lines_needed - from_scrollback;
            for _ in 0..new_lines {
                self.raw.push_back(Row::new(self.cols));
            }
        }

        self.rows = new_rows;
        self.dirty.resize_rows(new_rows);
        if resized {
            self.dirty.mark_all();
        }
    }

    fn resize_reflowing_columns(
        &mut self,
        new_rows: usize,
        new_cols: usize,
        points: &mut [ResizePoint],
    ) {
        let readers: Vec<_> = self
            .reflow_readers
            .lock()
            .expect("reflow reader registry poisoned")
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let before = self.evicted;
        let mut held: Vec<HeldPoint> = readers
            .iter()
            .enumerate()
            .flat_map(|(reader, positions)| {
                (*positions.lock().expect("reflow reader positions poisoned"))
                    .into_iter()
                    .enumerate()
                    .filter_map(move |(slot, point)| {
                        let (row, col) = point?;
                        (row >= before).then_some((row, col, reader, slot))
                    })
            })
            .collect();
        held.sort_unstable_by_key(|point| point.0);

        let mut old = self.history.take();
        let mut older = old.take_reflow_prefix(new_cols, new_rows);
        let mut tail_start = older.len();
        // A held view crossing the live reflow's edge needs one continuous
        // reflow so it cannot show a partially rewrapped logical line there.
        for &(row, col, _, slot) in held.iter().rev() {
            let top = (row - before) as usize;
            if slot == 0 && top < tail_start {
                let view = older.reflow_view((top, col), new_rows, new_cols);
                if view.end >= tail_start {
                    tail_start = view.start;
                }
            }
        }
        if tail_start < older.len() {
            older.move_prefix_to(tail_start, &mut self.history);
            old.move_prefix_to(old.len(), &mut older);
            old = older;
        } else {
            self.history = older;
        }
        let prefix = self.history.len();
        let old_history = old.len();
        let mut updated = vec![[None; 3]; readers.len()];
        let archive_end = before.saturating_add(prefix as u64);
        let (older, tail) = held.split_at(held.partition_point(|point| point.0 < archive_end));
        if !older.is_empty() {
            self.reflow_held_history(older, (new_rows, new_cols), &mut updated);
        }
        let mut held = tail.iter().copied().peekable();
        let next_row = self.evicted.saturating_add(self.history.len() as u64);
        if next_row != archive_end {
            for placement in &mut self.placements {
                if let Some(offset) = placement.abs_row.checked_sub(archive_end) {
                    placement.abs_row = next_row.saturating_add(offset);
                }
            }
        }

        let mut visible = std::mem::take(&mut self.raw).into_iter();
        let input_len = old_history + visible.len();
        let mut out = VecDeque::new();
        let mut archived = (next_row - before) as usize;
        let mut viewport_top = None;
        let mut current = LogicalLine::default();
        let mut held_offsets = Vec::new();
        let mut cursor_offsets = Vec::with_capacity(points.len());
        let mut mapped = Vec::with_capacity(points.len());
        let mut top_offset = None;
        let mut continuing = false;
        for index in 0..input_len {
            let mut row = if index < old_history {
                let cols = old.display_cols(0, self.cols).unwrap_or(self.cols);
                let mut row = old.consume_first().expect("retained history row");
                if row.len() != cols {
                    row.resize(cols, Cell::default());
                }
                row
            } else {
                visible.next().expect("retained viewport row")
            };
            let absolute = before + (prefix + index) as u64;
            let independent = index < old_history
                && !row.wrapped
                && !continuing
                && held.peek().is_none_or(|point| point.0 != absolute)
                && row
                    .cells
                    .get(new_cols..)
                    .is_none_or(|tail| tail.iter().all(is_padding));
            if independent {
                row.resize(new_cols, Cell::default());
                out.push_back(row);
            } else {
                let cells = row.reflow_cells();
                while let Some((_, col, reader, slot)) = held.next_if(|point| point.0 == absolute) {
                    held_offsets.push((reader, slot, current.read_width + col.min(cells.len())));
                }
                if index == old_history {
                    top_offset = Some(current.read_width);
                }
                for (point, p) in points.iter().enumerate() {
                    if old_history + p.row == index {
                        let col = p.col + usize::from(p.past_glyph);
                        cursor_offsets
                            .push((point, current.read_width + display_width_until(cells, col)));
                    }
                }
                current.push_row(cells);
                continuing = row.wrapped;
                if continuing && index + 1 < input_len {
                    continue;
                }

                let track =
                    top_offset.is_some() || !cursor_offsets.is_empty() || !held_offsets.is_empty();
                if let Some(map) =
                    append_reflowed_line(&mut out, std::mem::take(&mut current), new_cols, track)
                {
                    if let Some(offset) = top_offset.take() {
                        viewport_top = Some(archived + map.position_for_offset(offset, false).0);
                    }
                    for (point, offset) in cursor_offsets.drain(..) {
                        let (row, col, past) =
                            map.position_for_offset(offset, points[point].after_print);
                        mapped.push((point, (archived + row, col, past)));
                    }
                    for (reader, slot, offset) in held_offsets.drain(..) {
                        let (row, col, _) = map.position_for_offset(offset, false);
                        updated[reader][slot] = Some((before + (archived + row) as u64, col));
                    }
                }
            }
            // Before the old viewport, all but the last screenful can only
            // be history at the new geometry. Pack them as we go.
            if index < old_history && out.len() > new_rows {
                let count = out.len() - new_rows;
                for row in out.drain(..count) {
                    self.archive_row(&row);
                }
                archived += count;
            }
        }
        drop(old);

        let floor = mapped
            .iter()
            .filter(|(point, _)| points[*point].holds_row)
            .map(|(_, (row, _, _))| *row)
            .max();
        let min_total = viewport_top.unwrap_or(archived) + new_rows;
        while archived + out.len() > min_total
            && floor.is_none_or(|floor| archived + out.len() - 1 > floor)
            && out.back().is_some_and(|row| !row_has_content(row))
        {
            out.pop_back();
        }
        let total = archived + out.len();
        let history = out.len().saturating_sub(new_rows);
        for row in out.drain(..history) {
            self.archive_row(&row);
        }
        while out.len() < new_rows {
            if self
                .history
                .len()
                .checked_sub(1)
                .and_then(|last| self.history.display_cols(last, new_cols))
                .is_some_and(|cols| cols != new_cols)
            {
                break;
            }
            let Some(mut row) = self.history.pop() else {
                break;
            };
            row.resize(new_cols, Cell::default());
            out.push_front(row);
        }
        let total = total + new_rows.saturating_sub(out.len());
        while out.len() < new_rows {
            out.push_back(Row::new(new_cols));
        }

        let dropped_rows = (self.evicted - before) as usize;
        for position in updated.iter_mut().flatten() {
            if position.is_some_and(|(row, _)| row < self.evicted || row >= before + total as u64) {
                *position = None;
            }
        }
        for (reader, positions) in readers.iter().zip(updated) {
            *reader.lock().expect("reflow reader positions poisoned") = positions;
        }
        self.reflow_generation += 1;

        self.raw = out;
        self.rows = new_rows;
        self.cols = new_cols;
        self.dirty.resize_rows(new_rows);
        self.dirty.mark_all();

        let visible = self.scrollback_len()..self.total_lines();
        for (point, (abs_row, col, past_glyph)) in mapped {
            let on_screen = abs_row
                .checked_sub(dropped_rows)
                .is_some_and(|row| visible.contains(&row));
            let (row, col) =
                self.visible_cursor_from_abs(abs_row.saturating_sub(dropped_rows), col);
            let p = &mut points[point];
            (p.row, p.col, p.past_glyph) = (row, col, past_glyph && on_screen);
        }
    }

    /// Rewrap the older rows a client is looking at without decoding the
    /// archived pages between that view and the live screen.
    fn reflow_held_history(
        &mut self,
        held: &[HeldPoint],
        (rows, cols): (usize, usize),
        updated: &mut [ReflowPositions],
    ) {
        let before = self.evicted;
        let mut source = self.history.take();
        let source_len = source.len();
        let mut views: Vec<std::ops::Range<usize>> = Vec::new();
        for &(row, col, _, slot) in held {
            if slot != 0 {
                continue;
            }
            let range = source.reflow_view(((row - before) as usize, col), rows, cols);
            if range.is_empty() {
                continue;
            }
            if let Some(last) = views.last_mut().filter(|last| last.end >= range.start) {
                last.end = last.end.max(range.end);
            } else {
                views.push(range);
            }
        }

        let mut held = held.iter().copied().peekable();
        let mut consumed = 0;
        let mut out = VecDeque::new();
        let mut offsets = Vec::new();
        for range in views
            .into_iter()
            .chain(std::iter::once(source_len..source_len))
        {
            let skip = range.start - consumed;
            let top = self.evicted.saturating_add(self.history.len() as u64);
            while let Some((row, col, reader, slot)) =
                held.next_if(|point| point.0 < before + range.start as u64)
            {
                let offset = (row - before) as usize - consumed;
                let width = source.display_cols(offset, cols).unwrap_or(cols);
                updated[reader][slot] =
                    Some((top + offset as u64, col.min(width.saturating_sub(1))));
            }
            source.move_prefix_to(skip, &mut self.history);

            let mut line = LogicalLine::default();
            for index in range.clone() {
                let row = source.consume_first().expect("held history row");
                let cells = row.reflow_cells();
                let source_row = before + index as u64;
                while let Some((_, col, reader, slot)) = held.next_if(|point| point.0 == source_row)
                {
                    offsets.push((reader, slot, line.read_width + col.min(cells.len())));
                }
                line.push_row(cells);
                if row.wrapped && index + 1 < range.end {
                    continue;
                }
                line.open = row.wrapped;
                let track = !offsets.is_empty();
                if let Some(map) =
                    append_reflowed_line(&mut out, std::mem::take(&mut line), cols, track)
                {
                    let top = self.evicted.saturating_add(self.history.len() as u64);
                    for (reader, slot, offset) in offsets.drain(..) {
                        let (row, col, _) = map.position_for_offset(offset, false);
                        updated[reader][slot] = Some((top + row as u64, col));
                    }
                }
                while let Some(row) = out.pop_front() {
                    self.archive_row(&row);
                }
            }
            consumed = range.end;
        }
        let dropped = self
            .history
            .trim(self.history_limit, self.config.max_scrollback);
        self.evicted = self.evicted.saturating_add(dropped as u64);
    }

    pub(crate) fn reflow_generation(&self) -> u64 {
        self.reflow_generation
    }

    pub(crate) fn track_reflow(&self, positions: [(u64, usize); 3]) -> ReflowAnchors {
        ReflowAnchors::new(
            self.reflow_readers.clone(),
            self.reflow_generation,
            positions,
        )
    }

    fn visible_cursor_from_abs(&self, abs_row: usize, col: usize) -> (usize, usize) {
        let sb = self.scrollback_len();
        let visible_row = abs_row.saturating_sub(sb).min(self.rows.saturating_sub(1));
        let visible_col = col.min(self.cols.saturating_sub(1));
        (visible_row, visible_col)
    }

    /// Clear the scrollback buffer entirely.
    pub fn clear_scrollback(&mut self) {
        let sb = self.scrollback_len();
        self.history.take();
        self.evicted = self.evicted.saturating_add(sb as u64);
        self.clears = self.clears.saturating_add(1);
    }

    /// How many times the scrollback has been cleared.
    pub fn scrollback_clears(&self) -> u64 {
        self.clears
    }

    /// Every line, oldest scrollback first.
    pub fn lines(&self) -> impl ExactSizeIterator<Item = Cow<'_, Row>> {
        (0..self.total_lines()).map(|row| self.row(row).expect("retained grid row"))
    }

    /// Lay `lines` into this blank grid as content, sharing their cells,
    /// with one blank line after them and blank lines
    /// below to fill the screen. Returns the visible row of that first blank
    /// line, where the cursor goes. The last line never soft-wraps into it.
    pub(crate) fn seed(&mut self, lines: impl IntoIterator<Item = Row>) -> usize {
        self.history.take();
        self.raw.clear();
        for row in lines {
            if self.raw.len() == self.rows {
                let first = self.raw.pop_front().expect("nonempty viewport");
                self.archive_row(&first);
            }
            self.raw.push_back(row);
        }
        if let Some(last) = self.raw.back_mut() {
            last.wrapped = false;
        }
        if self.raw.len() == self.rows {
            let first = self.raw.pop_front().expect("nonempty viewport");
            self.archive_row(&first);
        }
        let cursor = self.raw.len();
        while self.raw.len() < self.rows {
            self.raw.push_back(Row::new(self.cols));
        }
        self.bump_mutations();
        self.dirty.mark_all();
        cursor
    }
}

impl ReflowedLineMap {
    /// `(abs_row, col, past_glyph)` for a display offset into the logical
    /// line. Past the content, the offset counts on along the final row and
    /// clamps to the last column. A position printing left there becomes a
    /// deferred wrap when it lands on the edge, or when the clamp would put
    /// it on content; an addressed one never does.
    fn position_for_offset(&self, offset: usize, after_print: bool) -> (usize, usize, bool) {
        let last_col = self.cols.saturating_sub(1);
        if offset >= self.display_width {
            let target = self.end_col + (offset - self.display_width);
            if target < self.cols {
                return (self.end_row, target, false);
            }
            let past = after_print && (target == self.cols || self.end_col >= self.cols);
            return (self.end_row, last_col, past);
        }

        for cell in &self.cells {
            if offset >= cell.offset && offset < cell.offset + cell.width {
                return (cell.row, cell.col + (offset - cell.offset), false);
            }
        }

        (self.range.start, 0, false)
    }
}

impl Row {
    /// The cells a reflow reads: all of them, less the wide-gap blanks that
    /// still end a soft-wrapped row.
    pub(crate) fn reflow_cells(&self) -> &[Cell] {
        let gaps = if self.wrapped {
            self.cells
                .iter()
                .rev()
                .take_while(|c| c.is_wide_gap())
                .count()
        } else {
            0
        };
        &self.cells[..self.cells.len() - gaps]
    }
}

fn row_has_content(row: &Row) -> bool {
    row.cells.iter().any(|cell| !is_padding(cell))
}

fn display_width_until(cells: &[Cell], col: usize) -> usize {
    cells
        .iter()
        .take(col.min(cells.len()))
        .map(|cell| usize::from(cell.width))
        .sum()
}

fn display_width(cells: &[Cell]) -> usize {
    cells.iter().map(|cell| usize::from(cell.width)).sum()
}

/// Lay one logical line out at `cols`.
///
/// Content wraps. Padding — the blanks after the last content cell, across
/// soft wraps, that an erase could have produced ([`is_padding`]) — never
/// wraps and never adds a row: the final row keeps, in order, as much of it
/// as fits after the content, and the rest is dropped. A space carrying
/// anything an erase does not write (a foreground, a flag, a hyperlink) is
/// content. An open line has no padding: what its last row lacks is marked
/// as gap, which no later reflow reads as text.
fn append_reflowed_line(
    rows: &mut VecDeque<Row>,
    line: LogicalLine,
    cols: usize,
    track_positions: bool,
) -> Option<ReflowedLineMap> {
    debug_assert!(cols > 0);

    let LogicalLine {
        mut cells,
        mut content_len,
        pending_defaults,
        open,
        ..
    } = line;
    if open {
        cells.extend(std::iter::repeat_n(Cell::default(), pending_defaults));
        content_len = cells.len();
    }
    let padding = cells.split_off(content_len);
    let display_width = track_positions.then(|| display_width(&cells));
    let start = rows.len();
    let mut row = Row::new(cols);
    let mut col = 0;
    let mut logical_offset = 0;
    let mut positions = Vec::new();

    for cell in cells
        .into_iter()
        .filter(|cell| !cell.is_wide_continuation())
    {
        let width = usize::from(cell.width).max(1);
        if col >= cols {
            row.wrapped = true;
            rows.push_back(row);
            row = Row::new(cols);
            col = 0;
        }
        if width > cols {
            let mut blank = cell;
            blank.reset(blank.style.bg);
            row[col] = blank;
            if track_positions {
                positions.push(ReflowedCellPosition {
                    offset: logical_offset,
                    row: rows.len(),
                    col,
                    width: 1,
                });
            }
            logical_offset += width;
            col += 1;
            continue;
        }
        if col + width > cols && col > 0 {
            row.wrapped = true;
            row[col] = Cell::wide_gap(Cell::default());
            rows.push_back(row);
            row = Row::new(cols);
            col = 0;
        }

        if track_positions {
            positions.push(ReflowedCellPosition {
                offset: logical_offset,
                row: rows.len(),
                col,
                width,
            });
        }

        row[col] = cell;
        if width == 2 && col + 1 < cols {
            row[col + 1] = Cell::wide_continuation();
        }
        logical_offset += width;
        col += width.min(cols);
    }

    let end_row = rows.len();
    let end_col = col;
    // `col <= cols`: every placement above ends at or before the edge.
    let rest = &mut row.cells_mut()[col..];
    if open {
        rest.fill(Cell::wide_gap(Cell::default()));
    }
    for (slot, cell) in rest.iter_mut().zip(padding) {
        *slot = cell;
    }
    row.wrapped = open;
    rows.push_back(row);
    let end = rows.len();

    display_width.map(|display_width| ReflowedLineMap {
        range: start..end,
        cells: positions,
        end_row,
        end_col,
        display_width,
        cols,
    })
}

impl Grid {
    /// Erase `count` characters starting at `(row, col)` in the visible area.
    /// Clearing the whole first visible row ends history's link into it.
    pub fn erase_chars(&mut self, row: usize, col: usize, count: usize, bg: Color) {
        self.bump_mutations();
        let erased = {
            let r = self.visible_row_mut_untracked(row);
            r.erase_chars_expanding_wide_pairs(col, count, bg)
        };
        self.after_erase(row, erased);
    }

    /// Mark what an erase actually cleared (wide pairs included) dirty. If
    /// that is the whole first visible row, history's link into it ends.
    fn after_erase(&mut self, row: usize, erased: Option<Range<usize>>) {
        let Some(range) = erased else {
            return;
        };
        if row == 0 && range.start == 0 && range.end >= self.cols {
            self.cut_history_link();
        }
        self.dirty.mark_range(row, range, self.rows, self.cols);
    }

    /// Erase `row` from `col` to its end (ED 0, EL 0, EL 2). The row no
    /// longer runs on into the next, so its soft wrap ends; erasing the whole
    /// first visible row also ends history's link into it.
    pub fn erase_to_row_end(&mut self, row: usize, col: usize, bg: Color) {
        self.bump_mutations();
        let count = self.cols.saturating_sub(col);
        let erased = {
            let r = self.visible_row_mut_untracked(row);
            r.wrapped = false;
            r.erase_chars_expanding_wide_pairs(col, count, bg)
        };
        self.after_erase(row, erased);
    }

    /// History's last row no longer continues into the first visible row.
    fn cut_history_link(&mut self) {
        self.cut_link_into(0);
    }

    /// The row above visible `row`, in history for row 0, no longer continues
    /// into it.
    fn cut_link_into(&mut self, row: usize) {
        self.set_link_into(row, false);
    }

    /// Set whether the row above visible `row` (in history for row 0)
    /// continues into it.
    pub(crate) fn set_link_into(&mut self, row: usize, wrapped: bool) {
        if let Some(above) = row.checked_sub(1) {
            self.raw[above].wrapped = wrapped;
        } else {
            self.history.set_last_wrap(wrapped);
        }
    }

    /// Insert `count` blank cells at `(row, col)`, shifting existing cells right.
    /// Cells that shift past the right edge are lost.
    pub fn insert_chars(&mut self, row: usize, col: usize, count: usize) {
        self.bump_mutations();
        let r = self.visible_row_mut_untracked(row);
        let len = r.len();
        if col < len {
            r.clear_wide_pair_around(col, Color::Default);
        }
        // Shift right from the end.
        let cells = r.cells_mut();
        clear_stale_gaps(cells);
        for i in (col..len).rev() {
            let target = i + count;
            if target < len {
                cells[target] = cells[i].clone();
            }
        }
        // Fill inserted positions with blanks.
        for cell in cells.iter_mut().take((col + count).min(len)).skip(col) {
            *cell = Cell::default();
        }
        r.sanitize_wide_pairs(Color::Default);
        if count > 0 && col < len {
            self.dirty
                .mark_range(row, col.saturating_sub(1)..len, self.rows, self.cols);
        }
    }

    /// Delete `count` cells at `(row, col)`, shifting remaining cells left.
    /// New cells at the right edge are blank.
    pub fn delete_chars(&mut self, row: usize, col: usize, count: usize) {
        self.bump_mutations();
        let r = self.visible_row_mut_untracked(row);
        let len = r.len();
        let actual = count.min(len.saturating_sub(col));
        if actual == 0 {
            return;
        }
        // Shift left. Blanks filling in after a wide gap at the edge are gap too.
        let cells = r.cells_mut();
        clear_stale_gaps(cells);
        let fill = if cells[len - 1].is_wide_gap() {
            Cell::wide_gap(Cell::default())
        } else {
            Cell::default()
        };
        for i in col..(len - actual) {
            cells[i] = cells[i + actual].clone();
        }
        // Fill right edge with blanks.
        for cell in cells.iter_mut().skip(len - actual) {
            *cell = fill.clone();
        }
        r.sanitize_wide_pairs(Color::Default);
        self.dirty
            .mark_range(row, col.saturating_sub(1)..len, self.rows, self.cols);
    }
}

/// A gap mark means something only in a row's trailing run of marks; drop
/// any a later write has stranded before content, so a shift cannot revive it.
fn clear_stale_gaps(cells: &mut [Cell]) {
    let trailing = cells.iter().rev().take_while(|c| c.is_wide_gap()).count();
    let end = cells.len() - trailing;
    for cell in cells[..end].iter_mut().filter(|c| c.is_wide_gap()) {
        cell.meta = Default::default();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cell::{CellFlags, CellStyle, ExtendedAttrs, UnderlineStyle};

    #[test]
    fn region_scroll_cost_is_linear_in_pane_height() {
        for rows in [128, 1024] {
            let height = rows - 2;
            let mut terminal = crate::VirtualTerminal::new(rows, 1);
            terminal.process(&b"x\r\n".repeat(2 * rows));
            terminal.process(format!("\x1b[2;{}r", rows - 1).as_bytes());
            for direction in ['S', 'T'] {
                REGION_SWAPS.set(0);
                REGION_CLEARS.set(0);
                terminal.process(format!("\x1b[{}{direction}", height - 1).as_bytes());
                assert_eq!(
                    REGION_SWAPS.get(),
                    height - 1,
                    "{direction}: swaps in one rotation"
                );
                assert_eq!(
                    REGION_CLEARS.get(),
                    height - 1,
                    "{direction}: clears per displaced row"
                );
            }
        }
    }

    fn write_text(mut row: impl std::ops::DerefMut<Target = Row>, text: &str) {
        for (idx, ch) in text.chars().enumerate() {
            row[idx].ch = ch;
        }
    }

    fn row_text(row: &Row) -> String {
        row.cells
            .iter()
            .filter(|cell| !cell.is_wide_continuation())
            .map(|cell| cell.ch)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    fn put_wide(mut row: impl std::ops::DerefMut<Target = Row>, col: usize, ch: char) {
        row[col] = Cell {
            ch,
            width: 2,
            style: CellStyle::default(),
            extended: None,
            meta: Default::default(),
        };
        row[col + 1] = Cell::wide_continuation();
    }

    fn assert_row_wide_invariants(row: &Row) {
        for col in 0..row.len() {
            let cell = &row[col];
            if cell.is_wide_continuation() {
                assert_eq!(
                    cell.ch, ' ',
                    "continuation at col {col} must not carry a glyph"
                );
                assert!(col > 0, "orphan continuation at col 0");
                assert!(row[col - 1].is_wide(), "orphan continuation at col {col}");
            }
            if cell.is_wide() {
                assert!(
                    col + 1 < row.len(),
                    "wide head at final col {col} is missing a tail"
                );
                assert!(
                    row[col + 1].is_wide_continuation(),
                    "wide head at col {col} is missing a tail"
                );
                assert_eq!(row[col + 1].ch, ' ', "wide tail at col {}", col + 1);
            }
        }
    }

    fn assert_grid_wide_invariants(grid: &Grid) {
        for row_idx in 0..grid.total_lines() {
            let row = grid.row(row_idx).expect("row exists");
            assert_row_wide_invariants(&row);
        }
    }

    #[test]
    fn test_new_grid_dimensions() {
        let grid = Grid::new(24, 80, GridConfig::default());
        assert_eq!(grid.rows(), 24);
        assert_eq!(grid.cols(), 80);
        assert_eq!(grid.scrollback_len(), 0);
    }

    #[test]
    fn test_visible_row_access() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.visible_row_mut(1)[0].ch = 'B';
        grid.visible_row_mut(2)[0].ch = 'C';
        assert_eq!(grid.visible_row(0)[0].ch, 'A');
        assert_eq!(grid.visible_row(1)[0].ch, 'B');
        assert_eq!(grid.visible_row(2)[0].ch, 'C');
    }

    #[test]
    fn test_scroll_up_adds_scrollback() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.scroll_up(0, 2);
        // Row with 'A' should now be in scrollback.
        assert_eq!(grid.scrollback_len(), 1);
        assert_eq!(grid.scrollback_row(0).unwrap()[0].ch, 'A');
        // New bottom row should be empty.
        assert_eq!(grid.visible_row(2)[0].ch, ' ');
    }

    #[test]
    fn history_keeps_more_than_five_thousand_short_rows() {
        let mut grid = Grid::new(2, 20, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        for _ in 0..5_001 {
            grid.scroll_up(0, 1);
        }
        assert_eq!(grid.scrollback_len(), 5_001);
        assert_eq!(grid.evicted(), 0);
        assert_eq!(grid.scrollback_row(0).unwrap()[0].ch, 'A');
    }

    #[test]
    fn test_scrollback_limit() {
        let config = GridConfig {
            max_scrollback: 2,
            ..GridConfig::default()
        };
        let mut grid = Grid::new(3, 10, config);
        for i in 0..5u8 {
            grid.visible_row_mut(0)[0].ch = char::from(b'A' + i);
            grid.scroll_up(0, 2);
        }
        // Only 2 lines should be in scrollback.
        assert_eq!(grid.scrollback_len(), 2);
    }

    #[test]
    fn test_scroll_region() {
        let mut grid = Grid::new(5, 10, GridConfig::default());
        grid.visible_row_mut(1)[0].ch = 'X';
        grid.visible_row_mut(3)[0].ch = 'Y';
        // Scroll region 1..3 up: row 1 disappears, row 3 shifts to row 2.
        grid.scroll_up(1, 3);
        assert_eq!(grid.visible_row(2)[0].ch, 'Y');
        assert_eq!(grid.visible_row(3)[0].ch, ' '); // New empty row.
        assert_eq!(grid.scrollback_len(), 0); // No scrollback for region scroll.
    }

    #[test]
    fn test_scroll_down() {
        let mut grid = Grid::new(5, 10, GridConfig::default());
        grid.visible_row_mut(1)[0].ch = 'A';
        grid.visible_row_mut(2)[0].ch = 'B';
        grid.visible_row_mut(3)[0].ch = 'C';
        // Scroll down in region 1..3: insert blank at top, bottom row gone.
        grid.scroll_down(1, 3);
        assert_eq!(grid.visible_row(1)[0].ch, ' '); // New blank row.
        assert_eq!(grid.visible_row(2)[0].ch, 'A'); // Shifted down.
        assert_eq!(grid.visible_row(3)[0].ch, 'B'); // Shifted down.
        // 'C' was at row 3 (bottom of region) and is gone.
    }

    #[test]
    fn test_resize_grow() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        grid.resize(5, 15);
        assert_eq!(grid.rows(), 5);
        assert_eq!(grid.cols(), 15);
    }

    #[test]
    fn test_resize_shrink_columns() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        grid.visible_row_mut(0)[9].ch = 'Z';
        grid.resize(3, 5);
        assert_eq!(grid.cols(), 5);
        assert_eq!(grid.visible_row(0).len(), 5);
    }

    #[test]
    fn test_resize_grow_reclaims_scrollback() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        // Generate some scrollback.
        grid.visible_row_mut(0)[0].ch = 'S';
        grid.scroll_up(0, 2);
        assert_eq!(grid.scrollback_len(), 1);
        // Growing should reclaim scrollback lines.
        grid.resize(4, 10);
        assert_eq!(grid.rows(), 4);
        assert_eq!(grid.scrollback_len(), 0);
        // The scrollback line with 'S' is now a visible line.
        assert_eq!(grid.visible_row(0)[0].ch, 'S');
    }

    #[test]
    fn resize_reflows_source_row_wrapped_runs_on_shrink_and_grow() {
        let mut grid = Grid::new(4, 5, GridConfig::default());
        write_text(grid.visible_row_mut(0), "HELLO");
        grid.visible_row_mut(0).wrapped = true;
        write_text(grid.visible_row_mut(1), "WORLD");

        grid.resize(5, 4);

        assert_eq!(row_text(grid.visible_row(0)), "HELL");
        assert!(grid.visible_row(0).wrapped);
        assert_eq!(row_text(grid.visible_row(1)), "OWOR");
        assert!(grid.visible_row(1).wrapped);
        assert_eq!(row_text(grid.visible_row(2)), "LD");
        assert!(!grid.visible_row(2).wrapped);

        grid.resize(5, 8);

        assert_eq!(row_text(grid.visible_row(0)), "HELLOWOR");
        assert!(grid.visible_row(0).wrapped);
        assert_eq!(row_text(grid.visible_row(1)), "LD");
        assert!(!grid.visible_row(1).wrapped);
    }

    #[test]
    fn resize_keeps_hard_line_breaks_hard() {
        let mut grid = Grid::new(3, 5, GridConfig::default());
        write_text(grid.visible_row_mut(0), "AAA");
        write_text(grid.visible_row_mut(1), "BBB");

        grid.resize(3, 4);

        assert_eq!(row_text(grid.visible_row(0)), "AAA");
        assert!(!grid.visible_row(0).wrapped);
        assert_eq!(row_text(grid.visible_row(1)), "BBB");
        assert!(!grid.visible_row(1).wrapped);
    }

    #[test]
    fn resize_ignores_trailing_styled_blanks_on_hard_lines() {
        let mut grid = Grid::new(4, 8, GridConfig::default());
        write_text(grid.visible_row_mut(0), "AB");
        for col in 2..8 {
            grid.visible_row_mut(0)[col].reset(Color::Indexed(4));
        }
        write_text(grid.visible_row_mut(1), "CD");

        grid.resize(4, 3);

        assert_eq!(row_text(grid.visible_row(0)), "AB");
        assert!(!grid.visible_row(0).wrapped);
        assert_eq!(row_text(grid.visible_row(1)), "CD");
        assert!(!grid.visible_row(1).wrapped);
    }

    #[test]
    fn resize_preserves_cell_style_rgb_and_extended_attrs() {
        let mut grid = Grid::new(2, 3, GridConfig::default());
        write_text(grid.visible_row_mut(0), "ABC");
        grid.visible_row_mut(0).wrapped = true;

        let mut flags = CellFlags::default();
        flags.set(CellFlags::BOLD);
        flags.set(CellFlags::UNDERLINE);
        let ext = Arc::new(ExtendedAttrs {
            grapheme: None,
            hyperlink: Some("https://example.com".to_string()),
            underline_color: Some(Color::Rgb(9, 8, 7)),
            underline_style: UnderlineStyle::Curly,
        });
        grid.visible_row_mut(1)[0] = Cell {
            ch: 'D',
            width: 1,
            style: CellStyle {
                fg: Color::Rgb(1, 2, 3),
                bg: Color::Indexed(4),
                flags,
            },
            extended: Some(ext.clone()),
            meta: Default::default(),
        };

        grid.resize(4, 2);

        let moved = &grid.visible_row(1)[1];
        assert_eq!(moved.ch, 'D');
        assert_eq!(moved.style.fg, Color::Rgb(1, 2, 3));
        assert_eq!(moved.style.bg, Color::Indexed(4));
        assert!(moved.style.flags.contains(CellFlags::BOLD));
        assert!(moved.style.flags.contains(CellFlags::UNDERLINE));
        assert_eq!(moved.extended.as_ref(), Some(&ext));
    }

    #[test]
    fn resize_keeps_wide_cells_atomic() {
        let mut grid = Grid::new(2, 3, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.visible_row_mut(0)[1] = Cell {
            ch: '\u{4f60}',
            width: 2,
            style: CellStyle::default(),
            extended: None,
            meta: Default::default(),
        };
        grid.visible_row_mut(0)[2] = Cell::wide_continuation();
        grid.visible_row_mut(0).wrapped = true;
        grid.visible_row_mut(1)[0].ch = 'B';

        grid.resize(4, 2);

        assert_eq!(grid.visible_row(0)[0].ch, 'A');
        assert_eq!(grid.visible_row(0)[1], Cell::default());
        assert_eq!(grid.visible_row(1)[0].ch, '\u{4f60}');
        assert!(grid.visible_row(1)[0].is_wide());
        assert!(grid.visible_row(1)[1].is_wide_continuation());
        assert_eq!(grid.visible_row(2)[0].ch, 'B');

        assert_grid_wide_invariants(&grid);
    }

    #[test]
    fn erase_from_continuation_clears_entire_wide_pair() {
        let mut grid = Grid::new(1, 5, GridConfig::default());
        put_wide(grid.visible_row_mut(0), 1, '界');
        grid.visible_row_mut(0)[3].ch = 'A';

        grid.erase_chars(0, 2, 1, Color::Default);

        assert_eq!(grid.visible_row(0)[1].ch, ' ');
        assert_eq!(grid.visible_row(0)[2].ch, ' ');
        assert_eq!(grid.visible_row(0)[3].ch, 'A');
        assert_grid_wide_invariants(&grid);
    }

    #[test]
    fn delete_from_continuation_shifts_by_exactly_one_then_sanitizes() {
        let mut grid = Grid::new(1, 5, GridConfig::default());
        put_wide(grid.visible_row_mut(0), 0, '界');
        grid.visible_row_mut(0)[2].ch = 'A';
        grid.visible_row_mut(0)[3].ch = 'B';

        grid.delete_chars(0, 1, 1);

        assert_eq!(grid.visible_row(0)[0].ch, ' ');
        assert_eq!(grid.visible_row(0)[1].ch, 'A');
        assert_eq!(grid.visible_row(0)[2].ch, 'B');
        assert_grid_wide_invariants(&grid);
    }

    #[test]
    fn insert_sanitizes_wide_pair_pushed_off_right_edge() {
        let mut grid = Grid::new(1, 4, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        put_wide(grid.visible_row_mut(0), 1, '界');

        grid.insert_chars(0, 1, 1);

        assert_eq!(grid.visible_row(0)[0].ch, 'A');
        assert_eq!(grid.visible_row(0)[1].ch, ' ');
        assert_grid_wide_invariants(&grid);
    }

    #[test]
    fn resize_canvas_sanitizes_truncated_wide_head() {
        let mut grid = Grid::new(1, 4, GridConfig::default());
        put_wide(grid.visible_row_mut(0), 2, '界');

        grid.resize_canvas(1, 3);

        assert_eq!(grid.visible_row(0)[2].ch, ' ');
        assert_grid_wide_invariants(&grid);
    }

    #[test]
    fn resize_reflow_preserves_scrollback_order_and_limit() {
        let config = GridConfig {
            max_scrollback: 2,
            ..GridConfig::default()
        };
        let mut grid = Grid::new(2, 5, config);

        for ch in ['A', 'B', 'C', 'D'] {
            grid.visible_row_mut(0)[0].ch = ch;
            grid.scroll_up(0, 1);
        }

        grid.resize(2, 3);

        assert_eq!(grid.scrollback_len(), 2);
        assert_eq!(grid.scrollback_row(0).unwrap()[0].ch, 'C');
        assert_eq!(grid.scrollback_row(1).unwrap()[0].ch, 'D');
    }

    #[test]
    fn test_clear_visible() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.visible_row_mut(1)[0].ch = 'B';
        grid.clear_visible(Color::Default);
        assert_eq!(grid.visible_row(0)[0].ch, ' ');
        assert_eq!(grid.visible_row(1)[0].ch, ' ');
    }

    #[test]
    fn test_clear_below() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.visible_row_mut(1)[0].ch = 'B';
        grid.visible_row_mut(2)[0].ch = 'C';
        grid.clear_below(1, Color::Default);
        assert_eq!(grid.visible_row(0)[0].ch, 'A');
        assert_eq!(grid.visible_row(1)[0].ch, ' ');
        assert_eq!(grid.visible_row(2)[0].ch, ' ');
    }

    #[test]
    fn test_clear_above() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.visible_row_mut(1)[0].ch = 'B';
        grid.visible_row_mut(2)[0].ch = 'C';
        grid.clear_above(1, Color::Default);
        assert_eq!(grid.visible_row(0)[0].ch, ' ');
        assert_eq!(grid.visible_row(1)[0].ch, ' ');
        assert_eq!(grid.visible_row(2)[0].ch, 'C');
    }

    #[test]
    fn test_clear_above_leaves_scrollback_alone() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        for ch in ['X', 'Y'] {
            grid.visible_row_mut(0)[0].ch = ch;
            grid.scroll_up(0, 2);
        }
        assert_eq!(grid.scrollback_len(), 2);
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.visible_row_mut(1)[0].ch = 'B';
        grid.visible_row_mut(2)[0].ch = 'C';
        let bg = Color::Rgb(1, 2, 3);
        grid.clear_above(1, bg);
        assert_eq!(grid.scrollback_row(0).unwrap()[0].ch, 'X');
        assert_eq!(grid.scrollback_row(1).unwrap()[0].ch, 'Y');
        for row in 0..2 {
            assert_eq!(grid.visible_row(row)[0].ch, ' ');
            assert_eq!(grid.visible_row(row)[0].style.bg, bg);
        }
        assert_eq!(grid.visible_row(2)[0].ch, 'C');
        assert_ne!(grid.visible_row(2)[0].style.bg, bg);
    }

    #[test]
    fn test_erase_chars() {
        let mut grid = Grid::new(1, 10, GridConfig::default());
        for i in 0..10 {
            grid.visible_row_mut(0)[i].ch = char::from(b'A' + i as u8);
        }
        grid.erase_chars(0, 2, 3, Color::Default);
        assert_eq!(grid.visible_row(0)[0].ch, 'A');
        assert_eq!(grid.visible_row(0)[1].ch, 'B');
        assert_eq!(grid.visible_row(0)[2].ch, ' ');
        assert_eq!(grid.visible_row(0)[3].ch, ' ');
        assert_eq!(grid.visible_row(0)[4].ch, ' ');
        assert_eq!(grid.visible_row(0)[5].ch, 'F');
    }

    #[test]
    fn test_insert_delete_chars() {
        let mut grid = Grid::new(1, 5, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'A';
        grid.visible_row_mut(0)[1].ch = 'B';
        grid.visible_row_mut(0)[2].ch = 'C';
        grid.insert_chars(0, 1, 1);
        assert_eq!(grid.visible_row(0)[0].ch, 'A');
        assert_eq!(grid.visible_row(0)[1].ch, ' '); // inserted
        assert_eq!(grid.visible_row(0)[2].ch, 'B'); // shifted
        assert_eq!(grid.visible_row(0)[3].ch, 'C'); // shifted

        grid.delete_chars(0, 1, 1);
        assert_eq!(grid.visible_row(0)[1].ch, 'B'); // shifted back
    }

    #[test]
    fn test_clear_scrollback() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        for _ in 0..5 {
            grid.scroll_up(0, 2);
        }
        assert!(grid.scrollback_len() > 0);
        grid.clear_scrollback();
        assert_eq!(grid.scrollback_len(), 0);
    }

    #[test]
    fn test_row_is_blank() {
        let row = Row::new(10);
        assert!(row.is_blank());
        let mut row2 = Row::new(10);
        row2[0].ch = 'X';
        assert!(!row2.is_blank());
    }

    #[test]
    fn test_total_lines() {
        let mut grid = Grid::new(3, 10, GridConfig::default());
        assert_eq!(grid.total_lines(), 3);
        grid.scroll_up(0, 2);
        assert_eq!(grid.total_lines(), 4);
    }

    #[test]
    fn test_clone_visible_drops_scrollback() {
        // Push scrollback in, then confirm clone_visible() keeps the
        // visible rows but discards the scrollback.
        let mut grid = Grid::new(3, 4, GridConfig::default());
        // Push scrollback via full-screen scroll-ups (the (0, rows-1)
        // shape is what hits the scrollback branch). Five iterations →
        // five scrollback rows on top of the three visible rows.
        for _ in 0..5 {
            grid.scroll_up(0, grid.rows() - 1);
        }
        assert!(grid.scrollback_len() >= 5, "scrollback was set up");
        // Mark a visible row so we can verify it survives the clone.
        grid.visible_row_mut(2)[0].ch = 'V';

        let snap = grid.clone_visible();
        assert_eq!(snap.rows(), 3);
        assert_eq!(snap.cols(), 4);
        assert_eq!(
            snap.scrollback_len(),
            0,
            "snapshot must not copy scrollback"
        );
        assert_eq!(snap.total_lines(), 3);
        // Visible content is preserved across the clone.
        assert_eq!(snap.visible_row(2).cells[0].ch, 'V');
    }

    #[test]
    fn dirty_direct_row_mutation_marks_the_row_and_take_clears() {
        let mut grid = Grid::new(2, 5, GridConfig::default());
        assert!(!grid.is_dirty());

        grid.visible_row_mut(0)[2].ch = 'X';
        assert!(grid.is_dirty());
        assert_eq!(
            grid.take_dirty_regions(),
            vec![DirtyRegion { row: 0, cols: 0..5 }]
        );
        assert!(!grid.is_dirty());
        assert!(grid.take_dirty_regions().is_empty());
    }

    #[test]
    fn dirty_erase_insert_delete_report_helper_ranges() {
        let mut grid = Grid::new(1, 6, GridConfig::default());
        write_text(grid.visible_row_mut(0), "ABCDEF");
        grid.take_dirty_regions();

        grid.erase_chars(0, 2, 2, Color::Default);
        assert_eq!(
            grid.take_dirty_regions(),
            vec![DirtyRegion { row: 0, cols: 2..4 }]
        );

        grid.insert_chars(0, 1, 2);
        assert_eq!(
            grid.take_dirty_regions(),
            vec![DirtyRegion { row: 0, cols: 0..6 }]
        );

        grid.delete_chars(0, 3, 1);
        assert_eq!(
            grid.take_dirty_regions(),
            vec![DirtyRegion { row: 0, cols: 2..6 }]
        );
    }

    #[test]
    fn dirty_insert_delete_include_repaired_wide_head_to_the_left() {
        let mut grid = Grid::new(1, 6, GridConfig::default());
        put_wide(grid.visible_row_mut(0), 1, '界');
        grid.take_dirty_regions();

        grid.insert_chars(0, 2, 1);
        assert_eq!(
            grid.take_dirty_regions(),
            vec![DirtyRegion { row: 0, cols: 1..6 }]
        );

        put_wide(grid.visible_row_mut(0), 1, '界');
        grid.take_dirty_regions();
        grid.delete_chars(0, 2, 1);
        assert_eq!(
            grid.take_dirty_regions(),
            vec![DirtyRegion { row: 0, cols: 1..6 }]
        );
    }

    #[test]
    fn dirty_scroll_and_resize_invalidate_visible_frame() {
        let mut grid = Grid::new(3, 4, GridConfig::default());
        grid.take_dirty_regions();

        grid.scroll_up(1, 2);
        assert_eq!(
            grid.take_dirty_regions(),
            vec![
                DirtyRegion { row: 1, cols: 0..4 },
                DirtyRegion { row: 2, cols: 0..4 },
            ]
        );

        grid.resize_canvas(4, 5);
        assert_eq!(
            grid.take_dirty_regions(),
            vec![
                DirtyRegion { row: 0, cols: 0..5 },
                DirtyRegion { row: 1, cols: 0..5 },
                DirtyRegion { row: 2, cols: 0..5 },
                DirtyRegion { row: 3, cols: 0..5 },
            ]
        );
    }

    // -----------------------------------------------------------------
    // Retired-buffer recycling primitives (issue #106)
    // -----------------------------------------------------------------

    /// Everything about a grid that a consumer can reach. `reset_blank` claims
    /// to produce a grid indistinguishable from a fresh one; this is what
    /// "indistinguishable" is checked against.
    #[derive(Debug, PartialEq, Eq)]
    struct GridSnapshot {
        rows: usize,
        cols: usize,
        total_lines: usize,
        mutations: u64,
        evicted: u64,
        dirty: bool,
        cells: Vec<(char, bool)>,
        config: GridConfig,
    }

    fn snapshot(grid: &Grid) -> GridSnapshot {
        GridSnapshot {
            rows: grid.rows(),
            cols: grid.cols(),
            total_lines: grid.total_lines(),
            mutations: grid.mutations(),
            evicted: grid.evicted(),
            dirty: grid.is_dirty(),
            cells: (0..grid.total_lines())
                .flat_map(|r| {
                    let row = grid.row(r).expect("row in range");
                    (0..row.len())
                        .map(|c| (row[c].ch, row.wrapped))
                        .collect::<Vec<_>>()
                })
                .collect(),
            config: grid.config.clone(),
        }
    }

    /// A grid that keeps only the viewport has dropped its scrollback off the
    /// front, so its absolute base has moved by exactly that many lines.
    #[test]
    fn a_viewport_clone_advances_the_eviction_count_by_the_history_it_drops() {
        let cfg = GridConfig {
            max_scrollback: 2,
            ..GridConfig::default()
        };
        let mut grid = Grid::new(4, 8, cfg);
        for _ in 0..10 {
            grid.scroll_up(0, 3);
        }
        assert_eq!(grid.scrollback_len(), 2, "history is capped, not empty");
        assert!(grid.evicted() > 0, "lines really fell off the front");

        // The line the clone's first row IS, counted in the original.
        let first_visible = grid.evicted() + grid.scrollback_len() as u64;

        assert_eq!(
            grid.clone_visible().evicted(),
            first_visible,
            "clone_visible kept the base of history it did not keep"
        );
        assert_eq!(
            grid.clone_presented_viewport().evicted(),
            first_visible,
            "clone_presented_viewport kept the base of history it did not keep"
        );
        assert_eq!(
            grid.clone().evicted(),
            grid.evicted(),
            "a full clone keeps history, so it keeps the base"
        );
    }

    /// `is_blank_canvas` licenses reusing a retired buffer WITHOUT blanking
    /// it, on the promise that it is "indistinguishable from a freshly built
    /// `Grid::new`". It does not compare the eviction base, so what makes that
    /// safe is a property, asserted here rather than argued: whatever the
    /// check admits counts from zero.
    #[test]
    fn a_grid_that_looks_blank_to_the_recycling_check_counts_from_zero() {
        let cfg = alt_config();

        let mut scrolled = Grid::new(4, 8, cfg.clone());
        for _ in 0..9 {
            scrolled.scroll_up(0, 3);
        }
        let mut reset = scrolled.clone();
        reset.reset_blank(4, 8, cfg.clone());

        let mut resized = Grid::new(8, 8, cfg.clone());
        resized.resize(2, 8);
        resized.resize(4, 8);

        // A grid whose scrollback arrived without a single scroll: the shrink
        // keeps non-blank rows, and `clear_scrollback` then moves the base.
        let mut restructured = Grid::new(4, 8, cfg.clone());
        for r in 0..4 {
            restructured.visible_row_mut(r)[0].ch = 'X';
        }
        restructured.resize(2, 8);
        restructured.clear_scrollback();
        assert!(restructured.evicted() > 0, "the base really moved");

        let candidates = [
            ("fresh", Grid::new(4, 8, cfg.clone())),
            ("scrolled", scrolled),
            ("reset", reset),
            ("resized", resized),
            ("restructured", restructured),
        ];

        // The reset grid is the one that discriminates: it is the state the
        // recycling branch actually hands back. A count alone stays green if
        // this specific candidate stops being admitted.
        assert!(
            candidates
                .iter()
                .any(|(name, g)| *name == "reset" && g.is_blank_canvas(4, 8, &cfg)),
            "the reset candidate is no longer admitted, so this test would \
             pass without exercising the recycling path at all"
        );

        for (name, grid) in &candidates {
            if grid.is_blank_canvas(4, 8, &cfg) {
                assert_eq!(
                    grid.evicted(),
                    0,
                    "{name}: a grid the recycling branch would reuse untouched \
                     is still counting from a discarded grid's base"
                );
            }
        }
    }

    /// What a caller actually sees. An absolute index taken in one
    /// alternate-screen session must not resolve onto a live row of the next:
    /// the recycled buffer discarded every line that index named.
    #[test]
    fn a_recycled_alternate_screen_buffer_does_not_alias_the_previous_session() {
        use crate::cursor::Cursor;

        let mut grid = Grid::new(4, 8, GridConfig::default());
        let mut cursor = Cursor::default();
        let (mut stashed_grid, mut stashed_cursor, mut spare) = (None, None, None);
        let mut alt_images = crate::graphics::image::ImageStore::default();
        let mut swaps = crate::screen::Swaps::default();

        macro_rules! swap {
            ($m:ident) => {{
                crate::screen::ScreenSwap {
                    grid: &mut grid,
                    cursor: &mut cursor,
                    stashed_grid: &mut stashed_grid,
                    stashed_cursor: &mut stashed_cursor,
                    spare: &mut spare,
                    reuse: true,
                    alt_images: &mut alt_images,
                    swaps: &mut swaps,
                }
                .$m(true);
            }};
        }

        swap!(enter);
        for _ in 0..4 {
            grid.scroll_up(0, 3);
        }
        grid.visible_row_mut(1)[0].ch = 'X';
        let anchor = grid.evicted() + (grid.scrollback_len() + 1) as u64;
        swap!(leave);

        // Session two gets the recycled buffer. Nothing session one wrote survives.
        swap!(enter);
        grid.visible_row_mut(1)[0].ch = 'Y';

        let resolved = anchor
            .checked_sub(grid.evicted())
            .and_then(|local| grid.row(local as usize));
        assert!(
            resolved.is_none(),
            "an anchor from the previous alternate-screen session resolved to \
             a live row of this one: {:?}",
            resolved.as_deref().map(row_text),
        );
    }

    fn alt_config() -> GridConfig {
        GridConfig {
            max_scrollback: 0,
            ..GridConfig::default()
        }
    }

    #[test]
    fn reset_blank_is_indistinguishable_from_a_fresh_grid() {
        let mut used = Grid::new(6, 10, alt_config());
        used.visible_row_mut(0)[0].ch = 'X';
        used.visible_row_mut(3).wrapped = true;
        used.scroll_up_n(0, 5, 4);
        used.take_dirty_regions();

        used.reset_blank(6, 10, alt_config());
        let fresh = Grid::new(6, 10, alt_config());
        assert_eq!(snapshot(&used), snapshot(&fresh));
    }

    #[test]
    fn reset_blank_retargets_geometry_in_both_directions() {
        for (from, to) in [((6usize, 10usize), (12usize, 30usize)), ((12, 30), (3, 4))] {
            let mut grid = Grid::new(from.0, from.1, alt_config());
            grid.visible_row_mut(0)[0].ch = 'X';
            grid.reset_blank(to.0, to.1, alt_config());
            assert_eq!(
                snapshot(&grid),
                snapshot(&Grid::new(to.0, to.1, alt_config())),
                "reset_blank {from:?} -> {to:?}"
            );
        }
    }

    /// A grid carrying scrollback must lose it: the alternate screen has none,
    /// and a recycled buffer that kept rows would report a history it does not
    /// have.
    #[test]
    fn reset_blank_discards_scrollback() {
        let mut grid = Grid::new(4, 8, GridConfig::default());
        for _ in 0..40 {
            grid.scroll_up(0, 3);
        }
        assert!(grid.scrollback_len() > 0);
        grid.reset_blank(4, 8, alt_config());
        assert_eq!(grid.scrollback_len(), 0);
        assert_eq!(grid.total_lines(), 4);
    }

    /// `is_blank_canvas` is the licence to skip re-blanking entirely, so it
    /// must say no to every grid that is not, in fact, a blank canvas —
    /// including one whose cells were written and then written back.
    #[test]
    fn is_blank_canvas_rejects_anything_that_was_touched() {
        let fresh = Grid::new(4, 8, alt_config());
        assert!(fresh.is_blank_canvas(4, 8, &alt_config()));

        // Wrong geometry.
        assert!(!fresh.is_blank_canvas(5, 8, &alt_config()));
        assert!(!fresh.is_blank_canvas(4, 9, &alt_config()));
        // Wrong scrollback budget: a primary buffer must never be mistaken
        // for a recyclable alternate one.
        assert!(!fresh.is_blank_canvas(4, 8, &GridConfig::default()));

        // Written, then restored to the original value. The write tally is
        // value-independent on purpose: this must still be rejected.
        let mut restored = Grid::new(4, 8, alt_config());
        let original = restored.visible_row(0)[0].ch;
        restored.visible_row_mut(0)[0].ch = 'X';
        restored.visible_row_mut(0)[0].ch = original;
        assert!(!restored.is_blank_canvas(4, 8, &alt_config()));

        // Scrolled but visually identical (blank rows shifting past blank rows).
        let mut scrolled = Grid::new(4, 8, alt_config());
        scrolled.scroll_up(0, 3);
        assert!(!scrolled.is_blank_canvas(4, 8, &alt_config()));

        // Cleared: `clear_visible` writes, so the tally moves.
        let mut cleared = Grid::new(4, 8, alt_config());
        cleared.clear_visible(Color::Default);
        assert!(!cleared.is_blank_canvas(4, 8, &alt_config()));
    }

    /// The one case the tally alone cannot see: restructuring operations do
    /// not advance it, so the geometry and line count carry that half of the
    /// proof.
    #[test]
    fn is_blank_canvas_rejects_restructured_grids() {
        let mut resized = Grid::new(4, 8, alt_config());
        resized.resize_canvas(6, 8);
        assert_eq!(resized.mutations(), 0, "resize is not a write, by design");
        assert!(
            !resized.is_blank_canvas(4, 8, &alt_config()),
            "a resized grid passed as a blank canvas at its OLD geometry"
        );

        let mut trimmed = Grid::new(4, 8, GridConfig::default());
        for _ in 0..10 {
            trimmed.scroll_up(0, 3);
        }
        trimmed.reset_blank(4, 8, alt_config());
        trimmed.clear_scrollback();
        assert!(trimmed.is_blank_canvas(4, 8, &alt_config()));
    }

    // ── DECALN alignment fill (issue #117) ──────────────────────────────

    #[test]
    fn fill_alignment_pattern_writes_every_visible_cell() {
        let mut grid = Grid::new(3, 5, GridConfig::default());
        write_text(grid.visible_row_mut(1), "abcde");
        grid.fill_alignment_pattern();

        for r in 0..3 {
            let row = grid.visible_row(r);
            assert!(!row.wrapped);
            for c in 0..5 {
                assert_eq!(row[c], Cell::ALIGNMENT, "cell ({r},{c})");
            }
        }
    }

    /// The fill is the page, not the pane's history.
    #[test]
    fn fill_alignment_pattern_leaves_scrollback_alone() {
        let mut grid = Grid::new(2, 6, GridConfig::default());
        write_text(grid.visible_row_mut(0), "keepme");
        grid.scroll_up(0, 1);
        assert_eq!(grid.scrollback_len(), 1);

        grid.fill_alignment_pattern();
        assert_eq!(
            row_text(&grid.scrollback_row(0).expect("history")),
            "keepme"
        );
    }

    /// A wide pair spans two cells; the fill replaces both with single-width
    /// `E`, so no continuation cell may be orphaned.
    #[test]
    fn fill_alignment_pattern_dissolves_wide_pairs() {
        let mut grid = Grid::new(1, 4, GridConfig::default());
        put_wide(grid.visible_row_mut(0), 0, '日');
        put_wide(grid.visible_row_mut(0), 2, '本');
        grid.fill_alignment_pattern();
        assert_row_wide_invariants(grid.visible_row(0));
        assert_eq!(row_text(grid.visible_row(0)), "EEEE");
    }

    /// Extended attributes are a heap payload hanging off a cell. The pattern
    /// must drop them rather than inherit them.
    #[test]
    fn fill_alignment_pattern_drops_extended_attributes() {
        let mut grid = Grid::new(1, 3, GridConfig::default());
        grid.visible_row_mut(0)[1].extended = Some(Arc::new(ExtendedAttrs {
            grapheme: Some("e\u{0301}".into()),
            hyperlink: Some("https://example.invalid".into()),
            underline_color: Some(Color::Indexed(9)),
            underline_style: UnderlineStyle::Curly,
        }));
        grid.fill_alignment_pattern();
        for c in 0..3 {
            assert!(grid.visible_row(0)[c].extended.is_none(), "cell {c}");
        }
    }

    /// The write tally is what licenses recycling a retired alternate-screen
    /// buffer as a blank canvas (issue #106). A fill that did not advance it
    /// would hand the next application a screen it never drew.
    #[test]
    fn fill_alignment_pattern_is_not_a_blank_canvas_afterwards() {
        let config = alt_config();
        let mut grid = Grid::new(4, 6, config.clone());
        assert!(grid.is_blank_canvas(4, 6, &config));

        let before = grid.mutations();
        grid.fill_alignment_pattern();
        assert!(grid.mutations() > before, "write tally did not advance");
        assert!(
            !grid.is_blank_canvas(4, 6, &config),
            "a screen full of `E` still reads as a blank canvas"
        );
        assert!(!grid.is_actually_blank(6));
    }

    /// A row still shared with a snapshot must be copied before the fill lands.
    #[test]
    fn fill_alignment_pattern_copies_shared_rows_first() {
        let mut grid = Grid::new(2, 4, GridConfig::default());
        write_text(grid.visible_row_mut(0), "held");
        let held = grid.clone();

        grid.fill_alignment_pattern();
        assert_eq!(row_text(held.visible_row(0)), "held");
        assert_eq!(row_text(grid.visible_row(0)), "EEEE");
    }

    #[test]
    fn fill_alignment_pattern_marks_the_viewport_dirty() {
        let mut grid = Grid::new(3, 5, GridConfig::default());
        grid.take_dirty_regions();
        assert!(!grid.is_dirty());
        grid.fill_alignment_pattern();
        let regions = grid.take_dirty_regions();
        for r in 0..3 {
            assert!(
                regions
                    .iter()
                    .any(|d| d.row == r && d.cols.start == 0 && d.cols.end >= 5),
                "row {r} not reported dirty: {regions:?}"
            );
        }
    }

    /// A grid with no cells has nothing to fill and must not panic doing it.
    #[test]
    fn fill_alignment_pattern_on_an_empty_grid_is_inert() {
        for (rows, cols) in [(0usize, 0usize), (0, 4), (4, 0)] {
            let mut grid = Grid::new(rows, cols, GridConfig::default());
            grid.fill_alignment_pattern();
            assert_eq!(grid.rows(), rows);
            assert_eq!(grid.cols(), cols);
        }
    }

    #[test]
    fn dirty_clone_and_clone_visible_start_clean() {
        let mut grid = Grid::new(2, 4, GridConfig::default());
        grid.visible_row_mut(0)[0].ch = 'X';

        let mut cloned = grid.clone();
        let mut visible = grid.clone_visible();
        assert!(grid.is_dirty());
        assert!(!cloned.is_dirty());
        assert!(!visible.is_dirty());
        assert!(cloned.take_dirty_regions().is_empty());
        assert!(visible.take_dirty_regions().is_empty());
    }
}

#[cfg(test)]
mod placement_refusal_tests {
    use std::sync::Arc;

    use super::*;
    use crate::graphics::image::StoredImage;

    fn img(bytes: usize) -> Arc<StoredImage> {
        Arc::new(StoredImage {
            payload: vec![7u8; bytes],
            format: crate::graphics::kitty::Format::Rgb24,
            compressed: false,
            width: 1,
            height: 1,
        })
    }

    fn at(id: u32, bytes: usize) -> Placement {
        Placement {
            image: img(bytes),
            abs_row: 0,
            col: 0,
            image_id: id,
            placement_id: 0,
            z: 0,
            geometry: ImageGeometry::full(1, 1),
        }
    }

    #[test]
    fn a_full_grid_reclaims_oldest_offscreen_placements_before_refusing() {
        let mut g = Grid::new(10, 20, GridConfig::default());
        let placement_at = |id, abs_row| Placement {
            abs_row,
            ..at(id, 3)
        };
        let mut partly_visible = placement_at(1, 1);
        partly_visible.geometry.display = Some((1, 2));
        assert!(g.put(partly_visible));
        assert!(g.put(placement_at(2, 1)));
        assert!(g.put(placement_at(3, 0)));
        for id in 4..=MAX_PLACEMENTS as u32 {
            assert!(g.put(placement_at(id, 2)));
        }
        g.scroll_up_n(0, 9, 2);

        let fresh = MAX_PLACEMENTS as u32 + 1;
        for (new, oldest) in [(fresh, 3), (fresh + 1, 2)] {
            assert!(g.put(placement_at(new, 2)), "new image {new} was refused");
            assert!(!g.shows_image(oldest), "oldest image {oldest} survived");
            assert!(g.shows_image(1), "a partially visible image was removed");
        }
        assert!(!g.put(placement_at(fresh + 2, 2)));
        assert_eq!(g.placements().len(), MAX_PLACEMENTS);
        assert_eq!(g.placed_bytes, 3 * MAX_PLACEMENTS);
    }

    /// A redraw under a live image id frees the old picture on its way in --
    /// which is kitty's own rule -- so a replacement the caps then REFUSE still
    /// changed the grid. Nothing recorded that, and `content_revision` is what
    /// `wait-settled` and `pane diff --since` read to decide the pane is quiet:
    /// the picture vanished while every reader was told nothing had happened.
    #[test]
    fn a_refused_replacement_still_records_that_the_old_picture_is_gone() {
        const MIB: usize = 1024 * 1024;
        let mut g = Grid::new(10, 20, GridConfig::default());
        for id in 1..=7u32 {
            assert!(g.put(at(id, 4 * MIB)), "setup placement {id} refused");
        }
        assert_eq!(g.placements().len(), 7);

        let before = g.mutations();
        // Frees id=7's 4 MiB, leaving 24 MiB, then asks for 10 more: past the
        // 32 MiB ceiling, so the replacement is refused.
        assert!(
            {
                g.unplace_image(7, 0);
                !g.put(at(7, 10 * MIB))
            },
            "the cap should have refused this"
        );
        assert_eq!(
            g.placements().len(),
            6,
            "the old picture under id=7 should be gone: kitty frees it too"
        );
        assert_ne!(
            g.mutations(),
            before,
            "a placement disappeared and the grid's revision did not move"
        );
    }
}
