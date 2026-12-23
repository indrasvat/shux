//! OSC 7501 program status inside the VT: raw-byte framing, the per-terminal
//! record table, and the generation stamped on every change.
//!
//! Framing is decided here from raw bytes, not from vte callbacks. vte ends
//! an OSC on any ESC and moves on with no callback for `ESC [`, `ESC ]`,
//! `ESC P`, `ESC X`, `ESC ^` and `ESC _`, so `Perform` cannot tell `ESC \`
//! from an aborted string; it also drops C0 bytes inside an OSC without
//! counting them, so its buffer length is not the wire length. The scanner
//! mirrors vte's string grammar, and its cuts are fed through the same
//! slicing as APC cuts (see `graphics::apc` for why slicing is neutral).

use std::sync::atomic::{AtomicU64, Ordering};

use shux_program_status::limits::MAX_SEQUENCE_BYTES;
use shux_program_status::wire::{self, Message};
use shux_program_status::{RecordView, StatusSummary, StatusTable};

/// Process-global, so a publication from a replaced terminal or from before
/// a disable is always older than anything that follows it.
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed) + 1
}

/// The newest stamp handed out so far. Read under the lock that orders a
/// pane's reports, every record it can see is stamped at or below it, and
/// every report accepted afterwards above it.
pub fn as_of() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// A fresh generation for a terminal whose program status is off.
pub(crate) fn disabled_generation() -> u64 {
    next_generation()
}

/// What the daemon forwards to the graph. Carries no program-authored text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusPublication {
    pub generation: u64,
    pub summary: Option<StatusSummary>,
    /// The terminal has received at least one report since the last RIS.
    pub seen: bool,
    /// Program status is on for this terminal. Lets a reader tell "disabled"
    /// from "enabled, nothing reported".
    pub enabled: bool,
}

/// Records plus the generation they were read at, for `pane.status`.
#[derive(Debug, Clone)]
pub struct StatusRecords {
    pub generation: u64,
    pub seen: bool,
    pub records: Vec<RecordView>,
}

/// Status state for one enabled terminal.
#[derive(Debug, Default)]
pub(crate) struct VtProgramStatus {
    table: StatusTable,
    seen: bool,
    generation: u64,
}

impl VtProgramStatus {
    pub(crate) fn new() -> Self {
        Self {
            generation: next_generation(),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn publication(&self) -> StatusPublication {
        StatusPublication {
            generation: self.generation,
            summary: self.table.summary(),
            seen: self.seen,
            enabled: true,
        }
    }

    pub(crate) fn records(&self) -> StatusRecords {
        StatusRecords {
            generation: self.generation,
            seen: self.seen,
            records: self.table.records(),
        }
    }

    /// Runs `f` against the table and moves the generation if anything
    /// observable changed.
    fn change(&mut self, f: impl FnOnce(&mut StatusTable, &mut bool)) {
        let (rev, seen) = (self.table.revision(), self.seen);
        f(&mut self.table, &mut self.seen);
        if self.table.revision() != rev || self.seen != seen {
            self.generation = next_generation();
        }
    }

    /// A finished OSC 7501 payload. Returns the reply to queue, if any.
    pub(crate) fn on_report(&mut self, payload: &[u8], terminator: &[u8]) -> Option<Vec<u8>> {
        match wire::decode(payload) {
            Ok(Message::Query) => Some(wire::query_reply(terminator)),
            Ok(Message::Report(report)) => {
                let stamp = next_generation();
                self.change(|t, seen| {
                    t.apply(report, stamp);
                    *seen = true;
                });
                None
            }
            Err(reject) => {
                tracing::trace!(?reject, "OSC 7501 report discarded");
                None
            }
        }
    }

    pub(crate) fn on_prompt_start(&mut self) {
        self.change(|t, _| t.on_prompt_start());
    }

    pub(crate) fn on_process_exit(&mut self) {
        self.change(|t, _| t.on_process_exit());
    }

    pub(crate) fn on_full_reset(&mut self) {
        self.change(|t, seen| {
            t.on_full_reset();
            *seen = false;
        });
    }
}

/// A finished OSC the status code acts on, located at `end` (one past its
/// terminator) within the scanned chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusCut {
    pub(crate) end: usize,
    /// Its wire length from `ESC ]`, across reads.
    pub(crate) len: usize,
    pub(crate) action: CutAction,
}

/// A validated OSC 52 clipboard write emitted by a program in a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Osc52Write {
    /// Sanitized selection targets (e.g. `"c"` or `"p"`). Never empty.
    pub selection: String,
    /// Canonical standard base64 payload (decoded length `<= max_bytes`).
    pub payload_b64: String,
}

impl Osc52Write {
    /// Wire sequence ready to emit to an outer terminal.
    pub fn to_sequence(&self) -> Vec<u8> {
        format!("\x1b]52;{};{}\x07", self.selection, self.payload_b64).into_bytes()
    }
}

/// Default decoded byte cap for OSC 52 clipboard writes (1 MiB).
pub const DEFAULT_OSC52_MAX_BYTES: usize = 1_048_576;

