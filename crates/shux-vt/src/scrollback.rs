//! Byte-budgeted history above the mutable terminal screen.

use std::collections::VecDeque;
use std::mem::size_of;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::CellMeta;
use crate::{
    grid::{Row, is_padding},
    packed_row,
};

pub const DEFAULT_HISTORY_BYTES: usize = 50_000_000;
const PAGE_BYTES: usize = 32 * 1024;
const PAGE_ROWS: usize = 64;
const LZ4_BOUND: usize = lz4_flex::block::get_maximum_output_size(PAGE_BYTES);

/// A logical line of up to this many rows is always rewrapped whole. A resize
/// rewraps only part of a longer one, which bounds the work.
const MAX_LINE_ROWS: usize = 1_000;

/// Shared reservations for scrollback pages. A page carries its reservation
/// until every reader releases it, even after eviction or pane close.
#[derive(Debug, Clone)]
pub struct HistoryBudget(Arc<Budget>);

#[derive(Debug)]
struct Budget {
    limit: AtomicUsize,
    used: AtomicUsize,
    pressured: AtomicBool,
}

impl HistoryBudget {
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(Budget {
            limit: AtomicUsize::new(limit),
            used: AtomicUsize::new(0),
            pressured: AtomicBool::new(false),
        }))
    }

    pub fn set_limit(&self, bytes: usize) {
        self.0.limit.store(bytes, Ordering::Relaxed);
    }

    pub fn used(&self) -> usize {
        self.0.used.load(Ordering::Relaxed)
    }

    /// Leave room for several new pages after admission hits the cap, so
    /// the writer can keep growing between background compression passes.
    pub fn take_pressure_target(&self) -> Option<usize> {
        if !self.0.pressured.load(Ordering::Relaxed)
            || !self.0.pressured.swap(false, Ordering::Relaxed)
        {
            return None;
        }
        let limit = self.0.limit.load(Ordering::Relaxed);
        Some(limit - (4 * PAGE_BYTES).min(limit / 16))
    }

    fn reserve(&self, bytes: usize) -> bool {
        let mut used = self.used();
        loop {
            let Some(next) = used.checked_add(bytes) else {
                return false;
            };
            if next > self.0.limit.load(Ordering::Relaxed) {
                return false;
            }
            match self.0.used.compare_exchange_weak(
                used,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(current) => used = current,
            }
        }
    }
}

#[derive(Debug)]
struct Reservation {
    budget: HistoryBudget,
    bytes: AtomicUsize,
}

impl Reservation {
    fn new(budget: HistoryBudget, bytes: usize) -> Self {
        Self {
            budget,
            bytes: AtomicUsize::new(bytes),
        }
    }

    fn release(&self, bytes: usize) {
        self.bytes.fetch_sub(bytes, Ordering::Relaxed);
        self.budget.0.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget
            .0
            .used
            .fetch_sub(*self.bytes.get_mut(), Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy)]
struct Record {
    start: usize,
    end: usize,
    cols: usize,
    reflow_width: u16,
    reflow_content: u16,
    wrapped: bool,
    tail_meta: CellMeta,
}

impl Record {
    fn logical_bytes(self) -> usize {
        self.end - self.start + size_of::<Self>()
    }

    fn of(row: &Row, encoded_cols: usize, tail_meta: CellMeta) -> Self {
        let cells = row.reflow_cells();
        let content = cells[..encoded_cols.min(cells.len())]
            .iter()
            .rposition(|cell| !is_padding(cell))
            .map_or(0, |index| index + 1);
        Self {
            start: 0,
            end: 0,
            cols: row.len(),
            reflow_width: u16::try_from(cells.len()).unwrap_or(u16::MAX),
            reflow_content: u16::try_from(content).unwrap_or(u16::MAX),
            wrapped: row.wrapped,
            tail_meta,
        }
    }
}

#[derive(Debug)]
enum Payload {
    Hot(Vec<u8>),
    Cold { block: Box<[u8]>, len: usize },
}

#[derive(Debug)]
pub(crate) struct Page {
    rows: Vec<Record>,
    payload: RwLock<Payload>,
    compression_tried: AtomicBool,
    reservation: Option<Reservation>,
    max_content_cols: usize,
    wrapped: bool,
}

impl Page {
    fn new(budget: Option<HistoryBudget>) -> Self {
        Self {
            rows: Vec::new(),
            payload: RwLock::new(Payload::Hot(Vec::new())),
            compression_tried: AtomicBool::new(false),
            reservation: budget.map(|budget| Reservation::new(budget, 0)),
            max_content_cols: 0,
            wrapped: false,
        }
    }

