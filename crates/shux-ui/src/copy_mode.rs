//! Copy mode — vim-style cursor + selection on one pane, yanking via OSC 52
//! (terminal-driven system clipboard).
//!
//! Activated by `prefix + [` (tmux convention) → `ActionKind::EnterCopyMode`,
//! or by the wheel over a pane with history. Modal copy mode keeps the pane's
//! lines as they were when it began ([`KeptLines`]) and reads nothing else:
//! its text, highlight, cursor, hit-testing, search and yank all go through one
//! [`CopyView`] of them, whatever the program does meanwhile. Cursor and
//! anchor are SOURCE coordinates (column, kept line), so moving the view keeps
//! a selection.
//!
//! A mouse selection outside copy mode is a [`Selection`] over the slice one
//! frame showed.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use shux_core::layout::Rect;
use shux_core::model::PaneId;
use shux_core::theme::{Rgb, Theme};
use shux_vt::{Cell, Row, VirtualTerminal};
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::buffer::{FrameBuffer, RenderAttrs, RenderCell};
use crate::viewport::{PaneViewport, blank_like};

/// A mouse selection, its ends local to the slice it was made over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Selection {
    pub cursor: (u16, u16),
    pub anchor: Option<(u16, u16)>,
}

/// The lines modal copy mode reads, at one size. A clone shares them.
#[derive(Clone)]
pub struct KeptLines {
    vt: Arc<VirtualTerminal>,
    id: u64,
}

impl KeptLines {
    fn new(vt: VirtualTerminal) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            vt: Arc::new(vt),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl std::ops::Deref for KeptLines {
    type Target = VirtualTerminal;

    fn deref(&self) -> &VirtualTerminal {
        &self.vt
    }
}

impl PartialEq for KeptLines {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for KeptLines {}

impl std::fmt::Debug for KeptLines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeptLines({})", self.id)
    }
}

/// The slice of one pane's kept lines that modal copy mode shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyView {
    /// The pane's viewport in the frame copy mode began from, or at the
    /// pane's place and size since.
    pub entry: PaneViewport,
    /// Line (history counted from 0) at the top when it began.
    pub entry_top: usize,
    /// Line at the top now.
    pub top: usize,
    /// First source column shown.
    pub col: usize,
    /// Which [`KeptLines`] the lines are counted in.
    lines: u64,
}

/// Where a pane's presented lines stood when a frame drew it: output since
/// moves its lines further into history, and eviction moves them back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drawn {
    pub history: usize,
    pub evicted: u64,
    reflow: u64,
    /// The screen they were on, as [`VirtualTerminal::presented_screen`].
    pub screen: u64,
}

impl Drawn {
    pub fn of(vt: &VirtualTerminal) -> Self {
        Self {
            history: history_len(vt),
            evicted: vt.presented_evicted(),
            reflow: vt.presented_reflow_generation(),
            screen: vt.presented_screen(),
        }
    }

    /// The line at the top of `entry`, drawn when lines stood here, as `vt`
    /// counts them now. `None` once it is dropped, or `vt` presents another
    /// screen.
    pub fn top_of(&self, entry: &PaneViewport, vt: &VirtualTerminal) -> Option<usize> {
        let gone = vt.presented_evicted().saturating_sub(self.evicted);
        (self.history + entry.row_offset)
            .checked_sub(usize::try_from(gone).ok()?)
            .filter(|_| self.screen == vt.presented_screen())
    }
}

impl CopyView {
    pub fn rect(&self) -> Rect {
        self.entry.rect
    }

    /// Lines shown: as many as the frame it began from showed.
    pub fn rows(&self) -> usize {
        self.entry.shown_rows()
    }

    pub fn cols(&self) -> usize {
        self.entry.shown_cols()
    }

    /// Lines a page moves: the hint bar covers the last row of a slice as
    /// tall as its rect.
    fn readable(&self) -> usize {
        let rows = self.rows();
        if rows >= usize::from(self.entry.rect.height) {
            rows.saturating_sub(1).max(1)
        } else {
            rows.max(1)
        }
    }

    /// Source `(column, line)` of the shown cell at pane-local `(x, y)`,
    /// pinned onto the slice's readable rows.
    pub fn source(&self, (x, y): (u16, u16)) -> (usize, usize) {
        (
            self.col + usize::from(x).min(self.cols().saturating_sub(1)),
            self.top + usize::from(y).min(self.readable() - 1),
        )
    }

    /// Pane-local position of source `(column, line)`, if the slice shows it.
    pub fn local(&self, (col, line): (usize, usize)) -> Option<(u16, u16)> {
        let x = col.checked_sub(self.col).filter(|&x| x < self.cols())?;
        let y = line.checked_sub(self.top).filter(|&y| y < self.rows())?;
        Some((x as u16, y as u16))
    }

    /// The cell drawn at local column `x` of presented `line`: a wide glyph
    /// cut by either edge of the slice is its blank half.
    fn cell<'v>(&self, row: &'v Row, x: usize) -> Option<Cow<'v, Cell>> {
        if x >= self.cols() {
            return None;
        }
        let c = self.col + x;
        let cell = row.get(c)?;
        Some(if x == 0 && c > 0 && cell.is_wide_continuation() {
            Cow::Owned(blank_like(&row[c - 1]))
        } else if x + 1 == self.cols() && cell.width == 2 {
            Cow::Owned(blank_like(cell))
        } else {
            Cow::Borrowed(cell)
        })
    }
}

fn history_len(vt: &VirtualTerminal) -> usize {
    vt.presented_total_lines().saturating_sub(vt.grid().rows())
}

/// The most rows a new width may turn the lines one reader keeps into. A full
/// history in one column would be ten million of them, and hold 760 MB.
pub const MOST_KEPT_ROWS: usize = 1_500_000;

/// One client's modal copy mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyModeState {
    /// The pane it opened on; it ends when focus leaves it.
    pub pane: PaneId,
    /// The pane's lines as they were when it opened.
    pub lines: KeptLines,
    /// What is shown while the pane is too narrow for them: a blank screen of
    /// its size. They stay at the last width they fitted.
    blank: Option<KeptLines>,
    pub view: CopyView,
    /// Source `(column, line)` of the copy cursor, always inside the slice.
    pub cursor: (usize, usize),
    /// Source `(column, line)` the selection started at.
    pub anchor: Option<(usize, usize)>,
    /// Active `/` or `?` prompt while the user is typing a search.
    pub search: Option<SearchState>,
    /// Last accepted search, used by `n` / `N`.
    pub last_search: Option<SearchMatch>,
    /// Tracks the first `g` for the vim-style `gg` top-of-history motion.
    pending_g: bool,
    /// Opened by the wheel rather than `prefix [`: it ends, handing the
    /// keyboard back, once the wheel brings the view back down to where it
    /// began. Starting a search makes it deliberate.
    pub wheel_initiated: bool,
    /// The pane's [`VirtualTerminal::output_revision`] when it opened.
    opened_at: u64,
    /// The pane's program has written since, which this view does not show.
    pub output_below: bool,
    /// Where the view, its beginning and the cursor were last put, as
    /// `(line, column)`: what a resize keeps in place.
    held: [(usize, usize); 3],
}

impl CopyModeState {
    /// Copy mode on `pane` over the slice `entry` showed of `vt` when its
    /// lines stood at `drawn`, its cursor at the slice's top-left. `None`
    /// when `vt` no longer has that grid, screen or line.
    pub fn enter(
        pane: PaneId,
        entry: PaneViewport,
        drawn: Drawn,
        vt: &VirtualTerminal,
    ) -> Option<Self> {
        let grid = vt.grid();
        if (grid.rows(), grid.cols()) != (entry.grid_rows, entry.grid_cols)
            || drawn.reflow != vt.presented_reflow_generation()
        {
            return None;
        }
        let top = drawn.top_of(&entry, vt)?;
        let lines = KeptLines::new(vt.kept());
        let view = CopyView {
            entry,
            entry_top: top,
            top,
            col: entry.col_offset,
            lines: lines.id,
        };
        let cursor = (view.col, view.top);
        Some(Self {
            pane,
            lines,
            blank: None,
            view,
            cursor,
            anchor: None,
            search: None,
            last_search: None,
            pending_g: false,
            wheel_initiated: false,
            opened_at: vt.output_revision(),
            output_below: false,
            held: [(top, 0), (top, 0), (top, view.col)],
        })
    }

    /// Take note of what `vt`, the live pane, has done since this opened.
    pub fn notice_output(&mut self, vt: &VirtualTerminal) {
        self.output_below |= vt.output_revision() != self.opened_at;
    }

    /// Show the kept lines in `rect`, where the pane is now.
    pub fn place(&mut self, rect: Rect) {
        if rect != self.view.entry.rect {
            self.show(rect, self.held);
        }
    }

    /// The same lines and place at the pane's new grid size, read once, off
    /// any lock: rewrapping a long history takes tens of milliseconds. A
    /// selection belongs to the old rows and is dropped. Lines that would take
    /// more than [`MOST_KEPT_ROWS`] there stay as they are, and unseen.
    pub fn resized(mut self, rows: usize, cols: usize) -> Self {
        let Some((vt, held)) = self.lines.kept_at(rows, cols, MOST_KEPT_ROWS, self.held) else {
            self.blank = Some(KeptLines::new(VirtualTerminal::new(rows, cols)));
            return self;
        };
        self.lines = KeptLines::new(vt);
        self.blank = None;
        self.anchor = None;
        self.show(self.view.entry.rect, held);
        self
    }

    /// Whether the pane is too narrow to show the lines.
    pub fn too_narrow(&self) -> bool {
        self.blank.is_some()
    }

    /// The lines a frame draws: a blank screen while the pane is too narrow.
    pub fn shown_lines(&self) -> &KeptLines {
        self.blank.as_ref().unwrap_or(&self.lines)
    }

    /// This as a frame draws it: over [`Self::shown_lines`].
    pub fn shown(mut self) -> Self {
        if let Some(blank) = &self.blank {
            self.lines = blank.clone();
            self.anchor = None;
            self.show(self.view.entry.rect, [(0, 0); 3]);
        }
        self
    }

