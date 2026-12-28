//! Shared status-bar builder used by both the live attach renderer
//! and the `window.snapshot` / `session.snapshot` rasterizer.
//!
//! Keeping this in one place is load-bearing: a snapshot PNG should
//! show the exact same bar a live attached client would see. Earlier
//! we had two separate builders (one in attach.rs, one in main.rs's
//! snapshot path) which drifted: the snapshot path still rendered the
//! v0.22.0 hardcoded "◆ session  [i/n] window  HH:MM:SS" bar after the
//! attach path moved on to the post-council OOTB design.

use std::time::{Duration, Instant};

use crossterm::style::Color;
use shux_core::graph::SessionGraphSnapshot;
use shux_core::model::{PaneId, SessionId, WindowId};
use shux_core::theme::{Rgb, Theme};
use shux_ui::{StatusBar, StatusSegment};

use crate::clients::{Seat, Sharing};
use crate::onboarding::OnboardingState;
use crate::session_meta::SessionMeta;

/// How long a transient command-feedback label (`[pane split]`) stays
/// in the center zone before clearing.
pub const ACTION_FEEDBACK_DWELL: Duration = Duration::from_millis(1500);

/// Inputs the builder needs that don't come from the graph snapshot.
/// The attach renderer fills this from live state; the snapshot path
/// fills it with defaults that produce a clean "first attach" bar.
pub struct StatusBarCtx<'a> {
    pub session_id: SessionId,
    pub session_name: &'a str,
    pub active_window_id: WindowId,
    /// Active focused pane — used by the `[pane split]` etc. transient
    /// feedback overlay path. Currently only consulted indirectly via
    /// `last_action`; we keep the field so future per-pane signals
    /// (zoom indicator from the pane vs. window, dirty indicator) have
    /// a place to land without another signature churn.
    pub active_pane_id: PaneId,
    pub session_meta: &'a SessionMeta,
    pub onboarding: &'a OnboardingState,
    pub daemon_uptime: Duration,
    pub nerd_fonts: bool,
    /// User-facing prefix label like `^Sp` or `^B`. Built from
    /// `config.keys.prefix` via `prefix_display`.
    pub prefix_label: &'a str,
    pub client_cols: u16,
    /// True when the user is currently in copy-mode. Drives the `Y `
    /// flag in the center zone.
    pub copy_mode_active: bool,
    /// Most-recent action label + when it fired. Transient overlay.
    /// `None` for the snapshot path (which has no input history).
    pub last_action: Option<(&'a str, Instant)>,
    /// Why the last action failed. Shown in place of the centre zone, in
    /// the error colour, until the caller clears it.
    pub action_error: Option<&'a str>,
}

/// Human-readable label for an action's transient feedback overlay.
/// Returns None for actions whose effect is self-evident (focus /
/// resize / window-switch / redraw) — we don't want to flash
/// `[focused right]` on every directional nudge.
pub fn action_feedback_label(kind: shux_rpc::attach::ActionKind) -> Option<&'static str> {
    use shux_rpc::attach::ActionKind::*;
    Some(match kind {
        SplitVertical | SplitHorizontal | SplitSmart => "pane split",
        ToggleZoom => "zoom toggled",
        KillPane => "pane closed",
        NewWindow => "+ window",
        EnterCopyMode => "copy mode",
        _ => return None,
    })
}

/// Render a config-format key string (`ctrl-space`, `ctrl-b`,
/// `alt-w`, `f12`, `ctrl-alt-f12`) into a compact label (`^Sp`, `^B`,
/// `M-W`, `F12`, `^M-F12`).
pub fn prefix_display(prefix: &str) -> String {
    let trimmed = prefix.trim();
    let lower = trimmed.to_lowercase();
    let parts: Vec<&str> = lower.split(['-', '+']).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return trimmed.to_string();
    }
    if parts.len() == 1 {
        return format_key_part(parts[0], trimmed);
    }
    let mut out = String::new();
    for &modifier in &parts[..parts.len() - 1] {
        match modifier {
            "ctrl" | "control" => out.push('^'),
            "alt" | "meta" => out.push_str("M-"),
            "shift" => out.push_str("S-"),
            "super" | "cmd" => out.push_str("Cmd-"),
            _ => return lower,
        }
    }
    let key = parts[parts.len() - 1];
    out.push_str(&format_key_part(key, key));
    out
}

fn format_key_part(lower: &str, original: &str) -> String {
    match lower {
        "space" => "Sp".to_string(),
        "tab" => "Tab".to_string(),
        "enter" | "return" => "Enter".to_string(),
        "esc" | "escape" => "Esc".to_string(),
        k if k.starts_with('f') && k.len() >= 2 && k[1..].bytes().all(|b| b.is_ascii_digit()) => {
            k.to_ascii_uppercase()
        }
        k if k.len() == 1 => k.to_ascii_uppercase(),
        _ => original.to_string(),
    }
}