    fn append(&mut self, mut record: Record, bytes: &[u8], content_cols: usize) -> Option<Record> {
        let Payload::Hot(data) = self.payload.get_mut().expect("history page lock") else {
            return None;
        };
        let row_capacity = self
            .rows
            .capacity()
            .max((self.rows.len() + 1).next_power_of_two());
        let data_capacity = data
            .capacity()
            .max((data.len() + bytes.len()).next_power_of_two());
        if let Some(reservation) = &mut self.reservation {
            // The ring entry and its copies held by readers accompany the page.
            let want = size_of::<Page>()
                + 3 * size_of::<Slice>()
                + row_capacity * size_of::<Record>()
                + data_capacity;
            let charged = reservation.bytes.get_mut();
            let growth = want.saturating_sub(*charged);
            if growth > 0 && !reservation.budget.reserve(growth) {
                return None;
            }
            *charged += growth;
        }
        if row_capacity > self.rows.capacity() {
            self.rows.reserve_exact(row_capacity - self.rows.len());
        }
        if data_capacity > data.capacity() {
            data.reserve_exact(data_capacity - data.len());
        }
        record.start = data.len();
        record.end = data.len() + bytes.len();
        let can_trim_at = if record.tail_meta == CellMeta::default() {
            content_cols
        } else {
            record.cols
        };
        self.max_content_cols = self.max_content_cols.max(can_trim_at);
        self.wrapped |= record.wrapped;
        self.rows.push(record);
        data.extend_from_slice(bytes);
        Some(record)
    }

    pub(crate) fn compress(&self) {
        if self.compression_tried.swap(true, Ordering::Relaxed) {
            return;
        }
        let payload = self.payload.read().expect("history page lock");
        let Payload::Hot(data) = &*payload else {
            return;
        };
        if data.is_empty() || data.len() > PAGE_BYTES {
            return;
        }
        let len = data.len();
        let capacity = data.capacity();
        let mut compressed = [0; LZ4_BOUND];
        let Ok(size) = lz4_flex::block::compress_into(data, &mut compressed) else {
            return;
        };
        if size >= len {
            return;
        }
        drop(payload);
        let mut payload = self.payload.write().expect("history page lock");
        // Release the old heap allocation before installing its smaller
        // replacement. The bounded workspace is on the worker's stack.
        *payload = Payload::Hot(Vec::new());
        *payload = Payload::Cold {
            block: compressed[..size].into(),
            len,
        };
        if let Some(reservation) = &self.reservation {
            reservation.release(capacity - size);
        }
    }
}

#[derive(Debug, Clone)]
struct Slice {
    page: Arc<Page>,
    /// Stable index of the first row in the slice inside this ring.
    first: usize,
    start: usize,
    end: usize,
    last_wrap_override: Option<(usize, bool)>,
}

#[derive(Debug)]
struct ReadCache {
    page: Arc<Page>,
    bytes: Vec<u8>,
    _reservation: Option<Reservation>,
}

/// End pages can be partially retained. Sealed pages are shared with readers,
/// and only the owner of the newest page can extend it.
#[derive(Debug, Default)]
pub(crate) struct Scrollback {
    pages: VecDeque<Slice>,
    len: usize,
    logical_bytes: usize,
    /// Reuse one retired page. Bigger allocations are released immediately.
    free: Option<Page>,
    cache: Arc<Mutex<VecDeque<ReadCache>>>,
    scratch: Vec<u8>,
    scratch_reservation: Option<Reservation>,
    budget: Option<HistoryBudget>,
}

impl Clone for Scrollback {
    fn clone(&self) -> Self {
        Self {
            pages: self.pages.clone(),
            len: self.len,
            logical_bytes: self.logical_bytes,
            free: None,
            // A deep scan must neither lock nor evict the renderer's cache.
            cache: Arc::default(),
            scratch: Vec::new(),
            scratch_reservation: None,
            budget: self.budget.clone(),
        }
    }
}

impl Scrollback {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn logical_bytes(&self) -> usize {
        self.logical_bytes
    }

