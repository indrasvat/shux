//! OSC 7577 Program Resume, the daemon's side: each pane's token, the reports
//! it accepts, and the record a restart resumes from.

/// The variable a program finds its terminal's token in.
pub const TOKEN_VAR: &str = "OSC7577_TOKEN";

/// One pane incarnation's secret. Never logged, serialized or returned: its
/// `Debug` prints nothing of it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(..)")
    }
}

impl Token {
    /// 32 characters of base64url from the OS's CSPRNG: 192 bits.
    pub(crate) fn mint() -> std::io::Result<Self> {
        use base64::Engine as _;
        let mut bytes = [0u8; 24];
        getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
        Ok(Self(
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes),
        ))
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub(crate) fn env(&self) -> (String, String) {
        (TOKEN_VAR.to_owned(), self.0.clone())
    }
}

/// What is wrong with one `[resume.trust.<name>]` table, for `config validate`.
/// At run time a rule with a mistake is left out whole, so nothing resumes
/// under a rule the user meant to narrow.
pub(crate) fn trust_mistakes<'a>(
    name: &str,
    dirs: &[String],
    flags: impl Iterator<Item = &'a String>,
) -> Vec<String> {
    let Some(rule) = shux_program_resume::builtin(name) else {
        return vec![format!(
            "no built-in rule named {name:?}; the rules are {}",
            shux_program_resume::BUILTIN.join(", ")
        )];
    };
    let mut mistakes: Vec<String> = flags
        .filter(|flag| !rule.flags.iter().any(|f| f.names.contains(&flag.as_str())))
        .map(|flag| format!("the {name} rule has no flag {flag:?}"))
        .collect();
    mistakes.extend(
        dirs.iter()
            .filter(|d| !(d.starts_with('/') || d.starts_with("~/") || *d == "~"))
            .map(|d| format!("dir {d:?} must be absolute or start with ~/")),
    );
    mistakes
}

/// One pane incarnation's resume state.
#[derive(Debug)]
pub(crate) struct PaneResume {
    token: Token,
    /// The pane's first process.
    leader: u32,
    /// The last accepted report's time, per owner (pid and start time).
    last_time: std::collections::HashMap<(u32, u64), u64>,
    /// Digests of reports seen inside the time window: one sent again
    /// unchanged is a replay, and would otherwise undo a later clear.
    seen: std::collections::VecDeque<([u8; 32], u64)>,
    /// The pane's one record: the last accepted report wins.
    record: Option<PResume>,
    /// A program in this pane has reported since it started: what it said
    /// stands, and shux never adopts in its place.
    decided: bool,
}

/// What a batch of reports did to a pane's record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Set(PResume),
    Cleared,
}

use shux_core::persist::{PResume, PathRepr, ProcessId};

impl PaneResume {
    pub(crate) fn new(token: Token, leader: u32) -> Self {
        Self {
            token,
            leader,
            last_time: Default::default(),
            seen: Default::default(),
            record: None,
            decided: false,
        }
    }

