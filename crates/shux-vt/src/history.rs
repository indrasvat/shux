//! A pane's primary-screen lines, saved so a restarted daemon can lay them
//! back above a fresh shell (#330).
//!
//! The file is JSON lines: a header, then one line per row, oldest first. Each
//! row is the lens-gate capture's run encoding of its cells plus its soft-wrap
//! bit, so colours, styles, wide glyphs, graphemes and links come back exactly.
//! Rows are cells, never the bytes that drew them: nothing in them is replayed.

use serde::{Deserialize, Serialize};

use crate::VirtualTerminal;
use crate::capture::{self, Defaults, MaskSet, Run, RunContent, Size};
use crate::cell::{Cell, MAX_GRAPHEME_SCALARS, TerminalDefaultColors};
use crate::grid::{Grid, Row};
use crate::parser::MAX_OSC_PAYLOAD_BYTES;
use crate::scrollback::{DEFAULT_HISTORY_BYTES, Scrollback};

/// The file format this build writes and reads.
const SCHEMA: u32 = 2;
const KIND: &str = "shux.pane-history";
/// A pane is at most this many cells on a side (`pane.set_size`).
const MAX_DIM: u16 = 1000;
/// Why a saved history cannot be used. [`HistoryError::reason`] names it in a
/// quarantined file's name.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HistoryError {
    #[error("the history uses schema {found}; this build reads schema {SCHEMA}")]
    FutureSchema { found: u32 },
    #[error("the history file is cut short: {0}")]
    Truncated(String),
    #[error("the history was saved for pane {found}, not this one")]
    WrongPane { found: String },
    #[error("the history's size is wrong: {0}")]
    WrongSize(String),
    #[error("the history file is not valid: {0}")]
    Invalid(String),
}

impl HistoryError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::FutureSchema { .. } => "future-schema",
            Self::Truncated(_) => "truncated",
            Self::WrongPane { .. } => "wrong-pane",
            Self::WrongSize(_) => "wrong-size",
            Self::Invalid(_) => "invalid",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schema: u32,
    kind: String,
    pane: String,
    size: Size,
    defaults: Defaults,
    lines: usize,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u16) -> bool {
    *n == 0
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    runs: Vec<Run>,
    /// Archived wraps can retain the width at which the pane produced them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cols: Option<u16>,
    #[serde(default, skip_serializing_if = "is_false")]
    wrapped: bool,
    /// Blanks a wrap left at the end of the row where a wide glyph did not
    /// fit; reflow drops them.
    #[serde(default, skip_serializing_if = "is_zero")]
    gaps: u16,
}

/// What a saved history depends on: equal keys, equal histories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryKey {
    pub(crate) mutations: u64,
    pub(crate) evicted: u64,
    pub(crate) size: (usize, usize),
    pub(crate) clears: u64,
    pub(crate) defaults: TerminalDefaultColors,
}

impl HistoryKey {
    /// How many times the scrollback has been cleared: a change is a clear
    /// whose saved copy must go at once.
    pub fn clears(&self) -> u64 {
        self.clears
    }
}

/// A pane's primary screen and default colours. Snapshots share archived
/// pages and visible cells. Decoding retains a bounded suffix of the file.
#[derive(Debug, Clone)]
pub struct PaneHistory {
    rows: usize,
    cols: usize,
    defaults: TerminalDefaultColors,
    content: Content,
}

#[derive(Debug, Clone)]
enum Content {
    Snapshot(Box<Grid>),
    Decoded {
        history: Box<Scrollback>,
        visible: Vec<Row>,
    },
}

impl PaneHistory {
    /// The primary screen of `vt` and the shell's colours, even while a
    /// full-screen program has the alternate one: that is the shell's history
    /// behind it. Left out: shux's notices and blank lines at the bottom.
    /// An idle prompt is kept: with no mark for where a prompt ends, its
    /// cells can't be told from output printed after it.
    pub fn from_vt(vt: &VirtualTerminal) -> Self {
        let grid = vt.primary_grid();
        Self {
            rows: grid.rows(),
            cols: grid.cols(),
            defaults: vt.primary_default_colors(),
            content: Content::Snapshot(Box::new(grid.clone())),
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.rows, self.cols)
    }

    pub fn defaults(&self) -> TerminalDefaultColors {
        self.defaults
    }

    pub fn lines(&self) -> Vec<Row> {
        let mut lines: Vec<_> = self.rows().collect();
        if matches!(self.content, Content::Snapshot(_)) {
            while lines.last().is_some_and(blank_end) {
                lines.pop();
            }
        }
        lines
    }