    fn slice_at(&self, index: usize) -> Option<(&Slice, usize)> {
        if index >= self.len {
            return None;
        }
        let position = self.first() + index;
        let slice = &self.pages[self.pages.partition_point(|p| p.first <= position) - 1];
        Some((slice, slice.start + position - slice.first))
    }

    pub(crate) fn display_cols(&self, index: usize, cols: usize) -> Option<usize> {
        let (slice, record) = self.slice_at(index)?;
        Some(if slice.fits(cols) {
            cols
        } else {
            slice.page.rows[record].cols
        })
    }

    /// Whether `row`, or the wrapped row it continues, is not laid out at `cols`.
    pub(crate) fn stale(&self, row: usize, cols: usize) -> bool {
        self.display_cols(row, cols) != Some(cols)
            || row > 0 && self.continues(row - 1) && self.display_cols(row - 1, cols) != Some(cols)
    }

    pub(crate) fn set_budget(&mut self, budget: HistoryBudget) {
        debug_assert!(self.len == 0);
        self.budget = Some(budget);
    }

    pub(crate) fn take(&mut self) -> Self {
        let budget = self.budget.clone();
        std::mem::replace(
            self,
            Self {
                budget,
                ..Self::default()
            },
        )
    }

    /// The rows a resize rewraps for a live screen of `rows`, leaving `self`
    /// with them and returning everything older. The cut falls where a fresh
    /// wrap starts a row too. Pages of fitting hard lines stay archived as
    /// well, because only their default right padding changes.
    pub(crate) fn take_reflow_prefix(&mut self, cols: usize, rows: usize) -> Self {
        let (mut start, mut need) = (self.len, rows);
        while need > 0 && start > 0 {
            let line = self.line_start(start, need, cols);
            need = need.saturating_sub(self.rows_at(line..start, cols));
            start = line;
        }
        let mut prefix = Self {
            budget: self.budget.clone(),
            cache: self.cache.clone(),
            ..Self::default()
        };
        self.move_prefix_to(start, &mut prefix);
        while let Some(front) = self.pages.front().filter(|slice| slice.fits(cols)) {
            let rows = front.end - front.start;
            self.move_prefix_to(rows, &mut prefix);
        }
        prefix
    }

    /// The rows to rewrap for a held view of `rows` whose top is column `col`
    /// of row `top`: whole logical lines, unless one is huge. Empty if none of
    /// them changes.
    pub(crate) fn reflow_view(
        &self,
        (top, col): (usize, usize),
        rows: usize,
        cols: usize,
    ) -> Range<usize> {
        let start = self.line_start(top + 1, 1, cols);
        let mut end = top;
        let mut rewrap = start < top;
        // The view's first row can begin before its top, and its first line
        // gives up the `col` columns above it.
        let mut need = rows + 1 + col.div_ceil(cols);
        while let Some((slice, _)) = self.slice_at(end).filter(|_| need > 0) {
            rewrap |= !slice.fits(cols);
            let line = end..self.line_end(end);
            need = need.saturating_sub(self.rows_at(line.clone(), cols));
            end = line.end;
        }
        start..if rewrap { end } else { start }
    }

    fn record(&self, row: usize) -> Option<Record> {
        self.slice_at(row).map(|(slice, index)| slice.record(index))
    }

    fn continues(&self, row: usize) -> bool {
        self.record(row).is_some_and(|record| record.wrapped)
    }

    fn text_width(&self, row: usize) -> usize {
        self.record(row)
            .map_or(0, |record| record.reflow_width.into())
    }

    /// The first row of the logical line that row `end - 1` is on. In a huge
    /// line, the last row that leaves `rows` full rows at `cols` before `end`
    /// and lies a multiple of `cols` from the line's true start.
    fn line_start(&self, end: usize, rows: usize, cols: usize) -> usize {
        let start = (0..end - 1)
            .rev()
            .find(|&above| !self.continues(above))
            .map_or(0, |above| above + 1);
        if end - start <= MAX_LINE_ROWS {
            return start;
        }
        let mut left: usize = (start..end).map(|row| self.text_width(row)).sum();
        let (mut offset, mut latest, mut cut) = (0, start, start);
        for row in start..end {
            if left < rows * cols {
                break;
            }
            latest = row;
            if offset % cols == 0 {
                cut = row;
            }
            let width = self.text_width(row);
            offset += width;
            left -= width;
        }
        // Wide glyphs can leave no such row nearby.
        if latest - cut > MAX_LINE_ROWS {
            latest
        } else {
            cut
        }
    }