/// Compact uptime: `up 2h17m`, `up 42m`, `up 8s`. Drops seconds once
/// we're above a minute so the renderer doesn't tick every frame.
pub fn format_uptime(d: Duration) -> String {
    let secs = d.as_secs();
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    if hours > 0 {
        format!("up {hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("up {minutes}m")
    } else {
        format!("up {secs}s")
    }
}

/// The actual OOTB bar. See module-level docs for design rationale.
pub fn build(snap: &SessionGraphSnapshot, theme: &Theme, ctx: &StatusBarCtx<'_>) -> StatusBar {
    let to_color = |rgb: Rgb| Color::Rgb {
        r: rgb.r,
        g: rgb.g,
        b: rgb.b,
    };
    let mut bar = StatusBar::new();
    bar.bg = Some(to_color(theme.status_bg));

    let cols = ctx.client_cols;
    let show_branch = cols >= 80 && ctx.session_meta.git_branch.is_some();
    let show_pane_count = cols >= 80;
    let show_uptime = cols >= 120 && ctx.onboarding.prefix_discovered;
    let show_ssh = cols >= 100 && ctx.session_meta.over_ssh;

    let icon_session = if ctx.nerd_fonts { "\u{f489}" } else { "◆" };
    let icon_branch = if ctx.nerd_fonts { "\u{e0a0}" } else { "±" };
    let icon_window = if ctx.nerd_fonts { "\u{f489}" } else { "▶" };
    let icon_ssh = if ctx.nerd_fonts { "\u{f015}" } else { "@" };

    // LEFT — identity
    bar.left.push(StatusSegment::styled(
        format!(" {icon_session} {} ", ctx.session_name),
        to_color(theme.status_accent),
        true,
    ));
    if show_branch && let Some(branch) = ctx.session_meta.git_branch.as_ref() {
        // A branch name comes from whatever repo the operator cloned, and
        // `git check-refname-format` only forbids ASCII controls — C1,
        // U+2028 and the bidi overrides all survive into a ref. The status
        // bar paints each char straight into a cell on the outer terminal,
        // so it goes through the shared title rule (issue #104).
        let branch = shux_core::model::sanitize_title(branch);
        bar.left.push(StatusSegment::styled(
            format!("{icon_branch} {branch} "),
            to_color(theme.status_branch),
            false,
        ));
    }
    if show_ssh {
        bar.left.push(StatusSegment::styled(
            format!("{icon_ssh} ssh "),
            to_color(theme.status_muted),
            false,
        ));
    }

    // CENTER — window nav + mode flags (+ transient overlay)
    if let Some(sess) = snap.sessions.get(&ctx.session_id) {
        let win_count = sess.windows.len();
        let active_idx = sess
            .windows
            .iter()
            .position(|w| *w == ctx.active_window_id)
            .unwrap_or(0);
        if let Some(win) = snap.windows.get(&ctx.active_window_id) {
            let title = if win.title.is_empty() {
                "shell".to_string()
            } else {
                win.title.clone()
            };

            let mut flags = String::new();
            if win.layout.is_zoomed() {
                flags.push_str("Z ");
            }
            if ctx.copy_mode_active {
                flags.push_str("Y ");
            }
            if !flags.is_empty() {
                bar.center.push(StatusSegment::styled(
                    flags,
                    to_color(theme.status_accent),
                    true,
                ));
            }

            let pane_count = win.layout.tree.pane_ids().len();
            let center_text = if show_pane_count {
                let pane_label = if pane_count == 1 { "pane" } else { "panes" };
                format!(
                    " {icon_window} #{}/{} {} · {} {pane_label} ",
                    active_idx + 1,
                    win_count,
                    title,
                    pane_count
                )
            } else {
                format!(
                    " {icon_window} #{}/{} {} ",
                    active_idx + 1,
                    win_count,
                    title
                )
            };
            bar.center.push(StatusSegment::styled(
                center_text,
                to_color(theme.status_fg),
                false,
            ));

            if let Some(error) = ctx.action_error {
                bar.center.clear();
                bar.center.push(StatusSegment::styled(
                    format!(" {error} "),
                    to_color(theme.status_error),
                    true,
                ));
            } else if let Some((label, at)) = ctx.last_action
                && at.elapsed() < ACTION_FEEDBACK_DWELL
            {
                bar.center.clear();
                bar.center.push(StatusSegment::styled(
                    format!(" [{}] ", label),
                    to_color(theme.status_accent),
                    true,
                ));
            }
        }
    }

    // RIGHT — onboarding hint OR uptime
    if !ctx.onboarding.prefix_discovered {
        let hint = if cols >= 80 {
            format!(
                " {} ?  help · {} d  detach ",
                ctx.prefix_label, ctx.prefix_label
            )
        } else {
            format!(" {} ?  help ", ctx.prefix_label)
        };
        bar.right.push(StatusSegment::styled(
            hint,
            to_color(theme.status_muted),
            false,
        ));
    } else if show_uptime {
        bar.right.push(StatusSegment::styled(
            format!(" {} ", format_uptime(ctx.daemon_uptime)),
            to_color(theme.status_muted),
            false,
        ));
    }

    bar
}

/// "◆ N waiting" at the head of the right zone, for `waiting` panes blocked
/// on the user in this session, of `everywhere` across their daemons.
/// Appended after every other segment, script ones included, so it is the
/// first thing dropped when the bar is full rather than painting over another
/// segment.
pub fn append_waiting(
    bar: &mut StatusBar,
    waiting: usize,
    everywhere: usize,
    theme: &Theme,
    nerd_fonts: bool,
    cols: u16,
) {
    let text = match (waiting, everywhere) {
        (0, 0) => return,
        (0, all) => format!("{all} waiting elsewhere "),
        (here, all) if all > here => format!("{all} waiting ({here} here) "),
        (here, _) => format!("{here} waiting "),
    };
    let (unicode, nerd) = crate::pane_chrome::glyphs(shux_program_status::State::Blocked);
    let glyph = if nerd_fonts { nerd } else { unicode };
    let Rgb { r, g, b } = theme.status_attention;
    let segment = StatusSegment::styled(format!("{glyph} {text}"), Color::Rgb { r, g, b }, true);
    let width = StatusBar::segments_width;
    let (lw, cw, rw) = (width(&bar.left), width(&bar.center), width(&bar.right));
    // StatusBar::render_row keeps a one-column gap either side of the centre.
    let gaps = if cw > 0 { 2 } else { 1 };
    if lw + cw + rw + gaps + width(std::slice::from_ref(&segment)) <= usize::from(cols) {
        bar.right.insert(0, segment);
    }
}

/// "◉ N attached" at the head of the right zone while more than one client
/// shows this session, so nobody is watched without seeing it. It outranks
/// every segment but the session name, and yields only to a passing notice:
/// on a full bar the others give way.
pub fn append_watchers(
    bar: &mut StatusBar,
    attached: usize,
    theme: &Theme,
    cols: u16,
    has_notice: bool,
) {
    if attached < 2 {
        return;
    }
    let Rgb { r, g, b } = theme.status_accent;
    let segment = StatusSegment::styled(
        format!("◉ {attached} attached "),
        Color::Rgb { r, g, b },
        true,
    );
    insert_at_head(bar, segment, cols, has_notice);
}

/// The focused pane's size label at the head of the right zone, when no
/// border shows it. It sheds words to fit the room the bar leaves and is
/// dropped whole rather than cut: `pinned W×H` → `W×H`, `⤡ W×H` → `⤡`.
pub fn append_viewing(
    bar: &mut StatusBar,
    label: Option<&shux_ui::viewport::SizeLabel>,
    theme: &Theme,
    cols: u16,
) {
    let Some(size) = label else {
        return;
    };
    let Rgb { r, g, b } = theme.status_attention;
    let width = StatusBar::segments_width;
    let (lw, cw, rw) = (width(&bar.left), width(&bar.center), width(&bar.right));
    let gaps = if cw > 0 { 2 } else { 1 };
    let room = usize::from(cols).saturating_sub(lw + cw + rw + gaps);
    let fits = size
        .ladder()
        .into_iter()
        .map(|t| StatusSegment::styled(format!("{t} "), Color::Rgb { r, g, b }, false))
        .find(|s| width(std::slice::from_ref(s)) <= room);
    if let Some(segment) = fits {
        bar.right.insert(0, segment);
    }
}

/// A newer shux than this daemon is installed: `↑ <version>`, and `at idle`
/// once the daemon will hand over when its last session ends. The badge
/// sheds words to fit and is dropped whole rather than cut; any other
/// segment outranks it.
pub fn append_upgrade(
    bar: &mut StatusBar,
    newer: Option<&str>,
    pending: bool,
    theme: &Theme,
    cols: u16,
) {
    // A leading gap: the zone's last segment may end flush (a clock).
    let mut ladder = Vec::new();
    match (newer, pending) {
        (None, false) => return,
        // Asked for by a build of the same release: no number to show.
        (None, true) => ladder.push(" ↑ at idle ".to_string()),
        (Some(version), pending) => {
            if pending {
                ladder.push(format!(" ↑ {version} at idle "));
            }
            ladder.push(format!(" ↑ {version} "));
        }
    }
    ladder.push(" ↑ ".to_string());
    let Rgb { r, g, b } = theme.status_accent;
    let width = StatusBar::segments_width;
    let (lw, cw, rw) = (width(&bar.left), width(&bar.center), width(&bar.right));
    let gaps = if cw > 0 { 2 } else { 1 };
    let room = usize::from(cols).saturating_sub(lw + cw + rw + gaps);
    let fits = ladder
        .into_iter()
        .map(|t| StatusSegment::styled(t, Color::Rgb { r, g, b }, false))
        .find(|s| width(std::slice::from_ref(s)) <= room);
    if let Some(segment) = fits {
        bar.right.push(segment);
    }
}

/// Marks the segments of a sharing badge: no fitting pass drops one.
const BADGE: usize = usize::MAX;

/// A live client's sharing badge: its words longest first, down to a letter
/// glued to the mark, the colour and whether it warns that another client's
/// keys reach the session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Badge {
    rungs: Vec<String>,
    /// The first rung without the optional peer counts.
    core: usize,
    warn: bool,
}

