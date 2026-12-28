//! Lays the history and the screen out again at a new width.
//!
//! Content wraps. Padding — the blanks after the last content cell, across
//! soft wraps, that an erase could have produced ([`crate::grid::is_padding`])
//! — never wraps and never adds a row: a line's last row keeps, in order, as
//! much of it as fits after the content, and the rest is dropped. A space
//! carrying anything an erase does not write is content.
//!
//! The pass reads packed cells, one page at a time, and holds one output row,
//! so its own memory does not grow with the history or with a line.

use std::collections::VecDeque;
use std::iter::Peekable;

use crate::cell::{Cell, CellMeta};
use crate::grid::Row;
use crate::packed_row::{self, DEFAULT_ATTRS, PackedCell, meta, width};
use crate::scrollback::{Record, Scrollback};

/// What follows a wide glyph.
const SECOND_CELL: PackedCell = (' ' as u32).to_le_bytes();
/// Rows between two tries at making room under the daemon-wide cap.
const SQUEEZE_ROWS: usize = 4_096;

/// Something that keeps its place in the text.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Mark {
    /// The first row of the old screen.
    Top,
    /// `after_print`: see [`crate::grid::ResizePoint`].
    Point {
        index: usize,
        after_print: bool,
    },
    Held {
        reader: usize,
        slot: usize,
    },
    Image(usize),
}

/// A mark on a source row, so many display columns in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pin {
    pub row: usize,
    pub col: usize,
    pub mark: Mark,
}

/// Where a mark landed. Rows count from the first one laid, dropped ones
/// included.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placed {
    pub mark: Mark,
    pub row: usize,
    pub col: usize,
    /// Just past the glyph at `col`, in the last column: a deferred wrap.
    pub past_glyph: bool,
}

/// Equal blanks that are padding until more content follows them.
struct Blanks {
    bg: [u8; 4],
    meta: u8,
    count: usize,
}

pub(crate) struct Rewrap<'a> {
    history: &'a mut Scrollback,
    limits: (usize, usize),
    cols: usize,
    pins: Peekable<std::vec::IntoIter<Pin>>,
    source_row: usize,
    squeeze_at: usize,
    /// Once the screen is being read: how many of the last rows laid can still
    /// end up on the new one. Older ones are history.
    screen_rows: Option<usize>,
    pub screen: VecDeque<(Record, Vec<u8>)>,
    pub rows: usize,
    pub dropped: usize,
    pub placed: Vec<Placed>,

    // The output row being filled: stored cells, then default blanks that are
    // stored only if something follows them.
    bytes: Vec<u8>,
    last_run: Option<usize>,
    stored: usize,
    blanks: usize,
    blank_meta: u8,
    content: usize,

    // The logical line being read, in display columns.
    open: bool,
    read: usize,
    laid: usize,
    padding: Vec<Blanks>,
    marks: Vec<(usize, Mark)>,
    next_mark: usize,

    /// Only count [`Self::rows`], until there are more than this.
    count_to: Option<usize>,
}

impl<'a> Rewrap<'a> {
    /// `pins` are in row order. `limits` are the history's bytes and rows.
    pub fn new(
        history: &'a mut Scrollback,
        limits: (usize, usize),
        cols: usize,
        pins: Vec<Pin>,
    ) -> Self {
        Self {
            history,
            limits,
            cols,
            pins: pins.into_iter().peekable(),
            source_row: 0,
            squeeze_at: 0,
            screen_rows: None,
            screen: VecDeque::new(),
            rows: 0,
            dropped: 0,
            placed: Vec::new(),
            bytes: Vec::new(),
            last_run: None,
            stored: 0,
            blanks: 0,
            blank_meta: 0,
            content: 0,
            open: false,
            read: 0,
            laid: 0,
            padding: Vec::new(),
            marks: Vec::new(),
            next_mark: usize::MAX,
            count_to: None,
        }
    }