    /// The row after the logical line `row` is on, or after its next
    /// [`MAX_LINE_ROWS`] rows.
    fn line_end(&self, row: usize) -> usize {
        let limit = self.len.min(row + MAX_LINE_ROWS);
        (row..limit)
            .find(|&row| !self.continues(row))
            .map_or(limit, |last| last + 1)
    }

    /// Rows the text in `line` is sure to fill at `cols`, without decoding it.
    /// Trailing erase-style padding never adds a row, and a line that goes on
    /// after `line` counts only for its full rows: all of them if `line` is all
    /// padding. A chunk cut from inside a line counts at least one, so a resize
    /// never walks a huge line without spending its row budget.
    fn rows_at(&self, line: Range<usize>, cols: usize) -> usize {
        let cut = line.start > 0 && self.continues(line.start - 1);
        let (mut width, mut content, mut open) = (0, 0, false);
        for record in line.filter_map(|row| self.record(row)) {
            if record.reflow_content != 0 {
                content = width + usize::from(record.reflow_content);
            }
            width += usize::from(record.reflow_width);
            open = record.wrapped;
        }
        // In a single column, a wide glyph's two cells share one row.
        let cols = cols.max(2);
        let rows = if !open {
            content.div_ceil(cols).max(1)
        } else if content == 0 {
            width / cols
        } else {
            content / cols
        };
        rows.max(usize::from(cut))
    }

    pub(crate) fn move_prefix_to(&mut self, mut count: usize, dest: &mut Self) {
        if dest.len == 0 && count == self.len {
            *dest = self.take();
            return;
        }
        while count > 0 {
            let front = self.pages.front_mut().expect("history prefix is in range");
            let rows = count.min(front.end - front.start);
            let mut prefix = if rows == front.end - front.start {
                self.pages.pop_front().expect("history prefix page")
            } else {
                let mut prefix = front.clone();
                prefix.end = front.start + rows;
                prefix.last_wrap_override = None;
                front.start += rows;
                front.first += rows;
                prefix
            };
            let bytes = prefix.logical_bytes();
            self.len -= rows;
            self.logical_bytes -= bytes;
            prefix.first = dest.first() + dest.len;
            dest.len += rows;
            dest.logical_bytes += bytes;
            dest.pages.push_back(prefix);
            count -= rows;
        }
    }

    pub(crate) fn release_oldest_page(&mut self, include_shared: bool) -> usize {
        self.free = None;
        self.scratch = Vec::new();
        self.scratch_reservation = None;
        if let Some(slice) = self.pages.front() {
            self.forget_cached(&slice.page);
            if !include_shared && Arc::strong_count(&slice.page) > 1 {
                return 0;
            }
        }
        let Some(slice) = self.pages.pop_front() else {
            return 0;
        };
        let count = slice.end - slice.start;
        self.len -= count;
        self.logical_bytes -= slice.logical_bytes();
        count
    }

    fn first(&self) -> usize {
        self.pages.front().map_or(0, |slice| slice.first)
    }

    pub(crate) fn row(&self, index: usize) -> Option<Row> {
        let (slice, index) = self.slice_at(index)?;
        let r = slice.record(index);
        let payload = slice.page.payload.read().expect("history page lock");
        match &*payload {
            Payload::Hot(data) => {
                packed_row::decode(&data[r.start..r.end], r.cols, r.wrapped, r.tail_meta)
            }
            Payload::Cold { block, len } => {
                let mut cache = self.cache.lock().expect("history cache lock");
                let cached = cache
                    .iter()
                    .position(|entry| Arc::ptr_eq(&entry.page, &slice.page));
                let entry = if let Some(index) = cached {
                    cache.remove(index).expect("checked cached page")
                } else {
                    if cache.len() == 2 {
                        cache.pop_front();
                    }
                    let reservation = if let Some(budget) = &self.budget {
                        let cache_bytes = len + size_of::<ReadCache>();
                        if !budget.reserve(cache_bytes) {
                            let mut scratch = [0; PAGE_BYTES];
                            let n = lz4_flex::block::decompress_into(block, &mut scratch[..*len])
                                .ok()?;
                            return packed_row::decode(
                                scratch.get(..n)?.get(r.start..r.end)?,
                                r.cols,
                                r.wrapped,
                                r.tail_meta,
                            );
                        }
                        Some(Reservation::new(budget.clone(), cache_bytes))
                    } else {
                        None
                    };
                    let bytes = lz4_flex::block::decompress(block, *len).ok()?;
                    ReadCache {
                        page: Arc::clone(&slice.page),
                        bytes,
                        _reservation: reservation,
                    }
                };
                let row = packed_row::decode(
                    &entry.bytes[r.start..r.end],
                    r.cols,
                    r.wrapped,
                    r.tail_meta,
                );
                cache.push_back(entry);
                row
            }
        }
    }