impl Badge {
    /// None for a writer alone with its session and no share link.
    fn of(sharing: Sharing) -> Option<Self> {
        let Sharing {
            seat,
            writers,
            viewers,
            link,
        } = sharing;
        let watching = (viewers > 0).then(|| format!(" · {viewers} watching"));
        let typing = format!("{writers} can type");
        let (rungs, core, warn): (Vec<String>, usize, bool) = match seat {
            Seat::Viewer => (
                vec!["viewing · read-only".into(), "read-only".into(), "r".into()],
                0,
                false,
            ),
            Seat::Host if writers > 0 => {
                let core = format!("shared · {typing}");
                let mut rungs: Vec<String> =
                    watching.iter().map(|w| format!("{core}{w}")).collect();
                let counted = rungs.len();
                rungs.extend([core, typing, "!".into()]);
                (rungs, counted, true)
            }
            // A link no guest has opened yet still says so: `0 watching`.
            Seat::Host if viewers > 0 || link => (
                vec![
                    format!("shared · {viewers} watching"),
                    "shared".into(),
                    String::new(),
                ],
                1,
                false,
            ),
            Seat::Host => return None,
            Seat::Writer => {
                let core = "writable · your keys go to this session".to_string();
                let counts = format!(" · {typing}{}", watching.unwrap_or_default());
                (
                    vec![
                        format!("{core}{counts}"),
                        core,
                        "writable".into(),
                        "!".into(),
                    ],
                    1,
                    true,
                )
            }
        };
        Some(Self { rungs, core, warn })
    }

    fn unit(&self, rung: usize, theme: &Theme, mark: &str) -> Vec<StatusSegment> {
        let Rgb { r, g, b } = if self.warn {
            theme.status_error
        } else {
            theme.status_shared
        };
        let color = Color::Rgb { r, g, b };
        // A one-letter rung is glued to the mark, so the narrowest badge
        // still says what it is: `◉!` another client can type, `◉r` read-only.
        let words = match self.rungs[rung].as_str() {
            "" => " ".to_string(),
            w if w.chars().count() == 1 => format!("{w} "),
            w => format!(" {w} "),
        };
        [mark.to_string(), words]
            .into_iter()
            .map(|text| StatusSegment {
                group: BADGE,
                ..StatusSegment::styled(text, color, self.warn)
            })
            .collect()
    }
}

/// The sharing badge at the head of the right zone. It is never cut: its peer
/// counts go first, then the bar's other segments, then its words down to the
/// mark and one letter (`◉!` for a warning, `◉r` read-only), then the session
/// name. `mark` is `◉`, or `*` where colour cannot carry it.
pub fn append_sharing(
    bar: &mut StatusBar,
    sharing: Option<Sharing>,
    theme: &Theme,
    cols: u16,
    mark: &str,
    has_notice: bool,
) {
    let Some(badge) = sharing.and_then(Badge::of) else {
        return;
    };
    let width = StatusBar::segments_width;
    let cols = usize::from(cols);
    let fits = |bar: &StatusBar, unit: &[StatusSegment]| {
        let (lw, cw) = (width(&bar.left), width(&bar.center));
        lw + cw + width(&bar.right) + width(unit) + usize::from(lw > 0) + usize::from(cw > 0)
            <= cols
    };
    let put = |bar: &mut StatusBar, unit: Vec<StatusSegment>| {
        bar.right.splice(0..0, unit);
    };
    let full = badge.unit(0, theme, mark);
    if fits(bar, &full) {
        return put(bar, full);
    }
    let core = badge.unit(badge.core, theme, mark);
    loop {
        if fits(bar, &core) {
            return put(bar, core);
        }
        if !bar.right.is_empty() {
            pop_unit(&mut bar.right);
        } else if bar.left.len() > 1 {
            pop_unit(&mut bar.left);
        } else if !bar.center.is_empty() && !has_notice {
            bar.center.clear();
        } else {
            break;
        }
    }
    for rung in badge.core + 1..badge.rungs.len() {
        let unit = badge.unit(rung, theme, mark);
        if fits(bar, &unit) {
            return put(bar, unit);
        }
    }
    // Only the name is left: it gives up its tail, then itself.
    let unit = badge.unit(badge.rungs.len() - 1, theme, mark);
    // A gap after the name, and one after a centre notice too.
    let cw = width(&bar.center);
    let room = cols.saturating_sub(width(&unit) + 1 + cw + usize::from(cw > 0));
    if let Some(name) = bar.left.first_mut()
        && let Some(text) = shortened(&name.text, room)
    {
        name.text = text;
    } else {
        bar.left.clear();
    }
    put(bar, unit);
}

/// The status row without colour, for a client whose `NO_COLOR` is set.
pub fn monochrome(bar: &mut StatusBar) {
    bar.bg = None;
    for s in bar
        .left
        .iter_mut()
        .chain(&mut bar.center)
        .chain(&mut bar.right)
    {
        s.fg = None;
        s.bg = None;
    }
}

/// Put `segment` first on the right, and make the bar fit around it.
fn insert_at_head(bar: &mut StatusBar, segment: StatusSegment, cols: u16, has_notice: bool) {
    bar.right.insert(0, segment);
    let width = StatusBar::segments_width;
    let gaps = |bar: &StatusBar| {
        usize::from(width(&bar.left) > 0)
            + usize::from(width(&bar.center) > 0)
            + usize::from(width(&bar.right) > 0)
            - 1
    };
    while width(&bar.left) + width(&bar.center) + width(&bar.right) + gaps(bar) > usize::from(cols)
    {
        if bar.right.len() > 1 {
            pop_unit(&mut bar.right);
        } else if bar.left.len() > 1 {
            pop_unit(&mut bar.left);
        } else if has_notice {
            return;
        } else if !bar.center.is_empty() {
            bar.center.clear();
        } else {
            // Only the session name is left: it gives up its tail, not the count.
            let room = usize::from(cols).saturating_sub(width(&bar.right) + 1);
            if let Some(name) = bar.left.first_mut()
                && let Some(text) = shortened(&name.text, room)
            {
                name.text = text;
            } else {
                bar.left.clear();
            }
            return;
        }
    }
}

/// Drop the zone's last segment, and with it every other run its script printed.
fn pop_unit(zone: &mut Vec<StatusSegment>) {
    if let Some(last) = zone.pop()
        && last.group != 0
    {
        while zone.last().is_some_and(|s| s.group == last.group) {
            zone.pop();
        }
    }
}

/// Fit `seg` in `max` columns, ending in "…".
fn shortened(text: &str, max: usize) -> Option<String> {
    let mut kept = String::new();
    let mut used = 0;
    for (cell, w) in shux_ui::text_cells(text) {
        if used + usize::from(w) + 1 > max {
            break;
        }
        used += usize::from(w);
        kept.push_str(&cell);
    }
    let kept = kept.trim_end();
    (!kept.is_empty()).then(|| format!("{kept}…"))
}

/// Colour a status pill: inverted accent/warning/error background with dark text,
/// or bracketed bold plain text when `no_color` is active.
fn mode_pill(text: &str, bg: Rgb, theme: &Theme, no_color: bool) -> StatusSegment {
    if no_color {
        StatusSegment {
            text: format!("[{text}]"),
            fg: None,
            bg: None,
            bold: true,
            group: 0,
        }
    } else {
        StatusSegment {
            text: format!(" {text} "),
            fg: Some(Color::Rgb {
                r: theme.status_bg.r,
                g: theme.status_bg.g,
                b: theme.status_bg.b,
            }),
            bg: Some(Color::Rgb {
                r: bg.r,
                g: bg.g,
                b: bg.b,
            }),
            bold: true,
            group: 0,
        }
    }
}

fn sharing_reserved_width(bar: &StatusBar) -> usize {
    let w: usize = bar
        .right
        .iter()
        .filter(|s| s.group == BADGE)
        .map(|s| StatusBar::segments_width(std::slice::from_ref(s)))
        .sum();
    if w == 0 { 0 } else { w + 1 }
}

