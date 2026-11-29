//! `shux resume install|uninstall <agent>`: the session-start hook that has a
//! coding agent report how to resume it (OSC 7577). Each agent keeps its
//! hooks in its own file; only shux's own entry there is ever changed.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use crate::cli::OutputFormat;
use crate::style;

/// The hook command: does nothing where shux is not installed, so an agent
/// started elsewhere never sees an error. agy reads a hook's stdout as JSON.
fn command(agent: &str) -> String {
    let report = format!("shux __report-resume {agent}");
    if agent == "agy" {
        format!("if command -v shux >/dev/null 2>&1; then {report}; else printf '{{}}'; fi")
    } else {
        format!("if command -v shux >/dev/null 2>&1; then {report}; fi")
    }
}

fn ours(entry: &Value) -> bool {
    entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains("shux __report-resume"))
}

/// The file `agent` reads hooks from, honouring its own home variable.
fn hook_file(agent: &str) -> anyhow::Result<PathBuf> {
    let home = || {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")
    };
    let under = |var: &str, dir: &str| -> anyhow::Result<PathBuf> {
        Ok(match std::env::var_os(var) {
            Some(v) => PathBuf::from(v),
            None => home()?.join(dir),
        })
    };
    Ok(match agent {
        "claude" => under("CLAUDE_CONFIG_DIR", ".claude")?.join("settings.json"),
        "codex" => under("CODEX_HOME", ".codex")?.join("hooks.json"),
        "grok" => under("GROK_HOME", ".grok")?.join("hooks").join("shux.json"),
        "agy" => home()?.join(".gemini").join("config").join("hooks.json"),
        _ => bail!("no hook for {agent}"),
    })
}

/// `existing` with shux's hook for `agent` in place of any earlier one.
pub(crate) fn with_hook(agent: &str, existing: Option<Value>) -> anyhow::Result<Value> {
    let mut root = existing.unwrap_or_else(|| json!({}));
    let handler = json!({ "type": "command", "command": command(agent), "timeout": 5 });
    let root_map = root
        .as_object_mut()
        .context("the file is not a JSON object")?;
    if agent == "agy" {
        // agy: hooks are named at the top level, each a map of events.
        root_map.insert("shux".into(), json!({ "SessionStart": [handler] }));
        return Ok(root);
    }
    let hooks = root_map.entry("hooks").or_insert_with(|| json!({}));
    let groups = hooks
        .as_object_mut()
        .context("\"hooks\" is not a JSON object")?
        .entry("SessionStart")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("\"hooks.SessionStart\" is not a list")?;
    strip(groups);
    groups.push(json!({ "hooks": [handler] }));
    Ok(root)
}

/// `existing` without shux's hook; `None` when it had none.
pub(crate) fn without_hook(agent: &str, mut root: Value) -> Option<Value> {
    let map = root.as_object_mut()?;
    if agent == "agy" {
        return map.remove("shux").map(|_| root);
    }
    let groups = map
        .get_mut("hooks")?
        .get_mut("SessionStart")?
        .as_array_mut()?;
    // Compared whole: a handler can share its group with someone else's.
    let before = groups.clone();
    strip(groups);
    (*groups != before).then_some(root)
}

/// Removes shux's handlers, and any group they leave empty.
fn strip(groups: &mut Vec<Value>) {
    for group in groups.iter_mut() {
        if let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) {
            handlers.retain(|h| !ours(h));
        }
    }
    groups.retain(|g| {
        g.get("hooks")
            .and_then(Value::as_array)
            .is_none_or(|h| !h.is_empty())
    });
}

