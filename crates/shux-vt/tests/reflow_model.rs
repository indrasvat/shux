//! A resized terminal shows what a new one of that size would, fed the same
//! bytes, and what was held or placed stays on its text.
//!
//! Two differences are by design and left out: blanks at a line's end are
//! clipped rather than wrapped, and one column has no room for a wide glyph.

use proptest::prelude::*;
use shux_vt::{Cell, Color, VirtualTerminal};

#[derive(Clone, Copy, Debug)]
enum Fill {
    Text,
    /// Text, then this many plain spaces.
    Clipped(usize),
    /// One letter every so many columns.
    Sparse(usize),
    Wide,
    /// Wide glyphs among narrow ones, so gaps land everywhere.
    Mixed,
    /// The last third is coloured spaces.
    Coloured,
}

#[derive(Clone, Debug)]
struct Line {
    fill: Fill,
    len: usize,
    image: bool,
}

#[derive(Clone, Debug)]
enum Op {
    Resize(usize, usize),
    Print(Vec<Line>),
    Hold(prop::sample::Index),
    Compress,
}

fn line(cols: usize) -> impl Strategy<Value = Line> {
    let fill = prop_oneof![
        4 => Just(Fill::Text),
        1 => (1..90usize).prop_map(Fill::Clipped),
        2 => (2..200usize).prop_map(Fill::Sparse),
        1 => Just(Fill::Wide),
        2 => Just(Fill::Mixed),
        1 => Just(Fill::Coloured),
    ];
    // Whole rows of the first width, a few of them far past a page.
    let rows = prop_oneof![6 => 0..4usize, 2 => 60..70usize, 1 => 200..700usize];
    (fill, rows, 0..=cols, prop::bool::weighted(0.05)).prop_map(move |(fill, rows, more, image)| {
        let len = rows * cols + more;
        Line { fill, len, image }
    })
}

fn case() -> impl Strategy<Value = (usize, usize, Vec<Line>, Vec<Op>)> {
    (2..24usize, 2..40usize).prop_flat_map(|(rows, cols)| {
        let resize = (1..30usize, 2..60usize).prop_map(|(r, c)| Op::Resize(r, c));
        let op = prop_oneof![
            5 => resize,
            1 => prop::collection::vec(line(cols), 1..6).prop_map(Op::Print),
            2 => any::<prop::sample::Index>().prop_map(Op::Hold),
            1 => Just(Op::Compress),
        ];
        let lines = prop::collection::vec(line(cols), 1..30);
        (
            Just(rows),
            Just(cols),
            lines,
            prop::collection::vec(op, 1..12),
        )
    })
}

/// Every glyph printed, by logical line, and where each image was put.
#[derive(Default)]
struct Printed {
    lines: Vec<usize>,
    images: Vec<(usize, usize)>,
    serial: u32,
}

impl Printed {
    fn shows(&self, (line, glyph): (usize, usize)) -> bool {
        self.lines.get(line).is_some_and(|&content| glyph < content)
    }

    fn print(&mut self, spec: &Line, out: &mut String) {
        if !self.lines.is_empty() {
            out.push_str("\r\n");
        }
        if spec.image {
            let id = self.images.len() + 1;
            out.push_str(&format!(
                "\x1b_Ga=T,f=24,s=1,v=1,i={id},p=1,q=2,C=1;AAAA\x1b\\"
            ));
            self.images.push((self.lines.len(), 0));
        }
        let (mut col, mut glyphs, mut content) = (0, 0, 0);
        while col < spec.len {
            self.serial += 1;
            let letter = char::from(b'!' + (self.serial * 7 % 90) as u8);
            let wide = char::from_u32(0x4E00 + self.serial * 131 % 20_000).unwrap();
            let ch = match spec.fill {
                Fill::Sparse(n) if col % n != 0 => ' ',
                Fill::Wide if col + 1 < spec.len => wide,
                Fill::Mixed if col % 7 < 4 && col + 1 < spec.len => wide,
                Fill::Coloured if col >= spec.len * 2 / 3 => ' ',
                _ => letter,
            };
            if matches!(spec.fill, Fill::Coloured) && col == spec.len * 2 / 3 {
                out.push_str("\x1b[44m");
            }
            out.push(ch);
            col += if ch == wide { 2 } else { 1 };
            glyphs += 1;
            if ch != ' ' {
                content = glyphs;
            }
        }
        out.push_str("\x1b[0m");
        if let Fill::Clipped(n) = spec.fill {
            out.extend(std::iter::repeat_n(' ', n));
        }
        self.lines.push(content);
    }
}

/// A retained row: its logical line, the glyphs of that line before it, and
/// its cells.
struct Row {
    line: usize,
    before: usize,
    cells: Vec<Cell>,
}

fn is_glyph(cell: &Cell) -> bool {
    !cell.is_wide_continuation()
}

fn read(vt: &VirtualTerminal) -> Vec<Row> {
    let (mut line, mut before) = (0, 0);
    (0..vt.presented_total_lines())
        .map(|i| {
            let row = vt.presented_row(i).expect("a retained row");
            let mut cells: Vec<Cell> = (0..row.len()).map(|c| row[c].clone()).collect();
            if row.wrapped {
                let gap = cells.iter().rev().take_while(|c| c.is_wide_gap()).count();
                cells.truncate(cells.len() - gap);
            }
            let glyphs = cells.iter().filter(|c| is_glyph(c)).count();
            let here = Row {
                line,
                before,
                cells,
            };
            (line, before) = if row.wrapped {
                (line, before + glyphs)
            } else {
                (line + 1, 0)
            };
            here
        })
        .collect()
}