/// Show the inline kill-confirmation prompt in the centre zone, keeping the
/// right-side sharing badge intact and never truncating `[y/N]`.
pub fn apply_confirm_kill(
    bar: &mut StatusBar,
    program: Option<&str>,
    session_name: &str,
    ends_session: bool,
    theme: &Theme,
    cols: u16,
    no_color: bool,
) {
    let clean_prog = program
        .map(shux_core::model::sanitize_title)
        .filter(|s| !s.is_empty());
    let clean_sess = shux_core::model::sanitize_title(session_name);
    let room = usize::from(cols).saturating_sub(sharing_reserved_width(bar));

    let mut candidates = Vec::new();
    match (clean_prog.as_deref(), ends_session) {
        (Some(p), true) => {
            candidates.push(format!("Close '{p}' and end session '{clean_sess}'? [y/N]"));
            candidates.push(format!("Close '{p}' (ends session)? [y/N]"));
            // Wrapper overhead: 2 pad/brackets + "Close '' (ends session)? [y/N]" (30 cols).
            let name_budget = room.saturating_sub(32);
            if name_budget >= 2
                && let Some(short) = shortened(p, name_budget)
            {
                candidates.push(format!("Close '{short}' (ends session)? [y/N]"));
            }
            candidates.push(format!("Close '{p}'? [y/N]"));
        }
        (None, true) => {
            candidates.push(format!(
                "Close busy pane and end session '{clean_sess}'? [y/N]"
            ));
            candidates.push("Close pane (ends session)? [y/N]".to_string());
        }
        (Some(p), false) => {
            candidates.push(format!("Close pane running '{p}'? [y/N]"));
            candidates.push(format!("Close '{p}'? [y/N]"));
        }
        (None, false) => {
            candidates.push("Close busy pane? [y/N]".to_string());
            candidates.push("Close pane? [y/N]".to_string());
        }
    }
    if let Some(p) = clean_prog.as_deref() {
        // Wrapper overhead: 2 pad/brackets + "Close ''? [y/N]" (15 cols).
        let name_budget = room.saturating_sub(17);
        if name_budget >= 2
            && let Some(short) = shortened(p, name_budget)
        {
            candidates.push(format!("Close '{short}'? [y/N]"));
        }
    }
    candidates.push("Close? [y/N]".to_string());

    let chosen = candidates
        .into_iter()
        .map(|text| mode_pill(&text, theme.status_error, theme, no_color))
        .find(|seg| StatusBar::segments_width(std::slice::from_ref(seg)) <= room)
        .unwrap_or_else(|| mode_pill("Close? [y/N]", theme.status_error, theme, no_color));

    bar.center = vec![chosen];
    make_room_for_notice(bar, cols);
}

/// Say in the centre zone why a copy mode shows nothing, down to `q exit` in a
/// narrow window, beside the sharing badge.
pub fn apply_too_narrow(bar: &mut StatusBar, theme: &Theme, cols: u16, no_color: bool) {
    let room = usize::from(cols).saturating_sub(sharing_reserved_width(bar));
    let pill = [
        "too narrow for so much history: widen the pane, or press q",
        "too narrow: widen the pane, or press q",
        "too narrow  q exit",
        "q exit",
    ]
    .map(|text| mode_pill(text, theme.status_error, theme, no_color));
    let fits = |pill: &StatusSegment| StatusBar::segments_width(std::slice::from_ref(pill)) <= room;
    let last = pill[3].clone();
    bar.center = vec![pill.into_iter().find(fits).unwrap_or(last)];
    make_room_for_notice(bar, cols);
}

/// Show the armed-leader badge and compact live hints in the centre zone so
/// the left session name never shifts on every leader press, while keeping
/// any right-side sharing badge intact.
pub fn apply_leader_armed(
    bar: &mut StatusBar,
    key_label: &str,
    hints: Option<&str>,
    theme: &Theme,
    cols: u16,
    no_color: bool,
) {
    let left_w = StatusBar::segments_width(&bar.left);
    let left_reserved = left_w + usize::from(left_w > 0);
    let room = usize::from(cols)
        .saturating_sub(sharing_reserved_width(bar))
        .saturating_sub(left_reserved);
    let pill = mode_pill(
        &format!("LEADER {key_label}"),
        theme.status_accent,
        theme,
        no_color,
    );
    let pill_w = StatusBar::segments_width(std::slice::from_ref(&pill));
    let fg = Color::Rgb {
        r: theme.status_fg.r,
        g: theme.status_fg.g,
        b: theme.status_fg.b,
    };

    let mut segs = vec![pill];
    let mut candidates: Vec<String> = Vec::new();
    if let Some(raw) = hints.filter(|h| !h.is_empty()) {
        candidates.push(raw.to_string());
        let parts: Vec<&str> = raw.split(" · ").collect();
        if parts.len() > 2 && parts.last() == Some(&"esc cancel") {
            let actions = &parts[..parts.len() - 1];
            for keep in (1..actions.len()).rev() {
                let mut joined = actions[..keep].join(" · ");
                joined.push_str(" · esc cancel");
                candidates.push(joined);
            }
        }
    }
    candidates.push("? help · esc cancel".to_string());
    candidates.push("esc cancel".to_string());
    for hint in candidates {
        let hint_seg = StatusSegment::styled(format!(" {hint} "), fg, false);
        if pill_w + StatusBar::segments_width(std::slice::from_ref(&hint_seg)) <= room {
            segs.push(hint_seg);
            break;
        }
    }
    bar.center = segs;
    make_room_for_notice(bar, cols);
}

/// Prepend the lock-mode pill at column 0 of the left zone. Never dropped;
/// sheds words cleanly down to the unlock key on narrow widths and preserves
/// any right-side sharing badge. Returns the badge's width in columns so a
/// click on it can unlock.
pub fn apply_locked_badge(
    bar: &mut StatusBar,
    unlock_label: &str,
    theme: &Theme,
    cols: u16,
    no_color: bool,
) -> u16 {
    let cols_usize = usize::from(cols);
    let reserved = sharing_reserved_width(bar);
    let avail = cols_usize.saturating_sub(reserved);
    let rungs = [
        format!("LOCKED · {unlock_label} to unlock"),
        format!("LOCKED · {unlock_label} unlock"),
        format!("LOCKED · {unlock_label}"),
        format!("LOCK·{unlock_label}"),
        unlock_label.to_string(),
    ];
    let badge = rungs
        .into_iter()
        .map(|t| mode_pill(&t, theme.status_attention, theme, no_color))
        .find(|seg| StatusBar::segments_width(std::slice::from_ref(seg)) <= avail)
        .unwrap_or_else(|| {
            let max_text = avail.saturating_sub(2);
            let text = shortened(unlock_label, max_text)
                .unwrap_or_else(|| unlock_label.chars().take(avail.max(1)).collect());
            mode_pill(&text, theme.status_attention, theme, no_color)
        });

    let badge_w = StatusBar::segments_width(std::slice::from_ref(&badge));
    let mut badge = badge;
    badge.group = BADGE;
    bar.left.insert(0, badge);

    // Trim lower-priority segments so the badge and any sharing badge stay intact.
    let width = StatusBar::segments_width;
    let gaps = |b: &StatusBar| {
        (usize::from(width(&b.left) > 0)
            + usize::from(width(&b.center) > 0)
            + usize::from(width(&b.right) > 0))
        .saturating_sub(1)
    };
    while width(&bar.left) + width(&bar.center) + width(&bar.right) + gaps(bar) > cols_usize {
        if let Some(at) = bar.right.iter().rposition(|s| s.group != BADGE) {
            let removed = bar.right.remove(at);
            if removed.group != 0 {
                bar.right.retain(|s| s.group != removed.group);
            }
        } else if !bar.center.is_empty() {
            bar.center.clear();
        } else if bar.left.len() > 1 {
            pop_unit(&mut bar.left);
        } else {
            break;
        }
    }
    u16::try_from(badge_w).unwrap_or(u16::MAX)
}