    /// Show the lines at `held` in `rect`. Where that would leave rows blank
    /// below the last line, show older lines instead, and return to the held
    /// ones once they fill the view.
    fn show(&mut self, rect: Rect, held: [(usize, usize); 3]) {
        let entry = PaneViewport::of(rect, &self.lines, 0);
        let [(top, _), (entry_top, _), (row, col)] = held;
        self.view = CopyView {
            entry,
            entry_top,
            top,
            // Panned as far as the cursor needs, within the lines.
            col: self
                .view
                .col
                .max((col + 1).saturating_sub(entry.shown_cols()))
                .min(col)
                .min(entry.grid_cols.saturating_sub(entry.shown_cols())),
            lines: self.lines.id,
        };
        // Scrolled as far as the cursor needs, too.
        self.view.top = top.max((row + 1).saturating_sub(self.view.readable()));
        self.set_cursor((col, row));
        self.view.top = self.view.top.min(self.max_top());
        // Until the reader moves, the place to come back to is the one held.
        self.held = held;
    }

    /// The last line readable at the bottom, above the hint bar.
    fn max_top(&self) -> usize {
        self.lines
            .presented_total_lines()
            .saturating_sub(self.view.readable())
    }

    /// Whether the view is back down where it began, or at the bottom when a
    /// taller view cannot reach that far.
    pub fn back_at_entry(&self) -> bool {
        self.view.top >= self.view.entry_top.min(self.max_top())
    }

    /// The viewport the frame draws the kept lines with, how many rows further
    /// back into history the view starts, and whether the view is drawn over
    /// it: a slice reaching into history, or past the grid's own columns,
    /// shows lines the grid does not.
    pub fn frame_view(&self) -> (PaneViewport, usize, bool) {
        let view = &self.view;
        let history = history_len(&self.lines);
        let row_offset = view
            .top
            .checked_sub(history)
            .unwrap_or(view.entry.row_offset);
        let back = history + row_offset - view.top;
        let max_col = view
            .entry
            .grid_cols
            .saturating_sub(view.entry.rect.width.into());
        let frame = PaneViewport {
            row_offset,
            col_offset: view.col,
            ..view.entry
        };
        (frame, back, back > 0 || view.col > max_col)
    }

    /// The cursor's position in the slice.
    pub fn cursor_local(&self) -> (u16, u16) {
        self.view.local(self.cursor).unwrap_or((0, 0))
    }

    /// Start a selection at the cursor.
    pub fn select_from_cursor(&mut self) {
        self.anchor = Some(self.cursor);
    }

    /// Put the cursor on source `(column, line)`, pinned onto the slice.
    pub fn set_cursor(&mut self, at: (usize, usize)) {
        self.cursor = at;
        self.keep_cursor_in_view();
    }

    fn keep_cursor_in_view(&mut self) {
        let v = self.view;
        let (col, line) = self.cursor;
        self.cursor = (
            col.clamp(v.col, v.col + v.cols().saturating_sub(1)),
            line.clamp(v.top, v.top + v.readable() - 1),
        );
        self.hold();
    }

    /// Hold on to where the reader has gone.
    fn hold(&mut self) {
        if self.held[0].0 != self.view.top {
            self.held[0] = (self.view.top, 0);
        }
        self.held[2] = (self.cursor.1, self.cursor.0);
    }

    /// Move the view's top to `top`, carrying the cursor with it.
    fn scroll_to(&mut self, top: usize) -> bool {
        let old = self.view.top;
        if top == old {
            return false;
        }
        self.view.top = top;
        self.cursor.1 = (self.cursor.1 + top).saturating_sub(old);
        self.keep_cursor_in_view();
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchState {
    pub direction: SearchDirection,
    pub query: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    Forward,
    Backward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    pub direction: SearchDirection,
    pub query: String,
}

/// What the input handler decided to do with a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyKey {
    /// Cursor / selection updated; redraw needed.
    Updated,
    /// User pressed `y` — caller should extract the selection text
    /// and emit OSC 52, then exit copy mode.
    Yank,
    /// User pressed `q` / `Esc` — caller should exit copy mode.
    Exit,
    /// Search the captured history outside the pane lock.
    Search(SearchMatch),
    /// Key not bound; ignored.
    Ignored,
}

/// Decode raw bytes from a single Input frame and update `state`.
///
/// Only the first byte that maps to a known action is consumed; everything
/// else is dropped. This keeps key-repeat behavior predictable when terminals
/// send escape sequences for arrow keys.
pub fn handle_key_deferred(bytes: &[u8], state: &mut CopyModeState) -> CopyKey {
    if bytes.is_empty() {
        return CopyKey::Ignored;
    }
    if state.search.is_some() {
        return handle_search_key(bytes, state);
    }
    let page = state.view.readable();

    // Arrow keys arrive as the 3-byte sequence ESC [ A/B/C/D. Match
    // the prefix first so users can navigate with arrows AND hjkl.
    if bytes.len() >= 3 && bytes[0] == 0x1b && bytes[1] == b'[' {
        match bytes[2] {
            b'A' => return move_by(state, 0, -1).then_updated(),
            b'B' => return move_by(state, 0, 1).then_updated(),
            b'C' => return move_by(state, 1, 0).then_updated(),
            b'D' => return move_by(state, -1, 0).then_updated(),
            _ => {}
        }
    }
    // PageUp/PageDown arrive as ESC [ 5 ~ / ESC [ 6 ~.
    if bytes.len() >= 4 && bytes[0] == 0x1b && bytes[1] == b'[' && bytes[3] == b'~' {
        match bytes[2] {
            b'5' => return scroll_up(state, page).then_updated(),
            b'6' => return scroll_down(state, page).then_updated(),
            _ => {}
        }
    }

    match bytes[0] {
        b'h' => move_by(state, -1, 0).then_updated(),
        b'j' => move_by(state, 0, 1).then_updated(),
        b'k' => move_by(state, 0, -1).then_updated(),
        b'l' => move_by(state, 1, 0).then_updated(),
        b'/' | b'?' => {
            state.pending_g = false;
            state.wheel_initiated = false;
            let direction = if bytes[0] == b'/' {
                SearchDirection::Forward
            } else {
                SearchDirection::Backward
            };
            state.search = Some(SearchState {
                direction,
                query: String::new(),
            });
            CopyKey::Updated
        }
        b'n' => repeat_search(state, false),
        b'N' => repeat_search(state, true),
        // Ctrl-b / Ctrl-f: full-page up/down. Ctrl-u / Ctrl-d: half-page.
        0x02 => scroll_up(state, page).then_updated(),
        0x06 => scroll_down(state, page).then_updated(),
        0x15 => scroll_up(state, page.div_ceil(2)).then_updated(),
        0x04 => scroll_down(state, page.div_ceil(2)).then_updated(),
        b'g' => {
            if state.pending_g {
                state.pending_g = false;
                state.scroll_to(0);
                state.set_cursor((state.view.col, 0));
                CopyKey::Updated
            } else {
                state.pending_g = true;
                CopyKey::Ignored
            }
        }
        b'G' => {
            state.pending_g = false;
            state.scroll_to(state.max_top());
            let v = state.view;
            state.set_cursor((v.col, v.top + v.readable() - 1));
            CopyKey::Updated
        }
        b'v' => {
            state.pending_g = false;
            match state.anchor {
                Some(_) => state.anchor = None,
                None => state.select_from_cursor(),
            }
            CopyKey::Updated
        }
        b'y' => {
            state.pending_g = false;
            CopyKey::Yank
        }
        b'q' | 0x1b => {
            state.pending_g = false;
            CopyKey::Exit
        }
        _ => {
            state.pending_g = false;
            CopyKey::Ignored
        }
    }
}

fn handle_search_key(bytes: &[u8], state: &mut CopyModeState) -> CopyKey {
    let Some(mut search) = state.search.take() else {
        return CopyKey::Ignored;
    };
    match bytes[0] {
        b'\r' | b'\n' => {
            if search.query.is_empty() {
                return CopyKey::Ignored;
            }
            let search = SearchMatch {
                direction: search.direction,
                query: search.query,
            };
            state.last_search = Some(search.clone());
            CopyKey::Search(search)
        }
        0x1b => CopyKey::Updated,
        0x7f | 0x08 => {
            search.query.pop();
            state.search = Some(search);
            CopyKey::Updated
        }
        byte if byte >= b' ' => {
            let typed = std::str::from_utf8(bytes)
                .ok()
                .filter(|text| !text.chars().any(char::is_control));
            let key = match typed {
                Some(text) if search.query.len() + text.len() <= 4096 => {
                    search.query.push_str(text);
                    CopyKey::Updated
                }
                _ => CopyKey::Ignored,
            };
            state.search = Some(search);
            key
        }
        _ => {
            state.search = Some(search);
            CopyKey::Ignored
        }
    }
}

fn repeat_search(state: &mut CopyModeState, reverse: bool) -> CopyKey {
    let Some(mut last) = state.last_search.clone() else {
        return CopyKey::Ignored;
    };
    last.direction = match (last.direction, reverse) {
        (d, false) => d,
        (SearchDirection::Forward, true) => SearchDirection::Backward,
        (SearchDirection::Backward, true) => SearchDirection::Forward,
    };
    CopyKey::Search(last)
}

/// A match: its presented line and the first and last cells it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    line: usize,
    start: usize,
    end_line: usize,
    end: usize,
}

/// The first match from `cursor` in `lines`, for as long as `keep_searching`.
pub fn find_hit(
    lines: &VirtualTerminal,
    cursor: (usize, usize),
    search: &SearchMatch,
    keep_searching: impl Fn() -> bool,
) -> Option<Hit> {
    let (query, total) = (&search.query, lines.presented_total_lines());
    if query.is_empty() {
        return None;
    }
    let (col, line) = cursor;
    let line = line.min(total - 1);
    let forward = search.direction == SearchDirection::Forward;
    // Every line once from the cursor's, the way the search reads, then
    // back onto the cursor's own: matches are told apart by first column.
    let mut text = String::new();
    let mut owners = Vec::new();
    (0..=total)
        .take_while(|_| keep_searching())
        .find_map(|step| {
            let at = if forward {
                (line + step) % total
            } else {
                (line + total - step % total) % total
            };
            text.clear();
            owners.clear();
            let mut first_len = 0;
            for index in at..total {
                if !keep_searching() {
                    return None;
                }
                let r = lines.presented_row(index)?;
                for (c, cell) in (0..r.len()).map(|c| (c, &r[c])) {
                    if cell.is_wide_continuation() || (r.wrapped && cell.is_wide_gap()) {
                        continue;
                    }
                    cell.push_display_text(&mut text);
                    owners.resize(text.len(), (index, c, cell.width));
                    if index > at && text.len() - first_len >= query.len() - 1 {
                        break;
                    }
                }
                if index == at {
                    first_len = text.len();
                }
                if !r.wrapped || text.len() - first_len >= query.len() - 1 {
                    break;
                }
            }
            let mut found = None;
            let mut from = 0;
            while let Some(offset) = text.get(from..).and_then(|rest| rest.find(query)) {
                let begin = from + offset;
                if begin >= first_len {
                    break;
                }
                let (_, start, _) = owners[begin];
                let (end_line, end, width) = owners[begin + query.len() - 1];
                let eligible = match (forward, step) {
                    (true, 0) => start > col,
                    (true, s) if s == total => start <= col,
                    (false, 0) => start < col,
                    (false, s) if s == total => start >= col,
                    _ => true,
                };
                if eligible {
                    found = Some(Hit {
                        line: at,
                        start,
                        end_line,
                        end: end + usize::from(width == 2),
                    });
                    if forward {
                        break;
                    }
                }
                from = begin + text[begin..].chars().next().map_or(1, char::len_utf8);
            }
            found
        })
}