    /// Whether `history` and the `screen` below it take at most `most` rows at
    /// `cols`. Reads them as a rewrap does and keeps nothing.
    pub fn fits_in(most: usize, history: Scrollback, screen: VecDeque<Row>, cols: usize) -> bool {
        let mut none = Scrollback::default();
        let mut pass = Rewrap::new(&mut none, (0, 0), cols, Vec::new());
        pass.count_to = Some(most);
        pass.read_history(history);
        pass.read_screen(screen, 0);
        pass.rows <= most
    }

    pub fn read_history(&mut self, mut source: Scrollback) {
        let mut unpacked = Vec::new();
        while let Some(slice) = source.pop_slice() {
            if self.count_to.is_some_and(|most| self.rows > most) {
                return;
            }
            let end = self.source_row + slice.rows();
            if !self.open
                && slice.fits(self.cols)
                && self.pins.peek().is_none_or(|pin| pin.row >= end)
            {
                self.rows += slice.rows();
                self.source_row = end;
                if self.count_to.is_none() {
                    self.dropped += self.history.push_slice(slice, self.limits);
                }
                continue;
            }
            slice.read(&mut unpacked, |record, bytes| self.read_row(record, bytes));
            self.history.recycle(slice.into_page());
        }
    }

    pub fn read_screen(&mut self, rows: VecDeque<Row>, new_rows: usize) {
        // Each old row can leave one blank row that gives way at the bottom.
        self.screen_rows = Some(new_rows + rows.len());
        let mut bytes = Vec::new();
        for row in rows {
            bytes.clear();
            let (encoded, tail_meta) = packed_row::encode(&row, &mut bytes);
            self.read_row(Record::of(&row, encoded, tail_meta), &bytes);
        }
        if self.open {
            self.end_line();
        }
    }

    /// Move the first screen rows that no longer fit `rows` into history.
    pub fn archive_above(&mut self, rows: usize) {
        while self.screen.len() > rows
            && let Some((record, bytes)) = self.screen.pop_front()
        {
            self.archive(record, &bytes);
        }
    }

    fn read_row(&mut self, mut record: Record, bytes: &[u8]) {
        let row = self.source_row;
        self.source_row += 1;
        if !self.open
            && !record.wrapped
            && usize::from(record.encoded) <= self.cols
            && record.tail_meta == CellMeta::default()
            && self.pins.peek().is_none_or(|pin| pin.row != row)
        {
            // Only its right padding changes.
            record.cols = self.cols;
            self.emit(record, bytes);
            return;
        }

        let end = text_end(&record, bytes);
        while let Some(pin) = self.pins.next_if(|pin| pin.row == row) {
            let at = self.read + pin.col.min(end);
            self.marks.push((at, pin.mark));
            self.next_mark = self.next_mark.min(at);
        }
        let content = usize::from(record.content);
        if content > 0 {
            for blanks in std::mem::take(&mut self.padding) {
                self.lay_blanks(&blanks);
            }
        }
        let mut col = 0;
        packed_row::runs(bytes, |attrs, cells| {
            let here = cells.len().min(end - col);
            let (text, rest) = cells[..here].split_at(content.saturating_sub(col).min(here));
            self.lay(attrs, text);
            for cell in rest {
                self.pad(background(attrs), meta(*cell), 1);
            }
            col += here;
        });
        if col < end {
            self.pad([0; 4], record.tail_meta.0, end - col);
        }
        self.read += end;
        self.open = record.wrapped;
        if !self.open {
            self.end_line();
        }
    }

    fn pad(&mut self, bg: [u8; 4], meta: u8, count: usize) {
        match self.padding.last_mut() {
            Some(last) if last.bg == bg && last.meta == meta => last.count += count,
            _ => self.padding.push(Blanks { bg, meta, count }),
        }
    }

    fn used(&self) -> usize {
        self.stored + self.blanks
    }