/// Clear segments, innermost first, right zone before left, until a transient
/// notice in the centre fits whole: it is shown for a moment and says
/// something the user has to read, so it outranks both zones for that moment.
pub fn make_room_for_notice(bar: &mut StatusBar, cols: u16) {
    let width = StatusBar::segments_width;
    // StatusBar::render_row keeps a one-column gap beside each zone that has
    // something in it.
    let gaps =
        |bar: &StatusBar| usize::from(width(&bar.left) > 0) + usize::from(width(&bar.right) > 0);
    while width(&bar.left) + width(&bar.center) + width(&bar.right) + gaps(bar) > usize::from(cols)
    {
        // The sharing badge leads the right zone and stays: the notice is cut
        // before it is.
        if let Some(at) = bar.right.iter().position(|s| s.group != BADGE) {
            let first = bar.right.remove(at);
            if first.group != 0 {
                while bar.right.get(at).is_some_and(|s| s.group == first.group) {
                    bar.right.remove(at);
                }
            }
        } else if bar.left.is_empty() {
            return;
        } else {
            pop_unit(&mut bar.left);
        }
    }
}

#[cfg(test)]
mod tests {
    fn bar(left: &str, center: &str, right: &str) -> StatusBar {
        let mut b = StatusBar::new();
        for (zone, text) in [
            (&mut b.left, left),
            (&mut b.center, center),
            (&mut b.right, right),
        ] {
            if !text.is_empty() {
                zone.push(StatusSegment::plain(text));
            }
        }
        b
    }

    /// The upgrade badge sheds words to fit, is dropped whole rather than
    /// cut or squeezing anything out, and loses only its colour under
    /// NO_COLOR.
    #[test]
    fn the_upgrade_badge_sheds_words_then_goes() {
        let last = |b: &StatusBar| b.right.last().map(|s| s.text.clone());
        let at = |cols, pending| {
            let mut b = bar("session", "", "up 3m");
            append_upgrade(&mut b, Some("0.65.0"), pending, &Theme::DEFAULT, cols);
            b
        };
        assert_eq!(last(&at(80, true)).as_deref(), Some(" ↑ 0.65.0 at idle "));
        assert_eq!(last(&at(80, false)).as_deref(), Some(" ↑ 0.65.0 "));
        assert_eq!(last(&at(24, true)).as_deref(), Some(" ↑ 0.65.0 "));
        assert_eq!(last(&at(17, true)).as_deref(), Some(" ↑ "));
        let full = at(15, true);
        assert_eq!(
            last(&full).as_deref(),
            Some("up 3m"),
            "the badge pushed nothing out"
        );
        assert_eq!(full.left[0].text, "session");

        let mut none = bar("session", "", "up 3m");
        append_upgrade(&mut none, None, false, &Theme::DEFAULT, 80);
        assert_eq!(none.right.len(), 1, "no newer build, no badge");
        let mut same = bar("session", "", "up 3m");
        append_upgrade(&mut same, None, true, &Theme::DEFAULT, 80);
        assert_eq!(
            last(&same).as_deref(),
            Some(" ↑ at idle "),
            "pending, by a same-release build"
        );

        let mut plain = at(80, true);
        monochrome(&mut plain);
        let badge = plain.right.last().expect("badge");
        assert_eq!(
            (badge.text.as_str(), badge.fg),
            (" ↑ 0.65.0 at idle ", None)
        );
    }

    #[test]
    fn waiting_leads_the_right_zone_when_it_fits() {
        let mut b = bar("left", "", "right");
        append_waiting(&mut b, 2, 2, &Theme::DEFAULT, false, 40);
        assert_eq!(b.right[0].text, "◆ 2 waiting ");
        assert_eq!(b.right[1].text, "right");
    }

    #[test]
    fn panes_waiting_in_other_sessions_are_counted_and_said_apart() {
        for (here, everywhere, text) in [
            (1, 3, "◆ 3 waiting (1 here) "),
            (0, 2, "◆ 2 waiting elsewhere "),
            (2, 2, "◆ 2 waiting "),
            (2, 1, "◆ 2 waiting "),
        ] {
            let mut b = bar("left", "", "");
            append_waiting(&mut b, here, everywhere, &Theme::DEFAULT, false, 80);
            assert_eq!(b.right[0].text, text, "{here} here of {everywhere}");
        }
    }

    #[test]
    fn waiting_never_paints_over_a_segment_with_combining_marks() {
        let accented = format!("e{}", "\u{301}".repeat(10));
        let mut b = bar(&accented, "", "");
        append_waiting(&mut b, 1, 1, &Theme::DEFAULT, false, 20);
        let row = b.render_row(20);
        assert_eq!(row[0].display_text(), accented, "the segment's cell");
        let text: String = row.iter().map(|c| c.ch).collect();
        assert!(text.ends_with("◆ 1 waiting "), "{text}");
        assert_eq!(text.chars().nth(1), Some(' '), "{text}");
    }

    #[test]
    fn waiting_is_dropped_rather_than_overpaint_a_full_bar() {
        // left 4 + centre 6 + right 5 + two gaps = 17; the segment is 12.
        let full = bar("left", "centre", "right");
        for (cols, fits) in [(29, true), (28, false)] {
            let mut b = full.clone();
            append_waiting(&mut b, 1, 1, &Theme::DEFAULT, false, cols);
            assert_eq!(b.right.len() == 2, fits, "{cols} columns");
        }
        let mut none = full.clone();
        append_waiting(&mut none, 0, 0, &Theme::DEFAULT, false, 200);
        assert_eq!(none.right.len(), 1, "nothing waiting, no segment");
    }

    #[test]
    fn a_second_client_is_shown_and_a_lone_one_is_not() {
        let mut alone = bar("left", "", "right");
        append_watchers(&mut alone, 1, &Theme::DEFAULT, 80, false);
        assert_eq!(alone.right.len(), 1, "a lone client sees a watcher count");
        let mut watched = bar("left", "", "right");
        append_watchers(&mut watched, 3, &Theme::DEFAULT, 80, false);
        assert_eq!(watched.right[0].text, "◉ 3 attached ");
    }

    #[test]
    fn watcher_count_yields_only_when_a_notice_needs_its_space() {
        let notice = format!(" [{}] ", "x".repeat(59));
        for (cols, show_count) in [(80, false), (100, true)] {
            let mut b = bar(" ◆ project ", &notice, "up 42m");
            append_watchers(&mut b, 2, &Theme::DEFAULT, cols, true);
            make_room_for_notice(&mut b, cols);
            let text: String = b.render_row(cols).iter().map(|c| c.ch).collect();
            assert!(text.contains(&notice), "{text:?}");
            assert_eq!(text.contains("◉ 2 attached"), show_count, "{text:?}");
        }
    }

    #[test]
    fn shortening_keeps_a_visible_prefix_and_trims_its_padding() {
        assert_eq!(shortened(" ◆ demo ", 2), None);
        assert_eq!(shortened(" ◆ demo ", 4).as_deref(), Some(" ◆…"));
        assert_eq!(shortened("日本", 2), None);
    }

    #[test]
    fn a_full_bar_gives_way_to_the_watcher_count() {
        // A user's script segments fill the bar: 4 + 6 + 30 + two gaps = 42.
        let mut b = bar("left", "centre", &"x".repeat(30));
        append_watchers(&mut b, 2, &Theme::DEFAULT, 42, false);
        let text: String = b.render_row(42).iter().map(|c| c.ch).collect();
        assert!(
            text.contains("◉ 2 attached"),
            "being watched was hidden: {text:?}"
        );
        assert!(
            text.starts_with("left"),
            "the session name was cleared: {text:?}"
        );
    }

    #[test]
    fn a_long_session_name_on_a_narrow_bar_still_shows_the_count() {
        let mut b = bar(&"日本".repeat(14), "", "r");
        append_watchers(&mut b, 9, &Theme::DEFAULT, 30, false);
        let text: String = b.render_row(30).iter().map(|c| c.ch).collect();
        assert!(text.contains("◉ 9 attached"), "the count was cut: {text:?}");
        assert!(text.starts_with('日') && text.contains('…'), "{text:?}");
    }