    pub(crate) fn push(&mut self, row: &Row, byte_limit: usize, row_limit: usize) -> usize {
        if row_limit == 0
            || byte_limit == 0
            || self
                .budget
                .as_ref()
                .is_some_and(|b| b.0.limit.load(Ordering::Relaxed) == 0)
        {
            let gone = self.len + 1;
            if self.len > 0 {
                self.take();
            }
            return gone;
        }
        let mut bytes = std::mem::take(&mut self.scratch);
        let scratch = self.scratch_reservation.take();
        bytes.clear();
        let (content_cols, tail_meta) = packed_row::encode(row, &mut bytes);
        let record = Record::of(row, content_cols, tail_meta);
        let mut dropped = 0;
        loop {
            if let Some(record) = self.try_append(record, &bytes, content_cols) {
                self.len += 1;
                self.logical_bytes += record.logical_bytes();
                dropped += self.trim(byte_limit, row_limit);
                break;
            }
            if let Some(budget) = &self.budget
                && budget.used() != 0
            {
                budget.0.pressured.store(true, Ordering::Relaxed);
            }
            let removed = self.release_oldest_page(true);
            dropped += removed;
            if removed == 0 {
                // No page can accommodate this row. The archive is empty, so
                // discarding it advances the visible absolute origin by one.
                dropped += 1;
                break;
            }
        }
        if bytes.capacity() <= PAGE_BYTES {
            if scratch
                .as_ref()
                .is_some_and(|charge| charge.bytes.load(Ordering::Relaxed) >= bytes.capacity())
            {
                self.scratch = bytes;
                self.scratch_reservation = scratch;
            } else if let Some(budget) = &self.budget {
                drop(scratch);
                if budget.reserve(bytes.capacity()) {
                    self.scratch_reservation =
                        Some(Reservation::new(budget.clone(), bytes.capacity()));
                    self.scratch = bytes;
                }
            } else {
                self.scratch = bytes;
            }
        }
        dropped
    }

    fn try_append(&mut self, record: Record, bytes: &[u8], content_cols: usize) -> Option<Record> {
        let appended = self.pages.back_mut().and_then(|tail| {
            let end = tail.end;
            let page = Arc::get_mut(&mut tail.page)?;
            if end != page.rows.len() || end >= PAGE_ROWS || tail.last_wrap_override.is_some() {
                return None;
            }
            if page
                .rows
                .last()
                .is_some_and(|r| r.end + bytes.len() > PAGE_BYTES)
            {
                return None;
            }
            let record = page.append(record, bytes, content_cols)?;
            tail.end += 1;
            Some(record)
        });
        if appended.is_some() {
            return appended;
        }
        let first = self.first() + self.len;
        let mut page = self
            .free
            .take()
            .unwrap_or_else(|| Page::new(self.budget.clone()));
        let record = page.append(record, bytes, content_cols)?;
        self.pages.push_back(Slice {
            page: Arc::new(page),
            first,
            start: 0,
            end: 1,
            last_wrap_override: None,
        });
        Some(record)
    }

    pub(crate) fn trim(&mut self, bytes: usize, rows: usize) -> usize {
        let old = self.len;
        while self.logical_bytes > bytes || self.len > rows {
            let Some(front) = self.pages.front_mut() else {
                break;
            };
            let r = front.page.rows[front.start];
            front.start += 1;
            front.first += 1;
            self.logical_bytes -= r.logical_bytes();
            self.len -= 1;
            if front.start == front.end
                && let Some(slice) = self.pages.pop_front()
            {
                self.recycle(slice.page);
            }
        }
        old - self.len
    }