fn read(path: &Path) -> anyhow::Result<Option<Value>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("{} is not valid JSON; left as it is", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Replaces `path` whole: a temp file beside it, renamed over it, so a crash
/// leaves the old file or the new one, never half of either.
fn write(path: &Path, value: &Value) -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    // A link (a dotfiles repo's settings) stays a link: the file it names is
    // the one replaced.
    let resolved = std::fs::canonicalize(path).ok();
    let path = resolved.as_deref().unwrap_or(path);
    let dir = path.parent().context("the hook file has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mode = std::fs::metadata(path).map_or(0o600, |m| m.permissions().mode() & 0o777);
    // A file its owner made read-only is not shux's to replace.
    if path.exists() && mode & 0o200 == 0 {
        bail!("{} is read-only; left as it is", path.display());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    tmp.write_all(text.as_bytes())?;
    tmp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// A failed install or uninstall in the error shape every command uses, so
/// `--format json` prints `{"error": {code, message}}` on stdout.
/// `detail` is what text mode prints, as the plain message.
pub(crate) fn as_error(e: anyhow::Error) -> anyhow::Error {
    let message = format!("{e:#}");
    anyhow::Error::new(crate::cli::rpc::RpcClientError::Rpc {
        code: -32603,
        data: Some(serde_json::json!({ "detail": message })),
        message,
    })
}

/// What an install or uninstall did, in the format asked for.
fn report(
    format: OutputFormat,
    action: &str,
    agent: &str,
    path: &Path,
    changed: bool,
) -> anyhow::Result<()> {
    let shown = path.display().to_string();
    match format {
        OutputFormat::Json => {
            let doc =
                json!({ "action": action, "agent": agent, "path": shown, "changed": changed });
            println!("{}", style::json_safe(&serde_json::to_string_pretty(&doc)?));
        }
        OutputFormat::Plain => println!("{action}\t{agent}\t{shown}\t{changed}"),
        OutputFormat::Text => {
            let what = match (action, changed) {
                ("install", true) => format!("Installed the {agent} resume hook in"),
                ("install", false) => format!("The {agent} resume hook is already in"),
                (_, true) => format!("Removed the {agent} resume hook from"),
                (_, false) => format!("No {agent} resume hook in"),
            };
            style::print_success(&what, &shown, None)?;
        }
    }
    Ok(())
}

pub fn handle_install(agent: &str, format: OutputFormat) -> anyhow::Result<()> {
    let path = hook_file(agent)?;
    let existing = read(&path)?;
    let value = with_hook(agent, existing.clone())?;
    let changed = existing.as_ref() != Some(&value);
    if changed {
        write(&path, &value)?;
    }
    report(format, "install", agent, &path, changed)?;
    if !matches!(format, OutputFormat::Text) {
        return Ok(());
    }
    match agent {
        "codex" => style::print_hint(
            "codex asks you to trust a new hook the next time it starts (Review hooks). \
             Start codex with --no-daemon: its shared background process runs hooks for every pane at once, so shux cannot tell which pane it is in.",
        ),
        "grok" => style::print_hint(
            "grok runs your own hooks only in folders you trust (/hooks-trust, or --trust); your home folder needs none.",
        ),
        _ => {}
    }
    Ok(())
}

pub fn handle_uninstall(agent: &str, format: OutputFormat) -> anyhow::Result<()> {
    let path = hook_file(agent)?;
    let changed = match read(&path)?.and_then(|v| without_hook(agent, v)) {
        Some(value) => {
            write(&path, &value)?;
            true
        }
        None => false,
    };
    report(format, "uninstall", agent, &path, changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handlers(v: &Value) -> Vec<String> {
        v["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().iter())
            .map(|h| h["command"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn uninstall_removes_a_handler_that_shares_its_group() {
        let shared = json!({ "hooks": { "SessionStart": [{ "hooks": [
            { "type": "command", "command": "peon.sh" },
            { "type": "command", "command": command("claude") },
        ] }] } });
        let back = without_hook("claude", shared).expect("the handler is removed");
        assert_eq!(handlers(&back), ["peon.sh".to_owned()]);
    }

    #[test]
    fn installing_twice_leaves_one_hook_and_keeps_everyone_elses() {
        let theirs = json!({
            "model": "opus",
            "hooks": {
                "SessionStart": [{ "hooks": [{ "type": "command", "command": "peon.sh" }] }],
                "Stop": [{ "hooks": [{ "type": "command", "command": "notify" }] }],
            }
        });
        let once = with_hook("claude", Some(theirs.clone())).unwrap();
        let twice = with_hook("claude", Some(once.clone())).unwrap();
        assert_eq!(once, twice);
        assert_eq!(handlers(&twice), ["peon.sh".to_owned(), command("claude")]);
        assert_eq!(twice["model"], "opus");
        assert_eq!(twice["hooks"]["Stop"], theirs["hooks"]["Stop"]);
        let back = without_hook("claude", twice).unwrap();
        assert_eq!(back, theirs, "uninstall restores the file as it was");
        assert!(without_hook("claude", theirs).is_none());
    }

    #[test]
    fn agy_names_its_hook() {
        let theirs = json!({ "orca": { "Stop": [] } });
        let v = with_hook("agy", Some(theirs.clone())).unwrap();
        assert_eq!(v["orca"], theirs["orca"]);
        assert!(
            v["shux"]["SessionStart"][0]["command"]
                .as_str()
                .unwrap()
                .contains("printf '{}'")
        );
        assert_eq!(without_hook("agy", v).unwrap(), theirs);
    }

    #[test]
    fn a_file_shux_cannot_read_is_never_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(read(&path).is_err());
        assert!(with_hook("claude", Some(json!(["a list"]))).is_err());
        assert!(with_hook("claude", Some(json!({ "hooks": { "SessionStart": {} } }))).is_err());
    }

    #[test]
    fn a_symlinked_settings_file_stays_a_link_to_the_updated_file() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-settings.json");
        let link = dir.path().join("settings.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write(&link, &json!({ "a": 1 })).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(read(&real).unwrap(), Some(json!({ "a": 1 })));
    }

    #[test]
    fn a_read_only_hook_file_is_left_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(write(&path, &json!({ "a": 1 })).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn a_rewrite_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        write(&path, &json!({ "a": 1 })).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}
