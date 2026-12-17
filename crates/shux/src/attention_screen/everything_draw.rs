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
    let height = usize::from(bottom - top);

    // Column headings over the numbers.
    let muted = Style::fg(t.status_muted);
    let cpu_x = list_w - 1 - MEM_W - CPU_W;
    cv.put(cpu_x + CPU_W - 3, 1, "CPU", muted, list_w);
    cv.put(list_w - 1 - 3, 1, "MEM", muted, list_w);

    let mut off = screen.all.scroll.min(nodes.len().saturating_sub(height));
    if let Some(s) = selected {
        if s < off {
            off = s;
        } else if s >= off + height {
            off = s + 1 - height;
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
    if off > 0 {
        cv.put(
            list_w.saturating_sub(12),
            top,
            &format!("↑ {off} more"),
            muted,
            list_w,
        );
    }
    let below = nodes.len().saturating_sub(off + height);
    if below > 0 {
        cv.put(
            list_w.saturating_sub(12),
            bottom - 1,
            &format!("↓ {below} more"),
            muted,
            list_w,
        );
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
    x = cv.put(
        x + 2,
        0,
        &clip(&summary, w.saturating_sub(x + 2)),
        Style::fg(t.status_muted),
        w,
    );
    let right = match (screen.all.marks.len(), down(screen)) {
        (0, 0) => None,
        (m, 0) => Some((format!("{m} marked"), t.status_accent)),
        (_, k) => Some((format!("{k} not answering"), t.status_error)),
    };
    if let Some((text, colour)) = right {
        let tw = plain_width(&text);
        if x + 3 + tw < w {
            cv.put(w - 1 - tw, 0, &text, Style::fg(colour).bold(), w);
        }
    }
}

fn down(screen: &Screen) -> usize {
    screen
        .daemons
        .iter()
        .filter(|d| {
            matches!(d.reach, Reach::Silent | Reach::Refused(_))
                || (!d.overview_fresh
                    && d.overview_why
                        .as_deref()
                        .is_some_and(|w| w != super::feed::TOO_OLD))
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

/// CPU and memory summed over panes.
fn load<'a>(panes: impl Iterator<Item = &'a Pane>) -> (Option<f64>, u64) {
    let mut c = Some(0.0);
    let mut m = 0;
    for p in panes {
        c = c.zip(p.cpu_pct).map(|(a, b)| a + b);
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
            format!("running · quiet {}", span(p.quiet_ms)),
        );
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
            let mut x = cv.put(2, y, fold(open), muted, text_end);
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
            tags.push((
                format!("{size} · quiet {}", span(s.quiet_ms())),
                t.status_muted,
            ));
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
            (_, Some(super::feed::TOO_OLD)) => (super::feed::TOO_OLD.into(), t.status_attention),
            (Reach::Silent, _) | (_, Some(_)) => ("not answering".into(), t.status_error),
            _ => ("reading…".into(), t.status_muted),
        };
    };
    let n = ov.sessions.len();
    let facts = format!(
        "v{} · up {} · {n} session{}",
        words::clean(&ov.version),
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
            if y + 4 < bottom {
                heading(cv, "WHAT THE KEYS DO HERE", x0, x1, y, t);
                y += 1;
                keys(
                    cv,
                    &[
                        ("D", "detach every attached terminal; programs keep running"),
                        ("S", "stop the daemon: every program ends (not a kill)"),
                        ("K", "kill every session, for good; the daemon stays up"),
                    ],
                    x0,
                    x1,
                    &mut y,
                    bottom,
                    t,
                );
            }
        }
        Node::Session(d, s) => {
            title(cv, &mut y, "session", &s.name);
            let created = view.now_ms.saturating_sub(s.created_at_ms);
            let mut rows = vec![
                ("daemon", words::clean(&d.label)),
                ("age", span(created)),
                ("quiet", span(s.quiet_ms())),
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
            session_keys(cv, x0, x1, &mut y, bottom, t);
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
            session_keys(cv, x0, x1, &mut y, bottom, t);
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

fn session_keys(cv: &mut Canvas, x0: u16, x1: u16, y: &mut u16, bottom: u16, t: &Theme) {
    heading(cv, "WHAT THE KEYS DO HERE", x0, x1, *y, t);
    *y += 1;
    keys(
        cv,
        &[
            ("↵", "go there"),
            ("D", "detach who is attached; programs keep running"),
            ("K", "kill: ends what is listed, gone for good"),
        ],
        x0,
        x1,
        y,
        bottom,
        t,
    );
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
    if a.editing_filter || a.prompt.is_some() {
        let (what, text) = match &a.prompt {
            Some(p) => (
                "mark sessions quiet, running nothing, at least: ",
                p.text.as_str(),
            ),
            None => ("filter: ", a.filter.as_str()),
        };
        let x = cv.put(1, y, what, label, w);
        let x = cv.put(x, y, text, Style::fg(t.status_fg), w);
        let x = cv.put(x, y, "▏", Style::fg(t.status_accent), w);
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
    let mut hints: Vec<(&str, &str)> = vec![("↑↓", "move"), ("←→", "fold"), ("↵", "go")];
    if a.marks.is_empty() {
        hints.extend([
            ("␣", "mark"),
            ("i", "mark quiet"),
            ("D", "detach"),
            ("S", "stop"),
            ("K", "kill"),
        ]);
    } else {
        hints.extend([
            ("␣", "mark"),
            ("esc", "clear marks"),
            ("D", detach.as_str()),
            ("K", kill.as_str()),
        ]);
    }
    hints.extend([("/", "filter"), ("a", "needs you"), ("q", "close")]);
    let tail = screen.flash().map(words::clean);
    let tail_w = tail.as_ref().map_or(0, |s| plain_width(s) + 2);
    let width = |h: &[(&str, &str)]| -> u16 {
        h.iter()
            .map(|(k, l)| plain_width(k) + 1 + plain_width(l) + 2)
            .sum::<u16>()
            + 1
    };
    // Movement goes first; the actions, `a` and `q` stay longest.
    let mut shown = hints;
    while shown.len() > 4 && width(&shown) + tail_w > w {
        shown.remove(0);
    }
    let mut x = 1;
    for (k, l) in &shown {
        x = cv.put(x, y, k, key, w);
        x = cv.put(x + 1, y, l, label, w) + 2;
    }
    if let Some(text) = tail {
        let text = clip(&text, w.saturating_sub(x + 1));
        let tw = plain_width(&text);
        if tw > 0 {
            cv.put(w - 1 - tw, y, &text, Style::fg(t.status_attention), w);
        }
    }
}

/// The dialog's size: width, consequence lines, list lines, height.
fn dialog_size(d: &Dialog, w: u16, h: u16) -> (u16, Vec<String>, usize, u16) {
    let bw = w.saturating_sub(4).min(84);
    let consequence = wrap(&d.consequence, bw.saturating_sub(4), 4);
    let kept_lines = if d.kept.is_empty() {
        0
    } else {
        d.kept.len().min(5) + 2
    };
    let fixed = 2 + usize::from(d.here) * 2 + 2 + kept_lines + 1 + consequence.len() + 2 + 2;
    let max_h = usize::from(h.saturating_sub(2));
    let list_room = max_h.saturating_sub(fixed).max(3).min(d.items.len().max(1));
    let bh = (fixed + list_room).min(max_h) as u16;
    (bw, consequence, list_room, bh)
}

/// How many list lines `d` shows at once in a `w`×`h` screen.
pub fn dialog_room(d: &Dialog, w: u16, h: u16) -> usize {
    dialog_size(d, w, h).2
}

fn dialog(cv: &mut Canvas, d: &Dialog, t: &Theme, w: u16, h: u16) {
    let colour = match d.action {
        Action::Detach => t.status_accent,
        Action::Stop => t.status_attention,
        Action::Kill => t.status_error,
    };
    let (bw, consequence, list_room, bh) = dialog_size(d, w, h);
    let inner = bw - 4;
    let (x0, y0) = ((w - bw) / 2, (h.saturating_sub(bh)) / 2);
    let bg = Some(Paint::Rgb(t.status_bg));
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
    let scroll = d.scroll.min(d.items.len().saturating_sub(list_room));
    for item in d.items.iter().skip(scroll).take(list_room) {
        let x = lx + item.depth * 2;
        let style = if item.warn {
            Style::fg(t.status_attention)
        } else {
            Style::fg(t.status_fg)
        };
        cv.put(x, y, &clip(&item.text, rx.saturating_sub(x)), style, rx);
        y += 1;
    }
    let below = d.items.len().saturating_sub(scroll + list_room);
    if below > 0 {
        let more = format!("↓ {below} more below (↑↓ scroll)");
        cv.put(
            rx - plain_width(&more),
            y - 1,
            &more,
            Style::fg(t.status_muted),
            rx,
        );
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
    for line in &consequence {
        cv.put(lx, y, line, Style::fg(t.status_fg), rx);
        y += 1;
    }
    let by = y0 + bh - 2;
    let key = Style::fg(t.status_accent).bold();
    let label = Style::fg(t.status_muted);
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
        Some(name) => {
            let ask = format!("Type {} to confirm: ", words::clean(name));
            let x = cv.put(lx, by, &clip(&ask, inner / 2 + 8), Style::fg(colour), rx);
            let x = cv.put(
                x,
                by,
                &clip_middle(&d.typed, 24),
                Style::fg(t.status_fg).bold(),
                rx,
            );
            let x = cv.put(x, by, "▏", Style::fg(t.status_accent), rx);
            let x = cv.put(x + 2, by, "↵", key, rx);
            let x = cv.put(x + 1, by, d.action.verb(), label, rx);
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
            let x = cv.put(x + 3, by, "n", key, rx);
            let x = cv.put(x + 1, by, "cancel", label, rx);
            if d.items.len() > list_room {
                let x = cv.put(x + 3, by, "↑↓", key, rx);
                cv.put(x + 1, by, "scroll", label, rx);
            }
        }
    }
}