    pub(crate) fn pop(&mut self) -> Option<Row> {
        let row = self.row(self.len.checked_sub(1)?)?;
        let tail = self.pages.back_mut()?;
        tail.end -= 1;
        self.logical_bytes -= tail.page.rows[tail.end].logical_bytes();
        self.len -= 1;
        if tail.end == tail.start
            && let Some(slice) = self.pages.pop_back()
        {
            self.recycle(slice.page);
        }
        Some(row)
    }

    pub(crate) fn consume_first(&mut self) -> Option<Row> {
        let row = self.row(0)?;
        self.trim(self.logical_bytes, self.len - 1);
        self.free = None;
        Some(row)
    }

    fn recycle(&mut self, page: Arc<Page>) {
        self.forget_cached(&page);
        if let Ok(mut page) = Arc::try_unwrap(page) {
            let payload = page.payload.get_mut().expect("history page lock");
            match payload {
                Payload::Hot(data) if data.capacity() <= PAGE_BYTES => data.clear(),
                Payload::Cold { .. } => return,
                _ => return,
            }
            page.rows.clear();
            page.max_content_cols = 0;
            page.wrapped = false;
            page.compression_tried.store(false, Ordering::Relaxed);
            self.free = Some(page);
        }
    }

    fn forget_cached(&self, page: &Arc<Page>) {
        self.cache
            .lock()
            .expect("history cache lock")
            .retain(|entry| !Arc::ptr_eq(&entry.page, page));
    }

    pub(crate) fn set_last_wrap(&mut self, wrapped: bool) {
        let Some(tail) = self.pages.back_mut() else {
            return;
        };
        let i = tail.end - 1;
        let current = tail
            .last_wrap_override
            .filter(|(index, _)| *index == i)
            .map_or(tail.page.rows[i].wrapped, |(_, value)| value);
        if current == wrapped {
            return;
        }
        if let Some(page) = Arc::get_mut(&mut tail.page) {
            page.rows[i].wrapped = wrapped;
            page.wrapped |= wrapped;
            tail.last_wrap_override = None;
        } else {
            tail.last_wrap_override = Some((i, wrapped));
        }
    }

    /// See only pages before the hot tail. Locking for a compression swap
    /// happens after encoding, and does not involve the outer grid lock.
    pub(crate) fn cold_candidates(&self, limit: usize) -> impl Iterator<Item = Arc<Page>> + '_ {
        self.pages
            .iter()
            .rev()
            .skip(2)
            .filter(|slice| !slice.page.compression_tried.load(Ordering::Relaxed))
            .take(limit)
            .map(|slice| Arc::clone(&slice.page))
    }
}

impl Slice {
    fn record(&self, index: usize) -> Record {
        let mut record = self.page.rows[index];
        if let Some((_, wrapped)) = self.last_wrap_override.filter(|(i, _)| *i == index) {
            record.wrapped = wrapped;
        }
        record
    }

    fn logical_bytes(&self) -> usize {
        self.page.rows[self.end - 1].end - self.page.rows[self.start].start
            + (self.end - self.start) * size_of::<Record>()
    }

    fn fits(&self, cols: usize) -> bool {
        self.last_wrap_override.is_none()
            && !self.page.wrapped
            && self.page.max_content_cols <= cols
    }
}

/// One sealed history page that can be compressed outside the terminal lock.
pub struct HistoryCompression(pub(crate) Arc<Page>);

impl HistoryCompression {
    pub fn run(self) {
        self.0.compress();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Color, VirtualTerminal};

    #[test]
    fn a_resize_cuts_a_huge_line_without_changing_its_text() {
        let text: String = (0..200_000u32)
            .map(|at| {
                if at % 40 >= 20 {
                    ' '
                } else {
                    (b'a' + (at % 25) as u8) as char
                }
            })
            .collect();
        let mut vt = VirtualTerminal::new(10, 4);
        vt.process(text.as_bytes());
        let held = vt.track_presented_reflow([(8_000, 0); 3]);
        for cols in [7, 9] {
            vt.resize(10, cols);
            let rows: Vec<_> = (0..vt.presented_total_lines())
                .map(|row| vt.presented_row(row).expect("retained row").into_owned())
                .collect();
            let got: String = rows
                .iter()
                .flat_map(|row| row.reflow_cells().iter().map(|cell| cell.ch))
                .collect();
            assert!(
                got.trim_end() == text.trim_end(),
                "text changed at {cols} columns"
            );
            let rewrapped = rows.iter().filter(|row| row.len() == cols).count();
            assert!(rewrapped < 3_000, "rewrapped into {rewrapped} rows");
            let (top, _) = vt.presented_reflow_anchors(&held)[0].expect("held row");
            assert!(
                rows[top..top + 10]
                    .iter()
                    .all(|row| row.reflow_cells().len() == cols)
            );
        }
    }