/// Maximum length of the selection parameter (`Pc`) in OSC 52.
const MAX_OSC52_SELECTION_BYTES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CutAction {
    /// Payload after `7501;`, and the terminator to mirror in a reply.
    Report { payload: Vec<u8>, bel: bool },
    /// OSC 133 `A`: a new shell prompt, and the line editor that draws it
    /// when the shell's integration names it (`shux-editor=`).
    PromptStart {
        editor: Option<crate::commands::LineEditor>,
    },
    /// OSC 133 `C`: a typed command started, with its text when the shell
    /// sent `cmdline_url=` (kitty's convention).
    CommandStart { cmdline: Option<String> },
    /// OSC 133 `D[;exit]`: it ended; `None` when no exit code came with it.
    CommandEnd { exit_code: Option<i32> },
    /// OSC 7577: the body after `7577;` exactly as received, control bytes
    /// included, because its mac covers those bytes.
    Resume { raw: Vec<u8> },
    /// OSC 52 validated clipboard write.
    Clipboard(Osc52Write),
    /// OSC 52 clipboard write dropped for exceeding the configured byte cap.
    ClipboardOversize,
}

/// Body bytes kept past [`MAX_SEQUENCE_BYTES`]: enough to know a `133;C` or
/// a `133;D;<exit>;` whose later parameters are long.
const POISONED_PREFIX: usize = 24;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    /// vte is in Escape: the previous byte was ESC, possibly followed by
    /// bytes vte executes or ignores without leaving Escape.
    Esc,
    Osc,
    /// Inside an OSC, previous byte was ESC.
    OscEsc,
}

/// Locates OSC 7501, OSC 133 A/C/D, OSC 7577, and OSC 52 sequences across
/// arbitrarily-chunked reads, following vte 0.15's string grammar exactly.
#[derive(Debug)]
pub(crate) struct OscStatusScanner {
    state: ScanState,
    /// The OSC body as vte would retain it: ignored C0 bytes are not stored.
    body: Vec<u8>,
    /// The same body as received, for OSC 7577; empty once poisoned or OSC 52.
    raw: Vec<u8>,
    /// Wire length of the current sequence, from `ESC ]` on.
    raw_len: usize,
    /// Past [`MAX_SEQUENCE_BYTES`] for non-OSC-52: tracked to its end, never cut.
    poisoned: bool,
    /// True once the current OSC body starts with `52;`.
    in_osc52: bool,
    /// True once an OSC 52 sequence exceeded its configured byte cap.
    osc52_oversize: bool,
    /// Maximum decoded clipboard payload size in bytes.
    osc52_max_bytes: usize,
}

impl Default for OscStatusScanner {
    fn default() -> Self {
        Self {
            state: ScanState::Ground,
            body: Vec::new(),
            raw: Vec::new(),
            raw_len: 0,
            poisoned: false,
            in_osc52: false,
            osc52_oversize: false,
            osc52_max_bytes: DEFAULT_OSC52_MAX_BYTES,
        }
    }
}

/// Bytes vte executes or ignores while staying in Escape
/// (vte-0.15 `advance_esc`), shared with `graphics::apc`.
fn stays_in_escape(b: u8) -> bool {
    matches!(b, 0x00..=0x17 | 0x19 | 0x1b..=0x1f | 0x7f..=0xff)
}

impl OscStatusScanner {
    pub(crate) fn set_osc52_max_bytes(&mut self, max_bytes: usize) {
        self.osc52_max_bytes = max_bytes.max(1);
    }

    fn osc52_max_body_bytes(&self) -> usize {
        // "52;" (3) + selection (<= 16) + ";" (1) + base64 payload (ceil(n/3)*4)
        let max_b64 = self.osc52_max_bytes.div_ceil(3).saturating_mul(4);
        3usize
            .saturating_add(MAX_OSC52_SELECTION_BYTES)
            .saturating_add(1)
            .saturating_add(max_b64)
    }
    /// Every relevant OSC that *completes* within `chunk`, in stream order.
    pub(crate) fn scan(&mut self, chunk: &[u8]) -> Vec<StatusCut> {
        if self.state == ScanState::Ground && memchr::memchr(0x1b, chunk).is_none() {
            return Vec::new();
        }
        let mut cuts = Vec::new();
        let mut i = 0;
        while i < chunk.len() {
            match self.state {
                ScanState::Ground => match memchr::memchr(0x1b, &chunk[i..]) {
                    Some(off) => {
                        self.state = ScanState::Esc;
                        i += off + 1;
                    }
                    None => break,
                },
                ScanState::Esc => {
                    let b = chunk[i];
                    i += 1;
                    match b {
                        b']' => self.begin(),
                        b if stays_in_escape(b) => {}
                        _ => self.state = ScanState::Ground,
                    }
                }
                ScanState::Osc => {
                    // Only BEL, CAN, SUB and ESC leave an OSC string. CAN/SUB
                    // are sought only before the first BEL/ESC, so each byte
                    // is examined at most twice per chunk.
                    let rest = &chunk[i..];
                    let stop = memchr::memchr2(0x07, 0x1b, rest);
                    let window = &rest[..stop.unwrap_or(rest.len())];
                    match memchr::memchr2(0x18, 0x1a, window).or(stop) {
                        Some(off) => {
                            self.take_body(&chunk[i..i + off]);
                            let b = chunk[i + off];
                            i += off + 1;
                            self.raw_len = self.raw_len.saturating_add(1);
                            match b {
                                0x07 => self.finish(i, true, &mut cuts),
                                0x1b => self.state = ScanState::OscEsc,
                                // CAN / SUB abort the string.
                                _ => self.reset(ScanState::Ground),
                            }
                        }
                        None => {
                            self.take_body(&chunk[i..]);
                            break;
                        }
                    }
                }
                ScanState::OscEsc => {
                    if chunk[i] == b'\\' {
                        i += 1;
                        self.raw_len = self.raw_len.saturating_add(1);
                        self.finish(i, false, &mut cuts);
                    } else {
                        // Not ST: the OSC ended malformed and vte is now in
                        // Escape with this byte still to come.
                        self.reset(ScanState::Esc);
                    }
                }
            }
        }
        cuts
    }