/// Bring a hit into the slice and put the cursor on its first cell. The view
/// moves only as far as it must: vertically not at all while the hit is
/// readable, else to centre it; across just enough to show it whole, or its
/// first cell when it is wider than the slice.
pub fn reveal(state: &mut CopyModeState, hit: Hit) {
    let v = state.view;
    let readable = v.readable();
    if hit.line < v.top || hit.line >= v.top + readable {
        let top = hit.line.saturating_sub(readable.saturating_sub(1) / 2);
        state.scroll_to(top.min(state.max_top()));
    }
    let cols = v.cols();
    let end = if hit.line == hit.end_line {
        hit.end
    } else {
        hit.start
    };
    if hit.start < v.col || end >= v.col + cols {
        state.view.col = if hit.start < v.col || end - hit.start >= cols {
            hit.start
        } else {
            end + 1 - cols
        };
    }
    state.cursor = (hit.start, hit.line);
    state.hold();
    state.pending_g = false;
}

fn move_by(state: &mut CopyModeState, dx: isize, dy: isize) -> bool {
    state.pending_g = false;
    let old = state.cursor;
    state.cursor = (
        old.0.saturating_add_signed(dx),
        old.1.saturating_add_signed(dy),
    );
    state.keep_cursor_in_view();
    state.cursor != old
}

pub fn scroll_up(state: &mut CopyModeState, lines: usize) -> bool {
    state.pending_g = false;
    state.scroll_to(state.view.top.saturating_sub(lines.max(1)))
}

pub fn scroll_down(state: &mut CopyModeState, lines: usize) -> bool {
    state.pending_g = false;
    let max = state.max_top();
    let top = state.view.top.saturating_add(lines.max(1)).min(max);
    top > state.view.top && state.scroll_to(top)
}

/// The slice a frame showed, so a mouse selection reads what it covered.
fn frame_cell<'v>(
    view: &PaneViewport,
    vt: &'v VirtualTerminal,
    x: u16,
    y: u16,
) -> Option<Cow<'v, Cell>> {
    let (x, y) = (usize::from(x), usize::from(y));
    let (row, col) = (view.row_offset + y, view.col_offset + x);
    let on_grid = row < vt.grid().rows() && col < vt.grid().cols();
    (on_grid && y < view.shown_rows() && x < view.shown_cols())
        .then(|| view.shown_cell(vt.grid().visible_row(row), col))
}

trait BoolExt {
    fn then_updated(self) -> CopyKey;
}
impl BoolExt for bool {
    fn then_updated(self) -> CopyKey {
        if self {
            CopyKey::Updated
        } else {
            CopyKey::Ignored
        }
    }
}

/// The text modal copy mode's selection covers: inclusive at both ends, the
/// cursor's cell alone with no anchor. Every line reads the columns the view
/// shows, as drawn, widened to both ends when a pan has left one outside it.
/// `None` for more than `max_bytes`.
pub fn extract_selection(state: &CopyModeState, max_bytes: usize) -> Option<String> {
    // With a page cache of its own, so a long read leaves the renderer's alone.
    let (v, lines) = (&state.view, state.lines.kept());
    let ends = ordered(state.anchor.unwrap_or(state.cursor), state.cursor);
    let ((a, _), (b, _)) = ends;
    let (first, last) = (
        v.col.min(a).min(b),
        (v.col + v.cols().saturating_sub(1)).max(a).max(b),
    );
    let ((_, start), (_, end)) = ends;
    let mut out = String::new();
    for line in start..=end {
        let row = lines.presented_row(line);
        let Some(row) = row.filter(|r| first < r.len()) else {
            continue;
        };
        let join = row.wrapped && first == 0 && last >= row.len() - 1;
        if let Some((lo, hi)) = span(ends, line, first, last) {
            for col in lo..=hi.min(row.len() - 1) {
                let cell = &row[col];
                if join && cell.is_wide_gap() {
                    continue;
                }
                if col == first && col > 0 && cell.is_wide_continuation()
                    || col == last && cell.width == 2
                {
                    out.push(' ');
                } else if !cell.is_wide_continuation() {
                    cell.push_display_text(&mut out);
                }
            }
        }
        if line != end && !join {
            out.truncate(out.trim_end_matches(' ').len());
            out.push('\n');
        }
        if out.len() > max_bytes && out.trim_end_matches(' ').len() > max_bytes {
            return None;
        }
    }
    out.truncate(out.trim_end_matches(' ').len());
    Some(out)
}

/// A selection's ends, as `(column, line)`, in reading order.
type Ends = ((usize, usize), (usize, usize));

fn ordered(anchor: (usize, usize), cursor: (usize, usize)) -> Ends {
    if (anchor.1, anchor.0) <= (cursor.1, cursor.0) {
        (anchor, cursor)
    } else {
        (cursor, anchor)
    }
}

/// The columns of `line` a selection covers, within `first..=last`.
fn span(
    ((start_col, start), (end_col, end)): Ends,
    line: usize,
    first: usize,
    last: usize,
) -> Option<(usize, usize)> {
    if line < start || line > end {
        return None;
    }
    let lo = if line == start {
        start_col.max(first)
    } else {
        first
    };
    let hi = if line == end { end_col.min(last) } else { last };
    (lo <= hi).then_some((lo, hi))
}

/// [`span`] in modal copy mode's view, as columns local to it.
fn modal_span(v: &CopyView, ends: Ends, line: usize) -> Option<(usize, usize)> {
    let (lo, hi) = span(ends, line, v.col, v.col + v.cols().saturating_sub(1))?;
    Some((lo - v.col, hi - v.col))
}

/// The text a selection covers: each line's span of cells, read through
/// `cell`, trailing blanks trimmed. A line with no cell at column `first`
/// is skipped.
fn read<'v>(
    ends: Ends,
    first: usize,
    span: impl Fn(usize) -> Option<(usize, usize)>,
    cell: impl Fn(usize, usize) -> Option<Cow<'v, Cell>>,
) -> String {
    let mut out = String::new();
    let ((_, start), (_, end)) = ends;
    for line in start..=end {
        if cell(first, line).is_none() {
            continue;
        }
        for x in span(line).into_iter().flat_map(|(lo, hi)| lo..=hi) {
            let Some(cell) = cell(x, line) else {
                break;
            };
            if !cell.is_wide_continuation() {
                cell.push_display_text(&mut out);
            }
        }
        if line != end {
            out.truncate(out.trim_end_matches(' ').len());
            out.push('\n');
        }
    }
    out.trim_end_matches(' ').to_string()
}

fn frame_ends(selection: &Selection) -> Ends {
    let local = |(x, y): (u16, u16)| (usize::from(x), usize::from(y));
    ordered(
        local(selection.anchor.unwrap_or(selection.cursor)),
        local(selection.cursor),
    )
}

/// [`extract_selection`] for a mouse selection made over `view`: the cells
/// that frame drew, cut glyphs at its edges blank as drawn.
pub fn extract_frame_selection(
    vt: &VirtualTerminal,
    selection: &Selection,
    view: &PaneViewport,
) -> String {
    let last = view.shown_cols().saturating_sub(1);
    let cell =
        |x: usize, y: usize| frame_cell(view, vt, u16::try_from(x).ok()?, u16::try_from(y).ok()?);
    let ends = frame_ends(selection);
    read(ends, 0, |row| span(ends, row, 0, last), cell)
}

/// A mouse selection's `(row, first, last)` runs in the cells `view` showed.
fn frame_runs(selection: &Selection, view: &PaneViewport) -> Vec<(u16, u16, u16)> {
    let (ends, last) = (frame_ends(selection), view.shown_cols().saturating_sub(1));
    (0..view.shown_rows())
        .filter_map(|row| {
            span(ends, row, 0, last).map(|(lo, hi)| (row as u16, lo as u16, hi as u16))
        })
        .collect()
}

/// The label on the view's last row: the keys, and at its right end what the
/// reader cannot tell from the lines. Whole hints go, the first ones first,
/// until both fit in `width` columns.
fn label(state: &CopyModeState, width: usize) -> (String, String) {
    if let Some(search) = &state.search {
        let key = match search.direction {
            SearchDirection::Forward => '/',
            SearchDirection::Backward => '?',
        };
        return (format!(" {key}{}", search.query), String::new());
    }
    let oldest = state.view.top == 0 && history_len(&state.lines) > 0;
    let right = match (oldest, state.output_below) {
        (true, true) if width >= 48 => "no older lines  new output below",
        (true, _) => "no older lines",
        (false, true) => "new output below",
        (false, false) => "",
    };
    let keys: &[&str] = if state.anchor.is_some() {
        &["hjkl move", "/ ? search", "n/N next", "y yank", "q exit"]
    } else {
        &[
            "hjkl move",
            "PgUp/PgDn scroll",
            "/ ? search",
            "v select",
            "y yank",
            "q exit",
        ]
    };
    let beside = |right: &str| {
        let gap = if right.is_empty() { 1 } else { 3 };
        (0..keys.len())
            .map(|first| format!(" COPY  {}", keys[first..].join("  ")))
            .chain([" COPY".into()])
            .find(|left| left.len() + gap + right.len() <= width)
    };
    match beside(right) {
        Some(left) => (left, right.into()),
        None if right.len() <= width => (String::new(), right.into()),
        None => (beside("").unwrap_or_default(), String::new()),
    }
}