    fn row(text: &str) -> Row {
        let mut vt = VirtualTerminal::new(2, 120);
        vt.process(text.as_bytes());
        vt.grid().visible_row(0).clone()
    }

    fn unfinished_line(cols: usize, head: &str, fill: &str, rows: usize) -> Scrollback {
        let mut history = Scrollback::default();
        for at in 0..rows {
            let mut vt = VirtualTerminal::new(2, cols);
            vt.process(if at == 0 { head } else { fill }.as_bytes());
            let mut row = vt.grid().visible_row(0).clone();
            row.wrapped = true;
            history.push(&row, usize::MAX, usize::MAX);
        }
        history
    }

    #[test]
    fn a_resize_takes_only_the_end_of_a_huge_blank_line() {
        let mut history = unfinished_line(10, "A", "", 20_000);
        let view = history.reflow_view((0, 0), 10, 11);
        assert!(view.len() <= 3 * MAX_LINE_ROWS, "view rewraps {view:?}");
        history.take_reflow_prefix(11, 10);
        assert!(history.len() <= 3 * MAX_LINE_ROWS, "{}", history.len());
    }

    #[test]
    fn a_resize_to_one_column_takes_only_the_rows_it_shows() {
        let mut history = unfinished_line(1, "a", "a", 5_000);
        history.take_reflow_prefix(1, 20);
        assert!(history.len() <= 100, "{}", history.len());
    }

    #[test]
    fn growing_taller_rejoins_a_line_wrapped_across_pages() {
        let mut vt = VirtualTerminal::new(10, 80);
        vt.process("a\r\n".repeat(PAGE_ROWS - 1).as_bytes());
        vt.process(format!("{}{}\r\n", "X".repeat(80), "Y".repeat(20)).as_bytes());
        vt.process(format!("{}b", "b\r\n".repeat(29)).as_bytes());
        vt.resize(10, 100);
        vt.resize(31, 100);
        let torn: Vec<usize> = (0..vt.presented_total_lines())
            .filter_map(|at| vt.presented_row(at))
            .map(|row| row.cells.iter().map(|cell| cell.ch).collect::<String>())
            .filter(|line| line.contains('Y'))
            .map(|line| line.matches('X').count())
            .collect();
        assert_eq!(torn, [80], "the wrapped line is torn");
    }

    #[test]
    fn byte_limit_evicts_the_oldest_row_and_retains_cell_metadata() {
        let mut first = row("first");
        first[0].mark_notice();
        let mut last = row("\x1b[38;2;40;50;60m界e\u{301}\x1b[4:3m!");
        last[0].mark_restored();
        last.wrapped = true;
        let budget = {
            let mut data = Vec::new();
            packed_row::encode(&last, &mut data);
            data.len() + size_of::<Record>()
        };
        let mut history = Scrollback::default();
        history.push(&first, budget, usize::MAX);
        assert_eq!(history.push(&last, budget, usize::MAX), 1);
        let got = history.row(0).unwrap();
        assert_eq!(got.cells, last.cells);
        assert_eq!(got[0].style.fg, Color::Rgb(40, 50, 60));
        assert!(got[0].is_restored());
        assert!(got[1].is_wide_continuation());
        assert!(got.wrapped);
        assert_eq!(history.logical_bytes, budget);
    }

    #[test]
    fn reservations_cover_pages_held_after_the_writer_closes() {
        let budget = HistoryBudget::new(10_000);
        let mut a = Scrollback::default();
        a.set_budget(budget.clone());
        let line = row("compiling shux");
        a.push(&line, usize::MAX, usize::MAX);
        let occupied = budget.used();
        let reader = a.clone();
        assert_eq!(a.release_oldest_page(false), 0);
        assert_eq!(a.len(), 1);
        drop(a);
        let held = budget.used();
        assert!(held > 0 && held <= occupied);
        let mut b = Scrollback::default();
        b.set_budget(budget.clone());
        budget.set_limit(held);
        assert_eq!(b.push(&line, usize::MAX, usize::MAX), 1);
        assert_eq!(b.len(), 0);
        drop(reader);
        assert_eq!(budget.used(), 0);
        assert_eq!(b.push(&line, usize::MAX, usize::MAX), 0);
        assert_eq!(b.len(), 1);
        assert_eq!(budget.used(), held);
    }