/// Rows holding text, as line, offset, and cells up to the last that shows.
fn text(rows: &[Row], printed: &Printed) -> Vec<(usize, usize, String)> {
    let shows = |c: &Cell| c.ch != ' ' && is_glyph(c);
    rows.iter()
        .filter(|r| {
            printed
                .lines
                .get(r.line)
                .is_some_and(|&content| r.before < content)
        })
        .map(|r| {
            let end = r.cells.iter().rposition(shows).map_or(0, |i| i + 1);
            let cells = r.cells[..end]
                .iter()
                .map(|c| match (is_glyph(c), c.style.bg) {
                    (false, _) => '~',
                    (true, Color::Default) => c.ch,
                    (true, _) => '#',
                });
            (r.line, r.before, cells.collect())
        })
        .collect()
}

/// The logical line and glyph under a cell; both halves of a wide one agree.
/// The gap a wide glyph left at a wrap is nowhere in the text.
fn place(rows: &[Row], row: usize, col: usize) -> (usize, usize) {
    let r = &rows[row];
    if col >= r.cells.len() {
        return (r.line, usize::MAX);
    }
    let glyphs = r.cells.iter().take(col + 1).filter(|c| is_glyph(c)).count();
    (r.line, r.before + glyphs.saturating_sub(1))
}

/// What a frame draws of a terminal: cells, cursor and the images in view.
type Screen = (Vec<Vec<Cell>>, (usize, usize), Vec<(u32, i64, usize)>);

fn screen(vt: &VirtualTerminal) -> Screen {
    let grid = vt.grid();
    let cells = (0..grid.rows())
        .map(|r| {
            let row = grid.visible_row(r);
            (0..row.len()).map(|c| row[c].clone()).collect()
        })
        .collect();
    let images = grid.placements().iter();
    let images = images
        .map(|image| (image.image_id, image.viewport_row(grid), image.col))
        .filter(|(_, row, _)| *row >= 0)
        .collect();
    (cells, (vt.cursor().row, vt.cursor().col), images)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn a_resized_terminal_matches_a_new_one((mut rows, mut cols, lines, ops) in case()) {
        let mut vt = VirtualTerminal::new(rows, cols);
        let (mut printed, mut tape) = (Printed::default(), String::new());
        let (mut held, mut longest) = (Vec::new(), 0);
        for op in std::iter::once(Op::Print(lines)).chain(ops) {
            match op {
                Op::Print(lines) => {
                    let mut out = String::new();
                    for line in &lines {
                        printed.print(line, &mut out);
                        longest = longest.max(line.len);
                    }
                    vt.process(out.as_bytes());
                    tape.push_str(&out);
                }
                Op::Resize(r, c) => {
                    let preview = vt.preview(r, c);
                    prop_assert_eq!(preview.is_none(), (r, c) == (rows, cols), "a preview");
                    (rows, cols) = (r, c);
                    vt.resize(rows, cols);
                    if let Some(preview) = preview
                        && longest <= VirtualTerminal::PREVIEW_LINE_CELLS
                    {
                        prop_assert_eq!(screen(&preview), screen(&vt), "the preview of a resize");
                    }
                }
                Op::Compress => vt.history_compression(usize::MAX).for_each(|page| page.run()),
                Op::Hold(at) => {
                    let now = read(&vt);
                    let row = at.index(now.len());
                    let abs = vt.presented_evicted() + row as u64;
                    let points = [0, cols / 2, cols - 1].map(|col| (abs, col));
                    // Only text is a place to hold.
                    let on = points
                        .map(|(_, col)| Some(place(&now, row, col)).filter(|&on| printed.shows(on)));
                    held.push((vt.track_presented_reflow(points), on));
                    continue;
                }
            }

            let now = read(&vt);
            for i in 0..now.len() {
                prop_assert_eq!(vt.presented_row(i).unwrap().len(), cols, "the width of row {}", i);
            }
            let mut new = VirtualTerminal::new(rows, cols);
            new.process(tape.as_bytes());
            let (got, want) = (text(&now, &printed), text(&read(&new), &printed));
            for (got, want) in got.iter().zip(&want) {
                prop_assert_eq!(got, want);
            }
            prop_assert_eq!(got.len(), want.len(), "rows of text");

            // A screen with history above it has no blank rows below its cursor.
            if now.len() > rows {
                prop_assert_eq!(vt.cursor().row, rows - 1, "blank rows below the cursor");
            }
            for (anchors, on) in &held {
                for (at, on) in vt.presented_reflow_anchors(anchors).into_iter().zip(on) {
                    if let Some(on) = on {
                        let (row, col) = at.expect("its row is still there");
                        prop_assert_eq!(place(&now, row, col), *on, "a held place");
                    }
                }
            }
            for image in vt.grid().placements() {
                let on = printed.images[image.image_id as usize - 1];
                if printed.shows(on) {
                    let row = (image.abs_row - vt.presented_evicted()) as usize;
                    prop_assert_eq!(place(&now, row, image.col), on, "an image");
                }
            }
        }
    }
}