    /// Start a new row if this one is full, and say how much room it has.
    fn room(&mut self) -> usize {
        if self.used() == self.cols {
            self.close_row(true);
        }
        self.cols - self.used()
    }

    /// Lay blanks that turned out to be inside the text.
    fn lay_blanks(&mut self, blanks: &Blanks) {
        let mut left = blanks.count;
        while left > 0 {
            let n = left.min(self.room());
            self.settle_marks(n);
            self.store_blanks(blanks.bg, blanks.meta, n);
            self.laid += n;
            left -= n;
        }
    }

    /// Wrap content cells that share `attrs`.
    fn lay(&mut self, attrs: &[u8], mut cells: &[PackedCell]) {
        let all_narrow = cells.iter().fold(true, |all, c| all & (width(*c) == 1));
        while !cells.is_empty() {
            let narrow = if all_narrow {
                cells.len()
            } else {
                cells.iter().take_while(|c| width(**c) == 1).count()
            };
            let (mut text, rest) = cells.split_at(narrow);
            while !text.is_empty() {
                let (now, later) = text.split_at(text.len().min(self.room()));
                self.settle_marks(now.len());
                self.store(attrs, now);
                self.laid += now.len();
                let plain = attrs[..4] == [0; 4] && attrs[8..] == [0, 0];
                let last = now
                    .iter()
                    .rposition(|cell| !plain || !packed_row::is_blank(*cell));
                if let Some(last) = last {
                    self.content = self.used() - now.len() + last + 1;
                }
                text = later;
            }
            // A second cell comes with its glyph.
            let mut done = 1;
            if let Some(cell) = rest.first().filter(|cell| width(**cell) == 2) {
                let pairs = self.wide_pairs(attrs, rest);
                if pairs == 0 {
                    self.lay_wide(attrs, *cell);
                } else {
                    done = 2 * pairs;
                    self.settle_marks(done);
                    self.store(attrs, &rest[..done]);
                    self.laid += done;
                    self.content = self.used();
                }
            }
            cells = rest.get(done..).unwrap_or_default();
        }
    }

    /// How many wide glyphs `cells` starts with that fit this row and are
    /// stored just as [`Self::lay_wide`] would store them.
    fn wide_pairs(&mut self, attrs: &[u8], cells: &[PackedCell]) -> usize {
        if attrs != DEFAULT_ATTRS {
            return 0;
        }
        let pairs = cells.as_chunks::<2>().0.iter().take(self.room() / 2);
        pairs
            .take_while(|[glyph, second]| width(*glyph) == 2 && *second == SECOND_CELL)
            .count()
    }

    fn lay_wide(&mut self, attrs: &[u8], cell: PackedCell) {
        if self.cols == 1 {
            // It cannot be drawn: both its columns share this one, blank.
            self.room();
            self.settle_marks(2);
            self.store_blanks(background(attrs), 0, 1);
            self.laid += 2;
            return;
        }
        if self.room() == 1 {
            let gap = Cell::wide_gap(Cell::default()).meta.0;
            self.store_blanks([0; 4], gap, 1);
            self.close_row(true);
        }
        self.settle_marks(2);
        self.store(attrs, &[cell]);
        self.store(&DEFAULT_ATTRS, &[SECOND_CELL]);
        self.laid += 2;
        self.content = self.used();
    }

    /// Place the marks on the next `n` columns, which fit this row.
    fn settle_marks(&mut self, n: usize) {
        let end = self.laid + n;
        if self.next_mark >= end {
            return;
        }
        let (row, start) = (self.rows, self.used());
        self.next_mark = usize::MAX;
        for (at, mark) in std::mem::take(&mut self.marks) {
            if at < end {
                self.placed.push(Placed {
                    mark,
                    row,
                    col: (start + at - self.laid).min(self.cols - 1),
                    past_glyph: false,
                });
            } else {
                self.next_mark = self.next_mark.min(at);
                self.marks.push((at, mark));
            }
        }
    }

