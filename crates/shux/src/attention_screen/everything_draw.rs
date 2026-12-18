//! The everything view as cells: the tree on the left, the selection's facts
//! (and a pane's screen) on the right, a confirmation over both.

use shux_core::theme::{Rgb, Theme};

use super::draw::{
    Canvas, Hits, PREVIEW_MIN_COLS, Paint, Preview, Style, View, clip, clip_middle, plain_width,
    screen_rows, wrap,
};
use super::everything::{Action, Dialog, Node, cannot_act, pane_text};
use super::screen::{Daemon, Reach, Screen};
use super::words;
use crate::overview::{Pane, Session, Window};

/// CPU and memory columns, right-aligned at the list's edge.
const CPU_W: u16 = 6;
const MEM_W: u16 = 6;

pub fn draw(screen: &Screen, view: &View<'_>, w: u16, h: u16) -> (Canvas, Hits, usize) {
    let t = view.theme;
    let mut cv = Canvas::new(w, h);
    let mut hits = Hits::new();
    if w < super::draw::MIN.0 || h < super::draw::MIN.1 {
        let msg = clip(
            &format!(
                "Make the terminal larger ({}×{})",
                super::draw::MIN.0,
                super::draw::MIN.1
            ),
            w,
        );
        cv.put(
            w.saturating_sub(plain_width(&msg)) / 2,
            h / 2,
            &msg,
            Style::fg(t.status_fg),
            w,
        );
        return (cv, hits, screen.all.scroll);
    }
    header(&mut cv, screen, t);
    let nodes = screen.nodes();
    let selected = screen.all_selected_index(&nodes);
    let narrow = w < PREVIEW_MIN_COLS;
    let list_w = if narrow {
        w
    } else {
        (u32::from(w) * 56 / 100).clamp(60, 118) as u16
    };
    let (top, bottom) = (2u16, h - 1);
    let mut height = usize::from(bottom - top);
    // An overflowing list gives its last row to where the rest is.
    let overflow = nodes.len() > height;
    if overflow {
        height -= 1;
    }

    // Column headings over the numbers.
    let muted = Style::fg(t.status_muted);
    let cpu_x = list_w - 1 - MEM_W - CPU_W;
    cv.put(cpu_x + CPU_W - 3, 1, "CPU", muted, list_w);
    cv.put(list_w - 1 - 3, 1, "MEM", muted, list_w);

    let max_off = nodes.len().saturating_sub(height);
    let mut off = screen.all.scroll.min(max_off);
    if let Some(s) = selected {
        // A few rows of context stay in view on either side of the cursor.
        let margin = (height / 4).min(4);
        if s < off + margin {
            off = s.saturating_sub(margin);
        } else if s + margin >= off + height {
            off = (s + margin + 1).saturating_sub(height).min(max_off);
        }
    }
    if nodes.is_empty() {
        let msg = if screen.daemons.is_empty() {
            "No shux daemon is running."
        } else if !screen.all.filter.is_empty() {
            "Nothing matches the filter."
        } else {
            "Reading the daemons…"
        };
        cv.put(
            (list_w.saturating_sub(plain_width(msg))) / 2,
            top + (bottom - top) / 2,
            msg,
            muted,
            list_w,
        );
    }
    for (n, node) in nodes.iter().enumerate().skip(off).take(height) {
        let y = top + (n - off) as u16;
        let is_sel = selected == Some(n);
        if is_sel {
            cv.band(y, 0, list_w - 1, Some(Paint::Rgb(t.status_bg)));
            cv.put(0, y, "▌", Style::fg(t.status_accent), list_w);
        }
        hits.push((y, n));
        tree_row(&mut cv, screen, node, y, list_w, is_sel, view);
    }
    if overflow {
        let below = nodes.len().saturating_sub(off + height);
        let more = match (off, below) {
            (0, b) => format!("↓ {b} more below"),
            (a, 0) => format!("↑ {a} more above"),
            (a, b) => format!("↑ {a} above · ↓ {b} below"),
        };
        cv.put(4, bottom - 1, &more, muted, list_w);
    }
    if !narrow {
        for y in 1..bottom {
            cv.put(list_w, y, "│", Style::fg(t.border_unfocused), w);
        }
        if let Some(i) = selected {
            detail(
                &mut cv,
                screen,
                &nodes[i],
                view,
                list_w + 2,
                w - 1,
                top - 1..bottom,
            );
        }
    }
    footer(&mut cv, screen, t, w, h);
    if let Some(d) = &screen.all.dialog {
        dialog(&mut cv, d, t, w, h);
    }
    (cv, hits, off)
}

fn header(cv: &mut Canvas, screen: &Screen, t: &Theme) {
    let w = cv.w;
    cv.band(0, 0, w, Some(Paint::Rgb(t.status_bg)));
    let need = screen.counts().need;
    let mut x = cv.put(1, 0, "◆", Style::fg(t.status_attention), w);
    x = cv.put(x + 1, 0, "attention", Style::fg(t.status_fg).bold(), w);
    let tab = format!("needs you {need}");
    x = cv.put(x + 3, 0, &tab, Style::fg(t.status_muted), w);
    x = cv.put(x + 1, 0, "│", Style::fg(t.border_unfocused), w);
    x = cv.put(x + 1, 0, "everything", Style::fg(t.status_accent).bold(), w);
    let (mut sessions, mut panes) = (0, 0);
    for ov in screen.daemons.iter().filter_map(|d| d.overview.as_deref()) {
        sessions += ov.sessions.len();
        panes += ov.sessions.iter().map(|s| s.panes().count()).sum::<usize>();
    }
    let n = screen.daemons.len();
    let s = |k: usize| if k == 1 { "" } else { "s" };
    let summary = format!(
        "{n} daemon{} · {sessions} session{} · {panes} pane{}",
        s(n),
        s(sessions),
        s(panes)
    );
    // What says why the list looks as it does, most needed first: the
    // summary gives way to it, and the last of it to the rest.
    let mut right: Vec<(String, Rgb)> = Vec::new();
    let k = down(screen);
    if k > 0 {
        right.push((format!("{k} not answering"), t.status_error));
    }
    let m = screen.all.marks.len();
    if m > 0 {
        let hidden = hidden_marks(screen);
        let text = if hidden > 0 {
            format!("{m} marked, {hidden} hidden by the filter")
        } else {
            format!("{m} marked")
        };
        right.push((text, t.status_accent));
    }
    let filter = &screen.all.filter;
    if !filter.is_empty() {
        right.push((
            format!("filter: {}", clip_middle(&words::clean(filter), 24)),
            t.status_accent,
        ));
    }
    let wide = |r: &[(String, Rgb)]| r.iter().map(|(s, _)| plain_width(s) + 3).sum::<u16>();
    while right.len() > 1 && x + 3 + wide(&right) >= w {
        right.pop();
    }
    let rw = wide(&right);
    cv.put(
        x + 2,
        0,
        &clip(&summary, w.saturating_sub(x + 2 + rw)),
        Style::fg(t.status_muted),
        w,
    );
    if x + 3 + rw < w {
        let mut at = w - rw + 2;
        for (i, (text, colour)) in right.iter().enumerate() {
            if i > 0 {
                cv.put(at - 2, 0, "·", Style::fg(t.status_muted), w);
            }
            at = cv.put(at, 0, text, Style::fg(*colour).bold(), w) + 3;
        }
    }
}

/// Marks on sessions the filter does not show.
fn hidden_marks(screen: &Screen) -> usize {
    if screen.all.filter.is_empty() {
        return 0;
    }
    let shown: std::collections::HashSet<(&str, &str)> = screen
        .nodes()
        .iter()
        .filter_map(|n| match n {
            Node::Session(d, s) => Some((d.instance.as_str(), s.id.as_str())),
            Node::Daemon(d) => Some((d.instance.as_str(), "")),
            _ => None,
        })
        .collect();
    screen
        .all
        .marks
        .iter()
        .filter(|(i, s)| !shown.contains(&(i.as_str(), s.as_str())))
        .count()
}

