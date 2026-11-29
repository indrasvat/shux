//! `shux __report-resume <agent>`: run by a coding agent's session-start hook,
//! it reports over OSC 7577 how to resume the agent that ran it.

use std::ffi::OsStr;
use std::io::{Read, Write as _};
use std::path::Path;

use anyhow::{Context as _, bail};

/// The agents a hook can report for, as `__report-resume` names them.
pub const AGENTS: [&str; 4] = shux_program_resume::BUILTIN;

/// Reports for the nearest ancestor running `agent`, with the session id from
/// the hook's JSON on `hook_input`. Does nothing outside a terminal that
/// supports the protocol (no token), and nothing when the nearest agent above
/// is another one: grok also runs Claude Code's hooks.
pub fn report(agent: &str, hook_input: impl Read) -> anyhow::Result<()> {
    // agy parses a hook's stdout as JSON; the others add it to the model's
    // context, so they get nothing.
    if agent == "agy" {
        print!("{{}}");
    }
    let Some(token) = std::env::var_os(crate::program_resume::TOKEN_VAR) else {
        return Ok(());
    };
    let rule = shux_program_resume::builtin(agent).context("no such agent")?;
    let hook: serde_json::Value =
        serde_json::from_reader(hook_input).context("reading the hook's JSON from stdin")?;
    let field = |k: &str| {
        hook.get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    };
    let id = match agent {
        "agy" => {
            // A subagent's conversation is not the one in the pane.
            if field("parentConversationId").is_some_and(|p| Some(p) != field("conversationId")) {
                return Ok(());
            }
            field("conversationId")
        }
        _ => field("session_id").or_else(|| field("sessionId")),
    }
    .context("the hook's JSON has no session id")?;
    let Some(owner) = agent_ancestor(agent, std::process::id())? else {
        return Ok(());
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("the clock is before 1970")?
        .as_secs();
    use std::os::unix::ffi::OsStrExt as _;
    let argv = [rule.program, rule.resume_flag, id];
    let seq = shux_program_resume::encode(owner, now, &argv, token.as_bytes());
    // Agents run hooks with no controlling terminal: the report goes to the
    // agent's own, which is the pane. One write, so it cannot interleave with
    // the agent's output; O_NOCTTY, so it never becomes this process's.
    use std::os::unix::fs::OpenOptionsExt as _;
    let tty = crate::procinfo::tty(owner).with_context(|| format!("{agent} has no terminal"))?;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&tty)
        .and_then(|mut t| t.write_all(seq.as_bytes()))
        .with_context(|| format!("writing the report to {}", tty.display()))
}

/// `shux __resume-exec <file>`: typed by a restoring daemon into a pane's
/// shell at its first prompt. Takes the command from `file` once and becomes
/// it, as a foreground job of that shell; the program found on PATH runs, not
/// a shell function or builtin of the same name. Returns only on failure.
pub fn exec_handoff(file: &Path) -> anyhow::Result<()> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::CommandExt as _;
    // Opened once, never through a link nor blocking on a FIFO, and checked
    // through that handle: what is checked is what is read.
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
        .with_context(|| format!("{} is not a private file of this user", file.display()))?;
    let meta = handle.metadata().context("reading the handoff")?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if !meta.file_type().is_file() || meta.uid() != me || meta.mode() & 0o077 != 0 {
        bail!("{} is not a private file of this user", file.display());
    }
    let mut body = Vec::new();
    handle
        .read_to_end(&mut body)
        .context("reading the handoff")?;
    std::fs::remove_file(file).context("taking the handoff")?;
    #[derive(serde::Deserialize)]
    struct Handoff {
        argv: Vec<String>,
        cwd: Option<std::path::PathBuf>,
    }
    let handoff: Handoff = serde_json::from_slice(&body).context("reading the handoff")?;
    let (program, args) = handoff
        .argv
        .split_first()
        .context("the handoff has no command")?;
    if let Some(cwd) = &handoff.cwd {
        std::env::set_current_dir(cwd).with_context(|| format!("entering {}", cwd.display()))?;
    }
    let err = std::process::Command::new(program).args(args).exec();
    Err(err).with_context(|| format!("starting {program}"))
}

/// The closest ancestor running any known agent: its pid when that agent is
/// `agent`, `None` when it is another. `node …/claude` is how an npm install
/// of Claude Code runs.
fn agent_ancestor(agent: &str, pid: u32) -> anyhow::Result<Option<u32>> {
    let mut at = crate::procinfo::info(pid)
        .context("reading this process")?
        .ppid;
    for _ in 0..16 {
        if at <= 1 {
            break;
        }
        let argv = crate::procinfo::argv(at).unwrap_or_default();
        let base = |i: usize| argv.get(i).and_then(|a| Path::new(a).file_name());
        let found = AGENTS.iter().find(|name| {
            base(0) == Some(OsStr::new(name))
                || (**name == "claude"
                    && base(0) == Some(OsStr::new("node"))
                    && base(1) == Some(OsStr::new("claude")))
        });
        if let Some(&name) = found {
            if name != agent {
                return Ok(None);
            }
            if agent == "codex" && argv.iter().any(|a| a == "app-server") {
                bail!(
                    "codex ran this hook in its shared app-server, which serves every pane, so \
                     the pane is unknown; start codex with --no-daemon to have it resumed"
                );
            }
            return Ok(Some(at));
        }
        at = crate::procinfo::info(at)
            .context("reading an ancestor")?
            .ppid;
    }
    bail!("no {agent} process above this hook")
}