    /// Applies one report body, as received, at `now`. `Some` when the
    /// pane's record changed.
    pub(crate) fn on_report(&mut self, raw: &[u8], now: u64, accept_root: bool) -> Option<Change> {
        use shux_program_resume::{Action, Outcome};
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if euid == 0 && !accept_root {
            return None;
        }
        let digest: [u8; 32] = {
            use sha2::{Digest, Sha256};
            Sha256::digest(raw).into()
        };
        // A report verifies while its time is within the window of the clock,
        // so a digest kept twice that long outlives any copy that could still
        // verify, however far ahead its time was.
        let window = 2 * shux_program_resume::wire::TIME_WINDOW_SECS;
        self.seen.retain(|(_, at)| at.abs_diff(now) <= window);
        let outcome = shux_program_resume::decode(raw, self.token.as_bytes(), now);
        // Only a set is refused when sent again: a clear or a reject can only
        // remove a record, and a program may clear twice in one second.
        if let Outcome::Accept(shux_program_resume::Report {
            action: Action::Set { .. },
            ..
        }) = &outcome
        {
            if self.seen.iter().any(|(d, _)| *d == digest) {
                return None;
            }
            self.seen.push_back((digest, now));
        }
        match outcome {
            Outcome::Ignore(_) | Outcome::Reject { pid: None, .. } => None,
            Outcome::Reject { pid: Some(pid), .. } => self.drop_owner(pid),
            Outcome::Accept(report) => {
                let pid = report.pid;
                // The pid is a claim: it must be a live process of this user
                // in this pane.
                let Some(info) = crate::procinfo::info(pid) else {
                    return self.drop_owner(pid);
                };
                if info.uid != euid || !self.in_pane(pid) {
                    return self.drop_owner(pid);
                }
                let key = (pid, info.start);
                if self.last_time.get(&key).is_some_and(|&t| report.time < t) {
                    return None;
                }
                self.last_time.insert(key, report.time);
                self.decided = true;
                match report.action {
                    Action::Clear => self.drop_owner(pid),
                    Action::Set { argv, cwd } => {
                        let record = PResume {
                            owner: ProcessId {
                                pid: pid as i32,
                                start_token: info.start,
                                boot: crate::workspace::boot_id().unwrap_or_default(),
                            },
                            uid: info.uid,
                            reported: argv,
                            cwd: cwd.map(|c| PathRepr::from_path(std::path::Path::new(&c))),
                            owner_cwd: crate::pane_cwd::sample(pid, info.start)
                                .map(|c| PathRepr::from_path(&c)),
                            launch: crate::procinfo::argv(pid).and_then(|argv| {
                                argv.into_iter().map(|a| a.into_string().ok()).collect()
                            }),
                            first_process: pid == self.leader,
                            under_leader: info.ppid == self.leader && runs_a_shell(self.leader),
                            reported_at: report.time,
                        };
                        if self.record.as_ref() == Some(&record) {
                            return None;
                        }
                        self.record = Some(record.clone());
                        Some(Change::Set(record))
                    }
                }
            }
        }
    }

    /// The record is gone if its owner has exited.
    pub(crate) fn owner_exited(&mut self) -> Option<Change> {
        let owner = &self.record.as_ref()?.owner;
        let pid = u32::try_from(owner.pid).ok()?;
        let alive = crate::procinfo::info(pid).is_some_and(|i| i.start == owner.start_token);
        if alive { None } else { self.drop_owner(pid) }
    }

    pub(crate) fn record(&self) -> Option<&PResume> {
        self.record.as_ref()
    }

    /// The record of a program shux itself just resumed as `command`, now
    /// running as `pid`: until it reports again (Codex reports only at its
    /// first message), a second restart brings it back the same way. `started`:
    /// shux spawned `command` as `pid` itself, so that is its launch, whatever
    /// the process calls itself yet.
    pub(crate) fn adopt(
        &mut self,
        pid: u32,
        command: &[String],
        now: u64,
        started: bool,
    ) -> Option<PResume> {
        let info = crate::procinfo::info(pid)?;
        let record = PResume {
            owner: ProcessId {
                pid: i32::try_from(pid).ok()?,
                start_token: info.start,
                boot: crate::workspace::boot_id().unwrap_or_default(),
            },
            uid: info.uid,
            reported: command.get(..3)?.to_vec(),
            cwd: None,
            owner_cwd: crate::pane_cwd::sample(pid, info.start).map(|c| PathRepr::from_path(&c)),
            launch: if started {
                Some(command.to_vec())
            } else {
                crate::procinfo::argv(pid)
                    .and_then(|argv| argv.into_iter().map(|a| a.into_string().ok()).collect())
            },
            first_process: pid == self.leader,
            under_leader: info.ppid == self.leader && runs_a_shell(self.leader),
            reported_at: now,
        };
        // A report that arrived since is the program's own word: it wins.
        if self.decided || self.record.is_some() {
            return None;
        }
        self.record = Some(record.clone());
        Some(record)
    }

    fn drop_owner(&mut self, pid: u32) -> Option<Change> {
        let owner = self.record.as_ref()?.owner.pid;
        if owner != pid as i32 {
            return None;
        }
        self.record = None;
        Some(Change::Cleared)
    }

    /// `pid` is the pane's first process or one of its descendants.
    fn in_pane(&self, pid: u32) -> bool {
        let mut at = pid;
        for _ in 0..64 {
            if at == self.leader {
                return true;
            }
            match crate::procinfo::info(at) {
                Some(info) if info.ppid > 1 => at = info.ppid,
                _ => return false,
            }
        }
        false
    }
}