fn down(screen: &Screen) -> usize {
    screen
        .daemons
        .iter()
        .filter(|d| {
            matches!(d.reach, Reach::Silent | Reach::Refused(_))
                || (!d.overview_fresh && d.overview_why.is_some())
        })
        .count()
}

/// `1 pane`, `2 panes`.
fn count(k: usize, one: &str) -> String {
    format!("{k} {one}{}", if k == 1 { "" } else { "s" })
}

/// A session's most pressing pane state, when anything is happening.
fn session_state(d: &Daemon, s: &Session, t: &Theme) -> Option<(&'static str, Rgb, String)> {
    let rank = |g: &str, c: Rgb| match g {
        "◆" => 0,
        "✕" if c == t.status_error => 1,
        "●" => 2,
        "✓" => 3,
        _ => 4,
    };
    s.panes()
        .map(|p| pane_state(d, p, t))
        .min_by_key(|(g, c, _)| rank(g, *c))
        .filter(|(g, c, _)| rank(g, *c) < 4)
        .map(|(g, c, text)| {
            let text = if text.starts_with("running") {
                // Name what runs when the pane's own line does not.
                s.panes()
                    .find(|p| p.runs_command())
                    .map_or(text, |p| format!("running {}", pane_text(p)))
            } else {
                text
            };
            (g, c, text)
        })
}

/// `4s`, `12m`, `3h`, `2d`.
fn span(ms: u64) -> String {
    words::age(0, ms)
}

/// Read through an older or newer build, which reports no quiet or prompt.
fn legacy(d: &Daemon) -> bool {
    d.overview.as_deref().is_some_and(|o| o.legacy.is_some())
}

fn mem(bytes: u64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    if bytes == 0 {
        "—".into()
    } else if b < K * K {
        format!("{:.0}K", b / K)
    } else if b < K * K * K {
        format!("{:.0}M", b / K / K)
    } else {
        format!("{:.1}G", b / K / K / K)
    }
}

fn cpu(pct: Option<f64>) -> String {
    match pct {
        None => "—".into(),
        Some(p) if p >= 99.5 => format!("{p:.0}%"),
        Some(p) => format!("{p:.1}%"),
    }
}

/// CPU and memory summed over panes; CPU unknown only when no pane's is known.
fn load<'a>(panes: impl Iterator<Item = &'a Pane>) -> (Option<f64>, u64) {
    let mut c = None;
    let mut m = 0;
    for p in panes {
        if let Some(b) = p.cpu_pct {
            c = Some(c.unwrap_or(0.0) + b);
        }
        m += p.rss_bytes;
    }
    (c, m)
}

/// A pane's glyph, its colour and its one line of state.
pub fn pane_state(d: &Daemon, p: &Pane, t: &Theme) -> (&'static str, Rgb, String) {
    let app = p
        .agent
        .as_ref()
        .and_then(|a| a.app.as_deref())
        .map(app_name);
    // A failure the pane has since moved past is not its state.
    let stale = |r: &&words::Row| r.group == words::Group::Fail && p.running;
    if let Some(row) = d
        .rows
        .iter()
        .find(|r| r.pane_id == p.id)
        .filter(|r| !stale(r))
    {
        let (one, _) = words::lines(row);
        return match row.group {
            words::Group::Need => ("◆", t.status_attention, one),
            words::Group::Fail => ("✕", t.status_error, one),
            words::Group::Done => ("✓", t.status_ok, one),
        };
    }
    if let Some(e) = &p.exited {
        let why = match (e.signal, e.code) {
            (Some(s), _) => format!("killed by signal {s}"),
            (None, Some(0)) => "exited 0".into(),
            (None, Some(c)) => format!("exited {c}"),
            (None, None) => "exited".into(),
        };
        let colour = if e.code == Some(0) && e.signal.is_none() {
            t.status_muted
        } else {
            t.status_error
        };
        return ("✕", colour, why);
    }
    match p.agent.as_ref().map(|a| a.state.as_str()) {
        Some("blocked") => {
            return (
                "◆",
                t.status_attention,
                format!("{} needs you", app.unwrap_or_else(|| "It".into())),
            );
        }
        Some("working") => {
            return (
                "●",
                t.status_accent,
                format!("{} working", app.unwrap_or_else(|| "agent".into())),
            );
        }
        Some("error") => {
            return (
                "✕",
                t.status_error,
                format!("{} hit an error", app.unwrap_or_else(|| "agent".into())),
            );
        }
        Some("done") => {
            return (
                "✓",
                t.status_ok,
                format!("{} finished", app.unwrap_or_else(|| "agent".into())),
            );
        }
        _ => {}
    }
    if p.runs_command() {
        return (
            "●",
            t.status_accent,
            if legacy(d) {
                "running".into()
            } else {
                format!("running · quiet {}", span(p.quiet_ms))
            },
        );
    }
    if legacy(d) {
        return ("○", t.status_muted, "state not read".into());
    }
    let last = p.last_command.as_ref().map(|c| {
        let text = c
            .text
            .as_deref()
            .map(words::clean)
            .filter(|s| !s.is_empty());
        (text.unwrap_or_else(|| "a command".into()), c.exit_code)
    });
    match last {
        Some((what, Some(code))) if code != 0 && code != 130 => {
            ("✕", t.status_error, format!("last: {what} exited {code}"))
        }
        Some((what, _)) => (
            "○",
            t.status_muted,
            format!("at prompt · quiet {} · last: {what}", span(p.quiet_ms)),
        ),
        None => (
            "○",
            t.status_muted,
            format!("at prompt · quiet {}", span(p.quiet_ms)),
        ),
    }
}

pub(super) fn app_name(app: &str) -> String {
    match app {
        "claude-code" | "claude" => "Claude Code".into(),
        "codex" => "Codex".into(),
        "grok" => "Grok".into(),
        "agy" => "Antigravity".into(),
        other => words::clean(other),
    }
}

#[expect(clippy::too_many_arguments, reason = "one row's inputs")]
fn numbers(
    cv: &mut Canvas,
    y: u16,
    list_w: u16,
    c: Option<f64>,
    m: u64,
    t: &Theme,
    strong: bool,
    sel: bool,
) {
    let style = if strong || sel {
        Style::fg(t.status_fg)
    } else {
        Style::fg(t.status_muted)
    };
    let c = cpu(c);
    let m = mem(m);
    let end = list_w - 1;
    cv.put(end - MEM_W - plain_width(&c), y, &c, style, end);
    cv.put(end - plain_width(&m), y, &m, style, end);
}