    fn begin(&mut self) {
        self.reset(ScanState::Osc);
        self.raw_len = 2;
    }

    fn reset(&mut self, state: ScanState) {
        self.state = state;
        self.body.clear();
        self.raw.clear();
        self.raw_len = 0;
        self.poisoned = false;
        self.in_osc52 = false;
        self.osc52_oversize = false;
    }

    /// Payload bytes between terminators. vte drops these C0 bytes without
    /// storing them (`advance_osc_string`); they still count on the wire.
    fn take_body(&mut self, span: &[u8]) {
        self.raw_len = self.raw_len.saturating_add(span.len());
        let kept = span
            .iter()
            .copied()
            .filter(|&b| !matches!(b, 0x00..=0x06 | 0x08..=0x17 | 0x19 | 0x1c..=0x1f));

        if self.in_osc52 {
            if self.osc52_oversize {
                return;
            }
            let cap = self.osc52_max_body_bytes();
            for b in kept {
                if self.body.len() >= cap {
                    self.osc52_oversize = true;
                    self.body = Vec::new();
                    return;
                }
                self.body.push(b);
            }
            return;
        }

        if self.poisoned {
            let room = POISONED_PREFIX.saturating_sub(self.body.len());
            if room > 0 {
                self.body.extend(kept.take(room));
            }
            return;
        }

        // Detect OSC 52 as soon as the first 3 filtered bytes arrive, before
        // MAX_SEQUENCE_BYTES can poison a large clipboard write delivered in one chunk.
        if self.body.len() < 3 {
            let mut iter = kept;
            while self.body.len() < 3 {
                let Some(b) = iter.next() else {
                    if self.raw_len <= MAX_SEQUENCE_BYTES {
                        self.raw.extend_from_slice(span);
                    } else {
                        self.raw = Vec::new();
                    }
                    return;
                };
                self.body.push(b);
            }
            if self.body.starts_with(b"52;") {
                self.in_osc52 = true;
                self.raw = Vec::new();
                let cap = self.osc52_max_body_bytes();
                for b in iter {
                    if self.body.len() >= cap {
                        self.osc52_oversize = true;
                        self.body = Vec::new();
                        return;
                    }
                    self.body.push(b);
                }
                return;
            }
            if self.raw_len > MAX_SEQUENCE_BYTES {
                self.raw = Vec::new();
                let room = POISONED_PREFIX.saturating_sub(self.body.len());
                self.body.extend(iter.take(room));
                self.poisoned = true;
                return;
            }
            self.body.extend(iter);
            self.raw.extend_from_slice(span);
            return;
        }

        if self.raw_len > MAX_SEQUENCE_BYTES {
            // Filled up to the prefix whatever the reads: the same bytes
            // classify the same way however they were cut.
            self.raw = Vec::new();
            self.body.truncate(POISONED_PREFIX);
            let room = POISONED_PREFIX - self.body.len();
            self.body.extend(kept.take(room));
            self.poisoned = true;
            return;
        }
        self.body.extend(kept);
        self.raw.extend_from_slice(span);
    }

    fn finish(&mut self, end: usize, bel: bool, cuts: &mut Vec<StatusCut>) {
        let action = if self.in_osc52 {
            if self.osc52_oversize {
                Some(CutAction::ClipboardOversize)
            } else {
                parse_osc52(&self.body, self.osc52_max_bytes)
            }
        } else if self.poisoned || self.raw_len > MAX_SEQUENCE_BYTES {
            // Only a command boundary survives; a D's exit counts only when
            // its field ended inside the prefix. A body short of the prefix
            // was not cut: the excess was ignored control bytes.
            match classify(&self.body, bel) {
                Some(CutAction::CommandStart { .. }) => {
                    Some(CutAction::CommandStart { cmdline: None })
                }
                Some(CutAction::CommandEnd { .. }) => Some(CutAction::CommandEnd {
                    exit_code: exit_field(&self.body, self.body.len() >= POISONED_PREFIX),
                }),
                _ => None,
            }
        } else if let Some(raw) = self.raw.strip_prefix(b"7577;") {
            Some(CutAction::Resume { raw: raw.to_vec() })
        } else {
            classify(&self.body, bel)
        };
        if let Some(action) = action {
            cuts.push(StatusCut {
                end,
                len: self.raw_len,
                action,
            });
        }
        self.reset(ScanState::Ground);
    }
}

