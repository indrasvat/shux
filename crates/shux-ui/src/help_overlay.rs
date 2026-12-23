//! Static keybinding and welcome overlays composed into the attach frame.

use unicode_width::UnicodeWidthStr;

use shux_core::theme::Theme;

use crate::buffer::FrameBuffer;
use crate::copy_mode::tile_style;

/// One row in the overlay: the displayable key combo + the action
/// description. Both are static strings keyed off what the input map
/// actually does — see `attach::key_to_prefix_action`.
struct Entry {
    key: &'static str,
    desc: &'static str,
}

/// Sectioned cheat sheet. Categories are ordered the way a new user
/// usually discovers features: navigation first, then layout, then
/// session/window management, then misc.
struct Section {
    title: &'static str,
    entries: &'static [Entry],
}

// Sections kept dense enough to fit a 37-row terminal: 20 entries across 6
// sections. Default keys are leader-only; when the legacy Alt preset is active,
// the footer notes it without expanding the box.
const SECTIONS: &[Section] = &[
    Section {
        title: "Pane focus",
        entries: &[
            Entry {
                key: "Prefix h / j / k / l",
                desc: "Focus pane left / down / up / right",
            },
            Entry {
                key: "Prefix o",
                desc: "Cycle focus to next pane",
            },
        ],
    },
    Section {
        title: "Pane layout",
        entries: &[
            Entry {
                key: "Prefix | / -",
                desc: "Split vertical / horizontal",
            },
            Entry {
                key: "Prefix Space",
                desc: "Smart split (auto-axis)",
            },
            Entry {
                key: "Prefix z",
                desc: "Toggle zoom on focused pane",
            },
            Entry {
                key: "Prefix x",
                desc: "Close focused pane (asks if busy)",
            },
            Entry {
                key: "Prefix ←/→/↑/↓",
                desc: "Resize focused pane (5%)",
            },
        ],
    },
    Section {
        title: "Windows",
        entries: &[
            Entry {
                key: "Prefix c / n / p / 1-9",
                desc: "Create / next / prev / switch window",
            },
            Entry {
                key: "Prefix a",
                desc: "Every pane that needs you, on all daemons",
            },
        ],
    },
    Section {
        title: "Mouse",
        entries: &[
            Entry {
                key: "Scroll wheel",
                desc: "Scrollback, or the app in the pane under the pointer",
            },
            Entry {
                key: "Click / drag",
                desc: "The app's when the pane uses the mouse; else select",
            },
            Entry {
                key: "Shift + drag",
                desc: "Selects even then, host permitting; right-click: menu",
            },
        ],
    },
    Section {
        title: "Copy mode",
        entries: &[
            Entry {
                key: "Prefix [",
                desc: "Enter copy mode on focused pane",
            },
            Entry {
                key: "hjkl / arrows",
                desc: "Move cursor (in copy mode)",
            },
            Entry {
                key: "v",
                desc: "Begin / clear selection",
            },
            Entry {
                key: "y",
                desc: "Yank to clipboard (OSC 52) and exit",
            },
        ],
    },
    Section {
        title: "Session & misc",
        entries: &[
            Entry {
                key: "Prefix g",
                desc: "Lock mode (pass all keys; {unlock} unlocks)",
            },
            Entry {
                key: "Prefix d / r / Prefix",
                desc: "Detach / force redraw / send literal leader",
            },
            Entry {
                key: "Prefix ?",
                desc: "Toggle this help overlay",
            },
            Entry {
                key: "Esc or q",
                desc: "Dismiss overlay / exit copy mode",
            },
        ],
    },
];