fn tree_row(
    cv: &mut Canvas,
    screen: &Screen,
    node: &Node<'_>,
    y: u16,
    list_w: u16,
    sel: bool,
    view: &View<'_>,
) {
    let t = view.theme;
    let a = &screen.all;
    let text_end = list_w - 2 - MEM_W - CPU_W;
    let fold = |open: bool| if open { "▾" } else { "▸" };
    let muted = Style::fg(t.status_muted);
    let fg = Style::fg(t.status_fg);
    match *node {
        Node::Daemon(d) => {
            let open =
                d.overview.is_some() && !a.folded.contains(&d.instance) || !a.filter.is_empty();
            // Nothing to unfold where nothing was read.
            let marked = a.marks.contains(&(d.instance.clone(), String::new()));
            let (glyph, style) = match (marked, a.marks.is_empty(), d.overview.is_some()) {
                (true, ..) => ("■", Style::fg(t.status_accent).bold()),
                (false, false, _) => ("□", Style::fg(t.status_accent).bold()),
                (_, _, true) => (fold(open), muted),
                _ => (" ", muted),
            };
            let mut x = cv.put(2, y, glyph, style, text_end);
            x = cv.put(
                x + 1,
                y,
                &words::clean(&d.label),
                Style::fg(t.status_branch).bold(),
                text_end,
            );
            let (state, colour) = daemon_state(d, view.now_ms, t);
            cv.put(
                x + 2,
                y,
                &clip(&state, text_end.saturating_sub(x + 2)),
                Style::fg(colour),
                text_end,
            );
            if let Some(ov) = d.overview.as_deref() {
                let (c, m) = load(ov.sessions.iter().flat_map(Session::panes));
                numbers(cv, y, list_w, c, m, t, true, sel);
            }
        }
        Node::Session(d, s) => {
            let key = (d.instance.clone(), s.id.clone());
            let marked = a.marks.contains(&key);
            let mark = if marked {
                "■"
            } else if !a.marks.is_empty() {
                "□"
            } else {
                " "
            };
            cv.put(2, y, mark, Style::fg(t.status_accent).bold(), text_end);
            let open = a.filter.is_empty() && a.here.is(s) != a.toggled.contains(&s.id)
                || !a.filter.is_empty();
            let mut x = cv.put(4, y, fold(open), muted, text_end);
            x = cv.put(x + 1, y, &words::clean(&s.name), fg.bold(), text_end);
            let mut tags: Vec<(String, Rgb)> = Vec::new();
            let state = session_state(d, s, t);
            if a.here.is(s) {
                tags.push(("you are here".into(), t.status_accent));
            }
            let people = s.clients.iter().filter(|c| !c.share).count();
            if people > 0 {
                tags.push((format!("{people} attached"), t.status_attention));
            }
            let guests = s.clients.iter().filter(|c| c.share).count();
            let links = d.overview.as_deref().map_or(0, |o| {
                o.shares
                    .links
                    .iter()
                    .filter(|l| l.session_id == s.id)
                    .count()
            });
            if links > 0 || guests > 0 {
                tags.push((format!("⇡ shared ({guests} watching)"), t.status_shared));
            }
            if let Some((glyph, colour, text)) = state {
                let colour = if colour == t.status_accent {
                    t.status_fg
                } else {
                    colour
                };
                tags.push((format!("{glyph} {text}"), colour));
            }
            let w_n = s.windows.len();
            let mut size = count(s.panes().count(), "pane");
            if w_n > 1 {
                size = format!("{} · {size}", count(w_n, "window"));
            }
            if !legacy(d) {
                size = format!("{size} · quiet {}", span(s.quiet_ms()));
            }
            tags.push((size, t.status_muted));
            for (text, colour) in tags {
                if x + 3 >= text_end {
                    break;
                }
                x = cv.put(
                    x + 2,
                    y,
                    &clip(&text, text_end - x - 2),
                    Style::fg(colour),
                    text_end,
                );
            }
            let (c, m) = load(s.panes());
            numbers(cv, y, list_w, c, m, t, false, sel);
        }
        Node::Window(_, _, w) => {
            let open = !a.folded.contains(&w.id) || !a.filter.is_empty();
            let mut x = cv.put(6, y, fold(open), muted, text_end);
            x = cv.put(
                x + 1,
                y,
                &format!("{} {}", w.index, words::clean(&w.name)),
                fg,
                text_end,
            );
            let n = w.panes.len();
            let what = if open {
                format!("{n} pane{}", if n == 1 { "" } else { "s" })
            } else {
                let busiest = w.panes.iter().max_by(|p, q| {
                    p.cpu_pct
                        .unwrap_or(0.0)
                        .total_cmp(&q.cpu_pct.unwrap_or(0.0))
                });
                format!(
                    "{n} pane{}{}",
                    if n == 1 { "" } else { "s" },
                    busiest.map_or(String::new(), |p| format!(" · {}", pane_text(p)))
                )
            };
            cv.put(
                x + 2,
                y,
                &clip(&what, text_end.saturating_sub(x + 2)),
                muted,
                text_end,
            );
            let (c, m) = load(w.panes.iter());
            numbers(cv, y, list_w, c, m, t, false, sel);
        }
        Node::Pane(d, _, _, p) => {
            let (glyph, colour, state) = pane_state(d, p, t);
            let mut x = cv.put(8, y, &p.index.to_string(), muted, text_end);
            x = cv.put(x + 1, y, glyph, Style::fg(colour), text_end);
            let name = pane_text(p);
            let name_w = plain_width(&name)
                .min(text_end.saturating_sub(x + 2) / 2 + 4)
                .min(32);
            x = cv.put(x + 1, y, &clip(&name, name_w), fg.bold(), text_end);
            let mut state = state;
            if p.recording {
                state.push_str(" · ⏺ rec");
            }
            let colour = if colour == t.status_accent {
                t.status_muted
            } else {
                colour
            };
            cv.put(
                x + 2,
                y,
                &clip(&state, text_end.saturating_sub(x + 2)),
                Style::fg(colour),
                text_end,
            );
            numbers(
                cv,
                y,
                list_w,
                p.cpu_pct,
                p.rss_bytes,
                t,
                p.cpu_pct.unwrap_or(0.0) >= 50.0,
                sel,
            );
        }
    }
}

/// A daemon's one line of state, and its colour.
fn daemon_state(d: &Daemon, now_ms: u64, t: &Theme) -> (String, Rgb) {
    if let Reach::Refused(why) = &d.reach {
        return (format!("refused: {}", words::clean(why)), t.status_error);
    }
    let Some(ov) = d.overview.as_deref() else {
        return match (&d.reach, d.overview_why.as_deref()) {
            (Reach::Silent, _) | (_, Some(_)) => ("not answering".into(), t.status_error),
            _ => ("reading…".into(), t.status_muted),
        };
    };
    let n = ov.sessions.len();
    let version = if ov.legacy.is_none() && ov.version == env!("CARGO_PKG_VERSION") {
        format!("v{}", words::clean(&ov.version))
    } else {
        super::feed::build_word(&ov.version)
    };
    let facts = format!(
        "{version} · up {} · {n} session{}",
        span(ov.now_ms.saturating_sub(ov.started_at_ms)),
        if n == 1 { "" } else { "s" }
    );
    if cannot_act(d).is_some() {
        let ago = span(now_ms.saturating_sub(ov.now_ms));
        return (
            format!("not answering · last known {ago} ago · actions off"),
            t.status_error,
        );
    }
    (format!("live · {facts}"), t.status_muted)
}

/// Facts, one per line: a muted label column, then the value.
fn facts(
    cv: &mut Canvas,
    rows: &[(&str, String)],
    x0: u16,
    x1: u16,
    y: &mut u16,
    end: u16,
    t: &Theme,
) {
    for (k, v) in rows {
        if *y >= end {
            return;
        }
        cv.put(x0, *y, k, Style::fg(t.status_muted), x1);
        cv.put(
            x0 + 12,
            *y,
            &clip(v, x1.saturating_sub(x0 + 12)),
            Style::fg(t.status_fg),
            x1,
        );
        *y += 1;
    }
}

fn heading(cv: &mut Canvas, text: &str, x0: u16, x1: u16, y: u16, t: &Theme) {
    cv.put(x0, y, text, Style::fg(t.status_muted).bold(), x1);
}

fn keys(
    cv: &mut Canvas,
    rows: &[(&str, &str)],
    x0: u16,
    x1: u16,
    y: &mut u16,
    end: u16,
    t: &Theme,
) {
    for (k, what) in rows {
        if *y >= end {
            return;
        }
        let x = cv.put(x0, *y, k, Style::fg(t.status_accent).bold(), x1);
        cv.put(
            (x0 + 4).max(x + 1),
            *y,
            &clip(what, x1.saturating_sub(x0 + 4)),
            Style::fg(t.status_muted),
            x1,
        );
        *y += 1;
    }
}

