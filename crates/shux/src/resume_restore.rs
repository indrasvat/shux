//! Bringing a pane's program back after a restart (OSC 7577, issue #322):
//! deciding from its record whether it may run, and handing its command to
//! the pane's shell without building shell source from it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shux_core::config::ResumeConfig;
use shux_core::model::PaneId;
use shux_core::persist::PResume;

/// How long a pane's shell may take to reach its first prompt, and automation
/// may be held back for it.
pub(crate) const HANDOFF_PATIENCE: Duration = Duration::from_secs(60);

/// What a restart runs in a pane in place of a bare shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Rebuilt from the rule and the launch argv; never the report's argv.
    pub(crate) argv: Vec<String>,
    /// Where to start it; `None` uses the pane's usual directories.
    pub(crate) cwd: Option<PathBuf>,
    /// The program was the pane's first process: it comes back as that.
    pub(crate) first_process: bool,
}

/// The reported program's name: the basename of the report's `argv[0]`.
pub(crate) fn program_name(record: &PResume) -> Option<String> {
    let first = record.reported.first()?;
    Some(Path::new(first).file_name()?.to_string_lossy().into_owned())
}

/// Whether `record` may be resumed under `cfg`, and how. `Err` names why not,
/// in Rex's `untrusted_reason` words where one fits.
pub(crate) fn plan(record: &PResume, cfg: &ResumeConfig, loaded: bool) -> Result<Plan, String> {
    if !loaded {
        return Err("config_invalid: config.toml did not load, so nothing resumes".into());
    }
    if !cfg.programs {
        return Err("resume_off: [resume] programs = false".into());
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 && !cfg.allow_root {
        return Err("root: the daemon runs as root and [resume] allow_root is off".into());
    }
    if record.uid != euid {
        return Err("other_user: the program ran as another user".into());
    }
    let name = program_name(record).unwrap_or_default();
    let name = name.as_str();
    let mut rule =
        shux_program_resume::builtin(name).ok_or("no_rule: no rule names this program")?;
    let mut dirs = Vec::new();
    if let Some(trust) = cfg.trust.get(name) {
        if trust.enabled == Some(false) {
            return Err(format!("rule_off: [resume.trust.{name}] enabled = false"));
        }
        // The check `config validate` makes: a rule with a mistake is left out.
        let flags = trust.flags.keys();
        if let Some(m) = crate::program_resume::trust_mistakes(name, &trust.dir, flags).first() {
            return Err(format!("rule_invalid: {m}"));
        }
        for (flag, action) in &trust.flags {
            let action = match action.as_str() {
                "keep" => shux_program_resume::FlagAction::Keep,
                "drop" => shux_program_resume::FlagAction::Drop,
                "refuse" => shux_program_resume::FlagAction::Refuse,
                _ => {
                    return Err(format!(
                        "rule_invalid: [resume.trust.{name}.flags] {flag} = {action:?}"
                    ));
                }
            };
            if !rule.set_flag(flag, action) {
                return Err(format!("rule_invalid: the {name} rule has no flag {flag}"));
            }
        }
        dirs = trust.dir.clone();
    }
    if !record.first_process && !record.under_leader {
        return Err("wrapped: the program ran under something other than the pane's shell".into());
    }
    let launch = record
        .launch
        .as_ref()
        .ok_or("launch_unreadable: its command line could not be read")?;
    let argv = rule
        .rebuild(&record.reported, launch)
        .map_err(|u| match &u {
            shux_program_resume::Untrusted::FlagNotListed(f)
            | shux_program_resume::Untrusted::FlagRefused(f)
            | shux_program_resume::Untrusted::FlagValue(f)
            | shux_program_resume::Untrusted::WordExcepted(f) => format!("{}: {f}", u.code()),
            _ => u.code().to_owned(),
        })?;
    // The directory the program ran in, resolved: the one checked below is the
    // one it starts in, whatever a link there points at later. A program
    // never resumes somewhere it did not run.
    let cwd = match record.cwd.as_ref().or(record.owner_cwd.as_ref()) {
        Some(dir) => {
            let at = dir
                .to_path()
                .and_then(|d| d.canonicalize().ok())
                .filter(|d| d.is_dir());
            Some(at.ok_or("cwd_gone: the directory the program ran in is gone")?)
        }
        None => None,
    };
    if !dirs.is_empty() {
        let at = cwd.clone();
        let allowed = at.is_some_and(|at| {
            dirs.iter()
                .filter_map(|d| expand(d))
                .any(|d| at.starts_with(d))
        });
        if !allowed {
            return Err(format!(
                "dir_not_allowed: outside [resume.trust.{name}] dir"
            ));
        }
    }
    Ok(Plan {
        argv,
        cwd,
        first_process: record.first_process,
    })
}

/// What `pane status` says of a pane's record: the program and whether a
/// restart now would resume it. Never its arguments, which may hold secrets.
pub(crate) fn describe(record: &PResume) -> serde_json::Value {
    let (cfg, loaded) = crate::pane_spawn::daemon_resume_policy();
    let decision = plan(record, &cfg, loaded);
    serde_json::json!({
        "program": program_name(record),
        "pid": record.owner.pid,
        "reported_at": record.reported_at,
        "trusted": decision.is_ok(),
        "reason": decision.err(),
    })
}

fn expand(dir: &str) -> Option<PathBuf> {
    let path = match dir.strip_prefix('~') {
        Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest.trim_start_matches('/')),
        None => PathBuf::from(dir),
    };
    path.canonicalize().ok()
}