    pub(crate) fn rows(&self) -> impl DoubleEndedIterator<Item = Row> + '_ {
        let len = match &self.content {
            Content::Snapshot(grid) => grid.total_lines(),
            Content::Decoded { history, visible } => history.len() + visible.len(),
        };
        (0..len).filter_map(|index| match &self.content {
            Content::Snapshot(grid) => without_notice(grid.row(index)?.as_ref()),
            Content::Decoded { history, visible } => match index.checked_sub(history.len()) {
                Some(i) => visible.get(i).cloned(),
                None => history.row(index),
            },
        })
    }

    /// The file for `pane`, at most `budget` bytes: the oldest lines are left
    /// out until it fits, down to none.
    pub fn encode(&self, pane: &str, budget: usize) -> Vec<u8> {
        self.encode_within(pane, budget).0
    }

    /// [`Self::encode`], and whether any line had to be left out.
    pub fn encode_within(&self, pane: &str, budget: usize) -> (Vec<u8>, bool) {
        let no_masks = MaskSet::default();
        let encode_line = |row: &Row| {
            let gaps = if row.wrapped {
                row.cells
                    .iter()
                    .rev()
                    .take_while(|c| c.is_wide_gap())
                    .count()
            } else {
                0
            };
            let line = Line {
                runs: capture::row_runs(Some(row), 0, row.len(), &no_masks),
                cols: (row.len() != self.cols).then_some(row.len() as u16),
                wrapped: row.wrapped,
                gaps: gaps as u16,
            };
            let mut bytes =
                serde_json::to_vec(&line).expect("a history line serializes infallibly");
            bytes.push(b'\n');
            bytes
        };
        let header = |lines: usize| {
            let header = Header {
                schema: SCHEMA,
                kind: KIND.to_owned(),
                pane: pane.to_owned(),
                size: Size {
                    rows: self.rows as u16,
                    cols: self.cols as u16,
                },
                defaults: Defaults {
                    fg: self.defaults.fg,
                    bg: self.defaults.bg,
                    cursor: self.defaults.cursor,
                },
                lines,
            };
            let mut bytes = serde_json::to_vec(&header).expect("a header serializes infallibly");
            bytes.push(b'\n');
            bytes
        };
        // Newest first, so lines that will not fit are never encoded.
        let mut kept: Vec<Vec<u8>> = Vec::new();
        let mut body = 0;
        let mut trimmed = false;
        let snapshot = matches!(self.content, Content::Snapshot(_));
        let rows = self
            .rows()
            .rev()
            .skip_while(|row| snapshot && blank_end(row));
        let header_base = header(0).len() - 1;
        for row in rows {
            let line = encode_line(&row);
            let digits = (kept.len() + 1).ilog10() as usize + 1;
            if header_base + digits + body + line.len() > budget {
                trimmed = true;
                break;
            }
            body += line.len();
            kept.push(line);
        }
        let mut out = header(kept.len());
        for line in kept.iter().rev() {
            out.extend_from_slice(line);
        }
        (out, trimmed)
    }

    /// Read a file [`PaneHistory::encode`] wrote for `pane`. Fails closed on
    /// anything else: another schema or pane, a size no pane can have, a file
    /// cut short, a row that does not fit.
    pub fn decode(bytes: &[u8], pane: &str) -> Result<Self, HistoryError> {
        Self::decode_with_limit(bytes, pane, DEFAULT_HISTORY_BYTES)
    }

    pub fn decode_with_limit(
        bytes: &[u8],
        pane: &str,
        history_bytes: usize,
    ) -> Result<Self, HistoryError> {
        let invalid = |e: &dyn std::fmt::Display| HistoryError::Invalid(e.to_string());
        let text = std::str::from_utf8(bytes).map_err(|e| invalid(&e))?;
        let Some(body) = text.strip_suffix('\n') else {
            return Err(HistoryError::Truncated("no final newline".into()));
        };
        let mut lines = body.split('\n');
        let first = lines.next().unwrap_or_default();
        #[derive(Deserialize)]
        struct Peek {
            schema: u32,
        }
        let peek: Peek = serde_json::from_str(first).map_err(|e| invalid(&e))?;
        if peek.schema > SCHEMA {
            return Err(HistoryError::FutureSchema { found: peek.schema });
        }
        if peek.schema == 0 {
            return Err(invalid(&format_args!("unknown schema {}", peek.schema)));
        }
        let header: Header = serde_json::from_str(first).map_err(|e| invalid(&e))?;
        if header.kind != KIND {
            return Err(invalid(&format_args!("kind {:?}", header.kind)));
        }
        if header.pane != pane {
            return Err(HistoryError::WrongPane { found: header.pane });
        }
        let Size { rows, cols } = header.size;
        if !(1..=MAX_DIM).contains(&rows) || !(1..=MAX_DIM).contains(&cols) {
            return Err(HistoryError::WrongSize(format!("{cols}x{rows}")));
        }
        let (rows, cols) = (rows as usize, cols as usize);
        let history_end = header.lines.saturating_sub(rows - 1);
        let mut history = Scrollback::default();
        let mut visible = Vec::new();
        let mut count = 0;
        for (n, text) in lines.enumerate() {
            if n >= header.lines {
                return Err(invalid(&format_args!(
                    "more lines than the {} its header says",
                    header.lines
                )));
            }
            let line: Line = serde_json::from_str(text)
                .map_err(|e| invalid(&format_args!("line {}: {e}", n + 1)))?;
            let line_cols = match line.cols {
                None => cols,
                Some(cols) if header.schema >= 2 && (1..=MAX_DIM).contains(&cols) => cols as usize,
                Some(cols) => {
                    return Err(HistoryError::WrongSize(format!(
                        "line {} has {cols} columns",
                        n + 1
                    )));
                }
            };
            let row = decode_line(&line, line_cols)
                .map_err(|e| invalid(&format_args!("line {}: {e}", n + 1)))?;
            if n < history_end {
                history.push(&row, history_bytes, usize::MAX);
            } else {
                visible.push(row);
            }
            count += 1;
        }
        if count != header.lines {
            return Err(HistoryError::Truncated(format!(
                "{} of {} lines",
                count, header.lines
            )));
        }
        Ok(Self {
            rows,
            cols,
            defaults: TerminalDefaultColors {
                fg: header.defaults.fg,
                bg: header.defaults.bg,
                cursor: header.defaults.cursor,
            },
            content: Content::Decoded {
                history: Box::new(history),
                visible,
            },
        })
    }
}

