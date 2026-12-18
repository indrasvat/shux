//! What `daemon.overview` answers: one daemon's sessions, windows and panes,
//! with what each pane runs and uses. The daemon writes it; the attention
//! screen's everything view reads it. Times are Unix milliseconds.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Overview {
    pub instance: String,
    pub label: String,
    pub version: String,
    pub pid: u32,
    pub started_at_ms: u64,
    pub now_ms: u64,
    /// Its sessions come back after a stop (`[restore] workspace`).
    pub restores: bool,
    pub shares: Shares,
    pub sessions: Vec<Session>,
    /// `lens run` sessions: never in the tree, but a stop ends them too.
    #[serde(default)]
    pub scratch: Vec<Session>,
    /// Read through the calls of a build without `daemon.overview`: each
    /// method it serves, with the params it takes.
    #[serde(skip)]
    pub legacy: Option<Caps>,
}

pub type Caps = std::collections::BTreeMap<String, Vec<String>>;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Shares {
    pub tunnel: String,
    pub links: Vec<Link>,
}

/// A live share link, by the session it shows; never its id or URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub session_id: String,
    pub expires_in_ms: u64,
    /// Guests watching now.
    pub viewers: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub version: u64,
    pub name: String,
    pub created_at_ms: u64,
    pub clients: Vec<Client>,
    pub windows: Vec<Window>,
    #[serde(default)]
    pub scratch: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Client {
    pub id: String,
    pub cols: u16,
    pub rows: u16,
    pub read_only: bool,
    /// A guest watching through a share link.
    pub share: bool,
    pub attached_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub id: String,
    pub version: u64,
    pub index: usize,
    pub name: String,
    pub active: bool,
    pub panes: Vec<Pane>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: String,
    pub version: u64,
    pub index: usize,
    pub active: bool,
    pub cols: u16,
    pub rows: u16,
    /// The pane's own program, as started; empty for the default shell.
    pub program: String,
    /// The foreground job's command line, when it is not the pane's shell
    /// and can be read.
    pub foreground: Option<String>,
    /// A process group other than the pane's own program holds its terminal,
    /// its command line read or not; `None` when that cannot be told.
    #[serde(default)]
    pub foreground_job: Option<bool>,
    pub cwd: String,
    /// A command the shell reported (OSC 133) has started and not ended.
    pub running: bool,
    /// Since the pane's screen last changed: quiet, which is not idle.
    pub quiet_ms: u64,
    pub last_command: Option<LastCommand>,
    pub exited: Option<Exited>,
    pub agent: Option<Agent>,
    /// The agent a daemon restart would bring back in this pane.
    pub resumes: Option<String>,
    pub recording: bool,
    /// Percent of one core since the previous overview, summed over the
    /// pane's shell and foreground job (so it can pass 100); `None` on the
    /// first read.
    pub cpu_pct: Option<f64>,
    pub rss_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastCommand {
    pub text: Option<String>,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exited {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Agent {
    pub app: Option<String>,
    /// `working`, `blocked`, `done`, `error` or `idle`.
    pub state: String,
}

impl Pane {
    /// An agent runs here, or a restart would bring one back.
    pub fn has_agent(&self) -> bool {
        self.agent.as_ref().is_some_and(|a| a.app.is_some()) || self.resumes.is_some()
    }

    /// Something runs here beyond a shell waiting at its prompt.
    pub fn busy(&self) -> bool {
        self.exited.is_none() && (self.runs_command() || self.has_agent())
    }

    /// A command runs: one typed into the shell, a foreground job, or the
    /// pane's own program when that is not an interactive shell.
    pub fn runs_command(&self) -> bool {
        self.exited.is_none()
            && (self.running
                || self.foreground.is_some()
                || self.foreground_job == Some(true)
                || !is_shell(&self.program))
    }

    /// What must not change between a confirmation and its act.
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{:?}|{}|{}|{}|{}",
            self.version,
            self.program,
            self.foreground.as_deref().unwrap_or(""),
            self.foreground_job,
            self.running,
            self.recording,
            self.has_agent(),
            self.exited.is_some(),
        )
    }
}

/// An interactive shell: empty (the default shell), or a shell given only
/// options known to start one; anything else may run a command.
pub(crate) fn is_shell(program: &str) -> bool {
    const SHELLS: &[&str] = &["bash", "zsh", "fish", "sh", "dash", "ksh", "tcsh", "nu"];
    const FLAGS: &[&str] = &[
        "--login",
        "--interactive",
        "--norc",
        "--noprofile",
        "--noediting",
        "--no-rcs",
        "--no-config",
        "--private",
    ];
    // Options whose value is the next word, or follows `=`.
    const TAKES_VALUE: &[&str] = &["--rcfile", "--init-file", "-o", "+o", "-O", "+O"];
    let words: Vec<&str> = program.split_whitespace().collect();
    let Some((first, args)) = words.split_first() else {
        return true;
    };
    let name = first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .trim_start_matches('-');
    if !SHELLS.contains(&name) {
        return false;
    }
    let mut args = args.iter();
    while let Some(w) = args.next() {
        let known = FLAGS.contains(w)
            || (TAKES_VALUE.contains(w) && args.next().is_some())
            || w.split_once('=')
                .is_some_and(|(k, _)| k.starts_with("--") && TAKES_VALUE.contains(&k))
            || w.strip_prefix('-')
                .is_some_and(|s| !s.is_empty() && s.chars().all(|c| matches!(c, 'i' | 'l')));
        if !known {
            return false;
        }
    }
    true
}

impl Overview {
    /// Some live pane has no CPU reading yet.
    pub fn unsampled(&self) -> bool {
        self.sessions
            .iter()
            .flat_map(Session::panes)
            .any(|p| p.exited.is_none() && p.cpu_pct.is_none())
    }
}

impl Session {
    pub fn panes(&self) -> impl Iterator<Item = &Pane> {
        self.windows.iter().flat_map(|w| w.panes.iter())
    }

    /// The least quiet pane's quiet time.
    pub fn quiet_ms(&self) -> u64 {
        self.panes().map(|p| p.quiet_ms).min().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_given_an_option_it_may_run_a_command_by_is_not_at_a_prompt() {
        for program in [
            "",
            "-zsh",
            "bash -l",
            "/bin/zsh -l -i",
            "bash --rcfile /tmp/rc -i",
        ] {
            assert!(is_shell(program), "{program}");
        }
        for program in [
            "fish --command=make",
            "fish --init-command=make",
            "bash --wordexp",
            "bash -x deploy.sh",
            "zsh -c make",
        ] {
            assert!(!is_shell(program), "{program}");
        }
    }

    #[test]
    fn starting_a_recording_a_command_or_an_exec_changes_the_fingerprint() {
        let pane: Pane = serde_json::from_value(serde_json::json!({
            "id": "p", "version": 1, "index": 1, "active": true, "cols": 80,
            "rows": 24, "program": "", "foreground": null, "foreground_job": false,
            "cwd": "/", "running": false, "quiet_ms": 0, "last_command": null,
            "exited": null, "agent": null, "resumes": null, "recording": false,
            "cpu_pct": null, "rss_bytes": 0
        }))
        .expect("a pane");
        let before = pane.fingerprint();
        for change in [
            Pane {
                recording: true,
                ..pane.clone()
            },
            Pane {
                running: true,
                ..pane.clone()
            },
            Pane {
                foreground_job: Some(true),
                ..pane.clone()
            },
            // `exec make` keeps the pid, group and version.
            Pane {
                program: "make".into(),
                ..pane.clone()
            },
        ] {
            assert_ne!(change.fingerprint(), before, "{change:?}");
        }
    }
}