/// Waits, outside the io lock, until `pane` is not handing off a resumed
/// program, so automation reaches the program or the shell, never the
/// handoff. Refused at `deadline` with nothing typed.
pub(crate) async fn await_handoff(
    io: &tokio::sync::Mutex<crate::pane_io::PaneIoState>,
    pane: PaneId,
    deadline: tokio::time::Instant,
) -> Result<(), shux_rpc::RpcError> {
    loop {
        let mut ended = {
            let state = io.lock().await;
            if !state.handoffs.contains(&pane) {
                return Ok(());
            }
            state.handoff_ended.subscribe()
        };
        if tokio::time::timeout_at(deadline, ended.changed())
            .await
            .is_err()
        {
            return Err(shux_rpc::RpcError::with_message_and_data(
                shux_rpc::ErrorCode::ResourceExhausted,
                "the pane is still bringing its program back after a restart, so nothing was typed (resuming)",
                serde_json::json!({
                    "resource": "pane shell",
                    "reason": "resuming",
                    "hint": "retry once the program is back (pane status, pane wait-for)",
                }),
            ));
        }
    }
}

/// `pid` runs `program`: as itself, or as `node …/program` (npm installs).
fn runs_program(pid: u32, program: Option<&str>) -> bool {
    let (Some(program), Some(argv)) = (program, crate::procinfo::argv(pid)) else {
        return false;
    };
    let base = |i: usize| {
        argv.get(i)
            .and_then(|a| Path::new(a).file_name())
            .and_then(|n| n.to_str())
    };
    base(0) == Some(program) || (base(0) == Some("node") && base(1) == Some(program))
}

/// A shell-quoted word: `'…'`, with each `'` as `'\''`.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn leader_is_shell(state: &crate::pane_io::PaneIoState, pane: PaneId) -> Result<bool, String> {
    let leader = state
        .pty_pids
        .get(&pane)
        .copied()
        .ok_or("the pane went away")?;
    match crate::procinfo::program(leader).as_deref() {
        Some("bash" | "zsh") => Ok(true),
        Some(name) => Err(format!("the pane's program is now {name}, not a shell")),
        None => Ok(false),
    }
}

fn ready_for_handoff(state: &crate::pane_io::PaneIoState, pane: PaneId) -> Result<bool, String> {
    Ok(leader_is_shell(state, pane)?
        && state.front(pane, true).is_some_and(|front| {
            front.program.is_some_and(|p| p.leader) && crate::run_framing::ready_for_a_line(&front)
        }))
}