/// What a read-only client can do: watch, scroll, select, copy, leave.
const VIEWER_SECTIONS: &[Section] = &[
    Section {
        title: "Read-only: your keys do not reach the session",
        entries: &[
            Entry {
                key: "Scroll wheel",
                desc: "Scroll the focused pane's scrollback",
            },
            Entry {
                key: "Click / drag",
                desc: "Select in the focused pane; right-click: menu",
            },
        ],
    },
    Section {
        title: "Copy mode",
        entries: &[
            Entry {
                key: "Prefix [",
                desc: "Enter copy mode on focused pane",
            },
            Entry {
                key: "hjkl / arrows",
                desc: "Move cursor (in copy mode)",
            },
            Entry {
                key: "/ or ?  n / N",
                desc: "search forward / back, next / previous",
            },
            Entry {
                key: "v",
                desc: "Begin / clear selection",
            },
            Entry {
                key: "y",
                desc: "Yank to clipboard (OSC 52) and exit",
            },
        ],
    },
    Section {
        title: "Session & misc",
        entries: &[
            Entry {
                key: "Prefix d",
                desc: "Detach client",
            },
            Entry {
                key: "Prefix r",
                desc: "Force full redraw",
            },
            Entry {
                key: "Prefix ?",
                desc: "Toggle this help overlay",
            },
            Entry {
                key: "Esc or q",
                desc: "Dismiss overlay / exit copy mode",
            },
        ],
    },
];

pub fn compose_help(
    buf: &mut FrameBuffer,
    theme: &Theme,
    prefix_label: &str,
    unlock_label: &str,
    alt_preset: bool,
    read_only: bool,
) {
    let (title, sections) = if read_only {
        (
            format!(" shux — read-only (prefix = {prefix_label}) "),
            VIEWER_SECTIONS,
        )
    } else {
        (
            format!(" shux — keybindings (prefix = {prefix_label}) "),
            SECTIONS,
        )
    };
    let body: Vec<String> = build_body_lines(sections)
        .into_iter()
        .map(|line| line.replace("{unlock}", unlock_label))
        .collect();
    let footer = if !read_only && alt_preset {
        "  Esc or q to dismiss · Alt preset active"
    } else {
        "  Esc or q to dismiss"
    };
    let title_width = display_width(&title);
    let inner_width = body
        .iter()
        .map(|line| display_width(line))
        .max()
        .unwrap_or(0)
        .max(title_width)
        .max(display_width(footer))
        .max(40);
    let width = inner_width + 6;
    let height = body.len() + 4;
    let (cols, rows) = (usize::from(buf.width()), usize::from(buf.height()));
    let border = tile_style(theme.status_accent, theme.status_bg, false);
    if cols < 8 || rows < 4 {
        return;
    }
    if width + 2 > cols || height + 2 > rows {
        let actions = format!(
            " {prefix_label} |/- split · hjkl focus · x close · g lock · d detach · Esc closes "
        );
        let size_note = format!(
            " Full help needs a taller window ({}×{}) · Esc or q closes ",
            width + 2,
            height + 2
        );
        if display_width(&actions) + 2 <= cols {
            let w = display_width(&actions);
            buf.paint_row(((cols - w) / 2) as u16, 0, w as u16, &actions, &border);
            if rows >= 5 && display_width(&size_note) + 2 <= cols {
                let sw = display_width(&size_note);
                buf.paint_row(((cols - sw) / 2) as u16, 1, sw as u16, &size_note, &border);
            }
            return;
        }
        let candidates = [
            format!(" {prefix_label} ? full help needs taller window · Esc closes "),
            format!(" {prefix_label} + ?  for help "),
        ];
        if let Some(hint) = candidates.iter().find(|h| display_width(h) + 2 <= cols) {
            let w = display_width(hint);
            buf.paint_row(((cols - w) / 2) as u16, 0, w as u16, hint, &border);
        }
        return;
    }

    let width = width as u16;
    let x = (buf.width() - width) / 2;
    let y = (buf.height() - height as u16) / 2;
    let title_pad = inner_width + 4 - title_width;
    let left = title_pad / 2;
    let top = format!(
        "╭{}{title}{}╮",
        "─".repeat(left),
        "─".repeat(title_pad - left)
    );
    buf.paint_row(x, y, width, &top, &border);

    let normal = tile_style(theme.status_fg, theme.status_bg, false);
    let mut dim = normal.clone();
    dim.attrs.dim = true;
    for (index, line) in body.iter().map(String::as_str).chain([footer]).enumerate() {
        let row = y + index as u16 + 1;
        buf.paint_row(x, row, 1, "│", &border);
        let (style, text) = if index == body.len() {
            (&dim, line.to_owned())
        } else {
            (&normal, format!("  {line}"))
        };
        buf.paint_row(x + 1, row, width - 2, &text, style);
        buf.paint_row(x + width - 1, row, 1, "│", &border);
    }
    let bottom = format!("╰{}╯", "─".repeat(usize::from(width - 2)));
    buf.paint_row(x, y + body.len() as u16 + 2, width, &bottom, &border);
}