fn blank_end(row: &Row) -> bool {
    !row.wrapped && row.cells.iter().all(|c| *c == Cell::EMPTY)
}

/// `row` without shux's notice cells, or `None` when nothing else is on it:
/// notices are never saved, so restarts don't stack them.
fn without_notice(row: &Row) -> Option<Row> {
    if !row.cells.iter().any(Cell::is_notice) {
        return Some(row.clone());
    }
    let cells: Vec<Cell> = row
        .cells
        .iter()
        .map(|c| {
            if c.is_notice() {
                Cell::EMPTY
            } else {
                c.clone()
            }
        })
        .collect();
    // A notice starts its own line; what overwrote it does not wrap into
    // whatever follows the notice.
    let kept = Row::from_cells(cells);
    kept.cells.iter().any(|c| *c != Cell::EMPTY).then_some(kept)
}

/// One fuzz case: any bytes a daemon might find as a pane's saved scrollback.
/// Decoding never panics; one it accepts seeds a terminal whose cells and
/// links hold no control character, and that saves back into a file that
/// decodes again.
#[doc(hidden)]
pub fn fuzz_one(bytes: &[u8]) {
    const PANE: &str = "00000000-0000-4000-8000-000000000000";
    let Ok(history) = PaneHistory::decode(bytes, PANE) else {
        return;
    };
    let mut vt = VirtualTerminal::new(24, 80);
    vt.seed_history(&history);
    for row in vt.primary_grid().lines() {
        for cell in row.cells.iter() {
            let link = cell
                .extended
                .as_deref()
                .and_then(|e| e.hyperlink.as_deref());
            assert!(
                !cell.display_text().chars().any(char::is_control)
                    && !link.is_some_and(|l| l.chars().any(char::is_control)),
                "a control character was laid into the grid: {cell:?}"
            );
        }
    }
    let again = PaneHistory::from_vt(&vt).encode(PANE, usize::MAX);
    if let Err(e) = PaneHistory::decode(&again, PANE) {
        panic!("a seeded history saved into one refused: {e}");
    }
}