fn detail(
    cv: &mut Canvas,
    screen: &Screen,
    node: &Node<'_>,
    view: &View<'_>,
    x0: u16,
    x1: u16,
    rows: std::ops::Range<u16>,
) {
    let t = view.theme;
    let (top, bottom) = (rows.start, rows.end);
    let mut y = top;
    let title = |cv: &mut Canvas, y: &mut u16, kind: &str, name: &str| {
        let x = cv.put(x0, *y, kind, Style::fg(t.status_muted), x1);
        cv.put(
            x + 1,
            *y,
            &clip(&words::clean(name), x1.saturating_sub(x + 1)),
            Style::fg(t.status_fg).bold(),
            x1,
        );
        *y += 1;
        cv.put(
            x0,
            *y,
            &"─".repeat(usize::from(x1 - x0)),
            Style::fg(t.border_unfocused),
            x1,
        );
        *y += 1;
    };
    let d = node.daemon();
    let blocked = cannot_act(d);
    match *node {
        Node::Daemon(d) => {
            title(cv, &mut y, "daemon", &d.label);
            let (state, colour) = daemon_state(d, view.now_ms, t);
            cv.put(x0, y, &clip(&state, x1 - x0), Style::fg(colour), x1);
            y += 2;
            let mut rows = vec![
                ("runtime dir", d.runtime_dir.display().to_string()),
                ("socket", d.socket.display().to_string()),
            ];
            if let Some(ov) = d.overview.as_deref() {
                let panes: Vec<&Pane> = ov.sessions.iter().flat_map(Session::panes).collect();
                let clients: usize = ov.sessions.iter().map(|s| s.clients.len()).sum();
                rows.splice(
                    0..0,
                    [
                        ("pid", ov.pid.to_string()),
                        ("version", words::clean(&ov.version)),
                        ("up", span(ov.now_ms.saturating_sub(ov.started_at_ms))),
                        (
                            "running",
                            format!(
                                "{} · {} · {}",
                                count(ov.sessions.len(), "session"),
                                count(panes.len(), "pane"),
                                count(panes.iter().filter(|p| p.has_agent()).count(), "agent")
                            ),
                        ),
                        ("attached", count(clients, "client")),
                        (
                            "shares",
                            format!(
                                "tunnel {} · {}",
                                words::clean(&ov.shares.tunnel),
                                count(ov.shares.links.len(), "link")
                            ),
                        ),
                        (
                            "recording",
                            count(panes.iter().filter(|p| p.recording).count(), "pane"),
                        ),
                        (
                            "on stop",
                            if ov.restores {
                                "sessions come back on next use".into()
                            } else {
                                "nothing comes back ([restore] workspace off)".into()
                            },
                        ),
                    ],
                );
            }
            facts(cv, &rows, x0, x1, &mut y, bottom, t);
            y += 1;
            if blocked.is_none() && y + 4 < bottom {
                heading(cv, "WHAT THE KEYS DO HERE", x0, x1, y, t);
                y += 1;
                let attached = d
                    .overview
                    .as_deref()
                    .is_some_and(|ov| ov.sessions.iter().any(|s| !s.clients.is_empty()));
                let mut list = Vec::new();
                if attached {
                    list.push(("D", "detach every attached terminal; programs keep running"));
                }
                list.push(("S", "stop the daemon: every program ends (not a kill)"));
                list.push(("K", "kill every session, for good; the daemon stays up"));
                keys(cv, &list, x0, x1, &mut y, bottom, t);
            }
        }
        Node::Session(d, s) => {
            title(cv, &mut y, "session", &s.name);
            let created = view.now_ms.saturating_sub(s.created_at_ms);
            let mut rows = vec![
                ("daemon", words::clean(&d.label)),
                ("age", span(created)),
                (
                    "quiet",
                    if legacy(d) {
                        "not read".into()
                    } else {
                        span(s.quiet_ms())
                    },
                ),
            ];
            if screen.all.here.is(s) {
                rows.push(("you", "are here".into()));
            }
            let attached: Vec<String> = s
                .clients
                .iter()
                .map(|c| {
                    let who = if c.share {
                        "share guest"
                    } else if c.read_only {
                        "read-only"
                    } else {
                        "terminal"
                    };
                    format!("{who} {}×{}", c.cols, c.rows)
                })
                .collect();
            rows.push((
                "attached",
                if attached.is_empty() {
                    "nobody".into()
                } else {
                    attached.join(", ")
                },
            ));
            facts(cv, &rows, x0, x1, &mut y, bottom, t);
            y += 1;
            heading(cv, "WINDOWS AND PANES", x0, x1, y, t);
            y += 1;
            for w in &s.windows {
                if y + 5 >= bottom {
                    break;
                }
                window_lines(cv, d, w, x0, x1, &mut y, bottom - 5, t);
            }
            y = y.max(bottom.saturating_sub(5));
            session_keys(cv, screen.all.marks.len(), d, s, x0, x1, &mut y, bottom, t);
        }
        Node::Window(d, s, w) => {
            title(cv, &mut y, "window", &format!("{} {}", w.index, w.name));
            facts(
                cv,
                &[
                    ("session", words::clean(&s.name)),
                    ("daemon", words::clean(&d.label)),
                ],
                x0,
                x1,
                &mut y,
                bottom,
                t,
            );
            y += 1;
            window_lines(cv, d, w, x0, x1, &mut y, bottom - 5, t);
            y = y.max(bottom.saturating_sub(5));
            session_keys(cv, screen.all.marks.len(), d, s, x0, x1, &mut y, bottom, t);
        }
        Node::Pane(d, _, w, p) => {
            title(
                cv,
                &mut y,
                "pane",
                &format!("{}.{} {}", w.index, p.index, pane_text(p)),
            );
            let (glyph, colour, state) = pane_state(d, p, t);
            let x = cv.put(x0, y, glyph, Style::fg(colour), x1);
            cv.put(
                x + 1,
                y,
                &clip(&state, x1.saturating_sub(x + 1)),
                Style::fg(colour),
                x1,
            );
            y += 1;
            let mut rows = vec![("program", words::clean(&p.program))];
            if let Some(f) = &p.foreground {
                rows.push(("job", words::clean(f)));
            }
            rows.push(("cwd", home(&p.cwd)));
            rows.push((
                "uses",
                format!(
                    "{} CPU · {} memory · {}×{}",
                    cpu(p.cpu_pct),
                    mem(p.rss_bytes),
                    p.cols,
                    p.rows
                ),
            ));
            if let Some(c) = &p.last_command {
                let text = c
                    .text
                    .as_deref()
                    .map(words::clean)
                    .unwrap_or_else(|| "a command".into());
                let code = c
                    .exit_code
                    .map_or_else(|| "no exit code".into(), |e| format!("exit {e}"));
                rows.push(("last", format!("{text} · {code}")));
            }
            if let Some(a) = &p.resumes {
                rows.push(("restart", format!("resumes {}", words::clean(a))));
            }
            let room = usize::from(bottom.saturating_sub(y + 8));
            facts(
                cv,
                &rows[..rows.len().min(room.max(2))],
                x0,
                x1,
                &mut y,
                bottom,
                t,
            );
            y += 1;
            if y + 3 < bottom {
                heading(cv, "ON SCREEN NOW", x0, x1, y, t);
                y += 1;
                let room = usize::from(bottom.saturating_sub(y + 1));
                match view.preview {
                    Preview::Ready(frame) => screen_rows(cv, frame, x0, x1, y, room),
                    Preview::Failed(why) => {
                        cv.put(
                            x0,
                            y,
                            &clip(&words::clean(why), x1 - x0),
                            Style::fg(t.status_error),
                            x1,
                        );
                    }
                    _ => {
                        cv.put(
                            x0,
                            y,
                            "Reading the pane's screen…",
                            Style::fg(t.status_muted),
                            x1,
                        );
                    }
                }
            }
        }
    }
    if let Some(why) = blocked
        && bottom > top + 1
    {
        cv.band(bottom - 1, x0, x1, None);
        cv.put(
            x0,
            bottom - 1,
            &clip(&why, x1 - x0),
            Style::fg(t.status_error),
            x1,
        );
    }
}

/// The keys that work on a session's rows: the footer's, explained.
#[expect(clippy::too_many_arguments, reason = "one block's inputs")]
fn session_keys(
    cv: &mut Canvas,
    marked: usize,
    d: &Daemon,
    s: &Session,
    x0: u16,
    x1: u16,
    y: &mut u16,
    bottom: u16,
    t: &Theme,
) {
    heading(cv, "WHAT THE KEYS DO HERE", x0, x1, *y, t);
    *y += 1;
    if marked > 0 {
        let why = format!("D and K act on the {marked} marked, not on this row");
        cv.put(
            x0,
            *y,
            &clip(&why, x1 - x0),
            Style::fg(t.status_attention),
            x1,
        );
        *y += 1;
        return;
    }
    if cannot_act(d).is_some() {
        let why = "none: its daemon cannot be acted on now";
        cv.put(x0, *y, &clip(why, x1 - x0), Style::fg(t.status_muted), x1);
        *y += 1;
        return;
    }
    let mut list = vec![("↵", "go there")];
    if !s.clients.is_empty() {
        list.push(("D", "detach who is attached; programs keep running"));
    }
    list.push(("K", "kill: ends what is listed, gone for good"));
    keys(cv, &list, x0, x1, y, bottom, t);
}

