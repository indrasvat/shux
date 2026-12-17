//! What a row says, in plain words: line 1 is what happened, line 2 who and
//! the one thing to do about it.

use serde::{Deserialize, Serialize};

/// One row as `attention.list` gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub key: String,
    pub group: Group,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    pub pane_id: String,
    pub window_id: String,
    pub session_id: String,
    pub session: String,
    pub window: String,
    pub window_index: usize,
    pub pane_index: usize,
    pub panes_in_window: usize,
    #[serde(default)]
    pub program: Option<String>,
    pub since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Need,
    Fail,
    Done,
}

/// Display text: controls and invisible characters removed, whitespace runs
/// kept as one space.
pub fn clean(s: &str) -> String {
    let spaced: String = s
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let safe = shux_program_status::display::sanitize_for_display(&spaced);
    safe.split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalised(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn some_clean(s: Option<&str>) -> Option<String> {
    s.map(clean).filter(|s| !s.is_empty())
}

/// The program's name as a person knows it.
pub fn app_name(row: &Row) -> String {
    match row.app.as_deref() {
        Some("claude-code" | "claude") => "Claude Code".into(),
        Some("codex") => "Codex".into(),
        Some("grok") => "Grok".into(),
        Some("agy") => "Antigravity".into(),
        Some(other) if !clean(other).is_empty() => clean(other),
        _ => program_name(row).unwrap_or_else(|| "The program".into()),
    }
}

/// The first word of the pane's program, without its directory.
fn program_name(row: &Row) -> Option<String> {
    let program = some_clean(row.program.as_deref())?;
    let first = program.split(' ').next()?;
    Some(first.rsplit('/').next().unwrap_or(first).to_string())
}

/// `SIGSEGV` for 11; `signal 99` for a number this system does not name.
fn signal_name(n: i32) -> String {
    nix::sys::signal::Signal::try_from(n)
        .map(|s| s.as_str().to_string())
        .unwrap_or_else(|_| format!("signal {n}"))
}

/// The signal a command's exit code says killed it: 128+n.
fn command_signal(row: &Row) -> Option<i32> {
    row.signal.or_else(|| {
        row.exit_code
            .filter(|c| (129..=128 + 64).contains(c))
            .map(|c| c - 128)
            .filter(|n| nix::sys::signal::Signal::try_from(*n).is_ok())
    })
}

/// Line 1 and line 2 of a row.
pub fn lines(row: &Row) -> (String, String) {
    let app = app_name(row);
    let window = clean(&row.window);
    let words = some_clean(row.text.as_deref()).map(|t| capitalised(&t));
    match (row.group, row.kind.as_deref()) {
        (Group::Need, kind) => {
            let (said, action) = match kind {
                Some("permission") => ("Wants permission to continue", "approve or deny"),
                Some("question") => ("Asked you a question", "answer it"),
                Some("auth") => ("Needs you to sign in", "sign in"),
                _ => ("Is waiting on you", "respond"),
            };
            (
                words.unwrap_or_else(|| said.into()),
                format!("{app} in {window} · {action}"),
            )
        }
        (Group::Fail, Some("command")) => {
            let what = some_clean(row.command.as_deref()).unwrap_or_else(|| "A command".into());
            let line1 = match command_signal(row) {
                Some(n) => format!("{what} was killed ({})", signal_name(n)),
                None => format!("{what} failed"),
            };
            let code = row
                .exit_code
                .map_or_else(|| "failed".into(), |c| format!("exit {c}"));
            (
                line1,
                format!("{code} · {window} · read the output, fix, re-run"),
            )
        }
        (Group::Fail, Some("agent")) => (
            words.unwrap_or_else(|| format!("{app} stopped with an error")),
            format!("{app} in {window} · read the error"),
        ),
        (Group::Fail, _) => {
            let what = some_clean(row.program.as_deref()).unwrap_or_else(|| "The program".into());
            let line1 = match (row.signal, row.exit_code) {
                (Some(n), _) => format!("{what} was killed ({})", signal_name(n)),
                (None, Some(c)) => format!("{what} exited {c}"),
                (None, None) => format!("{what} stopped"),
            };
            (
                line1,
                format!("{window} · read why it stopped, then restart it"),
            )
        }
        (Group::Done, _) => (
            words.unwrap_or_else(|| format!("{app} finished")),
            format!("{app} in {window} · review the result"),
        ),
    }
}

/// `<daemon> › <session>:<window>`, plus `.<n>` when the window has more than
/// one pane.
pub fn location(label: &str, row: &Row) -> String {
    let mut s = format!(
        "{} › {}:{}",
        clean(label),
        clean(&row.session),
        clean(&row.window)
    );
    if row.panes_in_window > 1 {
        s.push_str(&format!(".{}", row.pane_index));
    }
    s
}

/// The footer while a jump is under way.
pub fn going(label: &str, row: &Row) -> String {
    format!("Esc stays here · going to {}", location(label, row))
}

/// `12s`, `4m`, `2h`, `3d`.
pub fn age(since_ms: u64, now_ms: u64) -> String {
    let s = now_ms.saturating_sub(since_ms) / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn row(group: Group, kind: Option<&str>) -> Row {
        Row {
            key: "k".into(),
            group,
            kind: kind.map(str::to_string),
            app: None,
            text: None,
            command: None,
            exit_code: None,
            signal: None,
            pane_id: "p".into(),
            window_id: "w".into(),
            session_id: "s".into(),
            session: "api".into(),
            window: "agent".into(),
            window_index: 1,
            pane_index: 1,
            panes_in_window: 1,
            program: None,
            since: 0,
        }
    }

    #[test]
    fn every_row_says_what_happened_and_the_one_thing_to_do() {
        let mut need = row(Group::Need, Some("permission"));
        need.app = Some("claude-code".into());
        need.text = Some("approve Bash: make release".into());
        assert_eq!(
            lines(&need),
            (
                "Approve Bash: make release".into(),
                "Claude Code in agent · approve or deny".into()
            )
        );
        need.text = None;
        need.kind = Some("question".into());
        need.app = Some("codex".into());
        assert_eq!(
            lines(&need),
            (
                "Asked you a question".into(),
                "Codex in agent · answer it".into()
            )
        );

        let mut cmd = row(Group::Fail, Some("command"));
        cmd.command = Some("make test".into());
        cmd.exit_code = Some(2);
        cmd.window = "tests".into();
        assert_eq!(
            lines(&cmd),
            (
                "make test failed".into(),
                "exit 2 · tests · read the output, fix, re-run".into()
            )
        );
        cmd.exit_code = Some(139);
        assert_eq!(lines(&cmd).0, "make test was killed (SIGSEGV)");
        cmd.command = None;
        cmd.exit_code = Some(1);
        assert_eq!(lines(&cmd).0, "A command failed");

        let mut program = row(Group::Fail, Some("program"));
        program.program = Some("python3 serve.py".into());
        program.exit_code = Some(1);
        program.window = "server".into();
        assert_eq!(
            lines(&program),
            (
                "python3 serve.py exited 1".into(),
                "server · read why it stopped, then restart it".into()
            )
        );
        program.signal = Some(11);
        assert_eq!(lines(&program).0, "python3 serve.py was killed (SIGSEGV)");

        let mut done = row(Group::Done, None);
        done.app = Some("agy".into());
        assert_eq!(
            lines(&done),
            (
                "Antigravity finished".into(),
                "Antigravity in agent · review the result".into()
            )
        );
    }

    #[test]
    fn program_authored_text_reaches_the_screen_without_controls() {
        let mut need = row(Group::Need, None);
        need.text =
            Some("rm -rf /\x1b[2J\x07 now\u{202e}?\u{E0041}\u{200B}\u{FEFF}\u{3164}\n\tok".into());
        need.window = "a\x1b]0;x\x07b".into();
        let (one, two) = lines(&need);
        assert!(two.chars().all(|c| !c.is_control()), "{two:?}");
        assert_eq!(one, "Rm -rf /[2J now? ok");
    }

    #[test]
    fn a_window_with_several_panes_names_which() {
        let mut r = row(Group::Done, None);
        assert_eq!(location("hub", &r), "hub › api:agent");
        r.panes_in_window = 3;
        r.pane_index = 2;
        assert_eq!(location("hub", &r), "hub › api:agent.2");
    }

    #[test]
    fn same_named_windows_in_two_sessions_read_apart() {
        let api = row(Group::Need, None);
        let mut web = row(Group::Need, None);
        web.session = "web".into();
        assert_ne!(location("hub", &api), location("hub", &web));
        assert_eq!(location("hub", &web), "hub › web:agent");
    }

    #[test]
    fn ages_read_at_a_glance() {
        assert_eq!(age(0, 12_000), "12s");
        assert_eq!(age(0, 4 * 60_000 + 5), "4m");
        assert_eq!(age(0, 2 * 3_600_000), "2h");
        assert_eq!(age(0, 3 * 86_400_000), "3d");
        assert_eq!(age(5_000, 0), "0s");
    }
}
