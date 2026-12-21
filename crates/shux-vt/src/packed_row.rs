//! In-memory history encoding. Equal adjacent styles share a run header.
//! Scalars, width and bookkeeping bits fit in one word per cell.

use std::sync::Arc;

use crate::cell::{Cell, CellFlags, CellMeta, CellStyle, Color, ExtendedAttrs, UnderlineStyle};
use crate::grid::Row;

fn color(out: &mut Vec<u8>, color: Color) {
    out.extend_from_slice(&match color {
        Color::Default => [0, 0, 0, 0],
        Color::Indexed(i) => [1, i, 0, 0],
        Color::Rgb(r, g, b) => [2, r, g, b],
    });
}

fn string(out: &mut Vec<u8>, value: Option<&str>) {
    let len = value.map_or(0, |s| s.len() + 1);
    out.extend_from_slice(&len.to_le_bytes());
    if let Some(value) = value {
        out.extend_from_slice(value.as_bytes());
    }
}

pub(crate) fn encode(row: &Row, out: &mut Vec<u8>) -> (usize, CellMeta) {
    let cells = &row.cells;
    let tail_meta = cells
        .last()
        .filter(|c| **c == Cell::EMPTY)
        .map_or(CellMeta::default(), |c| c.meta);
    let count = cells
        .iter()
        .rposition(|c| c.meta != tail_meta || *c != Cell::EMPTY)
        .map_or(0, |i| i + 1);
    for cells in cells[..count].chunk_by(|a, b| a.style == b.style && a.extended == b.extended) {
        out.extend_from_slice(&cells.len().to_le_bytes());
        let cell = &cells[0];
        color(out, cell.style.fg);
        color(out, cell.style.bg);
        out.push(cell.style.flags.0);
        if let Some(attrs) = &cell.extended {
            out.push(1);
            string(out, attrs.grapheme.as_deref());
            string(out, attrs.hyperlink.as_deref());
            out.push(attrs.underline_style as u8);
            out.push(u8::from(attrs.underline_color.is_some()));
            if let Some(underline) = attrs.underline_color {
                color(out, underline);
            }
        } else {
            out.push(0);
        }
        for cell in cells {
            let word =
                u32::from(cell.ch) | (u32::from(cell.width) << 21) | (u32::from(cell.meta.0) << 24);
            out.extend_from_slice(&word.to_le_bytes());
        }
    }
    (count, tail_meta)
}

struct Packed<'a>(&'a [u8]);

impl Packed<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (bytes, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*bytes)
    }

    fn color(&mut self) -> Option<Color> {
        Some(match self.take()? {
            [0, _, _, _] => Color::Default,
            [1, i, _, _] => Color::Indexed(i),
            [2, r, g, b] => Color::Rgb(r, g, b),
            _ => return None,
        })
    }

    fn string(&mut self) -> Option<Option<String>> {
        let len = usize::from_le_bytes(self.take()?);
        if len == 0 {
            return Some(None);
        }
        let (text, rest) = self.0.split_at_checked(len - 1)?;
        self.0 = rest;
        Some(Some(std::str::from_utf8(text).ok()?.to_owned()))
    }

    fn extended(&mut self) -> Option<Option<Arc<ExtendedAttrs>>> {
        if self.take()? == [0] {
            return Some(None);
        }
        let grapheme = self.string()?;
        let hyperlink = self.string()?;
        let underline_style = match self.take()? {
            [0] => UnderlineStyle::None,
            [1] => UnderlineStyle::Single,
            [2] => UnderlineStyle::Double,
            [3] => UnderlineStyle::Curly,
            [4] => UnderlineStyle::Dotted,
            [5] => UnderlineStyle::Dashed,
            _ => return None,
        };
        let underline_color = if self.take()? == [0] {
            None
        } else {
            Some(self.color()?)
        };
        Some(Some(Arc::new(ExtendedAttrs {
            grapheme,
            hyperlink,
            underline_color,
            underline_style,
        })))
    }
}

pub(crate) fn decode(bytes: &[u8], cols: usize, wrapped: bool, tail_meta: CellMeta) -> Option<Row> {
    let mut input = Packed(bytes);
    let mut cells = Vec::with_capacity(cols);
    while !input.0.is_empty() {
        let len = usize::from_le_bytes(input.take()?);
        if len > cols - cells.len() {
            return None;
        }
        let style = CellStyle {
            fg: input.color()?,
            bg: input.color()?,
            flags: CellFlags(input.take::<1>()?[0]),
        };
        let extended = input.extended()?;
        let (words, rest) = input.0.split_at_checked(len.checked_mul(4)?)?;
        for word in words.as_chunks::<4>().0 {
            let word = u32::from_le_bytes(*word);
            cells.push(Cell {
                ch: char::from_u32(word & 0x1f_ffff)?,
                width: ((word >> 21) & 7) as u8,
                meta: CellMeta((word >> 24) as u8),
                style,
                extended: extended.clone(),
            });
        }
        input.0 = rest;
    }
    cells.resize(
        cols,
        Cell {
            meta: tail_meta,
            ..Cell::EMPTY
        },
    );
    let mut row = Row::from_cells(cells);
    row.wrapped = wrapped;
    Some(row)
}