    #[test]
    fn a_script_segment_gives_way_whole_not_word_by_word() {
        let mut b = bar("left", "centre", "");
        for (text, group) in [("up 3h ", 0), ("via ", 7), ("v1.97.1 ", 7)] {
            b.right.push(StatusSegment {
                group,
                ..StatusSegment::plain(text)
            });
        }
        // Room for the count and "up 3h", not for the script's two runs.
        append_watchers(&mut b, 2, &Theme::DEFAULT, 35, false);
        let text: String = b.render_row(35).iter().map(|c| c.ch).collect();
        assert!(
            text.contains("◉ 2 attached") && text.contains("up 3h"),
            "{text:?}"
        );
        assert!(
            !text.contains("via"),
            "half a script segment was left: {text:?}"
        );
    }

    use super::*;

    /// The focused pane's size label sheds words to fit, and is dropped whole
    /// rather than cut mid-word.
    #[test]
    fn the_viewing_segments_follow_a_width_ladder() {
        use shux_ui::viewport::SizeLabel;
        let pinned = SizeLabel {
            cols: 60,
            rows: 8,
            pinned: true,
        };
        let cropped = SizeLabel {
            cols: 118,
            rows: 37,
            pinned: false,
        };
        let right = |label: &SizeLabel, cols: u16| {
            let mut b = StatusBar::new();
            b.left.push(StatusSegment::plain("s "));
            append_viewing(&mut b, Some(label), &Theme::DEFAULT, cols);
            b.right.iter().map(|s| s.text.as_str()).collect::<String>()
        };
        for (label, cols, want) in [
            (&pinned, 40, "pinned 60×8 "),
            (&pinned, 12, "60×8 "),
            (&pinned, 4, ""),
            (&cropped, 40, "⤡ 118×37 "),
            (&cropped, 8, "⤡ "),
        ] {
            assert_eq!(right(label, cols), want, "{cols} cols");
        }
    }

    fn sharing(seat: Seat, writers: usize, viewers: usize) -> Sharing {
        Sharing {
            seat,
            writers,
            viewers,
            link: false,
        }
    }

    fn linked(s: Sharing) -> Sharing {
        Sharing { link: true, ..s }
    }

    /// The design's table, at full width: what each seat says, and whether
    /// it warns that another client's keys reach the session.
    #[test]
    fn each_seat_gets_its_badge() {
        let full = |s: Sharing| {
            let badge = Badge::of(s)?;
            Some((badge.rungs[0].clone(), badge.warn))
        };
        assert_eq!(full(sharing(Seat::Host, 0, 0)), None, "solo");
        for (s, words, warn) in [
            (sharing(Seat::Host, 0, 2), "shared · 2 watching", false),
            (
                linked(sharing(Seat::Host, 0, 0)),
                "shared · 0 watching",
                false,
            ),
            (
                linked(sharing(Seat::Host, 0, 1)),
                "shared · 1 watching",
                false,
            ),
            (
                linked(sharing(Seat::Host, 1, 0)),
                "shared · 1 can type",
                true,
            ),
            (
                linked(sharing(Seat::Viewer, 0, 0)),
                "viewing · read-only",
                false,
            ),
            (sharing(Seat::Host, 1, 0), "shared · 1 can type", true),
            (
                sharing(Seat::Host, 1, 2),
                "shared · 1 can type · 2 watching",
                true,
            ),
            (sharing(Seat::Viewer, 1, 0), "viewing · read-only", false),
            (sharing(Seat::Viewer, 0, 0), "viewing · read-only", false),
            (
                sharing(Seat::Writer, 1, 0),
                "writable · your keys go to this session · 1 can type",
                true,
            ),
            (
                sharing(Seat::Writer, 1, 3),
                "writable · your keys go to this session · 1 can type · 3 watching",
                true,
            ),
        ] {
            assert_eq!(full(s), Some((words.to_string(), warn)), "{s:?}");
        }
    }

    /// A bar as a live client builds it, with every kind of segment the badge
    /// competes with.
    fn busy_bar() -> StatusBar {
        let mut b = bar("◆ my-session ", " #1/2 shell ", " up 3h ");
        b.left.push(StatusSegment::plain("main "));
        let label = shux_ui::viewport::SizeLabel {
            cols: 60,
            rows: 8,
            pinned: true,
        };
        append_viewing(&mut b, Some(&label), &Theme::DEFAULT, 200);
        b
    }

    fn badged(s: Sharing, cols: u16, notice: bool) -> (String, String, StatusBar) {
        let mut b = busy_bar();
        if notice {
            b.center = vec![StatusSegment::plain(" [pane split] ")];
        }
        append_sharing(&mut b, Some(s), &Theme::DEFAULT, cols, "◉", notice);
        if notice {
            make_room_for_notice(&mut b, cols);
        }
        let badge: String = b
            .right
            .iter()
            .filter(|s| s.group == BADGE)
            .map(|s| s.text.as_str())
            .collect();
        let row: String = b.render_row(cols).iter().map(|c| c.ch).collect();
        (badge, row, b)
    }

    /// Down to two columns the badge is drawn whole: counts go first, then
    /// the other segments, then its words, then the session name; a warning
    /// ends on `!`, which survives monochrome.
    #[test]
    fn the_badge_is_never_cut_down_to_two_columns() {
        for s in [
            sharing(Seat::Host, 1, 2),
            sharing(Seat::Host, 0, 2),
            sharing(Seat::Viewer, 2, 0),
            sharing(Seat::Writer, 1, 1),
        ] {
            let rungs = Badge::of(s).unwrap().rungs;
            let mut last = 0;
            for cols in (2..=140u16).rev() {
                for notice in [false, true] {
                    let (badge, row, _) = badged(s, cols, notice);
                    assert!(
                        row.contains(badge.trim_end()),
                        "{s:?} at {cols}: {row:?} cut {badge:?}"
                    );
                    assert!(badge.starts_with('◉'), "{s:?} at {cols}: {badge:?}");
                    let rung = rungs
                        .iter()
                        .position(|w| {
                            badge.trim_end() == format!("◉ {w}").trim_end()
                                || badge.trim_end() == format!("◉{w}")
                        })
                        .unwrap_or_else(|| panic!("{s:?} at {cols}: {badge:?} is no rung"));
                    if !notice {
                        assert!(rung >= last, "{s:?} at {cols}: longer badge in less room");
                        last = rung;
                    }
                }
            }
            // Down to two columns the mark keeps a letter saying what it is:
            // `!` someone else can type, `r` read-only.
            let (badge, row, _) = badged(s, 2, false);
            let want = match (Badge::of(s).unwrap().warn, s.seat) {
                (true, _) => "◉!",
                (false, Seat::Viewer) => "◉r",
                (false, _) => "◉ ",
            };
            assert_eq!(row, want, "{s:?}: {badge:?}");
        }
        let mut b = busy_bar();
        let viewer = sharing(Seat::Viewer, 1, 0);
        append_sharing(&mut b, Some(viewer), &Theme::DEFAULT, 2, "*", false);
        let row: String = b.render_row(2).iter().map(|c| c.ch).collect();
        assert_eq!(row, "*r", "--plain");
    }

    /// Council of #191: a passing notice, the badge and the shortened session
    /// name all fit, with a gap either side of the notice: the name is not
    /// left one column too long for the row to hold the notice whole.
    #[test]
    fn a_notice_and_the_badge_fit_beside_a_shortened_name() {
        let notice = " [pane split] ";
        for cols in 20..70u16 {
            let mut b = bar(" ◆ a-very-long-session-name ", notice, " up 3h ");
            append_sharing(
                &mut b,
                Some(sharing(Seat::Viewer, 1, 0)),
                &Theme::DEFAULT,
                cols,
                "◉",
                true,
            );
            make_room_for_notice(&mut b, cols);
            let row: String = b.render_row(cols).iter().map(|c| c.ch).collect();
            let width = StatusBar::segments_width;
            let used = width(&b.left)
                + width(&b.center)
                + width(&b.right)
                + usize::from(width(&b.left) > 0)
                + usize::from(width(&b.right) > 0);
            assert!(
                used <= usize::from(cols),
                "{cols}: {used} columns of segments: {row:?}"
            );
            assert!(
                row.contains(notice.trim()),
                "{cols}: the notice was cut: {row:?}"
            );
            // Room for the shortest name (` ◆…`) beside both gaps: it is kept.
            if usize::from(cols) >= width(&b.center) + width(&b.right) + 2 + 3 {
                assert!(!b.left.is_empty(), "{cols}: the name went: {row:?}");
            }
        }
    }

