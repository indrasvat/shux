use std::borrow::Cow;
use std::sync::Arc;

/// Maximum Unicode scalars retained in one cell's grapheme payload.
///
/// Unicode's stream-safe format (UAX #15) caps a sensible grapheme at 30
/// non-starters; the longest real ZWJ sequences (family emoji with skin-tone
/// modifiers) are well under that. Anything beyond this is a pane streaming
/// combining marks to grow cell state without bound (issue #102).
pub const MAX_GRAPHEME_SCALARS: usize = 32;

/// Compact cell flags packed into a single byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellFlags(pub(crate) u8);

impl CellFlags {
    pub const BOLD: u8 = 0b0000_0001;
    pub const DIM: u8 = 0b0000_0010;
    pub const ITALIC: u8 = 0b0000_0100;
    pub const UNDERLINE: u8 = 0b0000_1000;
    pub const BLINK: u8 = 0b0001_0000;
    pub const INVERSE: u8 = 0b0010_0000;
    pub const HIDDEN: u8 = 0b0100_0000;
    pub const STRIKETHROUGH: u8 = 0b1000_0000;

    pub fn contains(self, flag: u8) -> bool {
        self.0 & flag != 0
    }

    pub fn set(&mut self, flag: u8) {
        self.0 |= flag;
    }

    pub fn unset(&mut self, flag: u8) {
        self.0 &= !flag;
    }

    pub fn reset(&mut self) {
        self.0 = 0;
    }
}

/// Terminal color representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    /// Default terminal color (foreground or background).
    #[default]
    Default,
    /// Named ANSI color (0-7 normal, 8-15 bright).
    Indexed(u8),
    /// 24-bit RGB color.
    Rgb(u8, u8, u8),
}

/// Pixel color (sRGB).
pub type Rgb = [u8; 3];

/// Dynamic terminal default colors set by OSC 10/11/12.
///
/// `None` means "use the embedding terminal / rasterizer fallback".
/// Real terminal emulators treat OSC 10 and OSC 11 as changes to the
/// default foreground/background that `SGR 39` and `SGR 49` resolve to.
/// OSC 12 sets the cursor color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalDefaultColors {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub cursor: Option<Rgb>,
}

/// Cell style attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellStyle {
    pub fg: Color,
    pub bg: Color,
    pub flags: CellFlags,
}

/// A single terminal cell.
///
/// Optimized for memory usage (PRD 5.5 targets 4 bytes for simple ASCII).
///
/// For the initial implementation, we use a slightly larger struct (approx 16 bytes)
/// to prioritize correctness, but the API hides this detail so internal representation
/// can be optimized later without breaking consumers.
#[derive(Debug, Clone)]
pub struct Cell {
    /// The character.
    pub ch: char,
    /// Display width.
    pub width: u8,
    /// Style attributes.
    pub style: CellStyle,
    /// Extended attributes (hyperlink, underline color, etc.).
    pub extended: Option<Arc<ExtendedAttrs>>,
    /// Grid bookkeeping. Never drawn or captured, and ignored by equality.
    pub meta: CellMeta,
}

/// Equality ignores `meta`: it never changes what a cell shows.
impl PartialEq for Cell {
    fn eq(&self, other: &Self) -> bool {
        self.ch == other.ch
            && self.width == other.width
            && self.style == other.style
            && self.extended == other.extended
    }
}

impl Eq for Cell {}

/// A cell's grid bookkeeping. It sits in `Cell`'s padding, so costs no space.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellMeta(pub(crate) u8);

impl CellMeta {
    /// The blank a wrap left where a wide glyph did not fit.
    const WIDE_GAP: u8 = 0b0000_0001;
    /// Laid back from a saved history (#330).
    const RESTORED: u8 = 0b0000_0010;
    /// Drawn by shux as a notice.
    const NOTICE: u8 = 0b0000_0100;

    pub(crate) fn is_wide_gap(self) -> bool {
        self.0 & Self::WIDE_GAP != 0
    }
}

/// Extended attributes that are rare enough to be heap-allocated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtendedAttrs {
    /// Full display text for rare multi-codepoint cells.
    ///
    /// Normal ASCII and simple Unicode cells keep this as `None` and use
    /// `Cell::ch` directly. The field lives in extended storage so the common
    /// cell layout does not grow for grapheme support.
    pub grapheme: Option<String>,
    /// OSC 8 hyperlink target.
    pub hyperlink: Option<String>,
    /// Underline color (separate from fg).
    pub underline_color: Option<Color>,
    /// Underline style (single, double, curly, dotted, dashed).
    pub underline_style: UnderlineStyle,
}