/// Compose the copy slice, including lines in history.
pub fn compose_copy_view(buf: &mut FrameBuffer, state: &CopyModeState) {
    let vt = &state.lines;
    let view = &state.view;
    let rect = view.rect();
    let defaults = vt.default_colors();
    for y in 0..view.rows() {
        let row = vt.presented_row(view.top + y);
        for x in 0..view.cols() {
            let cell = row
                .as_deref()
                .and_then(|row| view.cell(row, x))
                .map_or_else(RenderCell::default, |cell| {
                    RenderCell::from_vt_cell_with_defaults(&cell, defaults)
                });
            buf.set_cell(rect.x + x as u16, rect.y + y as u16, cell);
        }
    }
}

pub fn compose_copy_overlay(
    buf: &mut FrameBuffer,
    state: &CopyModeState,
    theme: &Theme,
    compact_hint: bool,
) {
    let view = &state.view;
    let pane = view.rect();
    if pane.width < 2 || pane.height < 2 {
        return;
    }
    let selection = accent_tile(theme, true);
    if let Some(anchor) = state.anchor {
        let ends = ordered(anchor, state.cursor);
        for y in 0..view.rows() {
            if let Some((lo, hi)) = modal_span(view, ends, view.top + y) {
                highlight(buf, pane, y as u16, lo as u16, hi as u16, &selection);
            }
        }
    }
    let (left, right) = label(state, pane.width.into());
    let row = pane.y + pane.height - 1;
    let mut width = pane.width;
    let mut at = usize::from(width).saturating_sub(right.len() + 1);
    if compact_hint {
        let cells = crate::chrome::text_cells(&left);
        at = cells.iter().map(|(_, columns)| usize::from(*columns)).sum();
        if !left.is_empty() && !right.is_empty() {
            at += 2;
        }
        width = (at + right.len()).min(usize::from(width)) as u16;
        buf.paint_row(
            pane.x + width,
            row,
            pane.width - width,
            "",
            &RenderCell::default(),
        );
    }
    buf.paint_row(pane.x, row, width, &left, &accent_tile(theme, false));
    let at = at.min(width.into()) as u16;
    if !right.is_empty() {
        let notice = accent_tile(theme, true);
        buf.paint_row(pane.x + at, row, width - at, &right, &notice);
    }

    if !state.too_narrow() {
        let (x, y) = state.cursor_local();
        let cursor = tile_style(theme.status_bg, theme.status_fg, false);
        highlight(buf, pane, y, x, x, &cursor);
    }
}

pub fn compose_selection_overlay(
    buf: &mut FrameBuffer,
    view: &PaneViewport,
    selection: &Selection,
    theme: &Theme,
) {
    let style = accent_tile(theme, true);
    for (row, lo, hi) in frame_runs(selection, view) {
        highlight(buf, view.rect, row, lo, hi, &style);
    }
}

/// Action chosen from the inline copy context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyMenuAction {
    Copy,
    Clear,
}

pub const COPY_MENU_WIDTH: u16 = 10;
pub const COPY_MENU_HEIGHT: u16 = 2;

pub fn copy_menu_origin(col: u16, row: u16, screen_cols: u16, screen_rows: u16) -> (u16, u16) {
    let max_col = screen_cols.saturating_sub(COPY_MENU_WIDTH);
    let max_row = screen_rows.saturating_sub(COPY_MENU_HEIGHT);
    (col.min(max_col), row.min(max_row))
}

pub fn copy_menu_action_at(
    menu_col: u16,
    menu_row: u16,
    click_col: u16,
    click_row: u16,
) -> Option<CopyMenuAction> {
    if click_col < menu_col || click_col >= menu_col.saturating_add(COPY_MENU_WIDTH) {
        return None;
    }
    match click_row.checked_sub(menu_row)? {
        0 => Some(CopyMenuAction::Copy),
        1 => Some(CopyMenuAction::Clear),
        _ => None,
    }
}

pub fn compose_copy_menu(buf: &mut FrameBuffer, col: u16, row: u16, theme: &Theme) {
    let (x, y) = copy_menu_origin(col, row, buf.width(), buf.height());
    let clear = tile_style(theme.status_fg, theme.status_bg, false);
    for (offset, (label, style)) in [(" Copy", accent_tile(theme, false)), (" Clear", clear)]
        .iter()
        .enumerate()
    {
        buf.paint_row(x, y + offset as u16, COPY_MENU_WIDTH, label, style);
    }
}

/// Text on the accent colour: whichever of the bar's two colours stands out
/// more, as a theme may pair a bright accent with a light bar.
fn accent_tile(theme: &Theme, bold: bool) -> RenderCell {
    // Contrast is a ratio of luminances (WCAG), not a difference of RGB sums.
    let light = |c: Rgb| {
        let part = |v: u8| (f64::from(v) / 255.0).powf(2.2);
        0.2126 * part(c.r) + 0.7152 * part(c.g) + 0.0722 * part(c.b) + 0.05
    };
    let accent = light(theme.status_accent);
    let contrast = |c: Rgb| {
        let text = light(c);
        (text / accent).max(accent / text)
    };
    let text = if contrast(theme.status_fg) > contrast(theme.status_bg) {
        theme.status_fg
    } else {
        theme.status_bg
    };
    tile_style(text, theme.status_accent, bold)
}

pub(crate) fn tile_style(fg: Rgb, bg: Rgb, bold: bool) -> RenderCell {
    let color = |Rgb { r, g, b }| crossterm::style::Color::Rgb { r, g, b };
    RenderCell::styled(
        ' ',
        Some(color(fg)),
        Some(color(bg)),
        RenderAttrs {
            bold,
            ..Default::default()
        },
    )
}

/// Recolor the cells the composed view actually shows. Extend the edges to
/// include both halves of a selected wide glyph.
fn highlight(buf: &mut FrameBuffer, pane: Rect, row: u16, lo: u16, hi: u16, style: &RenderCell) {
    let y = pane.y + row;
    let mut x = pane.x + lo;
    let mut end = pane.x + hi;
    if x > pane.x && buf.cell(x, y).is_some_and(|cell| cell.wide_continuation) {
        x -= 1;
    }
    if end + 1 < pane.x + pane.width
        && buf
            .cell(end + 1, y)
            .is_some_and(|cell| cell.wide_continuation)
    {
        end += 1;
    }
    let mut conceal_tail = false;
    for x in x..=end {
        let Some(cell) = buf.cell_mut(x, y) else {
            break;
        };
        let conceal = cell.attrs.hidden || (cell.wide_continuation && conceal_tail);
        conceal_tail = cell.attrs.hidden;
        cell.fg = style.fg;
        cell.bg = style.bg;
        cell.attrs = style.attrs;
        if conceal {
            cell.ch = ' ';
            cell.extended = None;
            cell.wide_continuation = false;
        }
    }
}