/// One saved line as a row `cols` wide, every cell marked restored. Runs must be in order, apart and
/// inside the row; geometry comes from the encoding alone (a `""` after a
/// glyph makes it wide), so a width table that changed since cannot refuse it.
fn decode_line(line: &Line, cols: usize) -> Result<Row, String> {
    let mut cells = vec![Cell::default(); cols];
    let mut next = 0usize;
    for run in &line.runs {
        let Run::Cells {
            col,
            content,
            style,
        } = run
        else {
            return Err("a masked run".into());
        };
        // What a pane can store, and nothing attach would replay as control.
        if let Some(link) = &style.hyperlink
            && (link.is_empty()
                || link.len() >= MAX_OSC_PAYLOAD_BYTES
                || link.chars().any(char::is_control))
        {
            return Err("a link no pane could hold".into());
        }
        let col = *col as usize;
        let span = match content {
            RunContent::Simple(s) => {
                if s.chars().any(char::is_control) {
                    return Err("a control character".into());
                }
                s.chars().count()
            }
            RunContent::Complex(entries) => {
                if entries.iter().any(|e| {
                    e.chars().count() > MAX_GRAPHEME_SCALARS || e.chars().any(char::is_control)
                }) {
                    return Err("a glyph no pane could hold".into());
                }
                entries.len()
            }
        };
        if col < next || span == 0 || col + span > cols {
            return Err(format!("a run at column {col} spanning {span} of {cols}"));
        }
        next = col + span;
        capture::decode_run_into(run, &mut cells, cols);
    }
    let gaps = line.gaps as usize;
    if gaps > cols || (gaps > 0 && !line.wrapped) {
        return Err(format!("{gaps} wrap gaps"));
    }
    // A gap is a blank, styled as the pen was when the glyph wrapped.
    for cell in &mut cells[cols - gaps..] {
        if cell.ch != ' ' || cell.width != 1 || cell.grapheme().is_some() {
            return Err(format!("a wrap gap holding {:?}", cell.ch));
        }
        *cell = Cell::wide_gap(cell.clone());
    }
    // Marked here, once: a seeded grid shares these cells and copies none.
    cells.iter_mut().for_each(Cell::mark_restored);
    let mut row = Row::from_cells(cells);
    row.wrapped = line.wrapped;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{Color, UnderlineStyle};

    const PANE: &str = "4b7e0c5e-0000-4000-8000-000000000001";

    /// Truecolor, 256-colour and basic colour, styles, an underline colour, a
    /// CJK line, an emoji grapheme, a link, a soft-wrapped line and a wide
    /// glyph pushed to the next row by a wrap, below enough lines to scroll.
    fn probe(rows: usize, cols: usize) -> VirtualTerminal {
        let mut vt = VirtualTerminal::new(rows, cols);
        for i in 0..40 {
            vt.process(format!("old-{i}\r\n").as_bytes());
        }
        vt.process(
            b"\x1b[38;2;255;100;0mTRUE\x1b[0m \x1b[38;5;45mIDX\x1b[0m \x1b[31;44mBASIC\x1b[0m\r\n",
        );
        vt.process(
            b"\x1b[1mbold\x1b[0m \x1b[3mitalic\x1b[0m \x1b[4:3;58;2;0;200;0mwavy\x1b[0m\r\n",
        );
        vt.process("漢字 👍🏽 \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\r\n".as_bytes());
        vt.process("L".repeat(cols * 2 + 5).as_bytes());
        vt.process(b"\r\n");
        vt.process("x".repeat(cols - 1).as_bytes());
        vt.process("漢\r\n".as_bytes());
        vt.process(b"\x1b]11;rgb:10/20/30\x1b\\$ ");
        vt
    }

    fn round_trip(vt: &VirtualTerminal) -> PaneHistory {
        let h = PaneHistory::from_vt(vt);
        PaneHistory::decode(&h.encode(PANE, usize::MAX), PANE).expect("decodes")
    }

    /// Text of each logical line, wraps joined.
    fn logical(lines: &[Row]) -> Vec<String> {
        let mut out = vec![String::new()];
        for row in lines {
            for c in row
                .cells
                .iter()
                .filter(|c| !c.is_wide_continuation() && !c.is_wide_gap())
            {
                c.push_display_text(out.last_mut().unwrap());
            }
            if !row.wrapped {
                let line = out.last_mut().unwrap();
                *line = line.trim_end().to_owned();
                out.push(String::new());
            }
        }
        out.retain(|l| !l.is_empty());
        out
    }

    #[test]
    fn a_history_comes_back_cell_for_cell() {
        let vt = probe(10, 30);
        let saved = PaneHistory::from_vt(&vt);
        let back = round_trip(&vt);
        assert_eq!(back.size(), (10, 30));
        assert_eq!(back.defaults().bg, Some([0x10, 0x20, 0x30]));
        assert_eq!(back.lines().len(), saved.lines().len());
        for (n, (a, b)) in saved.lines().iter().zip(back.lines()).enumerate() {
            assert_eq!(a.cells, b.cells, "line {n} cells");
            assert_eq!(a.wrapped, b.wrapped, "line {n} wrap");
            let gaps = |r: &Row| r.cells.iter().filter(|c| c.is_wide_gap()).count();
            assert_eq!(gaps(a), gaps(&b), "line {n} wrap gaps");
        }
        let cell = |text: &str| {
            back.lines()
                .iter()
                .flat_map(|r| r.cells.iter())
                .find(|c| c.display_text() == text)
                .cloned()
                .unwrap_or_else(|| panic!("{text} not restored"))
        };
        assert_eq!(cell("T").style.fg, Color::Rgb(255, 100, 0));
        assert_eq!(cell("I").style.fg, Color::Indexed(45));
        assert_eq!(cell("B").style.bg, Color::Indexed(4));
        let curly = cell("w");
        let ext = curly.extended.as_deref().expect("extended");
        assert_eq!(ext.underline_style, UnderlineStyle::Curly);
        assert_eq!(ext.underline_color, Some(Color::Rgb(0, 200, 0)));
        assert_eq!(cell("漢").width, 2);
        assert!(
            back.lines()
                .iter()
                .flat_map(|r| r.cells.iter())
                .any(|c| c.display_text().starts_with('👍') && c.width == 2)
        );
        let link = cell("k");
        assert_eq!(
            link.extended
                .as_deref()
                .and_then(|e| e.hyperlink.as_deref()),
            Some("https://example.com")
        );
    }

    #[test]
    fn seeded_lines_are_marked_and_reflow_as_the_original_would() {
        let original = probe(10, 30);
        let history = round_trip(&original);
        for cols in [17, 30, 61] {
            let mut seeded = VirtualTerminal::new(10, cols);
            seeded.seed_history(&history);
            let mut reference = probe(10, 30);
            reference.resize(10, cols);
            let content = |vt: &VirtualTerminal| {
                let lines: Vec<Row> = vt
                    .primary_grid()
                    .lines()
                    .map(|row| row.into_owned())
                    .collect();
                logical(&lines)
            };
            let want: Vec<String> = content(&reference)
                .into_iter()
                .filter(|l| l != "$")
                .collect();
            let got: Vec<String> = content(&seeded).into_iter().filter(|l| l != "$").collect();
            assert_eq!(got, want, "at {cols} columns");
            assert!(
                got.iter().any(|l| l == &"L".repeat(65)),
                "the wrapped line joins whole"
            );
            assert!(
                seeded.primary_grid().lines().all(|r| r
                    .cells
                    .iter()
                    .filter(|c| c.ch != ' ')
                    .all(Cell::is_restored)),
                "every seeded glyph is marked"
            );
        }
    }

    #[test]
    fn the_cursor_lands_on_a_fresh_line_below_the_history() {
        let history = round_trip(&probe(10, 30));
        let mut vt = VirtualTerminal::new(10, 30);
        vt.seed_history(&history);
        vt.print_notice("\x1b[2mshux: restored\x1b[0m\r\n");
        vt.process(b"$ fresh");
        let text = vt.capture_text(None);
        let lines: Vec<&str> = text.lines().collect();
        let n = lines.len();
        assert_eq!(lines[n - 1], "$ fresh");
        assert_eq!(lines[n - 2], "shux: restored");
        assert_eq!(
            lines[n - 3],
            "$",
            "the old prompt line stays above the notice"
        );
        assert_eq!(vt.capture_text_fresh(None).trim(), "$ fresh");
    }

    /// Laid into a terminal of the size it was saved at, a history shares
    /// its rows with the grid: a restore holds one copy of them, not two.
    #[test]
    fn seeding_at_the_saved_size_copies_no_row() {
        let history = round_trip(&probe(10, 30));
        let mut vt = VirtualTerminal::new(10, 30);
        vt.seed_history(&history);
        let grid = vt.primary_grid();
        let retained = grid.scrollback_len();
        for (n, saved) in history.lines().iter().enumerate().skip(retained) {
            assert!(
                std::sync::Arc::ptr_eq(&saved.cells, &grid.visible_row(n - retained).cells),
                "line {n} was copied"
            );
        }
    }

    #[test]
    fn a_last_line_cut_mid_wrap_never_joins_the_notice() {
        let mut vt = VirtualTerminal::new(6, 10);
        vt.process(b"0123456789 ");
        let mut fresh = VirtualTerminal::new(6, 10);
        fresh.seed_history(&round_trip(&vt));
        fresh.print_notice("NOTE\r\n");
        fresh.resize(6, 30);
        let lines: Vec<Row> = fresh
            .primary_grid()
            .lines()
            .map(|row| row.into_owned())
            .collect();
        assert_eq!(logical(&lines), ["0123456789", "NOTE"]);
    }

    #[test]
    fn a_wait_never_sees_restored_or_notice_cells_but_sees_what_replaces_them() {
        let mut vt = VirtualTerminal::new(6, 20);
        vt.process(b"SECRET-NEEDLE\r\n$ ");
        let history = round_trip(&vt);
        let mut fresh = VirtualTerminal::new(6, 20);
        fresh.seed_history(&history);
        fresh.print_notice("NOTICE-NEEDLE\r\n");
        assert!(fresh.capture_text(None).contains("SECRET-NEEDLE"));
        let seen = fresh.capture_text_fresh(None);
        assert!(
            !seen.contains("SECRET-NEEDLE") && !seen.contains("NOTICE-NEEDLE"),
            "{seen:?}"
        );
        fresh.process(b"\x1b[H\x1b[2JSECRET-NEEDLE again");
        assert!(
            fresh
                .capture_text_fresh(None)
                .contains("SECRET-NEEDLE again")
        );
    }

    #[test]
    fn a_notice_is_never_saved_so_restarts_do_not_stack_them() {
        let mut vt = VirtualTerminal::new(8, 40);
        vt.process(b"one\r\n");
        let mut next = VirtualTerminal::new(8, 40);
        next.seed_history(&round_trip(&vt));
        next.print_notice("shux: restored\r\n");
        next.process(b"two\r\n");
        let saved = PaneHistory::from_vt(&next);
        assert_eq!(logical(&saved.lines()), ["one", "two"]);
    }

    #[test]
    fn the_shell_behind_a_full_screen_program_is_what_is_saved() {
        let mut vt = VirtualTerminal::new(6, 20);
        vt.process(b"shell-line\r\n$ vim\r\n\x1b[?1049h\x1b[HVIM-FRAME");
        let saved = PaneHistory::from_vt(&vt);
        assert_eq!(logical(&saved.lines()), ["shell-line", "$ vim"]);
    }

    #[test]
    fn a_budget_drops_the_oldest_lines_first() {
        let mut vt = VirtualTerminal::new(5, 20);
        for i in 0..100 {
            vt.process(format!("line-{i}\r\n").as_bytes());
        }
        let full = PaneHistory::from_vt(&vt).encode(PANE, usize::MAX);
        let half = PaneHistory::from_vt(&vt).encode(PANE, full.len() / 2);
        assert!(half.len() <= full.len() / 2);
        let back = PaneHistory::decode(&half, PANE).unwrap();
        let text = logical(&back.lines());
        assert_eq!(text.last().map(String::as_str), Some("line-99"));
        assert!(!text.iter().any(|l| l == "line-0"));
        let none = PaneHistory::from_vt(&vt).encode(PANE, 1);
        assert_eq!(PaneHistory::decode(&none, PANE).unwrap().lines().len(), 0);
    }

    #[test]
    fn a_bad_file_is_refused_with_its_reason() {
        let mut vt = VirtualTerminal::new(5, 20);
        vt.process(b"a\r\nb\r\n");
        let good = PaneHistory::from_vt(&vt).encode(PANE, usize::MAX);
        let text = String::from_utf8(good.clone()).unwrap();
        let reason = |bytes: &[u8]| PaneHistory::decode(bytes, PANE).unwrap_err().reason();
        assert_eq!(reason(&good[..good.len() - 1]), "truncated");
        let mut lines: Vec<&str> = text.lines().collect();
        lines.pop();
        assert_eq!(reason((lines.join("\n") + "\n").as_bytes()), "truncated");
        assert_eq!(
            reason(text.replacen("\"schema\":2", "\"schema\":3", 1).as_bytes()),
            "future-schema"
        );
        assert_eq!(
            PaneHistory::decode(&good, "another-pane")
                .unwrap_err()
                .reason(),
            "wrong-pane"
        );
        assert_eq!(
            reason(text.replacen("\"cols\":20", "\"cols\":2000", 1).as_bytes()),
            "wrong-size"
        );
        assert_eq!(
            reason(text.replacen("\"rows\":5", "\"rows\":0", 1).as_bytes()),
            "wrong-size"
        );
        assert_eq!(reason(b"{not json\n"), "invalid");
        let line = |runs: &str| {
            format!(
                "{}\n{runs}\n",
                text.lines()
                    .next()
                    .unwrap()
                    .replacen("\"lines\":2", "\"lines\":1", 1)
            )
        };
        assert_eq!(
            reason(line(r#"{"runs":[[0,"a\u001b[2Jb"]]}"#).as_bytes()),
            "invalid"
        );
        assert_eq!(
            reason(line(r#"{"runs":[[0,null,{"mask":true,"cells":2}]]}"#).as_bytes()),
            "invalid"
        );
        assert_eq!(
            reason(line(r#"{"runs":[[0,"a",{"hyperlink":"http://x\u0007"}]]}"#).as_bytes()),
            "invalid"
        );
        assert_eq!(
            reason(line(r#"{"runs":[[3,"ab"],[2,"c"]]}"#).as_bytes()),
            "invalid"
        );
        assert_eq!(
            reason(line(r#"{"runs":[[19,"ab"]]}"#).as_bytes()),
            "invalid"
        );
        assert!(PaneHistory::decode(line(r#"{"runs":[[0,"ok"]]}"#).as_bytes(), PANE).is_ok());
    }

    #[test]
    fn a_deep_schema_one_file_restores_the_newest_rows_within_the_budget() {
        let mut vt = VirtualTerminal::new(2, 18);
        for i in 0..5_002 {
            vt.process(format!("\x1b[35mrow {i:04}\x1b[0m\r\n").as_bytes());
        }
        let encoded = PaneHistory::from_vt(&vt).encode(PANE, usize::MAX);
        let legacy =
            String::from_utf8(encoded)
                .unwrap()
                .replacen("\"schema\":2", "\"schema\":1", 1);
        let all =
            PaneHistory::decode(legacy.as_bytes(), PANE).expect("schema one can hold deep history");
        assert_eq!(all.rows().count(), 5_002);
        let suffix = PaneHistory::decode_with_limit(legacy.as_bytes(), PANE, 320).unwrap();
        let rows = suffix.lines();
        assert!(
            rows.len() > 1 && rows.len() < 10,
            "restore kept {} rows",
            rows.len()
        );
        assert_eq!(logical(&rows).last().map(String::as_str), Some("row 5001"));
        assert_eq!(rows.last().unwrap()[0].style.fg, Color::Indexed(5));
    }

    #[test]
    fn narrowing_keeps_deep_rows_and_their_width_through_restore() {
        let mut vt = VirtualTerminal::new(4, 120);
        let line = format!("\x1b[31m{}X\x1b[0m\r\n", "a".repeat(119));
        for _ in 0..400 {
            vt.process(line.as_bytes());
        }
        // A copy view near the live screen, opened from the oldest row.
        let anchors = vt.track_presented_reflow([(390, 0), (0, 119), (390, 0)]);
        vt.resize(4, 60);
        assert_eq!(vt.presented_reflow_anchors(&anchors)[1], Some((0, 119)));
        let row = vt.presented_row(0).unwrap();
        assert_eq!(row.len(), 120);
        assert_eq!(row[119].ch, 'X');
        let encoded = PaneHistory::from_vt(&vt).encode(PANE, usize::MAX);
        let decoded = PaneHistory::decode(&encoded, PANE).unwrap();
        let mut restored = VirtualTerminal::new(4, 60);
        restored.seed_history(&decoded);
        let row = restored.presented_row(0).unwrap();
        assert_eq!(row.len(), 120);
        assert_eq!(row[119].ch, 'X');
        assert_eq!(row[119].style.fg, Color::Indexed(1));
    }

    #[test]
    fn a_clear_moves_the_key_and_its_clear_count() {
        let mut vt = VirtualTerminal::new(5, 20);
        vt.process(b"x\r\n");
        let before = vt.history_key();
        vt.process(b"\x1b[3J");
        assert_eq!(vt.history_key().clears(), before.clears() + 1, "ED 3");
        let k = vt.history_key();
        vt.process(b"\x1bc");
        assert_eq!(vt.history_key().clears(), k.clears() + 1, "RIS");
        let k = vt.history_key();
        vt.process(b"\x1b]11;rgb:00/00/ff\x1b\\");
        assert_ne!(vt.history_key(), k, "a default colour alone");
        let k = vt.history_key();
        vt.process(b"\x1b[?1049h\x1b[3J");
        assert_eq!(
            vt.history_key().clears(),
            k.clears(),
            "ED 3 on the alternate screen"
        );
        vt.process(b"\x1bc");
        assert_eq!(
            vt.history_key().clears(),
            k.clears() + 1,
            "RIS leaves it and clears"
        );
    }

    #[test]
    fn a_styled_line_whose_wide_glyph_wrapped_comes_back() {
        for sgr in ["\x1b[31m", "\x1b[44m", "\x1b[1m"] {
            let mut vt = VirtualTerminal::new(5, 10);
            vt.process(format!("{sgr}xxxxxxxxx漢\x1b[0m\r\n$ ").as_bytes());
            let saved = PaneHistory::from_vt(&vt);
            let back = PaneHistory::decode(&saved.encode(PANE, usize::MAX), PANE)
                .unwrap_or_else(|e| panic!("{sgr:?}: a real screen must decode: {e}"));
            for (a, b) in saved.lines().iter().zip(back.lines()) {
                assert_eq!(a.cells, b.cells, "{sgr:?}");
                assert_eq!(a.wrapped, b.wrapped, "{sgr:?}");
                let gaps = |r: &Row| r.cells.iter().filter(|c| c.is_wide_gap()).count();
                assert_eq!(gaps(a), gaps(&b), "{sgr:?}");
            }
        }
    }

    #[test]
    fn a_linked_run_decodes_to_one_shared_link_not_a_copy_per_cell() {
        let url = format!("https://example.com/{}", "p".repeat(3000));
        let mut vt = VirtualTerminal::new(4, 40);
        vt.process(format!("\x1b]8;;{url}\x1b\\{}\x1b]8;;\x1b\\\r\n", "x".repeat(40)).as_bytes());
        let back = round_trip(&vt);
        let ext: Vec<_> = back.lines()[0]
            .cells
            .iter()
            .map(|c| c.extended.clone().expect("linked"))
            .collect();
        assert_eq!(ext[0].hyperlink.as_deref(), Some(url.as_str()));
        assert!(
            ext.iter().all(|e| std::sync::Arc::ptr_eq(e, &ext[0])),
            "each cell holds its own copy of the link"
        );
    }

    #[test]
    fn a_notice_row_partly_overwritten_is_still_never_saved() {
        let mut vt = VirtualTerminal::new(6, 30);
        vt.process(b"old\r\n");
        let mut next = VirtualTerminal::new(6, 30);
        next.seed_history(&round_trip(&vt));
        next.print_notice("shux: restored\r\n");
        next.process(b"\x1b[2;1HX$ ls\r\n");
        let saved = logical(&PaneHistory::from_vt(&next).lines());
        assert!(!saved.iter().any(|l| l.contains("restored")), "{saved:?}");
        assert!(saved.iter().any(|l| l == "X$ ls"), "{saved:?}");
    }

    #[test]
    fn a_notice_leaves_no_state_the_program_can_replay() {
        let mut vt = VirtualTerminal::new(6, 20);
        vt.print_notice("NOTICE\r\n");
        vt.process(b"\x1b[3b");
        assert_eq!(
            vt.capture_text_fresh(None).trim(),
            "",
            "REP repeated the notice's glyph"
        );
    }

    #[test]
    fn a_mark_the_program_joins_to_a_restored_glyph_is_fresh() {
        let mut vt = VirtualTerminal::new(6, 20);
        vt.process(b"old\r\n");
        let mut next = VirtualTerminal::new(6, 20);
        next.seed_history(&round_trip(&vt));
        next.process("\x1b[1;2H\u{301}".as_bytes());
        assert_eq!(next.capture_text_fresh(None).trim(), "o\u{301}");
    }

    #[test]
    fn a_full_screen_programs_colours_do_not_come_back_on_the_shell() {
        let mut vt = VirtualTerminal::new(6, 20);
        vt.process(b"\x1b]11;rgb:00/00/40\x1b\\$ vim\r\n");
        vt.process(b"\x1b[?1049h\x1b]11;rgb:80/00/00\x1b\\\x1b]10;rgb:ff/ff/00\x1b\\VIM");
        let mut fresh = VirtualTerminal::new(6, 20);
        fresh.seed_history(&round_trip(&vt));
        let want = TerminalDefaultColors {
            bg: Some([0, 0, 0x40]),
            ..Default::default()
        };
        assert_eq!(
            fresh.default_colors(),
            want,
            "the shell's colours, not vim's"
        );
    }

    #[test]
    fn what_follows_an_idle_prompt_is_saved_whole() {
        // bash and ble.sh mark no prompt end (133;B): prompt and later output
        // look alike, so nothing at the prompt is dropped.
        let prompt = "\x1b]133;A\x07$ ";
        let session = format!("{prompt}cmd\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07{prompt}");
        let saved = |tail: &str| {
            let mut vt = VirtualTerminal::new(6, 30);
            vt.process(format!("{session}{tail}").as_bytes());
            logical(&PaneHistory::from_vt(&vt).lines())
        };
        assert_eq!(saved(""), ["$ cmd", "out", "$"]);
        assert_eq!(
            saved("BG-1\r\nBG-2\r\nBG-PART"),
            ["$ cmd", "out", "$ BG-1", "BG-2", "BG-PART"],
            "a background job's output, its unfinished line too"
        );
    }
}