    #[test]
    fn a_busy_writer_requests_shared_eviction_before_losing_its_only_page() {
        let budget = HistoryBudget::new(200_000);
        let mut idle = Scrollback::default();
        let mut active = Scrollback::default();
        idle.set_budget(budget.clone());
        active.set_budget(budget.clone());
        let line = row("Compiling a dependency");
        for _ in 0..3 * PAGE_ROWS {
            idle.push(&line, usize::MAX, usize::MAX);
        }
        for _ in 0..PAGE_ROWS {
            active.push(&line, usize::MAX, usize::MAX);
        }
        let limit = budget.used();
        budget.set_limit(limit);
        active.push(&line, usize::MAX, usize::MAX);
        assert!(
            budget
                .take_pressure_target()
                .is_some_and(|target| target < limit),
            "needed capacity from the shared budget"
        );
        assert_eq!(budget.take_pressure_target(), None);
        assert_eq!(idle.release_oldest_page(false), PAGE_ROWS);
        for _ in 0..PAGE_ROWS + 1 {
            active.push(&line, usize::MAX, usize::MAX);
        }
        assert!(
            active.len() > PAGE_ROWS,
            "the active pane could not grow past one page"
        );
    }

    #[test]
    fn a_background_reader_does_not_fragment_new_output() {
        let mut history = Scrollback::default();
        let line = row("build output");
        history.push(&line, usize::MAX, usize::MAX);
        let reader = history.clone();
        for _ in 0..2 * PAGE_ROWS {
            history.push(&line, usize::MAX, usize::MAX);
        }
        assert_eq!(reader.len(), 1);
        assert_eq!(history.pages.len(), 3);
    }

    #[test]
    fn colored_build_log_page_storage_stays_within_budget() {
        let mut vt = VirtualTerminal::new(4, 120);
        let mut history = Scrollback::default();
        let crates = ["serde", "tokio", "tracing", "clap", "shux-vt", "shux"];
        for i in 0..4 * PAGE_ROWS {
            let name = crates[i % crates.len()];
            let log = format!(
                "\x1b[32mL{i:06}\x1b[0m \x1b[2m{}.{}s\x1b[0m \x1b[1;36mCompiling\x1b[0m {name} v1.{}.0 (\x1b[33m/registry/{name}\x1b[0m) warning: unused variable x{i}",
                i / 1000,
                i % 1000,
                i % 17
            );
            vt.process(b"\r\x1b[2K");
            vt.process(log.as_bytes());
            history.push(vt.grid().visible_row(0), usize::MAX, usize::MAX);
        }
        let measure = |page: &Page| {
            let payload = page.payload.read().unwrap();
            let capacity = match &*payload {
                Payload::Hot(data) => data.capacity(),
                Payload::Cold { block, .. } => block.len(),
            };
            capacity
                + page.rows.capacity() * size_of::<Record>()
                + size_of::<Page>()
                + size_of::<Slice>()
        };
        let all_hot = history
            .pages
            .iter()
            .map(|slice| measure(&slice.page))
            .sum::<usize>();
        assert!(
            all_hot <= history.len() * 1000,
            "{all_hot} hot bytes for {} rows",
            history.len()
        );

        for page in history.cold_candidates(usize::MAX) {
            page.compress();
        }
        let mut cold_bytes = 0;
        let mut cold_rows = 0;
        for slice in &history.pages {
            if matches!(*slice.page.payload.read().unwrap(), Payload::Cold { .. }) {
                cold_bytes += measure(&slice.page);
                cold_rows += slice.end - slice.start;
            }
        }
        assert!(cold_rows >= 64, "the fixture produced no cold page");
        assert!(
            cold_bytes <= cold_rows * 300,
            "{cold_bytes} cold bytes for {cold_rows} rows"
        );
        let first = history.row(0).unwrap();
        assert_eq!(first[0].ch, 'L');
        assert_eq!(first[0].style.fg, Color::Indexed(2));
        assert!(first.cells.contains(&Cell::EMPTY));
        eprintln!(
            "colored build log: {} hot bytes/row, {} cold bytes/row",
            all_hot / history.len(),
            cold_bytes / cold_rows
        );
    }
}