pub fn compose_welcome_toast(buf: &mut FrameBuffer, theme: &Theme, prefix: &str, nerd_fonts: bool) {
    let icon = if nerd_fonts { '\u{f489}' } else { '◆' };
    let lines = [
        format!(" {icon} welcome to shux "),
        String::new(),
        format!("prefix is {prefix}"),
        String::new(),
        format!("{prefix} ?    open help (every shortcut)"),
        format!("{prefix} d    detach (session keeps running)"),
        format!("{prefix} |    split vertical"),
        String::new(),
        " press any key to dismiss ".to_string(),
    ];
    let width = lines
        .iter()
        .map(|line| display_width(line))
        .max()
        .unwrap_or(0) as u16
        + 4;
    let height = lines.len() as u16 + 2;
    if buf.width() < width || buf.height() < height {
        return;
    }
    let x = (buf.width() - width) / 2;
    let y = (buf.height() - height) / 2;
    let border = tile_style(theme.status_accent, theme.status_bg, false);
    let title = tile_style(theme.status_accent, theme.status_bg, true);
    let body = tile_style(theme.status_muted, theme.status_bg, false);
    let rule = "─".repeat(usize::from(width - 2));
    buf.paint_row(x, y, width, &format!("╭{rule}╮"), &border);
    for (index, line) in lines.iter().enumerate() {
        let row = y + index as u16 + 1;
        let style = if index == 0 { &title } else { &body };
        buf.paint_row(x, row, 1, "│", &border);
        buf.paint_row(x + 1, row, width - 2, &format!(" {line}"), style);
        buf.paint_row(x + width - 1, row, 1, "│", &border);
    }
    buf.paint_row(x, y + height - 1, width, &format!("╰{rule}╯"), &border);
}

fn build_body_lines(sections: &[Section]) -> Vec<String> {
    // Two-column layout: key column padded to a fixed width, then desc.
    let key_col_w = sections
        .iter()
        .flat_map(|s| s.entries.iter())
        .map(|e| display_width(e.key))
        .max()
        .unwrap_or(20);

    let mut out = Vec::new();
    for (i, section) in sections.iter().enumerate() {
        if i > 0 {
            out.push(String::new()); // blank line between sections
        }
        // Section header: uppercase title, dim style applied at render time.
        out.push(format!("── {} ──", section.title));
        for entry in section.entries {
            let pad = key_col_w.saturating_sub(display_width(entry.key));
            out.push(format!(
                "  {}{}    {}",
                entry.key,
                " ".repeat(pad),
                entry.desc
            ));
        }
    }
    out
}

fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn help(cols: u16, rows: u16, prefix: &str) -> FrameBuffer {
        let mut frame = FrameBuffer::new(cols, rows);
        compose_help(&mut frame, &Theme::DEFAULT, prefix, "F12", false, false);
        frame
    }

    fn text(frame: &FrameBuffer) -> String {
        frame.diff().iter().map(|cell| cell.cell.ch).collect()
    }

    /// 37 rows is the overlay's minimum and nothing pinned it: a section that
    /// grows silently drops everyone on a 37-38 row terminal to the one-line
    /// fallback hint. If this fails, shrink the section, don't raise the bound.
    #[test]
    fn the_overlay_still_fits_the_smallest_terminal_it_always_has() {
        const MIN_ROWS: u16 = 37;
        let render = |rows: u16| text(&help(120, rows, "^Sp"));
        // A row from the LAST section -- proves the whole table rendered.
        assert!(
            render(MIN_ROWS).contains("Scroll wheel"),
            "the full cheat sheet no longer fits in {MIN_ROWS} rows; a section grew"
        );
        assert!(
            !render(MIN_ROWS - 1).contains("Scroll wheel"),
            "the fallback boundary moved DOWN — this test is now measuring \
             something other than the real minimum"
        );
    }

    #[test]
    fn renders_into_buffer_for_reasonable_size() {
        let s = text(&help(100, 40, "^Sp"));
        assert!(s.contains("Pane focus"), "missing 'Pane focus' section");
        assert!(s.contains("Copy mode"), "missing 'Copy mode' section");
        assert!(s.contains("Esc or q"), "missing dismiss hint");
        assert!(s.contains("Prefix a"), "missing the attention screen");
        assert!(s.contains("Prefix g"), "missing lock mode");
        assert!(
            !s.contains("Alt + arrows"),
            "default help must not advertise Alt keys"
        );
        assert!(s.contains('╭'), "missing border");

        let mut alt_frame = FrameBuffer::new(100, 40);
        compose_help(&mut alt_frame, &Theme::DEFAULT, "^Sp", "^G", true, false);
        let alt_text = text(&alt_frame);
        assert!(alt_text.contains("Alt preset active"));
        assert!(
            alt_text.contains("^G unlocks"),
            "help must name configured unlock key: {alt_text:?}"
        );
    }

    #[test]
    fn falls_back_to_hint_for_tiny_terminal() {
        let s = text(&help(30, 5, "^Sp"));
        // Tiny: should only emit the single-line hint, no section title.
        assert!(!s.contains("Pane focus"));
        assert!(s.contains("for help"));

        // 80x24: compact action strip names real verbs and notes taller window.
        let s80 = text(&help(80, 24, "^Sp"));
        assert!(s80.contains("|/- split"), "{s80:?}");
        assert!(s80.contains("hjkl focus"), "{s80:?}");
        assert!(s80.contains("taller window"), "{s80:?}");
        assert!(s80.contains("Esc closes"), "{s80:?}");
    }

    #[test]
    fn the_overlay_and_its_fallback_name_the_prefix_they_are_given() {
        let render = |cols, rows| text(&help(cols, rows, "^B"));
        let full = render(120, 40);
        assert!(
            full.contains("keybindings (prefix = ^B)"),
            "title: {full:?}"
        );
        let hint = render(30, 5);
        assert!(
            hint.contains(" ^B + ?  for help "),
            "fallback hint: {hint:?}"
        );
        for s in [full, hint] {
            assert!(!s.contains("Ctrl+Space"), "a default prefix is still named");
        }
    }

    #[test]
    fn produces_no_output_when_terminal_too_small() {
        assert!(help(4, 2, "^Sp").diff().is_empty());
    }

    #[test]
    fn body_lines_has_all_sections() {
        let lines = build_body_lines(SECTIONS);
        let joined = lines.join("\n");
        for s in SECTIONS {
            assert!(joined.contains(s.title), "missing section: {}", s.title);
        }
    }

    #[test]
    fn hint_uses_themes_truecolor() {
        let frame = help(30, 5, "^B");
        let hint = frame.diff();
        let expected = tile_style(
            Theme::DEFAULT.status_accent,
            Theme::DEFAULT.status_bg,
            false,
        );
        assert!(hint.iter().any(|cell| cell.cell.ch == '?'));
        assert!(
            hint.iter()
                .all(|cell| cell.cell.fg == expected.fg && cell.cell.bg == expected.bg)
        );
    }
}