/// Parse and validate an OSC 52 body (`"52;<selection>;<payload>"`).
///
/// - Reads (`?`) are always refused and return `None`.
/// - Empty payloads are dropped (`None`).
/// - Selection targets must be empty (normalized to `"c"`) or a subset of
///   `c, p, q, s, 0..=7` up to 16 bytes.
/// - Payload must be valid standard base64 (with or without `=` padding) and
///   decode to at most `max_bytes`; canonical padded base64 is returned.
fn parse_osc52(body: &[u8], max_bytes: usize) -> Option<CutAction> {
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

    let rest = body.strip_prefix(b"52;")?;
    let sep = rest.iter().position(|&b| b == b';')?;
    let sel_bytes = &rest[..sep];
    let payload = &rest[sep + 1..];

    if sel_bytes.len() > MAX_OSC52_SELECTION_BYTES
        || !sel_bytes
            .iter()
            .all(|b| matches!(b, b'c' | b'p' | b'q' | b's' | b'0'..=b'7'))
    {
        return None;
    }
    if payload.is_empty() || payload == b"?" {
        return None;
    }

    let decoded = if payload.contains(&b'=') {
        STANDARD.decode(payload).ok()?
    } else {
        STANDARD_NO_PAD.decode(payload).ok()?
    };
    if decoded.len() > max_bytes {
        return Some(CutAction::ClipboardOversize);
    }

    let selection = if sel_bytes.is_empty() {
        "c".to_string()
    } else {
        String::from_utf8(sel_bytes.to_vec()).ok()?
    };
    Some(CutAction::Clipboard(Osc52Write {
        selection,
        payload_b64: STANDARD.encode(&decoded),
    }))
}

fn classify(body: &[u8], bel: bool) -> Option<CutAction> {
    if let Some(payload) = body
        .strip_prefix(wire::OSC_NUMBER)
        .and_then(|r| r.strip_prefix(b";"))
    {
        return Some(CutAction::Report {
            payload: payload.to_vec(),
            bel,
        });
    }
    let rest = body.strip_prefix(b"133;")?;
    let (mark, params) = rest.split_first()?;
    if !(params.is_empty() || params.starts_with(b";")) {
        return None;
    }
    match mark {
        b'A' => Some(CutAction::PromptStart {
            editor: crate::commands::LineEditor::named(params),
        }),
        b'C' => Some(CutAction::CommandStart {
            cmdline: params
                .split(|&b| b == b';')
                .find_map(|p| p.strip_prefix(b"cmdline_url="))
                .filter(|v| !v.is_empty() && v.iter().all(|b| b.is_ascii_graphic()))
                .map(cmdline_text),
        }),
        b'D' => Some(CutAction::CommandEnd {
            exit_code: exit_field(body, false),
        }),
        _ => None,
    }
}

/// Bytes of command text kept from a `cmdline_url`.
pub(crate) const MAX_CMDLINE: usize = 1024;

/// A percent-encoded command line (printable ASCII only; anything else was
/// never encoded) as display text: invalid UTF-8 replaced,
/// whitespace controls as spaces, other controls removed, capped at
/// [`MAX_CMDLINE`] bytes.
fn cmdline_text(encoded: &[u8]) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut raw = Vec::with_capacity(encoded.len());
    let mut i = 0;
    while i < encoded.len() {
        let pair = encoded
            .get(i + 1)
            .copied()
            .and_then(hex)
            .zip(encoded.get(i + 2).copied().and_then(hex));
        match (encoded[i], pair) {
            (b'%', Some((hi, lo))) => {
                raw.push(hi << 4 | lo);
                i += 3;
            }
            (b, _) => {
                raw.push(b);
                i += 1;
            }
        }
    }
    let mut text = String::new();
    for c in String::from_utf8_lossy(&raw).chars() {
        let c = match c {
            '\t' | '\n' | '\r' | '\u{2028}' | '\u{2029}' => ' ',
            // Controls, and the marks that reorder what is drawn after them.
            '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{061c}' => {
                continue;
            }
            c if c.is_control() => continue,
            c => c,
        };
        if text.len() + c.len_utf8() > MAX_CMDLINE {
            break;
        }
        text.push(c);
    }
    text
}

