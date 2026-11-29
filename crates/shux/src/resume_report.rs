//! `shux __report-resume claude`: run by Claude Code's `SessionStart` hook,
//! it reports over OSC 7577 how to resume the Claude that ran it.
//!
//! It prints nothing on stdout: Claude Code adds a `SessionStart` hook's
//! stdout to the conversation.

use std::ffi::OsStr;
use std::io::{Read, Write as _};
use std::path::Path;

use anyhow::{Context as _, bail};

const TOKEN_VAR: &str = "OSC7577_TOKEN";

/// Reports for the nearest `claude` ancestor, with the session id from the
/// hook's JSON on `hook_input`. Outside a terminal that supports the protocol
/// (no token) it does nothing.
pub fn claude(hook_input: impl Read) -> anyhow::Result<()> {
    let Some(token) = std::env::var_os(TOKEN_VAR) else {
        return Ok(());
    };
    let hook: serde_json::Value =
        serde_json::from_reader(hook_input).context("reading the hook's JSON from stdin")?;
    let id = hook
        .get("session_id")
        .and_then(|v| v.as_str())
        .context("the hook's JSON has no session_id")?;
    let owner = claude_ancestor(std::process::id()).context("no claude process above this hook")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("the clock is before 1970")?
        .as_secs();
    use std::os::unix::ffi::OsStrExt as _;
    let seq =
        shux_program_resume::encode(owner, now, &["claude", "--resume", id], token.as_bytes());
    // One write, so the sequence cannot interleave with Claude's own output.
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .and_then(|mut tty| tty.write_all(seq.as_bytes()))
        .context("writing the report to /dev/tty")
}

/// The pid of the closest ancestor of `pid` that runs Claude Code: `claude`,
/// or `node …/claude` as an npm install runs it.
fn claude_ancestor(pid: u32) -> anyhow::Result<u32> {
    let mut at = crate::procinfo::info(pid)
        .context("reading this process")?
        .ppid;
    for _ in 0..16 {
        if at <= 1 {
            break;
        }
        let argv = crate::procinfo::argv(at).unwrap_or_default();
        let is = |i: usize, name: &str| {
            argv.get(i).and_then(|a| Path::new(a).file_name()) == Some(OsStr::new(name))
        };
        if is(0, "claude") || (is(0, "node") && is(1, "claude")) {
            return Ok(at);
        }
        at = crate::procinfo::info(at)
            .context("reading an ancestor")?
            .ppid;
    }
    bail!("no claude process above this hook")
}
