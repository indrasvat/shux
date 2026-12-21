//! Byte-budgeted history above the mutable terminal screen.

use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::CellMeta;
use crate::{grid::Row, packed_row};

pub const DEFAULT_HISTORY_BYTES: usize = 50_000_000;
const PAGE_BYTES: usize = 32 * 1024;
const PAGE_ROWS: usize = 64;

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

    pub fn take_pressure(&self) -> bool {
        self.0.pressured.swap(false, Ordering::Relaxed)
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
    bytes: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.0.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy)]
struct Record {
    start: usize,
    end: usize,
    cols: usize,
    wrapped: bool,
    tail_meta: CellMeta,
}

impl Record {
    fn logical_bytes(self) -> usize {
        self.end - self.start + size_of::<Self>()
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
            reservation: budget.map(|budget| Reservation { budget, bytes: 0 }),
            max_content_cols: 0,
            wrapped: false,
        }
    }

    fn append(
        &mut self,
        row: &Row,
        bytes: &[u8],
        content_cols: usize,
        tail_meta: CellMeta,
    ) -> Option<Record> {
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
            // Retain space for packing/compression and a bounded decoded
            // page alongside the payload, even when it currently lives cold.
            let want = size_of::<Page>()
                + 3 * size_of::<Slice>()
                + row_capacity * size_of::<Record>()
                + 4 * data_capacity;
            let growth = want.saturating_sub(reservation.bytes);
            if growth > 0 && !reservation.budget.reserve(growth) {
                return None;
            }
            reservation.bytes += growth;
        }
        if row_capacity > self.rows.capacity() {
            self.rows.reserve_exact(row_capacity - self.rows.len());
        }
        if data_capacity > data.capacity() {
            data.reserve_exact(data_capacity - data.len());
        }
        let record = Record {
            start: data.len(),
            end: data.len() + bytes.len(),
            cols: row.len(),
            wrapped: row.wrapped,
            tail_meta,
        };
        let can_trim_at = if tail_meta == CellMeta::default() {
            content_cols
        } else {
            row.len()
        };
        self.max_content_cols = self.max_content_cols.max(can_trim_at);
        self.wrapped |= row.wrapped;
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
        if data.is_empty() {
            return;
        }
        let block = lz4_flex::block::compress(data);
        let len = data.len();
        if block.len() >= len {
            return;
        }
        drop(payload);
        *self.payload.write().expect("history page lock") = Payload::Cold {
            block: block.into_boxed_slice(),
            len,
        };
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
    budget: Option<HistoryBudget>,
}

impl Clone for Scrollback {
    fn clone(&self) -> Self {
        Self {
            pages: self.pages.clone(),
            len: self.len,
            logical_bytes: self.logical_bytes,
            free: None,
            cache: self.cache.clone(),
            scratch: Vec::new(),
            budget: self.budget.clone(),
        }
    }
}

impl Scrollback {
    pub(crate) fn len(&self) -> usize {
        self.len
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

    /// Move pages whose hard lines will need only different default padding.
    pub(crate) fn take_stable_prefix(&mut self, cols: usize) -> Self {
        let mut prefix = Self {
            budget: self.budget.clone(),
            cache: self.cache.clone(),
            ..Self::default()
        };
        while self.pages.front().is_some_and(|slice| {
            slice.last_wrap_override.is_none()
                && !slice.page.wrapped
                && slice.page.max_content_cols <= cols
        }) {
            let page = self.pages.pop_front().expect("checked front page");
            let len = page.end - page.start;
            let bytes = page.page.rows[page.end - 1].end - page.page.rows[page.start].start
                + len * size_of::<Record>();
            self.len -= len;
            self.logical_bytes -= bytes;
            prefix.len += len;
            prefix.logical_bytes += bytes;
            prefix.pages.push_back(page);
        }
        prefix
    }

    pub(crate) fn release_oldest_page(&mut self) -> usize {
        self.free = None;
        let Some(slice) = self.pages.pop_front() else {
            return 0;
        };
        self.forget_cached(&slice.page);
        let count = slice.end - slice.start;
        self.len -= count;
        for r in &slice.page.rows[slice.start..slice.end] {
            self.logical_bytes -= r.logical_bytes();
        }
        count
    }

    fn first(&self) -> usize {
        self.pages.front().map_or(0, |slice| slice.first)
    }

    pub(crate) fn row(&self, index: usize) -> Option<Row> {
        if index >= self.len {
            return None;
        }
        let position = self.first() + index;
        let slice = &self.pages[self.pages.partition_point(|p| p.first <= position) - 1];
        let index = slice.start + position - slice.first;
        let mut r = slice.page.rows[index];
        if let Some((_, wrapped)) = slice.last_wrap_override.filter(|(i, _)| *i == index) {
            r.wrapped = wrapped;
        }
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
                    let bytes = lz4_flex::block::decompress(block, *len).ok()?;
                    ReadCache {
                        page: Arc::clone(&slice.page),
                        bytes,
                    }
                };
                let row = packed_row::decode(
                    &entry.bytes[r.start..r.end],
                    r.cols,
                    r.wrapped,
                    r.tail_meta,
                );
                if cache.len() == 2 {
                    cache.pop_front();
                }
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
        bytes.clear();
        let (content_cols, tail_meta) = packed_row::encode(row, &mut bytes);
        let mut dropped = 0;
        loop {
            if let Some(record) = self.try_append(row, &bytes, content_cols, tail_meta) {
                self.len += 1;
                self.logical_bytes += record.logical_bytes();
                dropped += self.trim(byte_limit, row_limit);
                break;
            }
            let removed = self.release_oldest_page();
            dropped += removed;
            if removed == 0 {
                // No page can accommodate this row. The archive is empty, so
                // discarding it advances the visible absolute origin by one.
                if let Some(budget) = &self.budget
                    && budget.used() != 0
                {
                    budget.0.pressured.store(true, Ordering::Relaxed);
                }
                dropped += 1;
                break;
            }
        }
        if bytes.capacity() <= PAGE_BYTES {
            self.scratch = bytes;
        }
        dropped
    }

    fn try_append(
        &mut self,
        row: &Row,
        bytes: &[u8],
        content_cols: usize,
        tail_meta: CellMeta,
    ) -> Option<Record> {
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
            let record = page.append(row, bytes, content_cols, tail_meta)?;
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
        let record = page.append(row, bytes, content_cols, tail_meta)?;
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
                Payload::Cold { len, .. } if *len <= PAGE_BYTES => {
                    *payload = Payload::Hot(Vec::new());
                }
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

    fn row(text: &str) -> Row {
        let mut vt = VirtualTerminal::new(2, 120);
        vt.process(text.as_bytes());
        vt.grid().visible_row(0).clone()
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
        assert!(occupied > 0);
        let reader = a.clone();
        drop(a);
        assert_eq!(budget.used(), occupied);
        let mut b = Scrollback::default();
        b.set_budget(budget.clone());
        budget.set_limit(occupied);
        assert_eq!(b.push(&line, usize::MAX, usize::MAX), 1);
        assert_eq!(b.len(), 0);
        drop(reader);
        assert_eq!(budget.used(), 0);
        assert_eq!(b.push(&line, usize::MAX, usize::MAX), 0);
        assert_eq!(b.len(), 1);
        assert_eq!(budget.used(), occupied);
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