/// A `133;D` body's exit code: its first field, a plain decimal number,
/// optionally negative. `truncated`: the body is a prefix, so the field
/// counts only if it ended within it.
fn exit_field(body: &[u8], truncated: bool) -> Option<i32> {
    let rest = body.strip_prefix(b"133;D;")?;
    let end = rest.iter().position(|&b| b == b';');
    if truncated && end.is_none() {
        return None;
    }
    let field = &rest[..end.unwrap_or(rest.len())];
    let digits = field.strip_prefix(b"-").unwrap_or(field);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// The scanner and its vte reference, for the differential tests and the
/// libFuzzer targets (`fuzz/`). Not part of the API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing {
    use super::*;

    /// Finished OSCs the scanner cuts from `chunks`, as debug strings.
    pub fn scan(chunks: &[&[u8]]) -> Vec<String> {
        let mut s = OscStatusScanner::default();
        chunks
            .iter()
            .flat_map(|c| s.scan(c))
            .filter_map(|c| vte_sees(c.action))
            .map(|a| format!("{a:?}"))
            .collect()
    }

    /// The cuts vte can judge. An OSC 7577 report is #322's own wire format:
    /// matched and kept as the raw bytes, which its mac covers, where vte only
    /// keeps them filtered. Its tests are in `tests/program_resume.rs`.
    pub(crate) fn vte_sees(action: CutAction) -> Option<CutAction> {
        (!matches!(
            action,
            CutAction::Resume { .. } | CutAction::Clipboard(_) | CutAction::ClipboardOversize
        ))
        .then_some(action)
    }

    /// The same, decided by vte itself fed one byte at a time.
    pub fn reference_strings(bytes: &[u8]) -> Vec<String> {
        reference(bytes)
            .into_iter()
            .map(|a| format!("{a:?}"))
            .collect()
    }

    // The byte that ended each OSC is known exactly: BEL, or ESC whose very
    // next byte is `\` (seen as `esc_dispatch('\')` with no callback in
    // between). Anything else ended the string malformed.
    #[derive(Default)]
    struct Recorder {
        finished: Vec<CutAction>,
        /// An OSC vte ended on ESC, waiting to see whether ST follows.
        pending: Option<Vec<u8>>,
        /// Set by any callback during the current byte.
        other: bool,
        dispatched: Option<(Vec<u8>, bool)>,
        st: bool,
    }

    impl vte::Perform for Recorder {
        fn print(&mut self, _: char) {
            self.other = true;
        }
        fn execute(&mut self, _: u8) {
            self.other = true;
        }
        fn hook(&mut self, _: &vte::Params, _: &[u8], _: bool, _: char) {
            self.other = true;
        }
        fn put(&mut self, _: u8) {
            self.other = true;
        }
        fn unhook(&mut self) {
            self.other = true;
        }
        fn osc_dispatch(&mut self, params: &[&[u8]], bell: bool) {
            self.dispatched = Some((params.join(&b';'), bell));
        }
        fn csi_dispatch(&mut self, _: &vte::Params, _: &[u8], _: bool, _: char) {
            self.other = true;
        }
        fn esc_dispatch(&mut self, intermediates: &[u8], _: bool, byte: u8) {
            if byte == b'\\' && intermediates.is_empty() {
                self.st = true;
            } else {
                self.other = true;
            }
        }
    }

    pub(crate) fn reference(bytes: &[u8]) -> Vec<CutAction> {
        let mut parser = crate::parser::VtParser::new_with_size();
        let mut r = Recorder::default();
        for &b in bytes {
            r.other = false;
            r.st = false;
            r.dispatched = None;
            parser.advance(&mut r, &[b]);
            if let Some(body) = r.pending.take()
                && r.st
                && !r.other
                && let Some(a) = classify(&body, false)
            {
                r.finished.push(a);
            }
            if let Some((body, bell)) = r.dispatched.take() {
                if bell {
                    if let Some(a) = classify(&body, true) {
                        r.finished.push(a);
                    }
                } else if b == 0x1b {
                    r.pending = Some(body);
                }
            }
        }
        r.finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cuts(chunks: &[&[u8]]) -> Vec<CutAction> {
        let mut s = OscStatusScanner::default();
        chunks
            .iter()
            .flat_map(|c| s.scan(c))
            .map(|c| c.action)
            .collect()
    }

    fn report(p: &[u8], bel: bool) -> CutAction {
        CutAction::Report {
            payload: p.to_vec(),
            bel,
        }
    }

    #[test]
    fn st_and_bel_both_finish_and_are_remembered() {
        assert_eq!(
            cuts(&[b"\x1b]7501;state=idle\x1b\\"]),
            [report(b"state=idle", false)]
        );
        assert_eq!(cuts(&[b"\x1b]7501;?\x07"]), [report(b"?", true)]);
    }

    #[test]
    fn cut_lands_one_past_the_terminator() {
        let mut s = OscStatusScanner::default();
        let bytes = b"ab\x1b]7501;?\x1b\\cd";
        assert_eq!(s.scan(bytes)[0].end, bytes.len() - 2);
    }

    #[test]
    fn every_interruption_aborts() {
        for tail in [
            &b"\x18"[..],
            b"\x1a",
            b"\x1b[",
            b"\x1b_Gx",
            b"\x1bPq",
            b"\x1bX",
            b"\x1b]0;t",
            b"\x1b\x1b",
            b"\x1b\n",
            b"\x1b[\x1b",
        ] {
            let mut stream = b"\x1b]7501;state=working".to_vec();
            stream.extend_from_slice(tail);
            stream.extend_from_slice(b"\x1b\\");
            assert_eq!(cuts(&[&stream]), [], "{:?}", String::from_utf8_lossy(tail));
        }
    }

    #[test]
    fn an_aborting_osc_still_opens_its_own_sequence() {
        // `ESC ]` both ends the 7501 and starts the next OSC.
        assert_eq!(
            cuts(&[b"\x1b]7501;state=done\x1b]7501;state=idle\x07"]),
            [report(b"state=idle", true)]
        );
    }

    #[test]
    fn framing_survives_any_chunking() {
        let stream: &[u8] = b"x\x1b[31m\x1b]7501;?\x1b\\\x1b]133;A\x07\x1b]7501;state=done\x1b\\y";
        let whole = cuts(&[stream]);
        assert_eq!(whole.len(), 3);
        let bytewise: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(cuts(&bytewise), whole);
        for split in 0..stream.len() {
            assert_eq!(
                cuts(&[&stream[..split], &stream[split..]]),
                whole,
                "split {split}"
            );
        }
    }

    #[test]
    fn ignored_c0_bytes_count_toward_the_wire_limit_but_not_the_payload() {
        assert_eq!(
            cuts(&[b"\x1b]7501;sta\x00te=idle\x07"]),
            [report(b"state=idle", true)]
        );
        let mut big = b"\x1b]7501;state=idle".to_vec();
        big.extend(std::iter::repeat_n(0u8, MAX_SEQUENCE_BYTES));
        big.push(0x07);
        assert_eq!(cuts(&[&big]), [], "over the limit in NULs alone");
    }

    #[test]
    fn del_and_8_bit_bytes_are_stored_like_vte_stores_them() {
        assert_eq!(
            cuts(&[b"\x1b]7501;a\x7fb\xc3\xa9\x07"]),
            [report(b"a\x7fb\xc3\xa9", true)]
        );
    }

    #[test]
    fn the_limit_is_the_whole_sequence_including_framing() {
        let fit = |extra: usize| {
            // ESC ] (2) + "7501;" (5) + body + ESC \ (2)
            let mut s = b"\x1b]7501;".to_vec();
            s.extend(std::iter::repeat_n(b'a', MAX_SEQUENCE_BYTES - 9 + extra));
            s.extend_from_slice(b"\x1b\\");
            cuts(&[&s]).len()
        };
        assert_eq!(fit(0), 1);
        assert_eq!(fit(1), 0);
    }

    #[test]
    fn scanning_resynchronises_after_a_poisoned_sequence() {
        let mut s = b"\x1b]7501;".to_vec();
        s.extend(std::iter::repeat_n(b'a', MAX_SEQUENCE_BYTES * 2));
        s.extend_from_slice(b"\x07\x1b]7501;state=done\x07");
        assert_eq!(cuts(&[&s]), [report(b"state=done", true)]);
    }

    fn start(cmdline: Option<&str>) -> CutAction {
        CutAction::CommandStart {
            cmdline: cmdline.map(str::to_owned),
        }
    }

    #[test]
    fn a_command_start_carries_its_cmdline_url_as_text() {
        assert_eq!(
            cuts(&[
                b"\x1b]133;C;cmdline_url=make%20test%20%7C%20tail\x07",
                b"\x1b]133;C;aid=4;cmdline_url=caf%C3%A9%0A%1B%5B2J\x1b\\",
                b"\x1b]133;C\x07",
                b"\x1b]133;C;cmdline_url=%ZZ%e2\x07",
                // Not encoded: bash with promptvars off sends PS0 unexpanded.
                b"\x1b]133;C;cmdline_url=$(__shux_osc133_line 5)\x07",
                b"\x1b]133;C;cmdline_url=\x07",
                // A right-to-left override, a line separator, an LRM.
                b"\x1b]133;C;cmdline_url=rm%20%E2%80%AEtxt.sh%E2%80%A8x%E2%80%8Ey\x07",
            ]),
            [
                start(Some("make test | tail")),
                // Control characters never survive: the text reaches a screen.
                start(Some("café [2J")),
                start(None),
                start(Some("%ZZ\u{fffd}")),
                start(None),
                start(None),
                start(Some("rm txt.sh xy")),
            ]
        );
    }

    #[test]
    fn a_cmdline_is_capped_and_an_oversized_start_still_starts() {
        let mut s = b"\x1b]133;C;cmdline_url=".to_vec();
        s.extend(std::iter::repeat_n(b'x', MAX_CMDLINE + 10));
        s.push(0x07);
        assert_eq!(cuts(&[&s]), [start(Some(&"x".repeat(MAX_CMDLINE)))]);

        let mut s = b"\x1b]133;C;cmdline_url=".to_vec();
        s.extend(std::iter::repeat_n(b'x', MAX_SEQUENCE_BYTES * 2));
        s.push(0x07);
        assert_eq!(cuts(&[&s]), [start(None)]);
    }

    #[test]
    fn only_133_a_and_7501_are_cut() {
        assert_eq!(
            cuts(&[b"\x1b]133;A\x07\x1b]133;A;aid=1\x1b\\\x1b]133;B\x07\x1b]133;AB\x07"]),
            [
                CutAction::PromptStart { editor: None },
                CutAction::PromptStart { editor: None }
            ]
        );
        assert_eq!(
            cuts(&[b"\x1b]0;7501;x\x07\x1b]75010;state=idle\x07\x1b]7501\x07"]),
            []
        );
    }

    #[test]
    fn escape_intermediate_does_not_open_an_osc() {
        // `ESC SP ]` is an escape sequence with an intermediate, not OSC.
        assert_eq!(cuts(&[b"\x1b ]7501;state=idle\x07"]), []);
        // vte stays in Escape across C0, DEL and 8-bit bytes.
        assert_eq!(cuts(&[b"\x1b\n]7501;?\x07"]), [report(b"?", true)]);
        assert_eq!(cuts(&[b"\x1b\x7f]7501;?\x07"]), [report(b"?", true)]);
        assert_eq!(cuts(&[b"\x1b\x1b]7501;?\x07"]), [report(b"?", true)]);
        assert_eq!(cuts(&[b"\x1b\x80]7501;?\x07"]), [report(b"?", true)]);
    }

    #[test]
    fn generation_moves_only_on_observable_change() {
        let mut ps = VtProgramStatus::new();
        let g0 = ps.generation();
        assert!(ps.on_report(b"?", b"\x07").is_some());
        assert_eq!(ps.generation(), g0, "a query changes nothing");
        ps.on_report(b"state=working", b"\x07");
        let g1 = ps.generation();
        assert!(g1 > g0);
        ps.on_report(b"state=working", b"\x07");
        assert_eq!(ps.generation(), g1, "identical report");
        ps.on_report(b"state=bogus", b"\x07");
        assert_eq!(ps.generation(), g1, "discarded report");
        ps.on_full_reset();
        assert!(ps.generation() > g1);
        assert!(!ps.publication().seen);
        assert!(
            VtProgramStatus::new().generation() > ps.generation(),
            "global and monotonic"
        );
    }

    mod differential {
        //! The scanner against vte itself. vte is fed one byte at a time so
        //! the byte that ended each OSC is known exactly: BEL, or ESC whose
        //! very next byte is `\` (seen as `esc_dispatch('\')` with no
        //! callback in between). Anything else ended the string malformed.

        use super::super::*;
        use crate::program_status::fuzzing::reference;
        use proptest::prelude::*;

        fn scanned(chunks: &[&[u8]]) -> Vec<CutAction> {
            let mut s = OscStatusScanner::default();
            chunks
                .iter()
                .flat_map(|c| s.scan(c))
                .filter_map(|c| crate::program_status::fuzzing::vte_sees(c.action))
                .collect()
        }

        /// Around a resume report, every cut vte can judge matches it.
        #[test]
        fn a_resume_report_is_cut_as_vte_frames_it() {
            for bytes in [
                &b"\x05\x007;50]s:\x05\x00\x1b]7577;0\xffA\x072\x1b\x1bt\xfe+a"[..],
                b"\x1b]7577;{\x01\"id\":1}\x1b\\",
                b"\x1b]75\x0277;x\x07",
            ] {
                assert_eq!(scanned(&[bytes]), reference(bytes), "{bytes:?}");
            }
        }

        /// Fragments that steer both parsers through every state.
        fn fragment() -> impl Strategy<Value = Vec<u8>> {
            prop::sample::select(vec![
                &b"\x1b]7501;"[..],
                b"\x1b]7577;",
                b"\x1b]133;A",
                b"\x1b]133;B",
                b"\x1b]0;t",
                b"\x1b]",
                b"\x1b\\",
                b"\x07",
                b"\x18",
                b"\x1a",
                b"\x1b",
                b"\x1b[",
                b"\x1b[31m",
                b"\x1bP",
                b"\x1bPq",
                b"\x1b_G",
                b"\x1bX",
                b"\x1b^",
                b"\x1b ",
                b"\x1b(",
                b"\x00",
                b"\n",
                b"\x7f",
                b"\xc3\xa9",
                b"\x9c",
                b"\x9d",
                b"]",
                b"]7501;",
                b"]133;A",
                b"\\",
                b"?",
                b"state=idle",
                b";",
                b":",
                b"A",
                b"text",
            ])
            .prop_map(<[u8]>::to_vec)
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8192))]

            #[test]
            fn scanner_frames_exactly_what_vte_frames(
                frags in prop::collection::vec(fragment(), 0..40),
                cut in any::<prop::sample::Index>(),
            ) {
                let bytes: Vec<u8> = frags.concat();
                // Keep vte's own caps out of play: params and buffer.
                prop_assume!(bytes.iter().filter(|&&b| b == b';').count() < 15);
                let expected = reference(&bytes);
                prop_assert_eq!(&scanned(&[&bytes]), &expected, "{:?}", String::from_utf8_lossy(&bytes));
                let at = cut.index(bytes.len() + 1);
                prop_assert_eq!(&scanned(&[&bytes[..at], &bytes[at..]]), &expected);
                let bytewise: Vec<&[u8]> = bytes.chunks(1).collect();
                prop_assert_eq!(&scanned(&bytewise), &expected);
            }
        }

        #[test]
        fn the_reference_itself_rejects_aborted_strings() {
            assert_eq!(
                reference(b"\x1b]7501;?\x1b\\"),
                [CutAction::Report {
                    payload: b"?".to_vec(),
                    bel: false
                }]
            );
            assert_eq!(reference(b"\x1b]7501;?\x1b[\x1b\\"), []);
            assert_eq!(reference(b"\x1b]7501;?\x1b_G\x1b\\"), []);
            assert_eq!(reference(b"\x1b]7501;?\x18"), []);
        }
    }

    #[test]
    fn osc52_parses_bel_st_unpadded_wrapped_and_split_at_every_byte() {
        let seq_bel = b"\x1b]52;c;aGVsbG8=\x07";
        let seq_st = b"\x1b]52;;aGVs\nbG8\x1b\\";
        let want = CutAction::Clipboard(Osc52Write {
            selection: "c".into(),
            payload_b64: "aGVsbG8=".into(),
        });
        assert_eq!(cuts(&[seq_bel]), std::slice::from_ref(&want));
        assert_eq!(cuts(&[seq_st]), std::slice::from_ref(&want));

        // Split at every possible single-byte boundary and bytewise.
        for seq in [&seq_bel[..], &seq_st[..]] {
            for split in 0..=seq.len() {
                assert_eq!(
                    cuts(&[&seq[..split], &seq[split..]]),
                    std::slice::from_ref(&want)
                );
            }
            let bytewise: Vec<&[u8]> = seq.chunks(1).collect();
            assert_eq!(cuts(&bytewise), std::slice::from_ref(&want));
        }
    }

    #[test]
    fn osc52_always_refuses_reads_empty_bad_base64_and_bad_selection() {
        for bad in [
            &b"\x1b]52;c;?\x07"[..],
            b"\x1b]52;c;?\x1b\\",
            b"\x1b]52;;?\x07",
            b"\x1b]52;p;?\x07",
            b"\x1b]52;c;\x07",
            b"\x1b]52;c;not!valid*base64\x07",
            b"\x1b]52;c;abcde\x07",      // invalid length 1 mod 4
            b"\x1b]52;c;aG=s\x07",       // misplaced padding
            b"\x1b]52;xyz;aGVsbG8=\x07", // invalid selection chars
            b"\x1b]52;ccccccccccccccccc;aGVsbG8=\x07", // selection > 16
            b"\x1b]52;c\x07",            // missing second semicolon
        ] {
            assert_eq!(
                cuts(&[bad]),
                [],
                "must drop {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn osc52_enforces_size_cap_and_recovers_after_oversize_or_abort() {
        let mut s = OscStatusScanner::default();
        s.set_osc52_max_bytes(8);
        // 8 decoded bytes = "12345678" -> "MTIzNDU2Nzg=" (accepted)
        let ok = b"\x1b]52;c;MTIzNDU2Nzg=\x07";
        assert_eq!(
            s.scan(ok).into_iter().map(|c| c.action).collect::<Vec<_>>(),
            [CutAction::Clipboard(Osc52Write {
                selection: "c".into(),
                payload_b64: "MTIzNDU2Nzg=".into(),
            })]
        );
        // 9 decoded bytes -> oversize, then a valid write right after still parses.
        let huge = format!("\x1b]52;c;{}\x07\x1b]52;p;aGk=\x07", "AAAA".repeat(10_000));
        let actions: Vec<_> = s
            .scan(huge.as_bytes())
            .into_iter()
            .map(|c| c.action)
            .collect();
        assert_eq!(
            actions,
            [
                CutAction::ClipboardOversize,
                CutAction::Clipboard(Osc52Write {
                    selection: "p".into(),
                    payload_b64: "aGk=".into(),
                }),
            ]
        );
        // Aborted OSC (CAN, SUB, ESC [) followed immediately by valid OSC 52.
        let aborted = b"\x1b]52;c;AAAA\x18\x1b]52;c;AAAA\x1a\x1b]52;c;AAAA\x1b[\x1b]52;c;aGk=\x07";
        let actions: Vec<_> = s.scan(aborted).into_iter().map(|c| c.action).collect();
        assert_eq!(
            actions,
            [CutAction::Clipboard(Osc52Write {
                selection: "c".into(),
                payload_b64: "aGk=".into(),
            })]
        );
    }
}