    /// Close the line's last row, with the padding that fits.
    ///
    /// Marks past the content count on along that row and clamp to its last
    /// column. One that printing left there becomes a deferred wrap when it
    /// lands on the edge, or when the clamp would put it on content.
    fn end_line(&mut self) {
        let end = self.used();
        for (at, mark) in std::mem::take(&mut self.marks) {
            let col = end + (at - self.laid);
            let printed = matches!(
                mark,
                Mark::Point {
                    after_print: true,
                    ..
                }
            );
            self.placed.push(Placed {
                mark,
                row: self.rows,
                col: col.min(self.cols - 1),
                past_glyph: printed && (col == self.cols || col > self.cols && end == self.cols),
            });
        }
        self.next_mark = usize::MAX;
        for blanks in std::mem::take(&mut self.padding) {
            let n = blanks.count.min(self.cols - self.used());
            self.store_blanks(blanks.bg, blanks.meta, n);
        }
        self.store_blanks([0; 4], 0, self.cols - self.used());
        self.close_row(false);
        (self.open, self.read, self.laid) = (false, 0, 0);
    }

    fn store_blanks(&mut self, bg: [u8; 4], meta: u8, n: usize) {
        if n == 0 {
            return;
        }
        if bg == [0; 4] {
            if self.blank_meta != meta {
                self.settle_blanks();
            }
            self.blanks += n;
            self.blank_meta = meta;
        } else {
            self.settle_blanks();
            let mut attrs = DEFAULT_ATTRS;
            attrs[4..8].copy_from_slice(&bg);
            self.store_run(&attrs, std::iter::repeat_n(packed_row::blank(meta), n));
        }
    }

    fn settle_blanks(&mut self) {
        let n = std::mem::take(&mut self.blanks);
        if n > 0 {
            let cell = packed_row::blank(self.blank_meta);
            self.store_run(&DEFAULT_ATTRS, std::iter::repeat_n(cell, n));
        }
    }

    fn store(&mut self, attrs: &[u8], cells: &[PackedCell]) {
        self.settle_blanks();
        self.store_run(attrs, cells.iter().copied());
    }

    fn store_run(&mut self, attrs: &[u8], cells: impl ExactSizeIterator<Item = PackedCell>) {
        let n = cells.len();
        // Packed attributes are self-delimiting, so a prefix is the whole.
        let run = self
            .last_run
            .filter(|run| packed_row::attrs(&self.bytes[*run..]).starts_with(attrs));
        match run {
            Some(run) => packed_row::grow_run(&mut self.bytes[run..], n),
            None => {
                self.last_run = Some(self.bytes.len());
                self.bytes.extend_from_slice(&n.to_le_bytes());
                self.bytes.extend_from_slice(attrs);
            }
        }
        for cell in cells {
            self.bytes.extend_from_slice(&cell);
        }
        self.stored += n;
    }

    /// Default blanks at the end are the row's tail, however they arrived.
    fn unstore_blanks(&mut self) {
        let Some(run) = self.last_run else {
            return;
        };
        let start = run + size_of::<usize>() + DEFAULT_ATTRS.len();
        if self.bytes.get(run + size_of::<usize>()..start) != Some(&DEFAULT_ATTRS[..]) {
            return;
        }
        let cells = self.bytes[start..].as_chunks::<4>().0;
        let Some(&last) = cells.last().filter(|cell| {
            packed_row::is_blank(**cell) && (self.blanks == 0 || self.blank_meta == meta(**cell))
        }) else {
            return;
        };
        let blanks = cells.iter().rev().take_while(|c| **c == last).count();
        let left = cells.len() - blanks;
        if left == 0 {
            self.bytes.truncate(run);
        } else {
            self.bytes.truncate(start + left * size_of::<PackedCell>());
            self.bytes[run..run + size_of::<usize>()].copy_from_slice(&left.to_le_bytes());
        }
        self.stored -= blanks;
        self.blanks += blanks;
        self.blank_meta = meta(last);
    }