    /// The counts give way before any other segment does.
    #[test]
    fn counts_go_before_other_segments() {
        let s = sharing(Seat::Host, 0, 2);
        let full = badged(s, 200, false);
        assert_eq!(full.0, "◉ shared · 2 watching ");
        let others = |b: &StatusBar| {
            let mut all: Vec<String> = b
                .left
                .iter()
                .chain(&b.center)
                .chain(&b.right)
                .filter(|s| s.group != BADGE)
                .map(|s| s.text.clone())
                .collect();
            all.sort();
            all
        };
        let width = StatusBar::segments_width;
        let need = |b: &StatusBar| width(&b.left) + width(&b.center) + width(&b.right) + 2;
        let tight = u16::try_from(need(&full.2) - 1).unwrap();
        let (badge, _, b) = badged(s, tight, false);
        assert_eq!(badge, "◉ shared ");
        assert_eq!(
            others(&b),
            others(&full.2),
            "a segment went before the count"
        );
    }

    /// The badge's own colours: amber for a host who is only watched, red and
    /// bold for a warning; monochrome strips every colour off the row.
    #[test]
    fn the_badge_takes_the_theme_and_monochrome_strips_it() {
        let rgb = |Rgb { r, g, b }: Rgb| Some(Color::Rgb { r, g, b });
        let (_, _, watched) = badged(sharing(Seat::Host, 0, 1), 120, false);
        assert!(
            watched
                .right
                .iter()
                .filter(|s| s.group == BADGE)
                .all(|s| s.fg == rgb(Theme::DEFAULT.status_shared) && !s.bold)
        );
        let (_, _, mut warned) = badged(sharing(Seat::Writer, 1, 0), 120, false);
        assert!(
            warned
                .right
                .iter()
                .filter(|s| s.group == BADGE)
                .all(|s| s.fg == rgb(Theme::DEFAULT.status_error) && s.bold)
        );
        warned.bg = Some(Color::Black);
        monochrome(&mut warned);
        assert!(warned.bg.is_none());
        assert!(
            warned
                .left
                .iter()
                .chain(&warned.center)
                .chain(&warned.right)
                .all(|s| s.fg.is_none() && s.bg.is_none())
        );
        let mut star = busy_bar();
        append_sharing(
            &mut star,
            Some(sharing(Seat::Viewer, 1, 0)),
            &Theme::DEFAULT,
            120,
            "*",
            false,
        );
        assert_eq!(star.right[0].text, "*");
    }

    #[test]
    fn prefix_display_canonical_forms() {
        assert_eq!(prefix_display("ctrl-space"), "^Sp");
        assert_eq!(prefix_display("ctrl-b"), "^B");
        assert_eq!(prefix_display("alt-w"), "M-W");
        assert_eq!(prefix_display("super-tab"), "Cmd-Tab");
        assert_eq!(prefix_display("f12"), "F12");
        assert_eq!(prefix_display("ctrl-alt-f12"), "^M-F12");
        assert_eq!(prefix_display("escape"), "Esc");
        // Unrecognized modifier falls through with the canonical form.
        assert_eq!(prefix_display("hyper-x"), "hyper-x");
    }

    #[test]
    fn leader_armed_keeps_session_stationary_and_preserves_sharing() {
        let mut b = bar(" ◆ work ", " #1/1 bash ", "up 4m");
        append_sharing(
            &mut b,
            Some(sharing(Seat::Host, 1, 0)),
            &Theme::DEFAULT,
            80,
            "◉",
            false,
        );
        apply_leader_armed(
            &mut b,
            "^Sp",
            Some("|/- split · x close · g lock · esc cancel"),
            &Theme::DEFAULT,
            80,
            false,
        );
        let row: String = b.render_row(80).iter().map(|c| c.ch).collect();
        assert!(row.starts_with(" ◆ work "), "left shifted: {row:?}");
        assert!(row.contains("LEADER ^Sp"), "{row:?}");
        assert!(row.contains("|/- split"), "lost real action hint: {row:?}");
        assert!(row.contains("◉"), "sharing badge lost: {row:?}");

        // Without sharing at 80 cols, progressive trimming keeps real actions instead
        // of jumping straight to `? help · esc cancel`.
        let mut b80 = bar(" ◆ demo ", " #1/1 bash ", "up 4m");
        apply_leader_armed(
            &mut b80,
            "^Sp",
            Some("|/- split · hjkl focus · x close · g lock · ? help · esc cancel"),
            &Theme::DEFAULT,
            80,
            false,
        );
        let row80: String = b80.render_row(80).iter().map(|c| c.ch).collect();
        assert!(row80.contains("|/- split"), "{row80:?}");
        assert!(row80.contains("g lock"), "{row80:?}");
        assert!(row80.contains("esc cancel"), "{row80:?}");
    }

    #[test]
    fn the_too_narrow_notice_keeps_q_in_every_window() {
        for (cols, says) in [
            (
                90,
                "too narrow for so much history: widen the pane, or press q",
            ),
            (59, "too narrow: widen the pane, or press q"),
            (39, "too narrow  q exit"),
            (12, "q exit"),
        ] {
            let mut b = bar(" ◆ work ", " #1/1 bash ", "up 4m");
            apply_too_narrow(&mut b, &Theme::DEFAULT, cols, false);
            let row: String = b.render_row(cols).iter().map(|c| c.ch).collect();
            assert!(row.contains(says), "{cols}: {row:?}");
        }
    }

    #[test]
    fn confirm_kill_names_program_session_end_and_never_truncates_yn() {
        let mut b = bar(" ◆ work ", " #1/1 nvim ", "up 4m");
        apply_confirm_kill(
            &mut b,
            Some("nvim"),
            "work",
            true,
            &Theme::DEFAULT,
            80,
            false,
        );
        let row: String = b.render_row(80).iter().map(|c| c.ch).collect();
        assert!(
            row.contains("Close 'nvim' and end session 'work'? [y/N]"),
            "{row:?}"
        );

        // Narrow 24-col bar keeps shortened program name and full [y/N].
        let mut narrow = bar(" ◆ work ", " #1/1 ", "up 4m");
        apply_confirm_kill(
            &mut narrow,
            Some("superlongprogram"),
            "work",
            false,
            &Theme::DEFAULT,
            24,
            false,
        );
        let row24: String = narrow.render_row(24).iter().map(|c| c.ch).collect();
        assert!(row24.contains("[y/N]"), "{row24:?}");
        assert!(
            row24.contains("super"),
            "preferred generic over shortened name: {row24:?}"
        );
    }

    #[test]
    fn locked_badge_survives_narrow_widths_and_long_keys_and_keeps_sharing() {
        for (cols, key) in [(120, "F12"), (50, "F12"), (24, "F12"), (14, "^M-F12")] {
            let mut b = bar(" ◆ work ", " #1/1 bash ", "up 4m");
            if cols >= 24 {
                append_sharing(
                    &mut b,
                    Some(sharing(Seat::Host, 1, 0)),
                    &Theme::DEFAULT,
                    cols,
                    "◉",
                    false,
                );
            }
            let width = apply_locked_badge(&mut b, key, &Theme::DEFAULT, cols, false);
            assert!(width > 0 && width <= cols, "cols={cols} width={width}");
            let row: String = b.render_row(cols).iter().map(|c| c.ch).collect();
            assert!(
                row.contains(key),
                "unlock key missing at {cols} cols: {row:?}"
            );
            if cols >= 24 {
                assert!(row.contains("LOCK"), "{row:?}");
                assert!(row.contains("◉"), "sharing lost at {cols} cols: {row:?}");
            }
        }
    }