impl Default for ExtendedAttrs {
    fn default() -> Self {
        ExtendedAttrs {
            grapheme: None,
            hyperlink: None,
            underline_color: None,
            underline_style: UnderlineStyle::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl Cell {
    /// An empty cell (space with default style).
    pub const EMPTY: Cell = Cell {
        ch: ' ',
        width: 1,
        style: CellStyle {
            fg: Color::Default,
            bg: Color::Default,
            flags: CellFlags(0),
        },
        extended: None,
        meta: CellMeta(0),
    };

    /// One cell of the DECALN screen-alignment pattern (`ESC # 8`, issue #117).
    ///
    /// A single-width `E` in DEFAULT attributes with no extended payload:
    /// DECALN draws a fixed test pattern, not text, so it carries neither the
    /// application's SGR pen nor anything left behind by the cell it replaces
    /// (a hyperlink, a grapheme payload, half of a wide pair).
    pub const ALIGNMENT: Cell = Cell {
        ch: 'E',
        width: 1,
        style: CellStyle {
            fg: Color::Default,
            bg: Color::Default,
            flags: CellFlags(0),
        },
        extended: None,
        meta: CellMeta(0),
    };

    /// A wide-character continuation cell (placeholder for the second column).
    pub fn wide_continuation() -> Cell {
        Cell {
            ch: ' ',
            width: 0,
            style: CellStyle::default(),
            extended: None,
            meta: CellMeta::default(),
        }
    }

    /// Whether this cell is a wide-character continuation placeholder.
    pub fn is_wide_continuation(&self) -> bool {
        self.width == 0
    }

    /// `blank`, marked as the gap a wrap leaves before a wide glyph. Reflow
    /// drops it; every reader sees `blank`.
    pub(crate) fn wide_gap(blank: Cell) -> Cell {
        Cell {
            meta: CellMeta(blank.meta.0 | CellMeta::WIDE_GAP),
            ..blank
        }
    }

    pub fn is_wide_gap(&self) -> bool {
        self.meta.is_wide_gap()
    }

    /// Whether this cell was laid back from a saved history rather than drawn
    /// by the pane's program. Any write replaces the cell, and the mark with it.
    pub fn is_restored(&self) -> bool {
        self.meta.0 & CellMeta::RESTORED != 0
    }

    pub(crate) fn mark_restored(&mut self) {
        self.meta.0 |= CellMeta::RESTORED;
    }

    /// Whether shux drew this cell as a notice (the "restored" line), not
    /// the pane's program. Never saved; any write replaces it.
    pub fn is_notice(&self) -> bool {
        self.meta.0 & CellMeta::NOTICE != 0
    }

    pub(crate) fn mark_notice(&mut self) {
        self.meta.0 |= CellMeta::NOTICE;
    }

    /// Whether this cell is a wide character (width 2).
    pub fn is_wide(&self) -> bool {
        self.width == 2
    }

    /// Full display text for this cell.
    pub fn display_text(&self) -> Cow<'_, str> {
        self.extended
            .as_ref()
            .and_then(|attrs| attrs.grapheme.as_deref())
            .map(Cow::Borrowed)
            .unwrap_or_else(|| Cow::Owned(self.ch.to_string()))
    }

    /// Append this cell's display text into `out` without allocating on the
    /// simple scalar path.
    pub fn push_display_text(&self, out: &mut String) {
        if let Some(text) = self
            .extended
            .as_ref()
            .and_then(|attrs| attrs.grapheme.as_deref())
        {
            out.push_str(text);
        } else {
            out.push(self.ch);
        }
    }

    /// Rare grapheme payload, if this cell stores multi-codepoint text.
    pub fn grapheme(&self) -> Option<&str> {
        self.extended
            .as_ref()
            .and_then(|attrs| attrs.grapheme.as_deref())
    }

    /// Whether this cell carries a multi-codepoint display payload.
    pub fn has_grapheme_payload(&self) -> bool {
        self.grapheme().is_some()
    }

    /// Set the rare grapheme payload. A payload equal to the scalar fast path is
    /// pruned so common cells keep `extended == None`.
    pub fn set_grapheme_payload(&mut self, text: String) {
        if text.chars().eq(std::iter::once(self.ch)) {
            if let Some(extended) = &mut self.extended {
                Arc::make_mut(extended).grapheme = None;
            }
            self.prune_default_extended();
            return;
        }
        let extended = self
            .extended
            .get_or_insert_with(|| Arc::new(ExtendedAttrs::default()));
        Arc::make_mut(extended).grapheme = Some(text);
    }

    /// Append one scalar to this cell's rare grapheme payload.
    ///
    /// Bounded at [`MAX_GRAPHEME_SCALARS`] and appended in place: the previous
    /// clone-the-whole-string-per-scalar form let one cell accumulate unbounded
    /// text at quadratic cost (issue #102). Once the cap is reached further
    /// continuation scalars are dropped — the cell keeps the grapheme it has
    /// rather than growing or resetting.
    /// Returns `false` when the payload is already full and the scalar was
    /// rejected. Callers driving a join MUST stop joining on `false` — treating
    /// a rejected scalar as consumed silently swallows pane output.
    pub fn append_grapheme_scalar(&mut self, ch: char) -> bool {
        let joined = self.join_scalar(ch);
        if joined {
            // The program changed it: no longer restored or shux's notice.
            self.meta.0 &= !(CellMeta::RESTORED | CellMeta::NOTICE);
        }
        joined
    }

    fn join_scalar(&mut self, ch: char) -> bool {
        match self.extended.as_ref().and_then(|e| e.grapheme.as_deref()) {
            Some(existing) => {
                if existing.chars().count() >= MAX_GRAPHEME_SCALARS {
                    return false;
                }
                // Safe to unwrap: the match arm proves `extended` is Some.
                let extended = self.extended.as_mut().expect("grapheme payload present");
                if let Some(text) = Arc::make_mut(extended).grapheme.as_mut() {
                    text.push(ch);
                }
                true
            }
            None => {
                // First continuation scalar: seed from the base char.
                let mut text = String::with_capacity(8);
                text.push(self.ch);
                text.push(ch);
                self.set_grapheme_payload(text);
                true
            }
        }
    }

    /// Remove extended storage when every rare field has returned to default.
    pub fn prune_default_extended(&mut self) {
        if self.extended.as_deref() == Some(&ExtendedAttrs::default()) {
            self.extended = None;
        }
    }

    /// Reset this cell to empty with the given background color.
    pub fn reset(&mut self, bg: Color) {
        self.ch = ' ';
        self.width = 1;
        self.style = CellStyle {
            fg: Color::Default,
            bg,
            flags: CellFlags(0),
        };
        self.extended = None;
        self.meta = CellMeta::default();
    }
}

impl Default for Cell {
    fn default() -> Self {
        Cell::EMPTY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cell_default_is_empty() {
        let cell = Cell::default();
        assert_eq!(cell.ch, ' ');
        assert_eq!(cell.width, 1);
        assert_eq!(cell.style.fg, Color::Default);
        assert_eq!(cell.style.bg, Color::Default);
        assert!(!cell.is_wide());
        assert!(!cell.is_wide_continuation());
        assert!(cell.extended.is_none());
    }

    #[test]
    fn test_cell_reset() {
        let mut cell = Cell {
            ch: 'X',
            width: 1,
            style: CellStyle {
                fg: Color::Indexed(1),
                bg: Color::Indexed(2),
                flags: CellFlags(CellFlags::BOLD),
            },
            extended: None,
            meta: Default::default(),
        };
        cell.reset(Color::Rgb(10, 20, 30));
        assert_eq!(cell.ch, ' ');
        assert_eq!(cell.width, 1);
        assert_eq!(cell.style.fg, Color::Default);
        assert_eq!(cell.style.bg, Color::Rgb(10, 20, 30));
        assert!(!cell.style.flags.contains(CellFlags::BOLD));
    }

    #[test]
    fn test_wide_continuation() {
        let cell = Cell::wide_continuation();
        assert!(cell.is_wide_continuation());
        assert!(!cell.is_wide());
        assert_eq!(cell.width, 0);
    }

    #[test]
    fn test_cell_flags() {
        let mut flags = CellFlags::default();
        assert!(!flags.contains(CellFlags::BOLD));

        flags.set(CellFlags::BOLD);
        assert!(flags.contains(CellFlags::BOLD));
        assert!(!flags.contains(CellFlags::ITALIC));

        flags.set(CellFlags::ITALIC);
        assert!(flags.contains(CellFlags::BOLD));
        assert!(flags.contains(CellFlags::ITALIC));

        flags.unset(CellFlags::BOLD);
        assert!(!flags.contains(CellFlags::BOLD));
        assert!(flags.contains(CellFlags::ITALIC));

        flags.reset();
        assert!(!flags.contains(CellFlags::ITALIC));
    }

    #[test]
    fn test_color_default() {
        assert_eq!(Color::default(), Color::Default);
    }

    #[test]
    fn test_cell_style_default() {
        let style = CellStyle::default();
        assert_eq!(style.fg, Color::Default);
        assert_eq!(style.bg, Color::Default);
        assert!(!style.flags.contains(CellFlags::BOLD));
    }

    #[test]
    fn test_extended_attrs() {
        let ext = ExtendedAttrs {
            grapheme: None,
            hyperlink: Some("https://example.com".to_string()),
            underline_color: Some(Color::Rgb(255, 0, 0)),
            underline_style: UnderlineStyle::Curly,
        };
        let cell = Cell {
            ch: 'A',
            width: 1,
            style: CellStyle::default(),
            extended: Some(Arc::new(ext)),
            meta: Default::default(),
        };
        let ext = cell.extended.as_ref().unwrap();
        assert_eq!(ext.hyperlink.as_deref(), Some("https://example.com"));
        assert_eq!(ext.underline_color, Some(Color::Rgb(255, 0, 0)));
        assert_eq!(ext.underline_style, UnderlineStyle::Curly);
    }
}