#[expect(clippy::too_many_arguments, reason = "one block's inputs")]
fn window_lines(
    cv: &mut Canvas,
    d: &Daemon,
    w: &Window,
    x0: u16,
    x1: u16,
    y: &mut u16,
    end: u16,
    t: &Theme,
) {
    if *y >= end {
        return;
    }
    cv.put(
        x0,
        *y,
        &clip(&format!("{} {}", w.index, words::clean(&w.name)), x1 - x0),
        Style::fg(t.status_fg),
        x1,
    );
    *y += 1;
    for p in &w.panes {
        if *y >= end {
            return;
        }
        let (glyph, colour, state) = pane_state(d, p, t);
        let x = cv.put(x0 + 2, *y, glyph, Style::fg(colour), x1);
        let x = cv.put(
            x + 1,
            *y,
            &clip(&pane_text(p), 24),
            Style::fg(t.status_fg),
            x1,
        );
        cv.put(
            x + 2,
            *y,
            &clip(&state, x1.saturating_sub(x + 2)),
            Style::fg(t.status_muted),
            x1,
        );
        *y += 1;
    }
}

/// `~/w/api` for a path under `$HOME`.
fn home(path: &str) -> String {
    let p = words::clean(path);
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && p.starts_with(&h) => format!("~{}", &p[h.len()..]),
        _ => p,
    }
}

fn footer(cv: &mut Canvas, screen: &Screen, t: &Theme, w: u16, h: u16) {
    let y = h - 1;
    cv.band(y, 0, w, Some(Paint::Rgb(t.status_bg)));
    let key = Style::fg(t.status_accent).bold();
    let label = Style::fg(t.status_muted);
    let a = &screen.all;
    // A message takes the whole line while it shows: it answers the last key.
    if let Some(text) = screen.flash().map(words::clean) {
        let text = clip(&text, w.saturating_sub(2));
        cv.put(1, y, &text, Style::fg(t.status_attention), w);
        return;
    }
    if a.dialog.is_some() {
        // The dialog carries its own keys; the list's do nothing now.
        let x = cv.put(1, y, "esc", key, w);
        cv.put(x + 1, y, "cancel", label, w);
        return;
    }
    if a.editing_filter || a.prompt.is_some() {
        let (what, text, hint) = match &a.prompt {
            Some(p) => (
                "mark idle sessions quiet at least: ",
                p.text.as_str(),
                "30m 2h 1d",
            ),
            None => ("filter: ", a.filter.as_str(), "^U clears"),
        };
        let x = cv.put(1, y, what, label, w);
        let x = cv.put(x, y, text, Style::fg(t.status_fg), w);
        let x = cv.put(x, y, "▏", Style::fg(t.status_accent), w);
        let x = cv.put(x + 2, y, hint, label, w);
        let x = cv.put(x + 3, y, "↵", key, w);
        let x = cv.put(
            x + 1,
            y,
            if a.prompt.is_some() { "mark" } else { "keep" },
            label,
            w,
        );
        let x = cv.put(x + 3, y, "esc", key, w);
        cv.put(x + 1, y, "cancel", label, w);
        return;
    }
    let marked = format!("{} marked", a.marks.len());
    let (detach, kill) = (format!("detach {marked}"), format!("kill {marked}"));
    let mut shown = footer_keys(screen, &detach, &kill);
    let width = |h: &[(&str, &str, u8)]| -> u16 {
        h.iter()
            .map(|(k, l, _)| plain_width(k) + 1 + plain_width(l) + 2)
            .sum::<u16>()
            + 1
    };
    // Shorter words before fewer keys.
    if width(&shown) > w {
        for k in &mut shown {
            k.1 = match k.1 {
                "move" => "",
                "mark quiet" => "quiet",
                "needs you" => "needs",
                "clear filter" => "unfilter",
                other => other,
            };
        }
    }
    while width(&shown) > w {
        let Some(i) = (0..shown.len()).max_by_key(|&i| (shown[i].2, i)) else {
            break;
        };
        if shown[i].2 == 0 {
            break;
        }
        shown.remove(i);
    }
    let mut x = 1;
    for (k, l, _) in &shown {
        x = cv.put(x, y, k, key, w);
        x = cv.put(x + 1, y, l, label, w) + 2;
    }
}

/// The keys that do something on the selected row, each with how early it
/// is dropped when the footer is narrow (0: never).
fn footer_keys<'a>(screen: &Screen, detach: &'a str, kill: &'a str) -> Vec<(&'a str, &'a str, u8)> {
    let mut keys = vec![("↑↓", "move", 1)];
    let node = screen.all_selected();
    let foldable = match node {
        Some(Node::Daemon(d)) => d.overview.is_some(),
        Some(Node::Pane(..)) | None => false,
        Some(_) => true,
    };
    if foldable {
        keys.push(("←→", "fold", 6));
    }
    // A key shows exactly when pressing it opens its dialog.
    let can = |a: Action| screen.build_dialog(a).is_ok();
    if !screen.all.marks.is_empty() {
        keys.extend([("␣", "mark", 3), ("esc", "clear marks", 0)]);
        if can(Action::Detach) {
            keys.push(("D", detach, 0));
        }
        if can(Action::Kill) {
            keys.push(("K", kill, 0));
        }
        if can(Action::Stop) {
            keys.push(("S", "stop marked", 0));
        }
        if can(Action::Upgrade) {
            keys.push(("U", "upgrade marked", 0));
        }
    } else if let Some(node) = node {
        let live = cannot_act(node.daemon()).is_none();
        if live && !matches!(node, Node::Daemon(_)) {
            keys.push(("↵", "go", 0));
        }
        match node {
            Node::Session(..) => keys.push(("␣", "mark", 3)),
            // Marking daemons is rarer than folding them: it goes first.
            Node::Daemon(_) => keys.push(("␣", "mark", 7)),
            _ => {}
        }
        for (a, k, l) in [
            (Action::Detach, "D", "detach"),
            (Action::Stop, "S", "stop"),
            (Action::Kill, "K", "kill"),
            (Action::Upgrade, "U", "upgrade"),
        ] {
            if can(a) {
                keys.push((k, l, 0));
            }
        }
    }
    if screen.all.marks.is_empty() {
        if !screen.all.filter.is_empty() {
            keys.push(("esc", "clear filter", 0));
        }
        keys.push(("i", "mark quiet", 5));
    }
    keys.extend([("/", "filter", 4), ("a", "needs you", 2), ("q", "close", 1)]);
    keys
}

/// `s` cut into lines `w` wide, every character kept.
fn hard_wrap(s: &str, w: u16) -> Vec<String> {
    let mut lines = Vec::new();
    let (mut line, mut width) = (String::new(), 0u16);
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) as u16;
        if width + cw > w && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            width = 0;
        }
        line.push(c);
        width += cw;
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The dialog's size: width, consequence lines, the text to type, list
/// lines, height.
fn dialog_size(d: &Dialog, w: u16, h: u16) -> (u16, Vec<String>, Vec<String>, usize, u16) {
    let bw = w.saturating_sub(4).min(84);
    let consequence = wrap(&d.consequence, bw.saturating_sub(4), 6);
    let need = d
        .needs
        .as_deref()
        .map(|n| hard_wrap(n, bw.saturating_sub(6)))
        .unwrap_or_default();
    let kept_lines = if d.kept.is_empty() {
        0
    } else {
        d.kept.len().min(5) + 2
    };
    // Frame 2, title and gap 2, the here warning 1, heading 1, gaps around the
    // consequence 2, the text to type, keys 1.
    let fixed =
        2 + usize::from(d.here) + 2 + kept_lines + 1 + consequence.len() + 2 + need.len() + 1;
    let max_h = usize::from(h.saturating_sub(2));
    // No room for a line of the list: nothing can be read, so nothing confirms.
    let rows = d.rows_at(bw.saturating_sub(4)).len();
    let list_room = max_h.saturating_sub(fixed).min(rows.max(1));
    let bh = (fixed + list_room).min(max_h) as u16;
    (bw, consequence, need, list_room, bh)
}

