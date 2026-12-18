//! The screen as cells: list on the left, the selected pane on the right,
//! keys at the bottom. Widths are measured on plain text, never styled.

use std::fmt::Write as _;

use shux_core::theme::{Rgb, Theme};
use shux_vt::{CapColor, FrameEnvelope, Run, RunContent};
use unicode_width::UnicodeWidthChar;

use super::screen::{Entry, Reach, Screen};
use super::words::{self, Group};

/// Below this many columns the preview opens on its own, full width.
pub const PREVIEW_MIN_COLS: u16 = 100;
pub const MIN: (u16, u16) = (40, 10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paint {
    Rgb(Rgb),
    Idx(u8),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<Paint>,
    pub bg: Option<Paint>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

impl Style {
    pub(super) fn fg(c: Rgb) -> Self {
        Self {
            fg: Some(Paint::Rgb(c)),
            ..Self::default()
        }
    }
    pub(super) fn bold(mut self) -> Self {
        self.bold = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    /// Empty for the second half of a wide character.
    text: String,
    style: Style,
}

/// A frame of cells.
#[derive(Debug, Clone)]
pub struct Canvas {
    pub w: u16,
    pub h: u16,
    cells: Vec<Cell>,
}

impl Canvas {
    pub fn new(w: u16, h: u16) -> Self {
        let blank = Cell {
            text: " ".into(),
            style: Style::default(),
        };
        Self {
            w,
            h,
            cells: vec![blank; usize::from(w) * usize::from(h)],
        }
    }

    fn at(&mut self, x: u16, y: u16) -> Option<&mut Cell> {
        (x < self.w && y < self.h)
            .then(|| &mut self.cells[usize::from(y) * usize::from(self.w) + usize::from(x)])
    }

    /// Paints `bg` across `x0..x1` of row `y`.
    pub(super) fn band(&mut self, y: u16, x0: u16, x1: u16, bg: Option<Paint>) {
        for x in x0..x1.min(self.w) {
            if let Some(c) = self.at(x, y) {
                c.style.bg = bg;
            }
        }
    }

    /// Mutes rows `y0..y1` to one plain colour: what sits behind a dialog.
    pub(super) fn dim(&mut self, y0: u16, y1: u16, fg: Paint) {
        for y in y0..y1.min(self.h) {
            for x in 0..self.w {
                if let Some(c) = self.at(x, y) {
                    c.style = Style {
                        fg: Some(fg),
                        ..Style::default()
                    };
                }
            }
        }
    }

    /// Writes `text` from `x` up to (not including) column `end`; returns
    /// the column after it. A wide character that does not fit is left out.
    /// Keeps a cell's background when `style` has none.
    pub fn put(&mut self, x: u16, y: u16, text: &str, style: Style, end: u16) -> u16 {
        let end = end.min(self.w);
        let mut x = x;
        for ch in text.chars().filter(|&c| !joins_glyphs(c)) {
            let w = ch.width().unwrap_or(0) as u16;
            if w == 0 {
                if x > 0
                    && let Some(prev) = self.at(x - 1, y)
                    && !ch.is_control()
                {
                    prev.text.push(ch);
                }
                continue;
            }
            if x + w > end {
                break;
            }
            for i in 0..w {
                if let Some(c) = self.at(x + i, y) {
                    let bg = style.bg.or(c.style.bg);
                    c.text = if i == 0 {
                        ch.to_string()
                    } else {
                        String::new()
                    };
                    c.style = Style { bg, ..style };
                }
            }
            x += w;
        }
        x
    }

    /// The whole frame, drawn in one synchronized update. Without colour
    /// only bold and the drawn characters remain.
    pub fn to_ansi(&self, colour: bool) -> Vec<u8> {
        let mut out = String::from("\x1b[?2026h\x1b[?25l");
        for y in 0..self.h {
            let _ = write!(out, "\x1b[{};1H\x1b[0m", y + 1);
            let mut current = Style::default();
            for x in 0..self.w {
                let c = &self.cells[usize::from(y) * usize::from(self.w) + usize::from(x)];
                if c.text.is_empty() {
                    continue;
                }
                let style = if colour {
                    c.style
                } else {
                    Style {
                        bold: c.style.bold,
                        ..Style::default()
                    }
                };
                if style != current {
                    out.push_str(&sgr(&style));
                    current = style;
                }
                out.push_str(&c.text);
            }
            out.push_str("\x1b[0m");
        }
        out.push_str("\x1b[?2026l");
        out.into_bytes()
    }
}

/// Joiners, variation selectors and skin tones: a terminal may merge the
/// glyphs around them into one of a width the canvas cannot know.
fn joins_glyphs(c: char) -> bool {
    matches!(c, '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}' | '\u{e0100}'..='\u{e01ef}')
}

fn sgr(s: &Style) -> String {
    let mut out = String::from("\x1b[0");
    for (on, code) in [
        (s.bold, "1"),
        (s.dim, "2"),
        (s.italic, "3"),
        (s.underline, "4"),
        (s.inverse, "7"),
    ] {
        if on {
            out.push(';');
            out.push_str(code);
        }
    }
    for (paint, base) in [(s.fg, 38), (s.bg, 48)] {
        match paint {
            Some(Paint::Rgb(Rgb { r, g, b })) => {
                let _ = write!(out, ";{base};2;{r};{g};{b}");
            }
            Some(Paint::Idx(i)) => {
                let _ = write!(out, ";{base};5;{i}");
            }
            None => {}
        }
    }
    out.push('m');
    out
}

/// The selected pane's screen, as the preview has it.
#[derive(Debug, Clone, Default)]
pub enum Preview {
    #[default]
    None,
    Loading,
    Ready(Box<FrameEnvelope>),
    Failed(String),
}

/// What a frame needs beyond the screen's state.
pub struct View<'a> {
    pub theme: &'a Theme,
    pub preview: &'a Preview,
    pub now_ms: u64,
}

/// Which list entry each screen row shows, for clicks.
pub type Hits = Vec<(u16, usize)>;

fn glyph(g: Group) -> &'static str {
    match g {
        Group::Need => "◆",
        Group::Fail => "✕",
        Group::Done => "✓",
    }
}

fn group_colour(t: &Theme, g: Group) -> Rgb {
    match g {
        Group::Need => t.status_attention,
        Group::Fail => t.status_error,
        Group::Done => t.status_ok,
    }
}

fn heading(g: Group) -> &'static str {
    match g {
        Group::Need => "NEEDS YOU",
        Group::Fail => "FAILED",
        Group::Done => "DONE",
    }
}