    #[test]
    fn format_uptime_tiers() {
        assert_eq!(format_uptime(Duration::from_secs(8)), "up 8s");
        assert_eq!(format_uptime(Duration::from_secs(60)), "up 1m");
        assert_eq!(format_uptime(Duration::from_secs(60 * 42)), "up 42m");
        assert_eq!(
            format_uptime(Duration::from_secs(3600 * 2 + 60 * 17)),
            "up 2h17m"
        );
    }

    #[test]
    fn action_label_is_terse_or_silent() {
        use shux_rpc::attach::ActionKind::*;
        assert_eq!(action_feedback_label(KillPane), Some("pane closed"));
        assert_eq!(action_feedback_label(ToggleZoom), Some("zoom toggled"));
        assert_eq!(action_feedback_label(SplitVertical), Some("pane split"));
        assert_eq!(action_feedback_label(FocusLeft), None);
        assert_eq!(action_feedback_label(ResizeLeft), None);
    }

    // ── width-tier integration tests ───────────────────────────────
    //
    // These exercise `build` end-to-end against a synthetic
    // SessionGraphSnapshot at four canonical widths (60 / 80 / 120 /
    // 200 cols). Each tier has a guarantee about what does / doesn't
    // appear: narrow drops branch + pane count, the hint never gets
    // pushed off, etc. If any of these regress the OOTB design
    // contract breaks silently — the rasterizer would happily render
    // a half-built bar.

    use shux_core::graph::SessionGraph;

    fn fixture() -> (
        SessionGraphSnapshot,
        SessionId,
        WindowId,
        PaneId,
        SessionMeta,
    ) {
        let (graph, state) = SessionGraph::new();
        let sid = graph
            .create_session("project".into(), std::path::PathBuf::from("/tmp"))
            .unwrap();
        let snap = state.load();
        let wid = snap.sessions[&sid].windows[0];
        let pid = snap.windows[&wid].active_pane;
        let meta = SessionMeta {
            git_branch: Some("main".into()),
            over_ssh: false,
        };
        (snap.as_ref().clone(), sid, wid, pid, meta)
    }

    fn ctx<'a>(
        sid: SessionId,
        name: &'a str,
        wid: WindowId,
        pid: PaneId,
        meta: &'a SessionMeta,
        onb: &'a OnboardingState,
        cols: u16,
    ) -> StatusBarCtx<'a> {
        StatusBarCtx {
            session_id: sid,
            session_name: name,
            active_window_id: wid,
            active_pane_id: pid,
            session_meta: meta,
            onboarding: onb,
            daemon_uptime: Duration::from_secs(0),
            nerd_fonts: false,
            prefix_label: "^Sp",
            client_cols: cols,
            copy_mode_active: false,
            last_action: None,
            action_error: None,
        }
    }

    fn flat(segs: &[shux_ui::StatusSegment]) -> String {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn narrow_width_drops_branch_and_pane_count_keeps_hint() {
        let (snap, sid, wid, pid, meta) = fixture();
        let onb = OnboardingState::default();
        let bar = build(
            &snap,
            &Theme::DEFAULT,
            &ctx(sid, "project", wid, pid, &meta, &onb, 60),
        );
        let left = flat(&bar.left);
        let center = flat(&bar.center);
        let right = flat(&bar.right);
        assert!(left.contains("project"), "session must always show: {left}");
        assert!(!left.contains("main"), "branch hidden at 60 cols: {left}");
        assert!(
            !center.contains("pane"),
            "no pane count at 60 cols: {center}"
        );
        assert!(right.contains("help"), "hint always shows: {right}");
    }

    #[test]
    fn wide_width_shows_full_identity_and_hint() {
        let (snap, sid, wid, pid, meta) = fixture();
        let onb = OnboardingState::default();
        let bar = build(
            &snap,
            &Theme::DEFAULT,
            &ctx(sid, "project", wid, pid, &meta, &onb, 120),
        );
        let left = flat(&bar.left);
        let center = flat(&bar.center);
        let right = flat(&bar.right);
        assert!(left.contains("project"));
        assert!(left.contains("main"), "branch at 120 cols: {left}");
        assert!(
            center.contains("1 pane"),
            "pane count at 120 cols: {center}"
        );
        assert!(right.contains("help"));
        assert!(right.contains("detach"), "detach hint at 120 cols: {right}");
    }

    #[test]
    fn dismissed_hint_shows_uptime_at_wide_widths() {
        let (snap, sid, wid, pid, meta) = fixture();
        let onb = OnboardingState {
            prefix_discovered: true,
            welcome_toast_seen: true,
        };
        let mut c = ctx(sid, "project", wid, pid, &meta, &onb, 120);
        c.daemon_uptime = Duration::from_secs(60 * 17 + 3600 * 2);
        let bar = build(&snap, &Theme::DEFAULT, &c);
        let right = flat(&bar.right);
        assert!(!right.contains("help"), "hint must be gone post-dismissal");
        assert!(right.contains("up 2h17m"), "uptime shown: {right}");
    }

    #[test]
    fn dismissed_hint_narrow_width_shows_nothing_on_right() {
        let (snap, sid, wid, pid, meta) = fixture();
        let onb = OnboardingState {
            prefix_discovered: true,
            welcome_toast_seen: true,
        };
        let bar = build(
            &snap,
            &Theme::DEFAULT,
            &ctx(sid, "project", wid, pid, &meta, &onb, 80),
        );
        // 80 cols, post-dismissal: hint gone, uptime gated at >=120 →
        // right zone is empty (calm, intentional).
        assert!(flat(&bar.right).is_empty());
    }

    #[test]
    fn a_failed_action_replaces_the_centre_in_the_error_colour() {
        let (snap, sid, wid, pid, meta) = fixture();
        let onb = OnboardingState::default();
        let mut c = ctx(sid, "project", wid, pid, &meta, &onb, 120);
        c.last_action = Some(("pane split", Instant::now()));
        c.action_error = Some("split failed: No such file or directory ([shell].command `x`)");
        let bar = build(&snap, &Theme::DEFAULT, &c);
        assert_eq!(
            flat(&bar.center),
            " split failed: No such file or directory ([shell].command `x`) "
        );
        let e = Theme::DEFAULT.status_error;
        assert_eq!(
            bar.center[0].fg,
            Some(Color::Rgb {
                r: e.r,
                g: e.g,
                b: e.b
            })
        );
    }

    #[test]
    fn a_notice_that_fits_clears_nothing() {
        let notice = " [pane not keeping up] ";
        for (left, right) in [(" left ", ""), ("", " right ")] {
            let mut b = bar(left, notice, right);
            let cols = (left.len() + notice.len() + right.len() + 1) as u16;
            make_room_for_notice(&mut b, cols);
            assert_eq!(
                (b.left.len(), b.right.len()),
                (
                    usize::from(!left.is_empty()),
                    usize::from(!right.is_empty())
                ),
                "a bar that already fit lost a segment"
            );
        }
    }

    #[test]
    fn a_notice_that_does_not_fit_clears_the_right_zone_first() {
        let notice = " [pane not keeping up] ";
        let mut b = bar(" left ", notice, " right ");
        make_room_for_notice(&mut b, (6 + notice.len() + 2) as u16);
        assert!(b.right.is_empty() && !b.left.is_empty());
        let row: String = b
            .render_row((6 + notice.len() + 2) as u16)
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(row.contains(notice.trim()), "{row:?}");
    }
}