/// `pid` runs an interactive shell, by its argv: an agent under anything else
/// (a sandbox, `nix develop`, a shell running a script) would come back
/// without it.
fn runs_a_shell(pid: u32) -> bool {
    crate::procinfo::argv(pid)
        .and_then(|argv| {
            argv.into_iter()
                .map(|a| a.into_string().ok())
                .collect::<Option<Vec<_>>>()
        })
        .is_some_and(|argv| crate::run_framing::interactive_shell(&argv))
}

/// Applies the reports one read of `pane` carried, and saves what changed.
pub(crate) fn on_reports(
    state: &mut crate::pane_io::PaneIoState,
    pane: shux_core::model::PaneId,
    reports: Vec<Vec<u8>>,
) {
    let accept_root = crate::pane_spawn::daemon_resume_policy().0.allow_root;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let Some(resume) = state.resume.get_mut(&pane) else {
        return;
    };
    let mut changed = None;
    for raw in reports {
        if let Some(change) = resume.on_report(&raw, now, accept_root) {
            changed = Some(change);
        }
    }
    match changed {
        Some(Change::Set(record)) => save(&state.persist, pane, Some(record)),
        Some(Change::Cleared) => save(&state.persist, pane, None),
        None => {}
    }
}

/// Records `pane`'s record and saves at once: a crash inside the save
/// debounce must not bring back a conversation the program just replaced or
/// cleared. Flushes are answered in order, so the last change is what stays.
pub(crate) fn save(
    persist: &crate::workspace::Persist,
    pane: shux_core::model::PaneId,
    record: Option<PResume>,
) {
    persist.set_resume(pane, record);
    let persist = persist.clone();
    tokio::spawn(async move {
        if let Err(e) = persist.flush().await {
            tracing::warn!(%pane, "resume: the record was not saved: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_795_543_200;

    fn body(seq: &str) -> Vec<u8> {
        let inner = seq.strip_prefix("\x1b]7577;").expect("OSC 7577");
        inner
            .strip_suffix("\x1b\\")
            .expect("ST")
            .as_bytes()
            .to_vec()
    }

    fn pane() -> (PaneResume, u32) {
        let me = std::process::id();
        (PaneResume::new(Token::mint().expect("mint"), me), me)
    }

    fn set(p: &PaneResume, pid: u32, time: u64, id: &str) -> Vec<u8> {
        body(&shux_program_resume::encode(
            pid,
            time,
            &["claude", "--resume", id],
            p.token.as_bytes(),
        ))
    }

    fn clear(p: &PaneResume, pid: u32, time: u64) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let b = format!("pid={pid}:time={time}:clear=1");
        let mut h = Sha256::new();
        h.update(b.as_bytes());
        h.update(b":");
        h.update(p.token.as_bytes());
        let mac: String = h.finalize().iter().map(|x| format!("{x:02x}")).collect();
        format!("{b}:mac={mac}").into_bytes()
    }

    #[test]
    fn an_accepted_report_records_the_owner_as_the_os_sees_it() {
        let (mut p, me) = pane();
        let Some(Change::Set(rec)) = p.on_report(&set(&p, me, NOW, "a"), NOW, false) else {
            panic!("not accepted");
        };
        assert_eq!(rec.reported, ["claude", "--resume", "a"]);
        assert_eq!(rec.owner.pid, me as i32);
        assert_eq!(
            Some(rec.owner.start_token),
            crate::lens_scratch::process_start_token(me)
        );
        assert!(rec.first_process);
        let launch = rec.launch.expect("launch argv readable");
        assert_eq!(
            std::path::Path::new(&launch[0]).file_name(),
            std::env::current_exe().unwrap().file_name()
        );
    }

    #[test]
    fn replays_older_reports_and_forgeries_never_undo_a_clear() {
        let (mut p, me) = pane();
        let first = set(&p, me, NOW, "a");
        assert!(p.on_report(&first, NOW, false).is_some());
        assert_eq!(
            p.on_report(&clear(&p, me, NOW), NOW, false),
            Some(Change::Cleared)
        );
        // The same report again, inside the window and at the same second.
        assert_eq!(p.on_report(&first, NOW, false), None);
        // An older one, freshly signed.
        assert_eq!(p.on_report(&set(&p, me, NOW - 5, "old"), NOW, false), None);
        // A wrong token: ignored, whatever it says.
        let other = PaneResume::new(Token::mint().unwrap(), me);
        assert_eq!(p.on_report(&set(&other, me, NOW, "evil"), NOW, false), None);
        assert!(p.record().is_none());
        // A newer one is accepted.
        assert!(matches!(
            p.on_report(&set(&p, me, NOW + 1, "b"), NOW + 1, false),
            Some(Change::Set(_))
        ));
    }

    #[test]
    fn a_programs_second_clear_in_the_same_second_is_honoured() {
        let (mut p, me) = pane();
        assert!(p.on_report(&set(&p, me, NOW, "a"), NOW, false).is_some());
        assert_eq!(
            p.on_report(&clear(&p, me, NOW), NOW, false),
            Some(Change::Cleared)
        );
        assert!(p.on_report(&set(&p, me, NOW, "b"), NOW, false).is_some());
        assert_eq!(
            p.on_report(&clear(&p, me, NOW), NOW, false),
            Some(Change::Cleared)
        );
        assert!(p.record().is_none());
    }

    #[test]
    fn a_future_dated_replay_after_the_receipt_window_never_undoes_a_clear() {
        let (mut p, me) = pane();
        let first = set(&p, me, NOW + 40, "a");
        assert!(p.on_report(&first, NOW, false).is_some());
        assert_eq!(
            p.on_report(&clear(&p, me, NOW + 40), NOW, false),
            Some(Change::Cleared)
        );
        assert_eq!(p.on_report(&first, NOW + 61, false), None);
        assert!(p.record().is_none());
    }

    #[test]
    fn only_a_shell_at_its_prompt_counts_as_one() {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(crate::run_framing::interactive_shell(&v(&["-bash"])));
        assert!(crate::run_framing::interactive_shell(&v(&[
            "/bin/zsh", "-l", "-i"
        ])));
        assert!(crate::run_framing::interactive_shell(&v(&[
            "bash",
            "--noprofile",
            "--rcfile",
            "/x/rc",
            "-i"
        ])));
        assert!(crate::run_framing::interactive_shell(&v(&[
            "zsh", "-o", "vi", "-i"
        ])));
        assert!(
            !crate::run_framing::interactive_shell(&v(&["bash", "run.sh"])),
            "a script"
        );
        assert!(!crate::run_framing::interactive_shell(&v(&[
            "bash", "-c", "x"
        ])));
        assert!(!crate::run_framing::interactive_shell(&v(&[
            "nix", "develop"
        ])));
    }

    #[test]
    fn adoption_never_overrides_the_programs_own_decision() {
        let (mut p, me) = pane();
        let command = ["claude", "--resume", "a"].map(String::from);
        // The resumed program cleared its record before shux saw it running.
        assert!(p.on_report(&set(&p, me, NOW, "a"), NOW, false).is_some());
        assert_eq!(
            p.on_report(&clear(&p, me, NOW), NOW, false),
            Some(Change::Cleared)
        );
        assert_eq!(p.adopt(me, &command, NOW, false), None);
        assert!(p.record().is_none());
    }

    #[test]
    fn a_verified_but_invalid_report_drops_its_owners_record() {
        let (mut p, me) = pane();
        assert!(p.on_report(&set(&p, me, NOW, "a"), NOW, false).is_some());
        let bad = body(&shux_program_resume::encode(
            me,
            NOW + 1,
            &["./run.sh"],
            p.token.as_bytes(),
        ));
        assert_eq!(p.on_report(&bad, NOW + 1, false), Some(Change::Cleared));
    }

    #[test]
    fn only_a_live_process_in_the_pane_may_own_a_record() {
        let (mut p, me) = pane();
        assert!(p.on_report(&set(&p, me, NOW, "a"), NOW, false).is_some());
        // pid 1 is alive but not in this pane: rejected, and its (absent)
        // record is all that could go, so ours stays.
        assert_eq!(p.on_report(&set(&p, 1, NOW, "x"), NOW, false), None);
        assert!(p.record().is_some());
        // A pane whose first process is someone else does not see us at all.
        let mut elsewhere = PaneResume::new(Token::mint().unwrap(), 1);
        assert_eq!(
            elsewhere.on_report(&set(&elsewhere, me, NOW, "a"), NOW, false),
            None
        );
    }

    #[test]
    fn a_token_meets_the_spec_and_never_prints() {
        let a = Token::mint().expect("mint");
        let b = Token::mint().expect("mint");
        assert_ne!(a, b);
        let s = std::str::from_utf8(a.as_bytes()).expect("ascii");
        assert!((22..=64).contains(&s.len()), "{} chars", s.len());
        assert!(
            s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        );
        assert!(!format!("{a:?}").contains(s));
    }
}