/// Build the OSC 52 clipboard write sequence for `text`. Most modern
/// terminals (iTerm2, Kitty, WezTerm, Alacritty, foot, recent xterm)
/// honor this and copy the bytes into the system clipboard without
/// any side-channel auth. `c;` selects the system clipboard.
pub fn osc52_copy(text: &str) -> Vec<u8> {
    let encoded = BASE64.encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x07").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use shux_vt::{CellFlags, Color};

    fn vt_with(rows: u16, cols: u16, payload: &str) -> VirtualTerminal {
        let mut vt = VirtualTerminal::new(rows as usize, cols as usize);
        vt.process(payload.as_bytes());
        vt
    }

    fn vt_with_lines(rows: u16, cols: u16, count: usize) -> VirtualTerminal {
        let mut vt = VirtualTerminal::new(rows as usize, cols as usize);
        for i in 0..count {
            vt.process(format!("line-{i:02}\r\n").as_bytes());
        }
        vt
    }

    /// Copy mode over `vt` as a frame drawing it in `rect` shows it.
    fn modal(vt: &VirtualTerminal, rect: Rect) -> CopyModeState {
        let pane = PaneId::from_uuid(uuid::Uuid::from_u128(1));
        CopyModeState::enter(pane, PaneViewport::of(rect, vt, 0), Drawn::of(vt), vt)
            .expect("copy mode")
    }

    fn whole(vt: &VirtualTerminal) -> CopyModeState {
        let (rows, cols) = (vt.grid().rows() as u16, vt.grid().cols() as u16);
        modal(vt, Rect::new(0, 0, cols, rows))
    }

    /// A key as the attach loop handles it, its search run to the end.
    fn handle_key(bytes: &[u8], s: &mut CopyModeState) -> CopyKey {
        let key = handle_key_deferred(bytes, s);
        let CopyKey::Search(search) = &key else {
            return key;
        };
        match find_hit(&s.lines, s.cursor, search, || true) {
            Some(hit) => {
                reveal(s, hit);
                CopyKey::Updated
            }
            None => CopyKey::Ignored,
        }
    }

    fn selected(s: &CopyModeState) -> String {
        extract_selection(s, usize::MAX).expect("no limit")
    }

    /// The cursor at local `(x, y)`, the anchor at local `anchor`.
    fn select(s: &mut CopyModeState, anchor: Option<(u16, u16)>, cursor: (u16, u16)) {
        s.anchor = anchor.map(|a| s.view.source(a));
        s.set_cursor(s.view.source(cursor));
    }

    fn encode(buf: &FrameBuffer) -> Vec<u8> {
        let mut out = Vec::new();
        crate::RenderBackend::new(&mut out)
            .render_diff(&buf.diff())
            .expect("compose bytes");
        out
    }

    fn selection_frame(
        cols: u16,
        rows: u16,
        vt: &VirtualTerminal,
        view: &PaneViewport,
        selection: &Selection,
    ) -> FrameBuffer {
        let mut frame = FrameBuffer::new(cols, rows);
        for y in 0..view.shown_rows() as u16 {
            for x in 0..view.shown_cols() as u16 {
                if let Some(cell) = frame_cell(view, vt, x, y) {
                    frame.set_cell(
                        view.rect.x + x,
                        view.rect.y + y,
                        RenderCell::from(cell.as_ref()),
                    );
                }
            }
        }
        compose_selection_overlay(&mut frame, view, selection, &Theme::DEFAULT);
        frame
    }

    #[test]
    fn handle_key_hjkl_clamps_to_pane() {
        let vt = vt_with(5, 10, "");
        let mut s = whole(&vt);
        assert_eq!(handle_key(b"h", &mut s), CopyKey::Ignored);
        assert_eq!(handle_key(b"k", &mut s), CopyKey::Ignored);
        assert_eq!(s.cursor_local(), (0, 0));
        assert_eq!(handle_key(b"j", &mut s), CopyKey::Updated);
        assert_eq!(handle_key(b"l", &mut s), CopyKey::Updated);
        assert_eq!(s.cursor_local(), (1, 1));
        for _ in 0..20 {
            handle_key(b"l", &mut s);
            handle_key(b"j", &mut s);
        }
        // The last row is under the hint bar: never drawn, never reachable.
        assert_eq!(s.cursor_local(), (9, 3), "the cursor left what is readable");
    }

    #[test]
    fn handle_key_arrow_keys_work() {
        let vt = vt_with(5, 10, "");
        let mut s = whole(&vt);
        assert_eq!(handle_key(b"\x1b[B", &mut s), CopyKey::Updated);
        assert_eq!(handle_key(b"\x1b[C", &mut s), CopyKey::Updated);
        assert_eq!(s.cursor_local(), (1, 1));
        handle_key(b"\x1b[A", &mut s);
        handle_key(b"\x1b[D", &mut s);
        assert_eq!(s.cursor_local(), (0, 0));
    }

    #[test]
    fn handle_key_v_toggles_anchor() {
        let vt = vt_with(5, 10, "");
        let mut s = whole(&vt);
        select(&mut s, None, (3, 2));
        handle_key(b"v", &mut s);
        assert_eq!(s.anchor, Some((3, 2)));
        handle_key(b"v", &mut s);
        assert_eq!(s.anchor, None);
    }

    #[test]
    fn handle_key_y_returns_yank() {
        let vt = vt_with(5, 10, "");
        assert_eq!(handle_key(b"y", &mut whole(&vt)), CopyKey::Yank);
    }

    #[test]
    fn handle_key_q_and_esc_exit() {
        let vt = vt_with(5, 10, "");
        let mut s = whole(&vt);
        assert_eq!(handle_key(b"q", &mut s), CopyKey::Exit);
        assert_eq!(handle_key(b"\x1b", &mut s), CopyKey::Exit);
    }

    #[test]
    fn page_keys_adjust_scroll_offset() {
        // A page is the READABLE height: the bottom row of the rect carries
        // the hint bar, so five rows show four lines.
        let vt = vt_with_lines(5, 10, 20);
        let mut s = whole(&vt);
        let top = s.view.top;
        assert_eq!(handle_key(b"\x1b[5~", &mut s), CopyKey::Updated);
        assert_eq!(s.view.top, top - 4);
        assert_eq!(handle_key(b"\x1b[6~", &mut s), CopyKey::Updated);
        assert_eq!(s.view.top, top);
    }

    /// Paging must TILE the lines a person can read: none skipped between
    /// pages, none shown twice. The hint bar covers a full-height slice's last
    /// row, so a page is one line fewer than the rect.
    #[test]
    fn paging_tiles_the_readable_lines_without_skipping_any() {
        for pane_rows in [3u16, 5, 12, 24, 30] {
            let vt = vt_with_lines(pane_rows, 40, 400);
            let readable = pane_rows as usize - 1;
            let mut s = whole(&vt);
            let mut seen: Vec<usize> = Vec::new();
            for _ in 0..6 {
                seen.extend(s.view.top..s.view.top + readable);
                if handle_key(b"\x1b[5~", &mut s) != CopyKey::Updated {
                    break;
                }
            }
            seen.sort_unstable();
            seen.dedup();
            let (lo, hi) = (seen[0], *seen.last().expect("lines"));
            assert_eq!(seen.len(), hi - lo + 1, "{pane_rows} rows skipped lines");
            assert_eq!(
                seen.len(),
                6 * readable,
                "{pane_rows} rows overlapped pages"
            );
        }
    }

    #[test]
    fn gg_and_g_jump_between_history_edges() {
        let vt = vt_with_lines(5, 10, 20);
        let mut s = whole(&vt);
        assert_eq!(handle_key(b"g", &mut s), CopyKey::Ignored);
        assert_eq!(handle_key(b"g", &mut s), CopyKey::Updated);
        assert_eq!((s.view.top, s.cursor), (0, (0, 0)));
        assert_eq!(handle_key(b"G", &mut s), CopyKey::Updated);
        // Four rows readable: the last line sits just above the hint bar.
        assert_eq!(s.view.top, vt.presented_total_lines() - 4);
        assert_eq!(
            s.cursor_local(),
            (0, 3),
            "G put the cursor under the hint bar"
        );
    }

    #[test]
    fn slash_search_focuses_scrollback_match() {
        let vt = vt_with_lines(5, 20, 20);
        let mut s = whole(&vt);
        for key in ["/", "l", "i", "n", "e", "-", "0", "7", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        assert!(s.view.top < s.view.entry_top, "{:?}", s.view);
        assert_eq!(selected(&s), "l");
        assert_eq!(
            vt.presented_row(s.cursor.1).map(|r| r[5].ch),
            Some('0'),
            "the cursor is not on line-07"
        );
        assert_eq!(
            s.last_search,
            Some(SearchMatch {
                direction: SearchDirection::Forward,
                query: "line-07".to_string()
            })
        );
    }

    #[test]
    fn repeat_search_moves_to_next_and_previous_match() {
        let vt = vt_with(5, 20, "apple\r\nbanana\r\napple\r\nbanana");
        let mut s = whole(&vt);
        for key in ["/", "a", "p", "p", "l", "e", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        let first = s.cursor;
        assert_eq!(handle_key(b"n", &mut s), CopyKey::Updated);
        assert_ne!(s.cursor, first);
        assert_eq!(handle_key(b"N", &mut s), CopyKey::Updated);
        assert_eq!(s.cursor, first);
    }

    #[test]
    fn search_and_yank_join_a_soft_wrap_across_history_pages() {
        let mut vt = VirtualTerminal::new(6, 20);
        for _ in 0..63 {
            vt.process(b"build step\r\n");
        }
        vt.process(b"0123456789abcdefMAGIC\r\n");
        for _ in 0..160 {
            vt.process(b"later step\r\n");
        }
        for page in vt.history_compression(usize::MAX) {
            page.run();
        }
        let search = SearchMatch {
            direction: SearchDirection::Backward,
            query: "MAGIC".into(),
        };
        let mut state = whole(&vt);
        let hit = find_hit(&vt, state.cursor, &search, || true).expect("cross-page search hit");
        assert_eq!(
            hit,
            Hit {
                line: 63,
                start: 16,
                end_line: 64,
                end: 0
            }
        );
        reveal(&mut state, hit);
        assert_eq!(state.cursor, (16, 63));
        state.anchor = Some(state.cursor);
        state.cursor = (0, 64);
        assert_eq!(extract_selection(&state, 5).as_deref(), Some("MAGIC"));
        assert_eq!(extract_selection(&state, 4), None);
    }

    /// A search that pans the slice keeps the selection's source anchor: the
    /// yank still starts where `v` was pressed.
    #[test]
    fn a_pan_keeps_the_selection_it_started_with() {
        let vt = vt_with(3, 60, "abc\x1b[1;50Hzz\x1b[1;1H");
        let mut s = modal(&vt, Rect::new(0, 0, 20, 3));
        handle_key(b"v", &mut s);
        let anchor = s.anchor;
        for key in ["/", "z", "z", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        assert_eq!(s.view.col, 49 + 2 - 20, "panned past what it had to");
        assert_eq!(s.anchor, anchor, "the pan moved the anchor");
        assert_eq!(s.cursor, (49, 0));
    }

    fn yank(payload: &str, anchor: Option<(u16, u16)>, cursor: (u16, u16)) -> String {
        let vt = vt_with(5, 20, payload);
        let mut s = whole(&vt);
        select(&mut s, anchor, cursor);
        selected(&s)
    }

    #[test]
    fn extract_selection_single_line() {
        assert_eq!(yank("hello world", Some((6, 0)), (10, 0)), "world");
    }

    #[test]
    fn extract_selection_no_anchor_returns_single_cell() {
        assert_eq!(yank("hello world", None, (0, 0)), "h");
    }

    #[test]
    fn extract_selection_multi_line() {
        assert_eq!(
            yank("first\r\nsecond", Some((0, 0)), (5, 1)),
            "first\nsecond"
        );
    }

    #[test]
    fn extract_selection_handles_reversed_endpoints() {
        assert_eq!(yank("hello world", Some((10, 0)), (6, 0)), "world");
    }

    /// `copy` once its pane fills a `cols`x`rows` screen.
    fn at_size(copy: CopyModeState, rows: u16, cols: u16) -> CopyModeState {
        let mut copy = copy.resized(rows.into(), cols.into());
        copy.place(Rect::new(0, 0, cols, rows));
        copy
    }

    /// Copy mode scrolled to the top of history.
    fn at_top(vt: &VirtualTerminal) -> CopyModeState {
        let mut s = whole(vt);
        handle_key(b"g", &mut s);
        handle_key(b"g", &mut s);
        s
    }

    #[test]
    fn extract_selection_reads_scrolled_history_view() {
        let vt = vt_with_lines(3, 20, 8);
        let mut s = at_top(&vt);
        select(&mut s, Some((0, 0)), (6, 0));
        assert_eq!(selected(&s), "line-00");
    }

    #[test]
    fn render_copy_view_draws_scrolled_history() {
        let vt = vt_with_lines(3, 20, 8);
        let s = at_top(&vt);
        let (_, _, over) = s.frame_view();
        assert!(over, "history is not the grid's to draw");
        let mut buf = FrameBuffer::new(20, 3);
        compose_copy_view(&mut buf, &s);
        let top: String = (0..7).map(|x| buf.cell(x, 0).unwrap().ch).collect();
        assert_eq!(top, "line-00");
    }

    #[test]
    fn a_held_history_row_follows_every_width_change() {
        let mut vt = VirtualTerminal::new(5, 36);
        for line in 0..12 {
            vt.process(format!("line {line}: wrapped wide text before the anchor\r\n").as_bytes());
        }
        vt.process(b"ANCHOR\r\n");
        for _ in 0..12 {
            vt.process(b"after the anchor\r\n");
        }
        let mut copy = whole(&vt);
        let anchor = |copy: &CopyModeState| {
            (0..copy.lines.presented_total_lines())
                .find(|&row| copy.lines.presented_row(row).unwrap()[0].ch == 'A')
                .unwrap()
        };
        assert!(copy.scroll_to(anchor(&copy)));
        for (rows, cols) in (18..28).map(|cols| (7, cols)).chain([(4, 28)]) {
            copy = at_size(copy, rows, cols);
            assert_eq!(copy.view.top, anchor(&copy), "{cols}x{rows}");
        }
    }

    #[test]
    fn a_held_continuation_returns_after_unwrapping() {
        let mut vt = VirtualTerminal::new(5, 10);
        vt.process(b"1234567890ANCHOR\r\n");
        for _ in 0..12 {
            vt.process(b"later\r\n");
        }
        let mut copy = whole(&vt);
        assert!(copy.scroll_to(1));
        let first = |copy: &CopyModeState| copy.lines.presented_row(copy.view.top).unwrap()[0].ch;
        assert_eq!(first(&copy), 'A');

        copy = at_size(copy, 5, 20);
        assert_eq!(copy.cursor, (10, 0));

        copy = at_size(copy, 5, 10);
        assert_eq!(copy.cursor, (0, 1));
        assert_eq!(first(&copy), 'A');
    }

    /// A view the wheel opened ends once it is back where it began: at the
    /// bottom of a taller window, but not there once the window shrinks back.
    #[test]
    fn growing_and_shrinking_keeps_where_the_view_began() {
        let vt = vt_with_lines(5, 20, 40);
        let mut copy = whole(&vt);
        assert!(scroll_up(&mut copy, 3));
        copy = at_size(copy, 15, 20);
        assert!(copy.back_at_entry(), "nothing below to scroll to");
        assert!(scroll_up(&mut copy, 3));
        assert!(!copy.back_at_entry());
        copy = at_size(copy, 5, 20);
        assert!(scroll_down(&mut copy, 3));
        assert!(!copy.back_at_entry(), "{:?}", copy.view);
        while scroll_down(&mut copy, 3) {}
        assert!(copy.back_at_entry());
    }

    /// A client that shows part of a wider pane keeps the cursor on its
    /// character through a new width, and pans to show it.
    #[test]
    fn a_new_width_pans_to_the_cursor() {
        let mut vt = VirtualTerminal::new(5, 20);
        vt.process(b"0123456789abcdefghijKLMNOP");
        vt.process(b"\x1b[1;1H");
        let rect = Rect::new(0, 0, 10, 5);
        let mut copy = modal(&vt, rect);
        copy.set_cursor((2, 1));
        assert_eq!(selected(&copy), "M");
        copy = copy.resized(5, 40);
        assert_eq!((selected(&copy), copy.cursor), ("M".into(), (22, 0)));
        assert!(copy.view.local(copy.cursor).is_some(), "{:?}", copy.view);
    }

    /// A pane that gets shorter keeps the cursor on its line, and shows the
    /// same rows again once it is as tall as before.
    #[test]
    fn a_shorter_pane_scrolls_to_the_cursor() {
        let vt = vt_with_lines(10, 20, 40);
        let mut copy = at_top(&vt);
        copy.set_cursor((6, 8));
        assert_eq!(selected(&copy), "8");
        copy = at_size(copy, 5, 20);
        assert_eq!((selected(&copy), copy.cursor), ("8".into(), (6, 8)));
        assert_eq!(copy.view.top, 5, "further than it had to");
        copy = at_size(copy, 10, 20);
        assert_eq!((copy.view.top, copy.cursor), (0, (6, 8)));
    }

    /// Output a synchronized redraw hides is news once a resize shows it.
    #[test]
    fn a_resize_that_shows_hidden_output_says_so() {
        let mut vt = vt_with_lines(5, 20, 40);
        let mut copy = whole(&vt);
        vt.resize(5, 21);
        copy.notice_output(&vt);
        assert!(!copy.output_below, "a resize alone is no output");
        for hidden in ["\x1b[?2026hNEW", "\x1b[?2026h\x1b]11;#102030\x07"] {
            let (mut vt, mut copy) = (vt_with_lines(5, 20, 40), copy.clone());
            copy.opened_at = vt.output_revision();
            vt.process(hidden.as_bytes());
            copy.notice_output(&vt);
            assert!(!copy.output_below, "nothing new is shown yet");
            vt.resize(5, 21);
            copy.notice_output(&vt);
            assert!(copy.output_below, "{hidden:?}");
        }
    }

    /// Narrowing a history that is full loses none of the lines being read,
    /// and widening again shows them as they were.
    #[test]
    fn narrowing_a_full_history_keeps_its_oldest_lines() {
        let config = shux_vt::GridConfig {
            max_scrollback: 20,
            ..Default::default()
        };
        let mut vt = VirtualTerminal::with_config(5, 20, config);
        for i in 0..60 {
            vt.process(format!("{i:02} a line of 20 col").as_bytes());
            vt.process(b"\r\n");
        }
        let mut copy = at_top(&vt);
        let text = |copy: &CopyModeState| {
            let row = copy.lines.presented_row(copy.view.top).unwrap();
            (0..2).map(|c| row[c].ch).collect::<String>()
        };
        let oldest = text(&copy);
        for cols in [7, 40, 20] {
            copy = at_size(copy, 5, cols);
            assert_eq!((copy.view.top, text(&copy)), (0, oldest.clone()), "{cols}");
        }
    }

    /// A grid taller than its rect, content and cursor at the top: the frame
    /// shows the top rows, and copy mode reads the rows it shows.
    #[test]
    fn extract_selection_reads_shown_rows_when_grid_exceeds_viewport() {
        let mut vt = VirtualTerminal::new(60, 40);
        vt.process(b"TOPLINE-UNIQUE\r\n");
        let mut s = modal(&vt, Rect::new(0, 0, 40, 20));
        select(&mut s, Some((0, 0)), (13, 0));
        assert_eq!(selected(&s), "TOPLINE-UNIQUE");
    }

    /// A grid that fits its rect opens copy mode on the live rows, below all
    /// of its history, drawn as the frame draws them.
    #[test]
    fn effective_total_lines_is_unchanged_when_grid_fits() {
        let mut vt = VirtualTerminal::new(24, 80);
        for _ in 0..50 {
            vt.process(b"line\r\n");
        }
        let s = whole(&vt);
        assert_eq!(s.view.top, vt.presented_total_lines() - 24);
        let live = PaneViewport::of(s.view.rect(), &vt, 0);
        assert_eq!(s.frame_view(), (live, 0, false));
    }

    /// The view opens where the frame showed the pane, on both axes, and the
    /// frame keeps drawing it there while the application moves its cursor.
    #[test]
    fn copy_view_render_matches_frame_for_oversized_pane() {
        let mut vt = VirtualTerminal::new(20, 60);
        for r in 0..20 {
            vt.process(format!("\x1b[{};1H{r:02}{}", r + 1, "x".repeat(50)).as_bytes());
        }
        vt.process(b"\x1b[15;45H");
        let rect = Rect::new(2, 1, 30, 10);
        let entry = PaneViewport::of(rect, &vt, 0);
        assert_eq!((entry.row_offset, entry.col_offset), (5, 15));
        let s = modal(&vt, rect);
        vt.process(b"\x1b[1;1H");
        assert_eq!(s.frame_view(), (entry, 0, false));
    }

    #[test]
    fn osc52_emits_well_formed_sequence() {
        let bytes = osc52_copy("hi");
        assert_eq!(&bytes[..6], b"\x1b]52;c");
        assert_eq!(*bytes.last().unwrap(), 0x07);
        let payload = std::str::from_utf8(&bytes[7..bytes.len() - 1]).unwrap();
        assert_eq!(BASE64.decode(payload).unwrap(), b"hi");
    }

    #[test]
    fn render_overlay_emits_cursor_position() {
        let vt = VirtualTerminal::new(10, 20);
        let mut s = modal(&vt, Rect::new(2, 3, 20, 10));
        select(&mut s, None, (4, 2));
        let mut buf = FrameBuffer::new(22, 13);
        compose_copy_overlay(&mut buf, &s, &Theme::DEFAULT, false);
        let cursor = buf.cell(6, 5).expect("cursor");
        assert_eq!(
            cursor.bg,
            tile_style(Theme::DEFAULT.status_bg, Theme::DEFAULT.status_fg, false).bg
        );
        let text: String = (3..7).map(|x| buf.cell(x, 12).unwrap().ch).collect();
        assert_eq!(text, "COPY");
    }

    #[test]
    fn compact_copy_hint_keeps_its_width_and_blanks_the_reserved_row() {
        let draw = |width, compact| {
            let vt = VirtualTerminal::new(3, usize::from(width));
            let state = whole(&vt);
            let mut buf = FrameBuffer::new(width, 3);
            buf.set_cell(width - 2, 2, RenderCell::text('x'));
            compose_copy_overlay(&mut buf, &state, &Theme::DEFAULT, compact);
            assert_eq!(buf.cell(width - 2, 2).unwrap().ch, ' ');
            let colored = (0..width)
                .filter(|&x| buf.cell(x, 2).unwrap().bg.is_some())
                .count();
            if compact {
                assert_ne!(buf.cell(colored as u16 - 1, 2).unwrap().ch, ' ');
            }
            colored
        };
        assert_eq!(draw(110, true), draw(132, true));
        assert_eq!(draw(132, false), 132);
    }

    /// Every width keeps the way out for as long as a hint fits, and cuts no
    /// hint short; what the reader cannot see stays at the right end.
    #[test]
    fn the_label_drops_whole_hints_and_keeps_the_notices() {
        let vt = vt_with_lines(5, 20, 40);
        let mut live = whole(&vt);
        live.output_below = true;
        let mut top = at_top(&vt);
        assert_eq!(label(&top, 80).1, "no older lines");
        top.output_below = true;
        for (state, width, left, right) in [
            (
                &live,
                91,
                " COPY  hjkl move  PgUp/PgDn scroll  / ? search  v select  y yank  q exit",
                "new output below",
            ),
            (
                &live,
                90,
                " COPY  PgUp/PgDn scroll  / ? search  v select  y yank  q exit",
                "new output below",
            ),
            (&live, 40, " COPY  y yank  q exit", "new output below"),
            (&live, 32, " COPY  q exit", "new output below"),
            (&live, 24, " COPY", "new output below"),
            (&live, 20, "", "new output below"),
            (&live, 17, "", "new output below"),
            (&live, 16, "", "new output below"),
            (&live, 15, " COPY  q exit", ""),
            (&live, 4, "", ""),
            (
                &top,
                77,
                " COPY  v select  y yank  q exit",
                "no older lines  new output below",
            ),
            (
                &top,
                48,
                " COPY  q exit",
                "no older lines  new output below",
            ),
            (&top, 47, " COPY  y yank  q exit", "no older lines"),
        ] {
            assert_eq!(label(state, width), (left.into(), right.into()), "{width}");
            let mut buf = FrameBuffer::new(width as u16, 5);
            let mut state = state.clone();
            state.place(Rect::new(0, 0, width as u16, 5));
            for compact in [false, true] {
                compose_copy_overlay(&mut buf, &state, &Theme::DEFAULT, compact);
                let row: String = (0..width as u16)
                    .map(|x| buf.cell(x, 4).unwrap().ch)
                    .collect();
                let said = row.trim_end();
                assert!(
                    said.starts_with(left) && said.ends_with(right),
                    "{width}: {row:?}"
                );
                let blank = width.saturating_sub(right.len()).min(1);
                assert!(
                    compact || row.ends_with(&format!("{right}{:blank$}", "")),
                    "{row:?}"
                );
            }
        }
    }

    #[test]
    fn render_overlay_with_vt_keeps_selected_text_legible() {
        let vt = vt_with(3, 20, "abcdef");
        let mut s = whole(&vt);
        select(&mut s, Some((0, 0)), (2, 0));
        let mut buf = FrameBuffer::new(20, 3);
        compose_copy_view(&mut buf, &s);
        compose_copy_overlay(&mut buf, &s, &Theme::DEFAULT, false);
        let text: String = (0..3).map(|x| buf.cell(x, 0).unwrap().ch).collect();
        assert_eq!(text, "abc");
        let theme = Theme::DEFAULT;
        let selected = tile_style(theme.status_bg, theme.status_accent, true);
        assert_eq!(buf.cell(1, 0).unwrap().bg, selected.bg);
        assert_eq!(buf.cell(1, 0).unwrap().fg, selected.fg);
    }

    #[test]
    fn both_rows_of_the_copy_menu_can_be_read() {
        // The WCAG contrast ratio; body text needs 4.5.
        let light = |color: Option<crossterm::style::Color>| {
            let Some(crossterm::style::Color::Rgb { r, g, b }) = color else {
                panic!("a menu cell without its own colour");
            };
            let part = |c: u8| (f64::from(c) / 255.0).powf(2.2);
            0.2126 * part(r) + 0.7152 * part(g) + 0.0722 * part(b) + 0.05
        };
        let light_bar = Theme {
            status_bg: Rgb::new(255, 255, 255),
            status_fg: Rgb::new(0, 0, 0),
            ..Theme::DEFAULT
        };
        let mid_accent = Theme {
            status_accent: Rgb::new(0, 0xaa, 0x44),
            ..Theme::DEFAULT
        };
        for theme in [Theme::DEFAULT, light_bar, mid_accent] {
            let mut buf = FrameBuffer::new(20, 4);
            compose_copy_menu(&mut buf, 0, 0, &theme);
            for row in 0..COPY_MENU_HEIGHT {
                let cell = buf.cell(1, row).unwrap();
                let (text, tile) = (light(cell.fg), light(cell.bg));
                let ratio = text.max(tile) / text.min(tile);
                assert!(ratio >= 4.5, "{:?} has a contrast of {ratio:.1}", cell.ch);
            }
        }
    }

    /// Draw the overlay into a fresh VT and read back the cell at `(col, row)`.
    fn overlay_cell(s: &CopyModeState, col: u16, row: u16) -> Cell {
        let r = s.view.rect();
        let mut buf = FrameBuffer::new(r.width, r.height);
        compose_copy_view(&mut buf, s);
        compose_copy_overlay(&mut buf, s, &Theme::DEFAULT, false);
        let mut screen = VirtualTerminal::new(r.height as usize, r.width as usize);
        screen.process(&encode(&buf));
        screen.grid().visible_row(row.into())[usize::from(col)].clone()
    }

    fn cursor_colours(cell: &Cell) {
        let (bg, fg) = (Theme::DEFAULT.status_bg, Theme::DEFAULT.status_fg);
        assert_eq!(
            (cell.style.fg, cell.style.bg),
            (Color::Rgb(bg.r, bg.g, bg.b), Color::Rgb(fg.r, fg.g, fg.b)),
            "the cursor cell is not in the cursor colours"
        );
    }

    #[test]
    fn the_copy_cursor_shows_the_glyph_under_it() {
        let vt = vt_with(
            3,
            20,
            "\x1b[38;2;120;220;180mTRUECOLOR\x1b[0m \x1b[38;5;208mINDEXED\x1b[0m \x1b[34mBASIC\x1b[0m",
        );
        let s = whole(&vt);
        let cell = overlay_cell(&s, 0, 0);
        assert_eq!(cell.display_text(), "T", "the cursor blanked the glyph");
        cursor_colours(&cell);
    }

    #[test]
    fn the_copy_cursor_covers_a_wide_glyph_from_either_half() {
        let vt = vt_with(3, 20, "a漢b");
        for col in [1, 2] {
            let mut s = whole(&vt);
            select(&mut s, None, (col, 0));
            let cell = overlay_cell(&s, 1, 0);
            assert_eq!(cell.display_text(), "漢", "cursor at {col} split it");
            assert!(cell.is_wide());
            cursor_colours(&cell);
        }
    }

    #[test]
    fn copy_mode_keeps_concealed_text_concealed() {
        let vt = vt_with(3, 20, "\x1b[8mSECRET\u{6f22}\x1b[0m");
        for (cursor, block) in [(0, 0), (6, 6), (7, 6)] {
            let mut s = whole(&vt);
            select(&mut s, None, (cursor, 0));
            let cell = overlay_cell(&s, block, 0);
            assert!(cell.display_text().trim().is_empty(), "cursor at {cursor}");
            cursor_colours(&cell);
        }
        let mut s = whole(&vt);
        select(&mut s, Some((0, 0)), (5, 0));
        let cell = overlay_cell(&s, 2, 0);
        assert!(
            cell.display_text().trim().is_empty(),
            "the selection showed it"
        );

        let mut buf = FrameBuffer::new(20, 3);
        compose_copy_view(&mut buf, &whole(&vt));
        let mut screen = VirtualTerminal::new(3, 20);
        screen.process(&encode(&buf));
        let cell = &screen.grid().visible_row(0)[2];
        assert!(
            cell.style.flags.contains(CellFlags::HIDDEN),
            "the view showed it"
        );
    }

    /// The hint bar sits on the pane's last row, which the cursor can reach.
    #[test]
    fn the_copy_cursor_shows_over_the_hint_bar() {
        // The hint bar covers the last row, so neither the cursor, a drag nor
        // a selection reaches it: what is yanked is what was drawn.
        let vt = vt_with(3, 20, "one\r\ntwo\r\nXYZ");
        let mut s = whole(&vt);
        select(&mut s, Some((0, 0)), (2, 2));
        assert_eq!(s.cursor_local(), (2, 1));
        assert_eq!(
            s.view.source((2, 2)),
            (2, 1),
            "a drag on the hint row named it"
        );
        assert_eq!(selected(&s), "one\ntwo");
        let cell = overlay_cell(&s, 2, 1);
        assert_eq!(cell.display_text(), "o");
        cursor_colours(&cell);
    }

    #[test]
    fn render_overlay_no_cursor_when_pane_too_small() {
        let vt = VirtualTerminal::new(1, 1);
        let s = whole(&vt);
        let mut buf = FrameBuffer::new(1, 1);
        compose_copy_overlay(&mut buf, &s, &Theme::DEFAULT, false);
        assert!(buf.diff().is_empty());
    }

    /// Whatever the program does, and with every line being read dropped from
    /// the pane's history, the view shows and `y` copies what they said.
    #[test]
    fn a_selection_outlives_its_lines_in_the_pane() {
        let config = shux_vt::GridConfig {
            max_scrollback: 4,
            ..Default::default()
        };
        let mut vt = VirtualTerminal::with_config(3, 10, config);
        for i in 0..6 {
            vt.process(format!("e{i}\r\n").as_bytes());
        }
        let mut s = at_top(&vt);
        for key in ["j", "v", "k"] {
            handle_key(key.as_bytes(), &mut s);
        }
        let before = (s.clone(), selected(&s));
        assert_eq!(before.1, "e0\ne");
        for output in [
            "e7\r\n".repeat(20).as_str(),
            "\x1b[H\x1b[2J\x1b[3J",
            "\x1b[?1049h",
        ] {
            vt.process(output.as_bytes());
        }
        assert_eq!(handle_key(b"y", &mut s), CopyKey::Yank);
        assert_eq!((s.clone(), selected(&s)), before);
    }

    /// A search match on the last line is brought into the readable rows,
    /// never left under the hint bar; `G` reaches that line too.
    #[test]
    fn the_last_line_is_reachable_above_the_hint_bar() {
        let vt = vt_with_lines_ending(5, 20, 12, "LAST");
        let readable = 4;
        let mut s = at_top(&vt);
        for key in ["/", "L", "A", "S", "T", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        assert_eq!(
            vt.presented_row(s.cursor.1).map(|r| r[0].ch),
            Some('L'),
            "the search did not find the last line"
        );
        assert!(
            s.cursor_local().1 < readable,
            "the match is under the hint bar: {:?}",
            s.cursor_local()
        );
        let mut s = at_top(&vt);
        handle_key(b"G", &mut s);
        assert_eq!(
            vt.presented_row(s.cursor.1).map(|r| r[0].ch),
            Some('L'),
            "G stopped short of the last line"
        );
        assert!(s.cursor_local().1 < readable);
        // The frame draws it from the grid; the row past the grid's last is
        // the hint bar's.
        let (view, _, over) = s.frame_view();
        let y = usize::from(s.cursor_local().1);
        assert!(!over);
        assert_eq!(view.row_offset + y, 4, "the frame does not draw LAST there");
        assert_eq!(view.shown_rows(), usize::from(readable));
    }

    /// A frame's slice names lines of the screen it was drawn on: once the
    /// A frame whose top line has since been evicted opens nothing: the
    /// lines now at its indices are others.
    #[test]
    fn a_stamp_whose_top_line_was_evicted_opens_nothing() {
        let pane = PaneId::from_uuid(uuid::Uuid::from_u128(1));
        let config = shux_vt::GridConfig {
            max_scrollback: 4,
            ..Default::default()
        };
        let mut vt = VirtualTerminal::with_config(3, 10, config);
        for i in 0..8 {
            vt.process(format!("e{i}\r\n").as_bytes());
        }
        let rect = Rect::new(0, 0, 10, 3);
        let (entry, drawn) = (PaneViewport::of(rect, &vt, 0), Drawn::of(&vt));
        for i in 8..20 {
            vt.process(format!("e{i}\r\n").as_bytes());
        }
        assert!(
            CopyModeState::enter(pane, entry, drawn, &vt).is_none(),
            "opened over lines that replaced the stamped ones"
        );
    }

    /// pane shows another screen, or went to the other and came back, it
    /// opens nothing.
    #[test]
    fn a_stamp_from_another_screen_opens_nothing() {
        let pane = PaneId::from_uuid(uuid::Uuid::from_u128(1));
        let rect = Rect::new(0, 0, 20, 5);
        let mut vt = vt_with_lines(5, 20, 10);
        let (entry, drawn) = (PaneViewport::of(rect, &vt, 0), Drawn::of(&vt));
        vt.process(b"\x1b[?1049hALT");
        assert!(
            CopyModeState::enter(pane, entry, drawn, &vt).is_none(),
            "opened on the alternate screen"
        );
        vt.process(b"\x1b[?1049l");
        assert!(
            CopyModeState::enter(pane, entry, drawn, &vt).is_none(),
            "opened after a round trip through the alternate screen"
        );

        // Inside a synchronized update the frame still shows the screen it
        // froze; once released it shows the other.
        let mut vt = vt_with_lines(5, 20, 10);
        vt.process(b"\x1b[?2026h\x1b[?1049hALT");
        let (entry, drawn) = (PaneViewport::of(rect, &vt, 0), Drawn::of(&vt));
        assert!(CopyModeState::enter(pane, entry, drawn, &vt).is_some());
        vt.process(b"\x1b[?2026l");
        assert!(CopyModeState::enter(pane, entry, drawn, &vt).is_none());
    }

    fn vt_with_lines_ending(rows: u16, cols: u16, count: usize, last: &str) -> VirtualTerminal {
        let mut vt = vt_with_lines(rows, cols, count);
        vt.process(last.as_bytes());
        vt
    }

    /// A wide glyph the view's edge cuts, wholly inside a selection a pan
    /// widened past that edge, is yanked whole.
    #[test]
    fn a_wide_glyph_at_the_views_edge_inside_a_panned_selection_is_yanked() {
        let vt = vt_with(3, 20, "abc中dzz\x1b[1;1H");
        let mut s = modal(&vt, Rect::new(0, 0, 4, 3));
        for key in ["/", "z", "z", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        handle_key(b"v", &mut s);
        for key in ["?", "a", "b", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        assert_eq!(s.view.col, 0, "setup: the search did not pan back");
        assert_eq!(selected(&s), "abc中dz");
    }

    /// A pan by search keeps the whole selection: the yank reads its source
    /// columns from end to end, wherever the view has moved since, in both
    /// directions, wide glyphs whole.
    #[test]
    fn a_panned_selection_yanks_every_column_it_covers() {
        let text = "ab中c\x1b[1;30H文de\x1b[1;50Hzz\x1b[1;1H";
        let vt = vt_with(3, 60, text);
        // Columns 0-4, blank to 28, 29-32, blank to 48, then the first `z`.
        let want = format!("ab中c{}文de{}z", " ".repeat(24), " ".repeat(16));
        // Right: `v` at column 0, then a search pans to `zz`.
        let mut s = modal(&vt, Rect::new(0, 0, 20, 3));
        handle_key(b"v", &mut s);
        for key in ["/", "z", "z", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        assert!(s.view.col > 0, "setup: the search did not pan");
        assert_eq!(selected(&s), want, "panned right");
        // Left: `v` on `zz`, then a backward search pans back to `ab`.
        let mut s = modal(&vt, Rect::new(0, 0, 20, 3));
        for key in ["/", "z", "z", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        handle_key(b"v", &mut s);
        for key in ["?", "a", "b", "\r"] {
            handle_key(key.as_bytes(), &mut s);
        }
        assert_eq!(s.view.col, 0, "setup: the search did not pan back");
        assert_eq!(selected(&s), want, "panned left");
    }

    #[test]
    fn render_selection_overlay_omits_modal_cursor_and_hint() {
        let vt = vt_with(3, 20, "abcdef");
        let sel = Selection {
            cursor: (2, 0),
            anchor: Some((0, 0)),
        };
        let view = PaneViewport::of(Rect::new(0, 0, 20, 3), &vt, 0);
        let buf = selection_frame(20, 3, &vt, &view, &sel);
        let plain: String = buf.diff().iter().map(|cell| cell.cell.ch).collect();
        assert!(plain.contains("abc"));
        assert!(!plain.contains("COPY"));
        let theme = Theme::DEFAULT;
        assert_eq!(
            buf.cell(2, 0).unwrap().bg,
            tile_style(theme.status_bg, theme.status_accent, true).bg
        );
    }

    #[test]
    fn copy_menu_origin_stays_on_screen() {
        assert_eq!(copy_menu_origin(95, 23, 100, 24), (90, 22));
        assert_eq!(copy_menu_origin(4, 5, 100, 24), (4, 5));
    }

    #[test]
    fn copy_menu_action_maps_rows() {
        assert_eq!(
            copy_menu_action_at(10, 5, 12, 5),
            Some(CopyMenuAction::Copy)
        );
        assert_eq!(
            copy_menu_action_at(10, 5, 12, 6),
            Some(CopyMenuAction::Clear)
        );
        assert_eq!(copy_menu_action_at(10, 5, 9, 5), None);
        assert_eq!(copy_menu_action_at(10, 5, 12, 7), None);
    }

    /// A mouse selection over a slice cropped on both axes highlights and
    /// yanks the same cells: those the frame drew, a glyph cut by the left
    /// edge blank in both.
    #[test]
    fn a_frame_selection_highlights_and_yanks_the_slice_it_was_made_over() {
        let mut vt = VirtualTerminal::new(8, 30);
        for r in 0..8 {
            vt.process(format!("\x1b[{};1H{r}abcdefghi界jklmnopqrstuvw", r + 1).as_bytes());
        }
        let view = PaneViewport {
            rect: Rect::new(2, 1, 6, 3),
            grid_rows: 8,
            grid_cols: 30,
            row_offset: 3,
            col_offset: 11,
        };
        let sel = Selection {
            anchor: Some((0, 0)),
            cursor: (3, 1),
        };
        assert_eq!(extract_frame_selection(&vt, &sel, &view), " jklmn\n jkl");
        let buf = selection_frame(10, 5, &vt, &view, &sel);
        let mut screen = VirtualTerminal::new(5, 10);
        screen.process(&encode(&buf));
        let line =
            |y: usize| -> String { (2..8).map(|x| screen.grid().visible_row(y)[x].ch).collect() };
        assert_eq!(line(1), " jklmn");
        assert_eq!(&line(2)[..4], " jkl");
    }

    #[test]
    fn a_selection_highlight_keeps_its_wide_glyphs() {
        let text = "A界😀B";
        let mut vt = VirtualTerminal::new(3, 20);
        vt.process(text.as_bytes());
        let view = PaneViewport::of(Rect::new(0, 0, 20, 3), &vt, 0);
        let sel = Selection {
            anchor: Some((0, 0)),
            cursor: (5, 0),
        };
        assert_eq!(extract_frame_selection(&vt, &sel, &view), text);
        let buf = selection_frame(20, 3, &vt, &view, &sel);
        let mut screen = VirtualTerminal::new(3, 20);
        screen.process(&encode(&buf));
        let row = screen.grid().visible_row(0);
        let shown: String = (0..6)
            .filter(|&c| !row[c].is_wide_continuation())
            .map(|c| row[c].display_text())
            .collect();
        assert_eq!(shown, text, "the highlight erased a glyph");
    }

    #[test]
    fn a_frame_selection_over_a_shrunk_grid_reads_no_cell_past_it() {
        let view = PaneViewport {
            rect: Rect::new(0, 0, 6, 3),
            grid_rows: 8,
            grid_cols: 30,
            row_offset: 3,
            col_offset: 11,
        };
        let sel = Selection {
            anchor: Some((0, 0)),
            cursor: (5, 2),
        };
        for (rows, cols) in [(4, 30), (8, 12)] {
            let mut vt = VirtualTerminal::new(8, 30);
            vt.process(b"abcdefghijklmnopqrstuvwxyz");
            vt.resize(rows, cols);
            let _ = extract_frame_selection(&vt, &sel, &view);
            let frame = selection_frame(6, 3, &vt, &view, &sel);
            assert!(frame.cell(5, 2).is_some());
        }
    }

    /// Modal copy mode draws and yanks wide glyphs by one rule: one on the
    /// slice's last column would spill into the neighbour, so it is its blank
    /// half on screen and in the yank.
    #[test]
    fn modal_copy_mode_draws_and_yanks_wide_glyphs_as_shown() {
        let mut vt = VirtualTerminal::new(2, 10);
        vt.process("a界b界xyz\x1b[1;1H".as_bytes());
        let mut s = modal(&vt, Rect::new(0, 0, 5, 2));
        let mut buf = FrameBuffer::new(8, 2);
        buf.set_cell(5, 0, RenderCell::text('N'));
        buf.set_cell(6, 0, RenderCell::text('N'));
        compose_copy_view(&mut buf, &s);
        let mut screen = VirtualTerminal::new(2, 8);
        screen.process(&encode(&buf));
        let row = screen.grid().visible_row(0);
        let shown: String = (0..7)
            .filter(|&c| !row[c].is_wide_continuation())
            .map(|c| row[c].display_text())
            .collect();
        assert_eq!(shown, "a界b NN", "a glyph shifted or spilled");
        select(&mut s, Some((0, 0)), (4, 0));
        assert_eq!(selected(&s), "a界b", "yanked what was not shown");
    }

    #[test]
    fn a_frame_selection_highlights_no_surplus() {
        let mut vt = VirtualTerminal::new(3, 4);
        vt.process(b"abcd\r\nefgh");
        let view = PaneViewport {
            rect: Rect::new(0, 0, 10, 3),
            grid_rows: 3,
            grid_cols: 4,
            row_offset: 0,
            col_offset: 0,
        };
        let sel = Selection {
            anchor: Some((1, 0)),
            cursor: (2, 1),
        };
        let buf = selection_frame(10, 3, &vt, &view, &sel);
        let mut screen = VirtualTerminal::new(3, 10);
        screen.process(&encode(&buf));
        let row = screen.grid().visible_row(0);
        let lit: Vec<usize> = (0..10)
            .filter(|&c| row[c].style.bg != Color::Default)
            .collect();
        assert_eq!(lit, vec![1, 2, 3], "highlighted past the grid");
    }
}