    fn close_row(&mut self, wrapped: bool) {
        self.unstore_blanks();
        let tail_meta = if self.blanks > 0 {
            CellMeta(self.blank_meta)
        } else {
            CellMeta::default()
        };
        let record = Record::new(self.cols, self.stored, self.content, wrapped, tail_meta);
        let bytes = std::mem::take(&mut self.bytes);
        self.emit(record, &bytes);
        self.bytes = bytes;
        self.bytes.clear();
        self.last_run = None;
        (self.stored, self.blanks, self.content) = (0, 0, 0);
    }

    fn emit(&mut self, record: Record, bytes: &[u8]) {
        self.rows += 1;
        if self.count_to.is_some() {
            return;
        }
        if let Some(rows) = self.screen_rows {
            self.screen.push_back((record, bytes.to_vec()));
            self.archive_above(rows);
        } else {
            self.archive(record, bytes);
        }
    }

    fn archive(&mut self, record: Record, bytes: &[u8]) {
        if self.rows >= self.squeeze_at && !self.history.has_room(bytes.len()) {
            self.history.compress_sealed();
            self.squeeze_at = self.rows + SQUEEZE_ROWS;
        }
        self.dropped += self.history.push_packed(record, bytes, self.limits);
    }
}

fn background(attrs: &[u8]) -> [u8; 4] {
    [attrs[4], attrs[5], attrs[6], attrs[7]]
}

/// The cells of a source row that belong to the text: all but the gap a wide
/// glyph left at a soft wrap. Asked while reading, because a row can gain its
/// soft wrap after it was archived.
fn text_end(record: &Record, bytes: &[u8]) -> usize {
    let stored = usize::from(record.encoded);
    let tail = if stored < record.cols {
        record.tail_meta
    } else {
        CellMeta(bytes.last().copied().unwrap_or_default())
    };
    if !record.wrapped || !tail.is_wide_gap() {
        record.cols
    } else {
        stored.min(record.cols - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blanks count as content only once text follows them, which here is on
    /// the screen. The rows they fill are history all the same.
    #[test]
    fn a_long_blank_line_ending_on_screen_is_not_held_there() {
        let mut blank = Row::new(80);
        blank.wrapped = true;
        let mut source = Scrollback::default();
        for _ in 0..1_000 {
            source.push(&blank, usize::MAX, usize::MAX);
        }
        let mut last = Row::new(80);
        last[79].ch = 'x';

        let mut history = Scrollback::default();
        let mut pass = Rewrap::new(&mut history, (usize::MAX, usize::MAX), 40, Vec::new());
        pass.read_history(source);
        pass.read_screen(VecDeque::from([last]), 5);
        assert_eq!((pass.rows, pass.screen.len()), (2_002, 6));
        assert_eq!(history.len(), 1_996);
    }

    /// The count that decides about a rewrap is the number of rows it makes.
    #[test]
    fn a_count_is_what_the_rewrap_makes() {
        let mut vt = crate::VirtualTerminal::new(4, 30);
        for n in 0..200 {
            let (gap, glyphs) = (" ".repeat(n % 41), "宽e\u{301}字".repeat(n % 13));
            vt.process(format!("{n}{gap}\x1b[44m{glyphs}\x1b[K\x1b[m{gap}\r\n").as_bytes());
        }
        vt.process(b"the last line has no end");
        let kept = vt.kept();
        for cols in 1..=20 {
            let at = |most| kept.kept_at(4, cols, most, [(0, 0); 3]);
            let rows = at(usize::MAX).expect("no limit").0.presented_total_lines();
            assert!(rows > kept.presented_total_lines());
            assert!(at(rows).is_some(), "{rows} rows at {cols} columns");
            assert!(at(rows - 1).is_none(), "{rows} rows at {cols} columns");
        }
    }
}