/// How many list rows `d` has at once in a `w`×`h` screen.
pub fn dialog_room(d: &Dialog, w: u16, h: u16) -> usize {
    dialog_size(d, w, h).3
}

/// Gives `d` the room and line width a `w`×`h` screen draws it with.
pub fn fit_to(d: &mut Dialog, w: u16, h: u16) {
    let (bw, .., room, _) = dialog_size(d, w, h);
    let width = bw.saturating_sub(4);
    // Rows read at another width cover other lines: reading starts again.
    if d.width != width {
        (d.width, d.seen, d.scroll) = (width, 0, 0);
    }
    d.fit(room);
}

fn dialog(cv: &mut Canvas, d: &Dialog, t: &Theme, w: u16, h: u16) {
    let colour = match d.action {
        Action::Detach | Action::Upgrade => t.status_accent,
        Action::Stop => t.status_attention,
        Action::Kill => t.status_error,
    };
    let (bw, consequence, need, list_room, bh) = dialog_size(d, w, h);
    let inner = bw - 4;
    let (x0, y0) = ((w - bw) / 2, (h.saturating_sub(bh)) / 2);
    let bg = Some(Paint::Rgb(t.status_bg));
    // Behind a dialog everything is muted, and its own rows (and one above
    // and below) are cleared edge to edge: nothing half-cut beside it.
    cv.dim(1, h - 1, Paint::Rgb(t.border_unfocused));
    let clear = " ".repeat(usize::from(w));
    for y in y0.saturating_sub(1).max(1)..(y0 + bh + 1).min(h - 1) {
        cv.put(0, y, &clear, Style::default(), w);
        cv.band(y, 0, w, None);
    }
    let blank = " ".repeat(usize::from(bw));
    for y in y0..y0 + bh {
        cv.put(x0, y, &blank, Style::default(), x0 + bw);
        cv.band(y, x0, x0 + bw, bg);
    }
    let edge = Style::fg(colour);
    cv.put(
        x0,
        y0,
        &format!("╭{}╮", "─".repeat(usize::from(bw - 2))),
        edge,
        x0 + bw,
    );
    cv.put(
        x0,
        y0 + bh - 1,
        &format!("╰{}╯", "─".repeat(usize::from(bw - 2))),
        edge,
        x0 + bw,
    );
    for y in y0 + 1..y0 + bh - 1 {
        cv.put(x0, y, "│", edge, x0 + bw);
        cv.put(x0 + bw - 1, y, "│", edge, x0 + bw);
    }
    let (lx, rx) = (x0 + 2, x0 + bw - 2);
    let mut y = y0 + 1;
    cv.put(lx, y, &clip(&d.title, inner), Style::fg(colour).bold(), rx);
    y += 1;
    if d.here {
        cv.put(
            lx,
            y,
            &clip(
                match d.action {
                    Action::Detach => "⚠ This is the session you are in: you are detached too.",
                    _ => "⚠ This is the session you are in: this screen and your terminal close.",
                },
                inner,
            ),
            Style::fg(t.status_attention).bold(),
            rx,
        );
        y += 2;
    } else {
        y += 1;
    }
    let what = match d.action {
        Action::Detach => "WHO IS LET GO",
        _ => "WHAT ENDS",
    };
    cv.put(lx, y, what, Style::fg(t.status_muted).bold(), rx);
    y += 1;
    let rows = d.rows_at(inner);
    let scroll = d.scroll.min(rows.len().saturating_sub(list_room));
    // While rows remain below, the last row is the marker's alone.
    let shown = if scroll + list_room >= rows.len() {
        list_room
    } else {
        list_room.saturating_sub(1)
    };
    let below = rows.len().saturating_sub(scroll + shown);
    for item in rows.iter().skip(scroll).take(shown) {
        let x = lx + item.depth * 2;
        let style = if item.warn {
            Style::fg(t.status_attention)
        } else {
            Style::fg(t.status_fg)
        };
        cv.put(x, y, &item.text, style, rx);
        y += 1;
    }
    if below > 0 && list_room > 0 {
        let more = clip(&format!("↓ {below} more below (↓ PgDn)"), inner);
        cv.put(
            rx - plain_width(&more),
            y,
            &more,
            Style::fg(t.status_muted),
            rx,
        );
        y += 1;
    }
    if !d.kept.is_empty() {
        y += 1;
        cv.put(
            lx,
            y,
            "KEPT: protected, kill one at a time",
            Style::fg(t.status_muted).bold(),
            rx,
        );
        y += 1;
        let shown = if d.kept.len() > 5 { 4 } else { 5 };
        for k in d.kept.iter().take(shown) {
            cv.put(lx + 2, y, &clip(k, inner - 2), Style::fg(t.status_fg), rx);
            y += 1;
        }
        if d.kept.len() > shown {
            let more = format!("and {} more", d.kept.len() - shown);
            cv.put(lx + 2, y, &more, Style::fg(t.status_muted), rx);
            y += 1;
        }
    }
    y += 1;
    let by = y0 + bh - 2;
    for line in consequence
        .iter()
        .take(usize::from(by.saturating_sub(y + 1)).saturating_sub(need.len()))
    {
        cv.put(lx, y, line, Style::fg(t.status_fg), rx);
        y += 1;
    }
    for line in &need {
        cv.put(lx + 2, y, line, Style::fg(colour).bold(), rx);
        y += 1;
    }
    let key = Style::fg(t.status_accent).bold();
    let label = Style::fg(t.status_muted);
    if shown == 0 && !d.seen_all() {
        let x = cv.put(
            lx,
            by,
            "make the terminal taller to read this",
            Style::fg(colour),
            rx,
        );
        let x = cv.put(x + 3, by, "esc", key, rx);
        cv.put(x + 1, by, "cancel", label, rx);
        return;
    }
    if !d.seen_all() {
        let x = cv.put(lx, by, "↓", key, rx);
        let x = cv.put(
            x + 1,
            by,
            "read the whole list before confirming",
            Style::fg(colour),
            rx,
        );
        let x = cv.put(x + 3, by, "esc", key, rx);
        cv.put(x + 1, by, "cancel", label, rx);
        return;
    }
    match &d.needs {
        Some(_) => {
            let x = cv.put(lx, by, "Type it here: ", Style::fg(colour), rx);
            let x = cv.put(
                x,
                by,
                &clip_middle(&d.typed, 24),
                Style::fg(t.status_fg).bold(),
                rx,
            );
            let x = cv.put(x, by, "▏", Style::fg(t.status_accent), rx);
            let x = cv.put(x + 2, by, "↵", key, rx);
            let x = cv.put(x + 1, by, &d.action.verb().to_lowercase(), label, rx);
            let x = cv.put(x + 2, by, "esc", key, rx);
            cv.put(x + 1, by, "cancel", label, rx);
        }
        None => {
            let x = cv.put(lx, by, "y", key, rx);
            let x = cv.put(
                x + 1,
                by,
                &d.action.verb().to_lowercase(),
                Style::fg(colour).bold(),
                rx,
            );
            let x = cv.put(x + 3, by, "n/↵", key, rx);
            let x = cv.put(x + 1, by, "cancel", label, rx);
            if rows.len() > list_room {
                let x = cv.put(x + 3, by, "↑↓", key, rx);
                cv.put(x + 1, by, "scroll", label, rx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attention_screen::everything::NodeId;
    use crate::attention_screen::everything::tests::{all, daemon, pane, select, session};

    #[test]
    fn an_exited_pane_does_not_hide_the_others_cpu() {
        let mut live = pane("a", false, 0);
        live.cpu_pct = Some(12.5);
        let mut gone = pane("b", false, 0);
        gone.exited = Some(crate::overview::Exited {
            code: Some(0),
            signal: None,
        });
        assert_eq!(load([&live, &gone].into_iter()).0, Some(12.5));
        assert_eq!(load([&gone].into_iter()).0, None);
    }

    fn lines(screen: &Screen, w: u16, h: u16) -> Vec<String> {
        let view = View {
            theme: &Theme::DEFAULT,
            preview: &Preview::None,
            now_ms: 0,
        };
        let (cv, _, _) = draw(screen, &view, w, h);
        let mut vt = shux_vt::VirtualTerminal::new(usize::from(h), usize::from(w));
        vt.process(&cv.to_ansi(false));
        vt.capture_text(None).lines().map(str::to_owned).collect()
    }

    fn footer(screen: &Screen, w: u16) -> String {
        lines(screen, w, 24).pop().unwrap_or_default()
    }

    #[test]
    fn the_footer_names_the_keys_the_row_takes_even_when_narrow() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        let f = footer(&screen, 80);
        for want in ["↑↓", "↵ go", "K kill", "q close"] {
            assert!(f.contains(want), "{want:?} missing: {f}");
        }
        assert!(!f.contains("detach"), "nobody is attached: {f}");
        assert!(!f.contains("stop"), "S is for a daemon row: {f}");
        let wide = lines(&screen, 160, 34).join("\n");
        assert!(
            !wide.contains("detach who"),
            "the detail pane agrees: {wide}"
        );
        screen.all_key(
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('K')),
            10,
        );
        let f = footer(&screen, 80);
        assert!(!f.contains("move"), "a dialog is open: {f}");
        // What the last key did is never crowded out.
        screen.say("Nobody is attached to that session".into());
        let f = footer(&screen, 80);
        assert!(f.contains("Nobody is attached"), "{f}");

        let mut frozen = daemon("i", vec![session("s", vec![pane("p", false, 0)], 1)]);
        frozen.reach = Reach::Silent;
        let mut screen = all(vec![frozen]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        let f = footer(&screen, 120);
        for gone in ["go", "detach", "stop", "kill"] {
            assert!(!f.contains(gone), "{gone:?} on a daemon not answering: {f}");
        }
        let mut unread = daemon("i", vec![]);
        (unread.reach, unread.overview) = (Reach::Silent, None);
        let mut screen = all(vec![unread]);
        select(&mut screen, NodeId::Daemon("i".into()));
        let f = footer(&screen, 120);
        assert!(!f.contains("fold"), "nothing to unfold: {f}");
    }

    #[test]
    fn a_long_list_says_how_much_is_below_without_covering_a_row() {
        let sessions = (0..30)
            .map(|i| {
                session(
                    &format!("s{i:02}"),
                    vec![pane(&format!("p{i}"), false, 0)],
                    0,
                )
            })
            .collect();
        let screen = all(vec![daemon("i", sessions)]);
        let lines = lines(&screen, 80, 24);
        let more = lines
            .iter()
            .find(|l| l.contains('↓'))
            .expect("a line says what is below");
        assert!(!more.contains("name-s"), "it covers a session: {more}");
    }

    #[test]
    fn a_dialog_has_one_blank_line_between_what_happens_and_its_keys() {
        for here in [false, true] {
            let mut screen = all(vec![daemon(
                "i",
                vec![session("s", vec![pane("p", false, 0)], 0)],
            )]);
            if here {
                screen.all.here.session = Some("s".into());
            }
            select(&mut screen, NodeId::Session("i".into(), "s".into()));
            screen.all_key(
                crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('K')),
                10,
            );
            if let Some(d) = screen.all.dialog.as_mut() {
                fit_to(d, 120, 34);
            }
            let lines = lines(&screen, 120, 34);
            let row = |needle: &str| {
                lines
                    .iter()
                    .rposition(|l| l.contains(needle))
                    .unwrap_or_else(|| panic!("{needle:?} in:\n{}", lines.join("\n")))
            };
            let keys = if here {
                row("Type it here")
            } else {
                row("y kill")
            };
            // With a name to type, the name itself is the last line above.
            let last = if here {
                assert_eq!(row("type its name:") + 1, row("name-s"));
                row("name-s")
            } else {
                row("never comes back")
            };
            assert_eq!(keys - last, 2, "here={here}:\n{}", lines.join("\n"));
        }
    }

    #[test]
    fn nothing_shows_beside_a_dialog() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        select(&mut screen, NodeId::Daemon("i".into()));
        screen.all_key(
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('S')),
            10,
        );
        let lines = lines(&screen, 120, 34);
        let top = lines
            .iter()
            .position(|l| l.contains('╭'))
            .expect("a dialog");
        let bottom = lines
            .iter()
            .position(|l| l.contains('╰'))
            .expect("its foot");
        for l in &lines[top..=bottom] {
            let chars: Vec<char> = l.chars().collect();
            let (a, b) = (
                chars.iter().position(|c| "╭│╰".contains(*c)).unwrap_or(0),
                chars.iter().rposition(|c| "╮│╯".contains(*c)).unwrap_or(0),
            );
            let outside: String = chars[..a].iter().chain(&chars[b + 1..]).collect();
            assert!(outside.trim().is_empty(), "beside the dialog: {l:?}");
        }
    }

    #[test]
    fn the_cursor_keeps_rows_of_context_below_it() {
        let sessions = (0..30)
            .map(|i| {
                session(
                    &format!("s{i:02}"),
                    vec![pane(&format!("p{i}"), false, 0)],
                    0,
                )
            })
            .collect();
        let mut screen = all(vec![daemon("i", sessions)]);
        select(&mut screen, NodeId::Session("i".into(), "s20".into()));
        let lines = lines(&screen, 80, 24);
        let at = lines
            .iter()
            .position(|l| l.contains("name-s20"))
            .expect("the cursor's row shows");
        let below = lines[at + 1..]
            .iter()
            .filter(|l| l.contains("name-s"))
            .count();
        assert!(
            below >= 4,
            "{below} rows below the cursor:\n{}",
            lines.join("\n")
        );
    }

    /// A dialog too short for any of its list shows none of it and cannot
    /// be confirmed, rather than drawing its keys over what ends.
    #[test]
    fn a_dialog_that_cannot_show_its_list_cannot_be_confirmed() {
        let panes = (0..3).map(|i| pane(&format!("p{i}"), false, 0)).collect();
        let mut screen = all(vec![daemon("i", vec![session("s", panes, 0)])]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        let key = |c| crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char(c));
        screen.all_key(key('K'), 10);
        let d = screen.all.dialog.as_mut().expect("a dialog");
        fit_to(d, 80, 10);
        assert_eq!(d.room, 0);
        let text = lines(&screen, 80, 10).join("\n");
        assert!(text.contains("taller"), "{text}");
        let first = screen
            .all
            .dialog
            .as_ref()
            .map(|d| d.items[d.items.len() - 1].text.clone());
        assert!(first.is_some_and(|f| !text.contains(&f)), "{text}");
        assert_eq!(
            screen.all_key(key('y'), 10),
            crate::attention_screen::screen::Effect::None
        );
        assert!(screen.all.dialog.is_some());
    }

    /// A name that must be typed is drawn whole, however long: it cannot be
    /// typed from a clipped copy.
    #[test]
    fn a_long_name_to_type_is_drawn_whole() {
        use crossterm::event::{KeyCode, KeyEvent};
        let name: String = (0..100)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let mut s = session("s", vec![pane("p", true, 0)], 0);
        s.name = name.clone();
        let mut screen = all(vec![daemon("i", vec![s])]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        screen.all_key(KeyEvent::from(KeyCode::Char('K')), 10);
        let d = screen.all.dialog.as_mut().expect("a dialog");
        assert_eq!(d.needs.as_deref(), Some(name.as_str()));
        fit_to(d, 80, 30);
        let joined: String = lines(&screen, 80, 30)
            .iter()
            .map(|l| l.replace(['│', ' '], ""))
            .collect();
        assert!(joined.contains(&name), "{joined}");
    }

    /// A line of the list too long for the dialog goes on below, whole: two
    /// sessions whose names differ only at the end must not read the same.
    #[test]
    fn a_long_line_of_what_ends_is_drawn_whole() {
        use crossterm::event::{KeyCode, KeyEvent};
        let name: String = (0..68).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let mut s = session("s", vec![pane("p", false, 0)], 0);
        s.name = name.clone();
        let mut screen = all(vec![daemon("i", vec![s])]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        screen.all_key(KeyEvent::from(KeyCode::Char('K')), 10);
        let d = screen.all.dialog.as_mut().expect("a dialog");
        assert_eq!(d.needs, None);
        fit_to(d, 80, 24);
        let joined: String = lines(&screen, 80, 24)
            .iter()
            .map(|l| l.replace(['│', ' '], ""))
            .collect();
        let list = joined.split_once("WHATENDS").map_or("", |(_, l)| l);
        assert!(list.contains(&name), "{joined}");
        assert!(screen.all.dialog.as_ref().is_some_and(Dialog::seen_all));
    }

    /// A long command in the list wraps between words at every width: no
    /// word, and no status like `· running now`, is broken across rows.
    #[test]
    fn what_ends_wraps_between_words() {
        use crossterm::event::{KeyCode, KeyEvent};
        let program = "python3 -m http.server 8731 --bind 127.0.0.1 --directory /srv/static/site";
        let mut p = pane("p", false, 0);
        p.program = program.into();
        p.running = true;
        let words: Vec<String> = format!("session name-s pane 1 {program} · running now")
            .split_whitespace()
            .map(String::from)
            .collect();
        for w in 40..=90 {
            let mut screen = all(vec![daemon("i", vec![session("s", vec![p.clone()], 0)])]);
            select(&mut screen, NodeId::Session("i".into(), "s".into()));
            screen.all_key(KeyEvent::from(KeyCode::Char('K')), 10);
            let d = screen.all.dialog.as_mut().expect("a dialog");
            fit_to(d, w, 30);
            let rows = d.rows_at(d.width);
            let drawn: Vec<&str> = rows
                .iter()
                .flat_map(|r| r.text.split_whitespace())
                .collect();
            for word in &drawn {
                assert!(
                    words.iter().any(|x| x == word),
                    "width {w}: {word:?} in {rows:?}"
                );
            }
            let text: String = rows
                .iter()
                .map(|r| r.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(text.contains("· running now"), "width {w}: {rows:?}");
        }
    }

    /// Rows read at one width say nothing about another: widening the screen
    /// mid-dialog does not count lines never drawn as read.
    #[test]
    fn a_wider_screen_does_not_count_unread_lines_as_read() {
        use crossterm::event::{KeyCode, KeyEvent};
        let sessions = (0..12)
            .map(|i| {
                let mut s = session(&format!("s{i}"), vec![pane(&format!("p{i}"), false, 0)], 0);
                s.name = format!("project-with-an-extraordinarily-long-session-name-{i:02}");
                s
            })
            .collect();
        let mut screen = all(vec![daemon("i", sessions)]);
        select(&mut screen, NodeId::Daemon("i".into()));
        screen.all_key(KeyEvent::from(KeyCode::Char('K')), 10);
        let d = screen.all.dialog.as_mut().expect("a dialog");
        fit_to(d, 50, 30);
        assert!(!d.seen_all(), "the narrow list does not fit");
        fit_to(d, 200, 20);
        assert!(!d.seen_all(), "rows {} read narrow", d.seen);
    }

    /// A kill confirms only once every line of its list was drawn in full:
    /// pages turned while no line fit, and the row the "more below" marker
    /// shares, are not read.
    #[test]
    fn every_line_is_drawn_in_full_before_a_kill_confirms() {
        use crossterm::event::{KeyCode, KeyEvent};
        let jobs: Vec<String> = (0..7).map(|i| format!("job-{i}")).collect();
        let panes = jobs
            .iter()
            .enumerate()
            .map(|(i, j)| Pane {
                program: j.clone(),
                ..pane(&format!("p{i}"), false, 0)
            })
            .collect();
        let mut screen = all(vec![daemon("i", vec![session("s", panes, 0)])]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        screen.all_key(KeyEvent::from(KeyCode::Char('K')), 10);
        let fit = |screen: &mut Screen, h: u16| {
            let d = screen.all.dialog.as_mut().expect("a dialog");
            fit_to(d, 40, h);
            d.room
        };
        assert_eq!(fit(&mut screen, 10), 0);
        for _ in 0..jobs.len() {
            screen.all_key(KeyEvent::from(KeyCode::PageDown), 10);
            fit(&mut screen, 10);
        }
        let h = (11..60)
            .find(|&h| dialog_room(screen.all.dialog.as_ref().expect("a dialog"), 40, h) == 3)
            .expect("a height with three list rows");
        let mut drawn = std::collections::HashSet::new();
        let mut confirmed = false;
        for _ in 0..2 * jobs.len() {
            fit(&mut screen, h);
            for line in lines(&screen, 40, h) {
                drawn.extend(jobs.iter().filter(|j| line.contains(j.as_str())).cloned());
            }
            if screen.all_key(KeyEvent::from(KeyCode::Char('y')), 10)
                != crate::attention_screen::screen::Effect::None
            {
                confirmed = true;
                break;
            }
            screen.all_key(KeyEvent::from(KeyCode::PageDown), 10);
        }
        assert!(confirmed, "paging through never confirmed");
        let unread: Vec<_> = jobs.iter().filter(|j| !drawn.contains(*j)).collect();
        assert!(
            unread.is_empty(),
            "confirmed with {unread:?} never drawn in full"
        );
    }

    /// The footer offers D and K for marks only when pressing them would
    /// open a dialog: a marked agent session nobody watches has neither.
    #[test]
    fn the_footer_offers_only_what_the_marks_allow() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", true, 0)], 0)],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        screen.all.marks.insert(("i".into(), "s".into()));
        let lines = lines(&screen, 120, 34);
        let footer = lines.last().expect("a footer");
        assert!(footer.contains("clear marks"), "{footer}");
        assert!(!footer.contains("detach 1 marked"), "{footer}");
        assert!(!footer.contains("kill 1 marked"), "{footer}");
    }

    /// A build without `daemon.overview` cannot say how long a pane was quiet
    /// or whether its shell is at its prompt: neither is shown as if known.
    #[test]
    fn an_other_build_shows_no_quiet_or_prompt_it_never_reported() {
        let mut d = daemon("i", vec![session("s", vec![pane("p", false, 0)], 0)]);
        if let Some(ov) = d.overview.as_mut() {
            ov.legacy = Some(Default::default());
        }
        let mut screen = all(vec![d]);
        screen.all.toggled.insert("s".into());
        let text = lines(&screen, 160, 34).join("\n");
        assert!(!text.contains("quiet 0s"), "{text}");
        assert!(!text.contains("at prompt"), "{text}");
        assert!(text.contains("state not read"), "{text}");
    }

    /// Under a filter the header still says who is not answering, and how
    /// many marks the filter hides.
    #[test]
    fn the_header_keeps_outages_and_hidden_marks_under_a_filter() {
        let mut down = daemon("j", Vec::new());
        down.reach = Reach::Silent;
        let mut screen = all(vec![
            daemon(
                "i",
                vec![
                    session("a", vec![pane("ap", false, 0)], 0),
                    session("b", vec![pane("bp", false, 0)], 0),
                ],
            ),
            down,
        ]);
        screen.all.marks.insert(("i".into(), "b".into()));
        // A daemon mark on a row the filter keeps is not hidden.
        screen.all.marks.insert(("i".into(), String::new()));
        screen.all.filter = "name-a".into();
        let header = lines(&screen, 160, 34).remove(0);
        assert!(header.contains("1 not answering"), "{header}");
        assert!(
            header.contains("2 marked, 1 hidden by the filter"),
            "{header}"
        );
        assert!(header.contains("filter: name-a"), "{header}");
    }

    /// At 80 columns a daemon row's footer still shows how to fold and how
    /// to mark quiet sessions: words shorten before keys go.
    #[test]
    fn a_narrow_footer_shortens_words_before_dropping_keys() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 1)],
        )]);
        select(&mut screen, NodeId::Daemon("i".into()));
        let lines = lines(&screen, 80, 24);
        let footer = lines.last().expect("a footer");
        assert!(footer.contains("←→ fold"), "{footer}");
        assert!(footer.contains("i quiet"), "{footer}");
        assert!(footer.contains("D detach"), "{footer}");
    }
}