/// Types the line that runs `plan` into `pane`'s shell at its first ready
/// prompt, holding back automation (`send-keys`, `pane run`) until the
/// helper has taken it. The command travels in a 0600 file the helper reads
/// once; the typed line names only the helper and that file.
pub(crate) async fn hand_off(
    pane: PaneId,
    plan: Plan,
    io: Arc<tokio::sync::Mutex<crate::pane_io::PaneIoState>>,
    cancel: tokio_util::sync::CancellationToken,
) {
    let typed = type_line(pane, &plan, &io, &cancel).await;
    // Automation stays held until the resumed program is seen running (or
    // the shell is back): a launcher still starting it is neither.
    let seen = match typed {
        Ok(()) => adopt_when_running(pane, &plan.argv, &io, &cancel).await,
        Err(_) => Ok(()),
    };
    let mut state = io.lock().await;
    let program = plan.argv[0].clone();
    let outcome = match (typed, seen) {
        (Err(why), _) => {
            tracing::warn!(%pane, program, "resume: not handed off: {why}");
            state.pending_notices.remove(&pane);
            if let Some(vt) = state.vts.get_mut(&pane) {
                let line = format!("\x1b[33mshux: {program} was not resumed: {why}\x1b[0m\r\n");
                vt.process(line.as_bytes());
            }
            Outcome::refused(program, why)
        }
        // Nothing drawn: a live shell or program owns the screen now.
        (Ok(()), Err(why)) => Outcome::refused(program, why),
        (Ok(()), Ok(())) => Outcome::resumed(program),
    };
    state.restore_outcomes.insert(pane, outcome);
    state.end_handoff(pane);
}

/// How a restore went for a pane whose program it could have resumed: what
/// `pane status` reports as `last_restore`. A notice drawn into the pane can
/// be erased by a shell that clears the screen as it starts; this cannot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Outcome {
    pub(crate) program: String,
    pub(crate) resumed: bool,
    pub(crate) reason: Option<String>,
}

impl Outcome {
    pub(crate) fn resumed(program: String) -> Self {
        Self {
            program,
            resumed: true,
            reason: None,
        }
    }

    pub(crate) fn refused(program: String, reason: String) -> Self {
        Self {
            program,
            resumed: false,
            reason: Some(reason),
        }
    }
}

/// Once the pane's foreground program is the one just resumed, record it as
/// the pane's program to resume. `Err` says why it was not seen running: a
/// shell back at its prompt (the exec failed; nothing is recorded, so it is
/// not tried again), or neither within the patience automation waits.
async fn adopt_when_running(
    pane: PaneId,
    command: &[String],
    io: &Arc<tokio::sync::Mutex<crate::pane_io::PaneIoState>>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + HANDOFF_PATIENCE;
    let mut wake = io.lock().await.boundaries_moved.subscribe();
    let program = Path::new(&command[0])
        .file_name()
        .map(|p| p.to_string_lossy().into_owned());
    while !cancel.is_cancelled() && tokio::time::Instant::now() < deadline {
        {
            let mut state = io.lock().await;
            let Some(front) = state.front(pane, true) else {
                return Err("pane_gone: the pane closed while it started".into());
            };
            // The program first: one that is the pane's first process reads in
            // raw mode, as a shell at its prompt does.
            let group = front.program.and_then(|p| u32::try_from(p.group).ok());
            if let Some(pid) = group.filter(|&g| runs_program(g, program.as_deref())) {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let adopted = state
                    .resume
                    .get_mut(&pane)
                    .and_then(|r| r.adopt(pid, command, now, false));
                if let Some(record) = adopted {
                    crate::program_resume::save(&state.persist, pane, Some(record));
                }
                return Ok(());
            }
            if crate::run_framing::ready_for_a_line(&front) {
                return Err("not_started: the shell was back before the program ran".into());
            }
        }
        let next =
            (tokio::time::Instant::now() + crate::rpc::program_status::WAIT_REPOLL).min(deadline);
        let _ = tokio::time::timeout_at(next, wake.changed()).await;
    }
    if cancel.is_cancelled() {
        return Err("stopping: the daemon stopped while it started".into());
    }
    // Still starting, or a launcher that runs it under another name.
    Err(format!(
        "unconfirmed: not seen running within {} s",
        HANDOFF_PATIENCE.as_secs()
    ))
}