pub(super) fn plain_width(s: &str) -> u16 {
    let w: usize = s.chars().map(|c| c.width().unwrap_or(0)).sum();
    u16::try_from(w).unwrap_or(u16::MAX)
}

/// `s` cut to `w` columns, with `…` when cut.
pub(super) fn clip(s: &str, w: u16) -> String {
    if plain_width(s) <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0) as u16;
        if used + cw + 1 > w {
            break;
        }
        out.push(c);
        used += cw;
    }
    if w > 0 {
        out.push('…');
    }
    out
}

/// `s` cut to `w` columns in the middle, so its end (a pane's `.N`) stays.
pub(super) fn clip_middle(s: &str, w: u16) -> String {
    if plain_width(s) <= w || w < 3 {
        return clip(s, w);
    }
    let head = clip(s, (w - 1) / 2 + 1);
    let mut tail = Vec::new();
    let mut room = w - plain_width(&head);
    for c in s.chars().rev() {
        let cw = c.width().unwrap_or(0) as u16;
        if cw > room {
            break;
        }
        tail.push(c);
        room -= cw;
    }
    head + &tail.iter().rev().collect::<String>()
}

/// Words wrapped to `w` columns, at most `max` lines; the last says `…` when cut.
pub(super) fn wrap(s: &str, w: u16, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in s.split(' ') {
        let candidate = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if plain_width(&candidate) <= w {
            line = candidate;
        } else {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            line = word.to_string();
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.len() > max {
        lines.truncate(max);
        if let Some(last) = lines.last_mut() {
            *last = clip(&format!("{last} …"), w);
        }
    }
    lines.into_iter().map(|l| clip(&l, w)).collect()
}

enum Line {
    Heading(Group, usize),
    First(usize),
    Second(usize),
    Blank,
}

/// Draws the screen; also the first list line to show next time, so the selection stays in view.
pub fn draw(screen: &Screen, view: &View<'_>, w: u16, h: u16) -> (Canvas, Hits, usize) {
    let t = view.theme;
    let mut cv = Canvas::new(w, h);
    let mut hits = Hits::new();
    if w < MIN.0 || h < MIN.1 {
        let msg = clip(
            &format!("Make the terminal larger ({}×{})", MIN.0, MIN.1),
            w,
        );
        let x = w.saturating_sub(plain_width(&msg)) / 2;
        cv.put(x, h / 2, &msg, Style::fg(t.status_fg), w);
        return (cv, hits, screen.scroll);
    }
    let muted = Style::fg(t.status_muted);
    header(&mut cv, screen, t);
    let narrow = w < PREVIEW_MIN_COLS;
    let entries = screen.entries();
    let selected = screen.selected_index(&entries);
    let (top, bottom) = (2u16, h - 1);

    if entries.is_empty() {
        let (big, small, colour) = if !screen.settled() {
            let n = screen.daemons.len();
            (
                format!("Checking {n} daemon{}…", if n == 1 { "" } else { "s" }),
                String::new(),
                t.status_muted,
            )
        } else if !screen.filter.is_empty() {
            (
                format!("No rows match \"{}\"", words::clean(&screen.filter)),
                String::new(),
                t.status_muted,
            )
        } else {
            let n = screen.daemons.len();
            let live = screen
                .daemons
                .iter()
                .filter(|d| d.reach == Reach::Live)
                .count();
            let silent = screen
                .daemons
                .iter()
                .filter(|d| matches!(d.reach, Reach::Silent | Reach::Refused(_)))
                .count();
            let s = |k: usize| if k == 1 { "" } else { "s" };
            if silent > 0 {
                (
                    "Nothing listed".into(),
                    format!(
                        "{silent} of {n} daemon{} not answering: what waits there is unknown.",
                        s(n)
                    ),
                    t.status_attention,
                )
            } else if n == 0 {
                (
                    "All clear".into(),
                    "No shux daemon is running.".into(),
                    t.status_ok,
                )
            } else {
                (
                    "All clear".into(),
                    format!("Nothing is waiting on you across {live} daemon{}.", s(live)),
                    t.status_ok,
                )
            }
        };
        let mid = top + (bottom - top) / 2;
        let big = clip(&big, w - 2);
        cv.put(
            (w - plain_width(&big)) / 2,
            mid.saturating_sub(1),
            &big,
            Style::fg(colour).bold(),
            w,
        );
        let small = clip(&small, w - 2);
        cv.put((w - plain_width(&small)) / 2, mid + 1, &small, muted, w);
        footer(&mut cv, screen, t, narrow, false);
        return (cv, hits, screen.scroll);
    }

    let list_w = if narrow {
        w
    } else {
        (u32::from(w) * 46 / 100).clamp(56, 92) as u16
    };
    if narrow && screen.preview_open {
        if let Some(i) = selected {
            preview(
                &mut cv,
                &entries[i],
                view,
                1,
                w - 1,
                top..bottom,
                !screen.is_going(),
            );
        }
        footer(&mut cv, screen, t, narrow, true);
        return (cv, hits, screen.scroll);
    }

    // The list.
    let mut lines = Vec::new();
    let mut first_at = Vec::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        if i == 0 || entries[i - 1].row.group != e.row.group {
            let n = entries
                .iter()
                .filter(|x| x.row.group == e.row.group)
                .count();
            lines.push(Line::Heading(e.row.group, n));
        }
        first_at.push(lines.len());
        lines.push(Line::First(i));
        lines.push(Line::Second(i));
        lines.push(Line::Blank);
    }
    let height = usize::from(bottom - top);
    let sel_line = selected.map_or(0, |s| first_at[s]);
    let max_off = lines.len().saturating_sub(height);
    let mut off = screen.scroll.min(max_off);
    for _ in 0..2 {
        let above = usize::from(off > 0);
        let below = usize::from(off + height < lines.len());
        if sel_line < off + above {
            // Keep the group's heading in view with its first row.
            let heading =
                usize::from(sel_line > 0 && matches!(lines[sel_line - 1], Line::Heading(..)));
            off = sel_line.saturating_sub(heading + usize::from(sel_line > heading));
        } else if sel_line + 2 > off + height - below {
            off = (sel_line + 2 + 1).saturating_sub(height);
        }
        off = off.min(max_off);
    }

    // The markers take the edge lines; a row cut by them or by the edge is
    // left out whole, and the markers count what is left out.
    let above = usize::from(off > 0);
    let below = usize::from(off + height < lines.len());
    let drawable = off + above..(off + height).min(lines.len()) - below;
    let shown: Vec<usize> = (0..entries.len())
        .filter(|&i| drawable.contains(&first_at[i]) && drawable.contains(&(first_at[i] + 1)))
        .collect();
    let hidden_above = shown.first().copied().unwrap_or(entries.len());
    let hidden_below = shown.last().map_or(0, |&l| entries.len() - 1 - l);
    for (n, line) in lines.iter().enumerate().skip(off).take(height) {
        let y = top + (n - off) as u16;
        if n == off && above == 1 {
            cv.put(4, y, &format!("↑ {hidden_above} more"), muted, list_w);
            continue;
        }
        if n + 1 == off + height && below == 1 {
            cv.put(4, y, &format!("↓ {hidden_below} more"), muted, list_w);
            continue;
        }
        match *line {
            // A heading shows only with its group's first row.
            Line::Heading(..) if !matches!(lines.get(n + 1), Some(Line::First(i)) if shown.contains(i)) =>
                {}
            Line::First(i) | Line::Second(i) if !shown.contains(&i) => {}
            Line::Heading(g, count) => {
                let x = cv.put(
                    2,
                    y,
                    heading(g),
                    Style::fg(group_colour(t, g)).bold(),
                    list_w,
                );
                cv.put(
                    x + 1,
                    y,
                    &count.to_string(),
                    Style::fg(group_colour(t, g)),
                    list_w,
                );
            }
            Line::Blank => {}
            Line::First(i) | Line::Second(i) => {
                let e = &entries[i];
                let first = matches!(line, Line::First(_));
                let is_sel = selected == Some(i);
                if is_sel {
                    cv.band(y, 1, list_w - 1, Some(Paint::Rgb(t.status_bg)));
                    cv.put(1, y, "▌", Style::fg(t.status_accent), list_w);
                }
                hits.push((y, i));
                row_line(&mut cv, e, first, is_sel, y, list_w, view);
            }
        }
    }
    if !narrow {
        for y in top..bottom {
            cv.put(list_w, y, "│", Style::fg(t.border_unfocused), w);
        }
        if let Some(i) = selected {
            preview(
                &mut cv,
                &entries[i],
                view,
                list_w + 2,
                w - 1,
                top..bottom,
                !screen.is_going(),
            );
        }
    }
    footer(&mut cv, screen, t, narrow, false);
    (cv, hits, off)
}

fn row_line(
    cv: &mut Canvas,
    e: &Entry<'_>,
    first: bool,
    selected: bool,
    y: u16,
    list_w: u16,
    view: &View<'_>,
) {
    let t = view.theme;
    let (one, two) = words::lines(e.row);
    let right = list_w - 1;
    if first {
        let colour = group_colour(t, e.row.group);
        cv.put(2, y, glyph(e.row.group), Style::fg(colour), right);
        let age_w = 4;
        let loc = words::location(&e.daemon.label, e.row);
        // Title and location share what the glyph, gaps and age leave: the
        // location takes what it needs, cut only when the title needs the
        // rest, and never below half.
        let room = list_w.saturating_sub(8 + age_w);
        let loc_w = plain_width(&loc).min(room.saturating_sub(plain_width(&one)).max(room / 2));
        let age_x = right - age_w;
        let loc_x = age_x - 1 - loc_w;
        let text_end = loc_x - 2;
        let mut style = Style::fg(t.status_fg);
        style.bold = true;
        cv.put(4, y, &clip(&one, text_end - 4), style, text_end);
        let label = words::clean(&e.daemon.label);
        let prefix = format!("{label} › ");
        let pw = plain_width(&prefix);
        // A pane keeps its `.N` and its session's start; the label stays whole.
        let loc = match loc.strip_prefix(&prefix) {
            Some(rest) if e.row.panes_in_window > 1 && loc_w >= pw + 3 => {
                prefix.clone() + &clip_middle(rest, loc_w - pw)
            }
            _ => clip(&loc, loc_w),
        };
        let start = loc_x + loc_w - plain_width(&loc);
        // The daemon's label in its own colour, the rest muted.
        let split = loc.find(" › ").filter(|_| loc.starts_with(&label));
        match split {
            Some(at) => {
                let x = cv.put(start, y, &loc[..at], Style::fg(t.status_branch), age_x);
                cv.put(x, y, &loc[at..], Style::fg(t.status_muted), age_x);
            }
            None => {
                cv.put(start, y, &loc, Style::fg(t.status_muted), age_x);
            }
        }
        let age = words::age(e.row.since, view.now_ms);
        cv.put(
            right - plain_width(&age),
            y,
            &age,
            Style::fg(t.status_muted),
            right,
        );
    } else if matches!(e.daemon.reach, Reach::Silent) {
        let why = format!(
            "{} is not answering · last known",
            words::clean(&e.daemon.label)
        );
        cv.put(
            4,
            y,
            &clip(&why, right - 4),
            Style::fg(t.status_error),
            right,
        );
    } else {
        let mut style = Style::fg(t.status_muted);
        if selected {
            style.fg = Some(Paint::Rgb(t.status_fg));
        }
        cv.put(4, y, &clip(&two, right - 4), style, right);
    }
}

fn header(cv: &mut Canvas, screen: &Screen, t: &Theme) {
    let w = cv.w;
    let bg = Some(Paint::Rgb(t.status_bg));
    cv.band(0, 0, w, bg);
    let c = screen.counts();
    let parts = |labels: [&str; 3]| {
        [
            (c.need, t.status_attention),
            (c.fail, t.status_error),
            (c.done, t.status_ok),
        ]
        .into_iter()
        .zip(labels)
        .map(|((n, colour), label)| {
            let colour = if n == 0 { t.status_muted } else { colour };
            (format!("{n} {label}"), colour)
        })
        .collect::<Vec<_>>()
    };
    let (state, brief, colour) = health(screen, t);
    let sw = plain_width(&state);
    // The full title and labels when they fit (with a warning, if any), else
    // the short ones.
    let full = parts(["need you", "failed", "done"]);
    let full_w =
        1 + plain_width("◆ attention") + full.iter().map(|(s, _)| 3 + plain_width(s)).sum::<u16>();
    let short = if brief.is_some() {
        full_w + 4 + sw >= w
    } else {
        full_w >= w
    };
    let mut parts = if short {
        parts(["need", "fail", "done"])
    } else {
        full
    };
    // A warning outranks the last counts.
    if let Some(brief) = &brief {
        let end = |p: &[(String, Rgb)]| {
            p.iter().map(|(s, _)| 3 + plain_width(s)).sum::<u16>() + if short { 0 } else { 12 }
        };
        while parts.len() > 1 && end(&parts) + 4 + plain_width(brief) >= w {
            parts.pop();
        }
    }
    let mut x = cv.put(1, 0, "◆", Style::fg(t.status_attention), w);
    if !short {
        x = cv.put(x + 1, 0, "attention", Style::fg(t.status_fg).bold(), w);
    }
    for (i, (text, colour)) in parts.iter().enumerate() {
        let gap = if i == 0 && short { 1 } else { 3 };
        x = cv.put(x + gap, 0, text, Style::fg(*colour), w);
    }
    let state = match brief {
        Some(brief) if x + 4 + sw >= w => brief,
        _ => state,
    };
    let sw = plain_width(&state);
    if x + 4 + sw < w {
        cv.put(w - 1 - sw, 0, &state, Style::fg(colour), w);
    }
}

/// The header's word on the daemons: live only when every one answers. A
/// warning comes with a short form, for a header too narrow for the long one.
fn health(screen: &Screen, t: &Theme) -> (String, Option<String>, Rgb) {
    let n = screen.daemons.len();
    let s = if n == 1 { "" } else { "s" };
    let unread = screen
        .daemons
        .iter()
        .filter(|d| matches!(d.reach, Reach::Silent | Reach::Refused(_)))
        .count();
    if n == 0 {
        ("no daemons".into(), None, t.status_muted)
    } else if !screen.settled() {
        let answered = screen
            .daemons
            .iter()
            .filter(|d| d.reach != Reach::Checking)
            .count();
        let state = format!("checking {answered} of {n} daemon{s}");
        (state, None, t.status_muted)
    } else if unread > 0 {
        let state = format!("{unread} of {n} not answering");
        (state, Some(format!("{unread} down")), t.status_error)
    } else {
        (format!("{n} daemon{s} · live"), None, t.status_muted)
    }
}

fn footer(cv: &mut Canvas, screen: &Screen, t: &Theme, narrow: bool, preview_open: bool) {
    let (w, y) = (cv.w, cv.h - 1);
    cv.band(y, 0, w, Some(Paint::Rgb(t.status_bg)));
    let key = Style::fg(t.status_accent).bold();
    let label = Style::fg(t.status_muted);
    if screen.editing_filter {
        let x = cv.put(1, y, "filter: ", label, w);
        let x = cv.put(x, y, &screen.filter, Style::fg(t.status_fg), w);
        let x = cv.put(x, y, "▏", Style::fg(t.status_accent), w);
        let x = cv.put(x + 3, y, "↵", key, w);
        let x = cv.put(x + 1, y, "keep", label, w);
        let x = cv.put(x + 3, y, "esc", key, w);
        cv.put(x + 1, y, "clear", label, w);
        return;
    }
    let hints: Vec<(&str, &str)> = if screen.is_going() {
        Vec::new()
    } else if preview_open {
        vec![("←", "back"), ("↵", "go"), ("d", "dismiss"), ("q", "close")]
    } else {
        let mut h = vec![("↑↓ j k", "move"), ("↵", "go")];
        if narrow {
            h.push(("→", "preview"));
        }
        h.push(("a", "everything"));
        h.extend([
            ("d", "dismiss"),
            ("u", "undo"),
            ("/", "filter"),
            ("q", "close"),
        ]);
        h
    };
    let tail = tail(screen, t);
    let tail_w = tail.as_ref().map_or(0, |(s, _)| plain_width(s) + 2);
    // Drop hints from the middle until they fit; `q close` always stays.
    let mut shown = hints.clone();
    let width = |h: &[(&str, &str)]| -> u16 {
        h.iter()
            .map(|(k, l)| plain_width(k) + 1 + plain_width(l) + 3)
            .sum::<u16>()
            + 1
    };
    while shown.len() > 1 && width(&shown) + tail_w > w {
        shown.remove(shown.len() - 2);
    }
    let mut x = 1;
    for (k, l) in &shown {
        x = cv.put(x, y, k, key, w);
        x = cv.put(x + 1, y, l, label, w) + 3;
    }
    if let Some((text, colour)) = tail {
        let text = clip(&text, w.saturating_sub(x + 1));
        let tw = plain_width(&text);
        if tw > 0 {
            cv.put(w - 1 - tw, y, &text, Style::fg(colour), w);
        }
    }
}

/// The footer's right end: a passing message, else what is wrong, else the filter.
fn tail(screen: &Screen, t: &Theme) -> Option<(String, Rgb)> {
    if let Some(f) = screen.flash() {
        return Some((words::clean(f), t.status_attention));
    }
    let silent: Vec<String> = screen
        .daemons
        .iter()
        .filter(|d| matches!(d.reach, Reach::Silent | Reach::Refused(_)))
        .map(|d| words::clean(&d.label))
        .collect();
    if !silent.is_empty() {
        return Some((
            format!("{} not answering", silent.join(", ")),
            t.status_error,
        ));
    }
    (!screen.filter.is_empty()).then(|| {
        (
            format!("filter: {}", words::clean(&screen.filter)),
            t.status_muted,
        )
    })
}

fn cap_paint(c: Option<CapColor>) -> Option<Paint> {
    c.map(|c| match c {
        CapColor::Idx(i) => Paint::Idx(i),
        CapColor::Rgb([r, g, b]) => Paint::Rgb(Rgb::new(r, g, b)),
    })
}

fn preview(
    cv: &mut Canvas,
    e: &Entry<'_>,
    view: &View<'_>,
    x0: u16,
    x1: u16,
    rows: std::ops::Range<u16>,
    buttons: bool,
) {
    let (top, bottom) = (rows.start, rows.end);
    let t = view.theme;
    let w = x1.saturating_sub(x0);
    let row = e.row;
    let colour = group_colour(t, row.group);
    let muted = Style::fg(t.status_muted);
    let mut y = top;
    let mut place = format!(
        "{} › session {} · window {}",
        words::clean(&e.daemon.label),
        words::clean(&row.session),
        words::clean(&row.window)
    );
    if row.panes_in_window > 1 {
        place.push_str(&format!(" · pane {}", row.pane_index));
    }
    let tag = format!(
        "{} {}",
        glyph(row.group),
        row.kind
            .as_deref()
            .map(words::clean)
            .unwrap_or_else(|| match row.group {
                Group::Need => "waiting".into(),
                Group::Fail => "failed".into(),
                Group::Done => "done".into(),
            })
    );
    let tag_w = plain_width(&tag);
    cv.put(x0, y, &clip(&place, w.saturating_sub(tag_w + 2)), muted, x1);
    cv.put(x1 - tag_w, y, &tag, Style::fg(colour), x1);
    y += 1;
    cv.put(
        x0,
        y,
        &"─".repeat(usize::from(w)),
        Style::fg(t.border_unfocused),
        x1,
    );
    y += 1;
    let (one, two) = words::lines(row);
    let (title, body) = match row.group {
        Group::Need => (
            "WAITING ON",
            row.text.as_deref().map(words::clean).unwrap_or(one),
        ),
        Group::Fail => (
            "WHAT FAILED",
            row.command
                .as_deref()
                .map(words::clean)
                .filter(|c| !c.is_empty())
                .unwrap_or(one),
        ),
        Group::Done => (
            "FINISHED",
            row.text.as_deref().map(words::clean).unwrap_or(one),
        ),
    };
    cv.put(x0, y, title, Style::fg(colour).bold(), x1);
    y += 1;
    for line in wrap(&body, w, 3) {
        cv.put(
            x0,
            y,
            &line,
            Style::fg(if row.group == Group::Need {
                colour
            } else {
                t.status_fg
            }),
            x1,
        );
        y += 1;
    }
    cv.put(x0, y, &clip(&two, w), muted, x1);
    y += 2;
    let button_y = bottom - 1;
    if y + 2 <= button_y {
        cv.put(x0, y, "ON SCREEN NOW", muted.bold(), x1);
        y += 1;
        let room = usize::from(button_y.saturating_sub(y + 1));
        match view.preview {
            Preview::Ready(frame) => screen_rows(cv, frame, x0, x1, y, room),
            Preview::Loading | Preview::None => {
                cv.put(x0, y, "Reading the pane's screen…", muted, x1);
            }
            Preview::Failed(why) => {
                cv.put(
                    x0,
                    y,
                    &clip(&words::clean(why), w),
                    Style::fg(t.status_error),
                    x1,
                );
            }
        }
    }
    if !buttons {
        return;
    }
    let x = cv.put(x0, button_y, "↵", Style::fg(t.status_accent).bold(), x1);
    let x = cv.put(
        x + 1,
        button_y,
        "go to this pane",
        Style::fg(t.status_fg),
        x1,
    );
    let x = cv.put(x + 4, button_y, "d", Style::fg(t.status_accent).bold(), x1);
    cv.put(x + 1, button_y, "dismiss", muted, x1);
}

/// The pane's last non-blank rows that fit, in their own colours, clipped.
pub(super) fn screen_rows(
    cv: &mut Canvas,
    frame: &FrameEnvelope,
    x0: u16,
    x1: u16,
    y: u16,
    room: usize,
) {
    let text_of = |r: &shux_vt::RowRepr| -> bool {
        r.runs.iter().any(|run| match run {
            Run::Cells {
                content: RunContent::Simple(s),
                ..
            } => !s.trim().is_empty(),
            Run::Cells {
                content: RunContent::Complex(v),
                ..
            } => v.iter().any(|s| !s.trim().is_empty()),
            Run::Mask { .. } => true,
        })
    };
    let Some(last) = frame.rows.iter().rposition(text_of) else {
        return;
    };
    let first = (last + 1).saturating_sub(room);
    for (n, r) in frame.rows[first..=last].iter().enumerate() {
        let row_y = y + n as u16;
        for run in &r.runs {
            let Run::Cells {
                col,
                content,
                style,
            } = run
            else {
                continue;
            };
            let s = Style {
                fg: cap_paint(style.fg),
                bg: cap_paint(style.bg),
                bold: style.bold,
                dim: style.dim,
                italic: style.italic,
                underline: style.underline,
                inverse: style.inverse,
            };
            let text: String = match content {
                RunContent::Simple(s) => s.clone(),
                RunContent::Complex(v) => v.concat(),
            };
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            cv.put(x0 + col, row_y, &text, s, x1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_wider_than_u16_measures_as_the_widest() {
        assert_eq!(plain_width(&"x".repeat(70_000)), u16::MAX);
    }

    #[test]
    fn text_after_a_joined_emoji_lands_where_the_canvas_put_it() {
        let mut cv = Canvas::new(24, 1);
        let end = cv.put(
            0,
            0,
            "a👨\u{200d}👩\u{200d}👧 ❤\u{fe0f}👍\u{1f3fd}b",
            Style::default(),
            24,
        );
        cv.put(end, 0, "|", Style::default(), 24);
        let mut vt = shux_vt::VirtualTerminal::new(1, 24);
        vt.process(&cv.to_ansi(false));
        let at = vt.grid().visible_row(0).get(usize::from(end)).map(|c| c.ch);
        assert_eq!(at, Some('|'), "{:?}", vt.capture_text(None));
    }

    #[test]
    fn a_daemon_that_never_answered_is_not_all_clear() {
        for reach in [Reach::Silent, Reach::Refused("refused".into())] {
            let unread = super::super::screen::Daemon {
                instance: "i1".into(),
                label: "api".into(),
                socket: "/tmp/api.sock".into(),
                runtime_dir: "/tmp".into(),
                counts: Default::default(),
                reach,
                rows: Vec::new(),
                overview: None,
                overview_fresh: false,
                overview_why: None,
                pid: 0,
                started_at_ms: 0,
            };
            let view = View {
                theme: &Theme::DEFAULT,
                preview: &Preview::None,
                now_ms: 0,
            };
            let (cv, _, _) = draw(&Screen::new(vec![unread]), &view, 120, 34);
            let mut vt = shux_vt::VirtualTerminal::new(34, 120);
            vt.process(&cv.to_ansi(false));
            let text = vt.capture_text(None);
            assert!(!text.contains("All clear"), "{text}");
            assert!(text.contains("1 of 1 daemon not answering"), "{text}");
        }
    }

    use crate::attention_screen::screen::tests::{daemon, row};
    use crate::attention_screen::words::{Group, Row};

    /// The frame's text lines, its hits and the scroll it chose.
    fn frame(s: &Screen, w: u16, h: u16) -> (Vec<String>, Hits, usize) {
        let view = View {
            theme: &Theme::DEFAULT,
            preview: &Preview::None,
            now_ms: 0,
        };
        let (cv, hits, off) = draw(s, &view, w, h);
        let mut vt = shux_vt::VirtualTerminal::new(usize::from(h), usize::from(w));
        vt.process(&cv.to_ansi(false));
        let lines = vt.capture_text(None).lines().map(str::to_owned).collect();
        (lines, hits, off)
    }

    #[test]
    fn the_header_never_calls_a_frozen_daemon_live() {
        let mut frozen = daemon("i2", "hub", vec![row("h", Group::Need, 5, "agent")]);
        frozen.reach = Reach::Silent;
        let s = Screen::new(vec![
            daemon("i1", "api", vec![row("a", Group::Need, 1, "build")]),
            frozen,
        ]);
        let (lines, _, _) = frame(&s, 120, 34);
        assert!(!lines[0].contains("live"), "{}", lines[0]);
        assert!(lines[0].contains("1 of 2 not answering"), "{}", lines[0]);
        // However narrow: the header is the one place that always shows.
        for w in [MIN.0, 50, 60] {
            let (lines, _, _) = frame(&s, w, MIN.1);
            let said = lines[0].contains("1 of 2 not answering") || lines[0].contains("1 down");
            assert!(said, "{w}: {}", lines[0]);
        }
        // Even when two-digit counts fill the narrowest header.
        let many: Vec<Row> = [Group::Need, Group::Fail, Group::Done]
            .into_iter()
            .flat_map(|g| (0..10).map(move |i| row(&format!("{g:?}{i}"), g, i, "agent")))
            .collect();
        let mut frozen = daemon("i2", "hub", Vec::new());
        frozen.reach = Reach::Silent;
        let mut s = Screen::new(vec![daemon("i1", "api", Vec::new()), frozen]);
        s.listing("i1", many, Default::default());
        s.silent("i2");
        let (lines, _, _) = frame(&s, MIN.0, MIN.1);
        assert!(lines[0].contains("1 down"), "{}", lines[0]);

        let (lines, _, _) = frame(&Screen::new(Vec::new()), 120, 34);
        assert!(!lines[0].contains("live"), "{}", lines[0]);
    }

    #[test]
    fn a_jump_keeps_its_way_back_in_view_at_forty_columns() {
        let mut r = row("r", Group::Need, 1, "agent");
        r.session = "api".into();
        let mut s = Screen::new(vec![daemon("i1", "api", Vec::new())]);
        s.listing("i1", vec![r.clone()], Default::default());
        s.going(crate::attention_screen::words::going("api", &r));
        let (lines, _, _) = frame(&s, MIN.0, 24);
        let foot = lines.last().expect("a footer");
        assert!(foot.contains("Esc stays here"), "{foot}");
        // q gives up the jump; it closes nothing while one is under way.
        assert!(!foot.contains("close"), "{foot}");
        // Nor does the preview offer keys that do something else now.
        let (lines, _, _) = frame(&s, 120, 34);
        assert!(
            !lines.iter().any(|l| l.contains("go to this pane")),
            "{lines:#?}"
        );
        s.say("Stayed here".into());
        let (lines, _, _) = frame(&s, MIN.0, 24);
        assert!(lines.last().expect("a footer").contains("q close"));
    }

    #[test]
    fn the_preview_names_the_pane_the_row_names() {
        let mut r = row("r", Group::Need, 1, "agent");
        (r.panes_in_window, r.pane_index) = (2, 2);
        let mut s = Screen::new(vec![daemon("i1", "hub", Vec::new())]);
        s.listing("i1", vec![r], Default::default());
        let (lines, _, _) = frame(&s, 120, 34);
        assert!(lines.iter().any(|l| l.contains("· pane 2")), "{lines:#?}");
    }

    #[test]
    fn two_panes_of_one_window_read_apart_with_room_to_spare() {
        let panes = |session: &str| -> Vec<Row> {
            let mut rows: Vec<Row> = (1..=2)
                .map(|i| {
                    let mut r = row(&format!("p{i}"), Group::Need, i as u64, "agent");
                    r.session = session.into();
                    (r.panes_in_window, r.pane_index) = (2, i);
                    r
                })
                .collect();
            let mut long = row("f", Group::Fail, 3, "deploy");
            long.text = Some("q9-work.sh stopped with an error".into());
            rows.push(long);
            rows
        };
        let s = Screen::new(vec![daemon("i1", "hub", panes("frontend-app"))]);
        for (w, h) in [(120, 34), (200, 50), (80, 24)] {
            let (lines, _, _) = frame(&s, w, h);
            for p in ["hub › frontend-app:agent.1", "hub › frontend-app:agent.2"] {
                assert!(lines.iter().any(|l| l.contains(p)), "{w}: {p}\n{lines:#?}");
            }
        }
        let long = "checkout-service-payments-reconciliation";
        let s = Screen::new(vec![daemon("i1", "hub", panes(long))]);
        for (w, h) in [(200, 50), (60, 24), (MIN.0, MIN.1)] {
            let (lines, _, _) = frame(&s, w, h);
            for p in ["t.1 ", "t.2 "] {
                assert!(lines.iter().any(|l| l.contains(p)), "{w}: {p}\n{lines:#?}");
            }
        }
    }

    #[test]
    fn panes_of_two_sessions_read_apart_at_forty_columns() {
        let rows: Vec<Row> = ["frontend-app", "backend-api"]
            .into_iter()
            .flat_map(|session| {
                (1..=2).map(move |i| {
                    let mut r = row(&format!("{session}{i}"), Group::Need, 1, "agent");
                    r.text = Some("Is waiting on you".into());
                    r.session = session.into();
                    (r.panes_in_window, r.pane_index) = (2, i);
                    r
                })
            })
            .collect();
        let s = Screen::new(vec![daemon("i1", "hub", rows)]);
        let (lines, _, _) = frame(&s, MIN.0, 24);
        let firsts: std::collections::HashSet<String> = lines
            .iter()
            .filter(|l| l.contains("Is waiting"))
            .map(|l| l.replace('▌', " "))
            .collect();
        assert_eq!(firsts.len(), 4, "{lines:#?}");
    }

    #[test]
    fn a_row_names_its_whole_location_at_eighty_columns() {
        let mut r = row("r", Group::Done, 1, "review");
        r.session = "api".into();
        let s = Screen::new(vec![daemon("i1", "hub", vec![r])]);
        let (lines, _, _) = frame(&s, 80, 24);
        assert!(
            lines.iter().any(|l| l.contains("hub › api:review")),
            "{lines:#?}"
        );
    }

    #[test]
    fn every_count_in_the_header_fits_at_forty_columns() {
        let need = (0..12).map(|i| row(&format!("n{i}"), Group::Need, i, "agent"));
        let done = (0..105).map(|i| row(&format!("d{i}"), Group::Done, i, "build"));
        let s = Screen::new(vec![daemon("i1", "api", need.chain(done).collect())]);
        let (lines, _, _) = frame(&s, MIN.0, MIN.1);
        for count in ["12 need", "0 fail", "105 done"] {
            assert!(lines[0].contains(count), "{count} in {:?}", lines[0]);
        }
    }

    #[test]
    fn a_row_shows_both_its_lines_or_neither_and_the_more_counts_agree() {
        use crossterm::event::{KeyCode, KeyEvent};
        let rows: Vec<Row> = [Group::Need, Group::Fail, Group::Done]
            .into_iter()
            .flat_map(|g| (0..3).map(move |i| row(&format!("{g:?}{i}"), g, i, "agent")))
            .collect();
        let n = rows.len();
        for h in MIN.1..MIN.1 + 8 {
            let mut s = Screen::new(vec![daemon("i1", "api", Vec::new())]);
            s.listing("i1", rows.clone(), Default::default());
            let keys =
                std::iter::repeat_n(KeyCode::Down, n).chain(std::iter::repeat_n(KeyCode::Up, n));
            for (step, key) in keys.enumerate() {
                s.scroll = whole_rows(&s, n, h, &format!("height {h}, step {step}"));
                s.key(KeyEvent::from(key), 1, true);
            }
        }
    }

    /// Asserts that `s` at 40 × `h` draws each row whole or not at all, keeps
    /// the selection in view and counts the hidden rows rightly; the scroll it drew.
    fn whole_rows(s: &Screen, n: usize, h: u16, step: &str) -> usize {
        let (lines, hits, off) = frame(s, MIN.0, h);
        let shown: Vec<usize> = (0..n)
            .filter(|i| {
                let halves = hits.iter().filter(|(_, at)| at == i).count();
                assert!(
                    halves == 0 || halves == 2,
                    "{step}: row {i} has {halves} line(s)\n{lines:#?}"
                );
                halves == 2
            })
            .collect();
        let selected = s.selected_index(&s.entries()).expect("selected");
        assert!(
            shown.contains(&selected),
            "{step}: selection hidden\n{lines:#?}"
        );
        let more = |arrow: &str| -> usize {
            lines
                .iter()
                .filter_map(|l| l.trim().strip_prefix(arrow)?.strip_suffix(" more"))
                .map(|k| k.trim().parse::<usize>().expect("a count"))
                .sum()
        };
        let first = shown.first().copied().unwrap_or(0);
        let last = shown.last().copied().unwrap_or(0);
        assert_eq!(more("↑"), first, "{step}\n{lines:#?}");
        assert_eq!(more("↓"), n - 1 - last, "{step}\n{lines:#?}");
        off
    }
}