async fn type_line(
    pane: PaneId,
    plan: &Plan,
    io: &Arc<tokio::sync::Mutex<crate::pane_io::PaneIoState>>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    let dir = tempfile::Builder::new()
        .prefix("shux-resume-")
        .tempdir()
        .map_err(|e| format!("no private directory for the handoff: {e}"))?;
    let file = dir.path().join("command.json");
    let body = serde_json::json!({ "argv": plan.argv, "cwd": plan.cwd });
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .map_err(|e| format!("writing the handoff: {e}"))?;
        f.write_all(body.to_string().as_bytes())
            .map_err(|e| format!("writing the handoff: {e}"))?;
    }
    let helper = crate::kept_build::helper_exe()
        .map_err(|e| format!("no shux binary to hand off with: {e}"))?;
    let (Some(helper), Some(path)) = (helper.to_str(), file.to_str()) else {
        return Err("the handoff paths are not UTF-8".into());
    };
    // A leading space keeps it out of the history of a shell that ignores those.
    let line = format!(" {} __resume-exec {}\n", quote(helper), quote(path));
    let deadline = tokio::time::Instant::now() + HANDOFF_PATIENCE;
    let mut wake = io.lock().await.boundaries_moved.subscribe();
    loop {
        let writer = loop {
            if cancel.is_cancelled() {
                return Err("the daemon is stopping".into());
            }
            {
                let state = io.lock().await;
                wake.borrow_and_update();
                if ready_for_handoff(&state, pane)? {
                    break state
                        .writers
                        .get(&pane)
                        .cloned()
                        .ok_or("the pane went away")?;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("no ready shell prompt within a minute (use zsh or bash 4.4+ with bracketed paste or shell integration)".into());
            }
            let next = (tokio::time::Instant::now() + crate::rpc::program_status::WAIT_REPOLL)
                .min(deadline);
            let _ = tokio::time::timeout_at(next, wake.changed()).await;
        };
        // A pane whose input never drains must not hold the handoff open.
        let permit = tokio::select! {
            room = tokio::time::timeout_at(deadline, writer.reserve(line.len())) => match room {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err("the pane went away".into()),
                Err(_) => return Err("the pane took no input within a minute".into()),
            },
            () = cancel.cancelled() => return Err("the daemon is stopping".into()),
        };
        // Checked again under the lock the line is queued under: keys a
        // person typed while room was awaited win, and the wait goes on.
        let mut state = io.lock().await;
        if !state.is_current_writer(pane, &permit) {
            return Err("the pane was replaced while waiting to hand off".into());
        }
        if !ready_for_handoff(&state, pane)? {
            drop(permit);
            continue;
        }
        if !state.send_outside_paste(pane, permit, line.clone().into_bytes()) {
            return Err("the pane went away".into());
        }
        break;
    }
    // The helper removes the file as it takes the command; then it execs.
    while file.exists() {
        if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
            return Err("the shell did not run the handoff".into());
        }
        leader_is_shell(&*io.lock().await, pane)?;
        let next =
            (tokio::time::Instant::now() + crate::rpc::program_status::WAIT_REPOLL).min(deadline);
        // A boundary in the pane or the repoll, whichever comes first.
        if let Ok(Err(_)) = tokio::time::timeout_at(next, wake.changed()).await {
            return Err("the pane went away".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shux_core::config::TrustConfig;
    use shux_core::persist::{PathRepr, ProcessId};

    const ID: &str = "015d3962-6f9e-45c3-92bc-c7cef5068215";

    fn record(launch: &[&str]) -> PResume {
        PResume {
            owner: ProcessId {
                pid: 4242,
                start_token: 1,
                boot: "b".into(),
            },
            // SAFETY: geteuid has no preconditions.
            uid: unsafe { libc::geteuid() },
            reported: vec!["claude".into(), "--resume".into(), ID.into()],
            cwd: None,
            owner_cwd: Some(PathRepr::from_path(&std::env::temp_dir())),
            launch: Some(launch.iter().map(|a| (*a).to_owned()).collect()),
            first_process: false,
            under_leader: true,
            reported_at: 0,
        }
    }

    #[test]
    fn a_trusted_record_becomes_the_rebuilt_command() {
        let p = plan(
            &record(&["claude", "--model", "opus", "-c"]),
            &ResumeConfig::default(),
            true,
        )
        .unwrap();
        assert_eq!(p.argv, ["claude", "--resume", ID, "--model", "opus"]);
        assert_eq!(p.cwd, std::env::temp_dir().canonicalize().ok());
    }

    #[test]
    fn every_check_fails_closed() {
        let ok = record(&["claude"]);
        let cfg = ResumeConfig::default();
        let why = |r: &PResume, c: &ResumeConfig, loaded| plan(r, c, loaded).unwrap_err();
        assert!(why(&ok, &cfg, false).starts_with("config_invalid"));
        assert!(
            why(
                &ok,
                &ResumeConfig {
                    programs: false,
                    ..cfg.clone()
                },
                true
            )
            .starts_with("resume_off")
        );
        assert!(
            why(
                &PResume {
                    uid: ok.uid + 1,
                    ..ok.clone()
                },
                &cfg,
                true
            )
            .starts_with("other_user")
        );
        assert!(
            why(
                &PResume {
                    under_leader: false,
                    ..ok.clone()
                },
                &cfg,
                true
            )
            .starts_with("wrapped")
        );
        assert!(
            why(
                &PResume {
                    launch: None,
                    ..ok.clone()
                },
                &cfg,
                true
            )
            .starts_with("launch_unreadable")
        );
        let gone = PResume {
            cwd: Some(PathRepr::from_path(Path::new("/no/such/dir"))),
            ..ok.clone()
        };
        assert!(why(&gone, &cfg, true).starts_with("cwd_gone"));
        let rm = PResume {
            reported: vec!["rm".into(), "--resume".into(), ID.into()],
            ..ok.clone()
        };
        assert!(why(&rm, &cfg, true).starts_with("no_rule"));
        assert!(why(&record(&["claude", "-p", "x"]), &cfg, true).starts_with("flag_refused: -p"));
        let mut off = cfg.clone();
        off.trust.insert(
            "claude".into(),
            TrustConfig {
                enabled: Some(false),
                ..Default::default()
            },
        );
        assert!(why(&ok, &off, true).starts_with("rule_off"));
        let mut typo = cfg.clone();
        typo.trust.insert(
            "claude".into(),
            TrustConfig {
                flags: [("--model".into(), "keeep".into())].into(),
                ..Default::default()
            },
        );
        assert!(
            why(&ok, &typo, true).starts_with("rule_invalid"),
            "a mistake leaves the rule out"
        );
        // A relative dir would resolve against the daemon's own directory and
        // widen the rule: a mistake leaves it out, as `config validate` says.
        let mut relative = cfg.clone();
        relative.trust.insert(
            "claude".into(),
            TrustConfig {
                dir: vec![".".into()],
                ..Default::default()
            },
        );
        assert!(why(&ok, &relative, true).starts_with("rule_invalid"));
        let mut elsewhere = cfg.clone();
        elsewhere.trust.insert(
            "claude".into(),
            TrustConfig {
                dir: vec!["/no/such/root".into()],
                ..Default::default()
            },
        );
        assert!(why(&ok, &elsewhere, true).starts_with("dir_not_allowed"));
    }

    #[test]
    fn a_gone_owner_cwd_is_refused_like_a_gone_reported_one() {
        let r = PResume {
            owner_cwd: Some(PathRepr::from_path(Path::new("/no/such/dir"))),
            ..record(&["claude"])
        };
        assert!(
            plan(&r, &ResumeConfig::default(), true)
                .unwrap_err()
                .starts_with("cwd_gone")
        );
    }

    #[test]
    fn the_allowed_directory_is_the_one_that_runs() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("allowed");
        std::fs::create_dir(&allowed).unwrap();
        let link = root.path().join("lnk");
        std::os::unix::fs::symlink(&allowed, &link).unwrap();
        let mut cfg = ResumeConfig::default();
        cfg.trust.insert(
            "claude".into(),
            TrustConfig {
                dir: vec![allowed.to_str().unwrap().into()],
                ..Default::default()
            },
        );
        let r = PResume {
            cwd: Some(PathRepr::from_path(&link)),
            ..record(&["claude"])
        };
        assert_eq!(
            plan(&r, &cfg, true).unwrap().cwd,
            Some(allowed.canonicalize().unwrap())
        );
    }

    #[test]
    fn a_dropped_flag_stays_out_even_when_the_program_ran_with_it() {
        let mut cfg = ResumeConfig::default();
        cfg.trust.insert(
            "claude".into(),
            TrustConfig {
                flags: [("--dangerously-skip-permissions".into(), "drop".into())].into(),
                ..Default::default()
            },
        );
        let p = plan(
            &record(&["claude", "--dangerously-skip-permissions"]),
            &cfg,
            true,
        )
        .unwrap();
        assert_eq!(p.argv, ["claude", "--resume", ID]);
    }

    #[test]
    fn quoting_keeps_a_word_one_word() {
        assert_eq!(quote("/a b/it's"), r"'/a b/it'\''s'");
    }
}
