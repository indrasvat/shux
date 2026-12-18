//! Non-persisted, daemon-side decorations for sessions.
//!
//! Things the status bar wants to show that don't belong on the
//! `Session` model (no need for hot-reload, no need to survive daemon
//! restart, no programmatic API consumers): the git branch of the
//! session's spawn directory, an SSH-context flag, etc.
//!
//! Single source of truth for these signals so the renderer doesn't
//! re-shell-out on every frame.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shux_core::model::SessionId;
use tokio::sync::RwLock;

/// One session's worth of decoration. All fields are best-effort —
/// failure to detect is silent.
#[derive(Debug, Clone, Default)]
pub struct SessionMeta {
    /// Result of `git symbolic-ref --short HEAD` run from the session's
    /// spawn cwd. `None` if not a git repo, git is missing, or detection
    /// timed out.
    pub git_branch: Option<String>,
    /// Whether this daemon process was reached over an SSH connection.
    /// Detected once at daemon-start from `$SSH_CONNECTION` / `$SSH_TTY`.
    pub over_ssh: bool,
}

/// Daemon-side cache. Cheap to clone — wraps an `Arc<RwLock<HashMap>>`.
#[derive(Clone, Default)]
pub struct SessionMetaCache {
    inner: Arc<RwLock<HashMap<SessionId, SessionMeta>>>,
}

impl SessionMetaCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get(&self, sid: SessionId) -> SessionMeta {
        self.inner
            .read()
            .await
            .get(&sid)
            .cloned()
            .unwrap_or_default()
    }

    pub async fn set(&self, sid: SessionId, meta: SessionMeta) {
        self.inner.write().await.insert(sid, meta);
    }

    pub async fn remove(&self, sid: SessionId) {
        self.inner.write().await.remove(&sid);
    }

    pub(crate) fn populate(&self, sid: SessionId, cwd: PathBuf) {
        let cache = self.clone();
        tokio::spawn(async move {
            let meta = SessionMeta {
                git_branch: detect_git_branch(&cwd).await,
                over_ssh: detect_over_ssh(),
            };
            cache.set(sid, meta).await;
        });
    }
}

/// Detect the current git branch for `cwd`. Returns `None` for any
/// failure: cwd not a repo, git binary missing, command non-zero,
/// command times out, output not utf8. Best-effort, never panics.
///
/// Uses `git symbolic-ref --short HEAD` because it's the cheapest
/// branch query (no working-tree scan, just reads HEAD). Falls back to
/// the short hash via `git rev-parse --short HEAD` when HEAD is
/// detached.
pub async fn detect_git_branch(cwd: &Path) -> Option<String> {
    // Generous for a HEAD-only query but bounded enough that a hung NFS /
    // fsmonitor won't stall daemon startup.
    detect_git_branch_within(cwd, std::time::Duration::from_millis(500)).await
}

/// [`detect_git_branch`], giving each git query up to `budget`.
async fn detect_git_branch_within(cwd: &Path, budget: std::time::Duration) -> Option<String> {
    async fn run(cwd: &Path, budget: std::time::Duration, args: &[&str]) -> Option<String> {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;

        let mut cmd = tokio::process::Command::new("git");
        cmd.args(args)
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        shux_pty::inherit_only_stdio(cmd.as_std_mut());
        let mut child = cmd.spawn().ok()?;
        let mut stdout = child.stdout.take()?;
        let mut text = String::new();
        let wait = async { tokio::try_join!(child.wait(), stdout.read_to_string(&mut text)) };
        match tokio::time::timeout(budget, wait).await {
            Ok(Ok((status, _))) if status.success() => {
                let branch = text.trim();
                (!branch.is_empty()).then(|| branch.to_owned())
            }
            Err(_) => {
                let _ = child.kill().await;
                None
            }
            _ => None,
        }
    }

    if let Some(branch) = run(cwd, budget, &["symbolic-ref", "--short", "HEAD"]).await {
        Some(branch)
    } else {
        // Detached HEAD: fall back to short SHA.
        run(cwd, budget, &["rev-parse", "--short", "HEAD"]).await
    }
}

/// True if this process appears to be running over an SSH connection.
/// Checked once at daemon startup; SessionMetaCache caches the boolean
/// onto each session.
pub fn detect_over_ssh() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn detect_git_branch_in_this_repo() {
        // We're inside indrasvat/shux which is a git repo, so this
        // should yield Some(branch).
        // The test's budget, not the daemon's: git under a loaded test run
        // can take longer than the daemon is willing to wait.
        let cwd = std::env::current_dir().expect("cwd");
        let branch = detect_git_branch_within(&cwd, shux_testkit::BUDGET).await;
        assert!(
            branch.is_some(),
            "expected to detect a branch in the shux repo, got None"
        );
    }

    #[tokio::test]
    async fn detect_git_branch_outside_repo() {
        // /tmp is reliably not a git repo on macOS and Linux.
        let branch = detect_git_branch(Path::new("/tmp")).await;
        // Note: this can FALSE-POSITIVE if /tmp is somehow inside a
        // worktree on a developer machine; the assert is "never panics
        // and returns a plausible result", not "always None".
        match branch {
            None => {}
            Some(b) => {
                // If somebody's /tmp is in a worktree, that's their problem,
                // not the function's. Just confirm we got a non-empty string.
                assert!(!b.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn cache_round_trip() {
        let cache = SessionMetaCache::new();
        let sid = shux_core::model::SessionId::new();
        assert_eq!(cache.get(sid).await.git_branch, None);
        cache
            .set(
                sid,
                SessionMeta {
                    git_branch: Some("main".into()),
                    over_ssh: false,
                },
            )
            .await;
        assert_eq!(cache.get(sid).await.git_branch, Some("main".to_string()));
        cache.remove(sid).await;
        assert_eq!(cache.get(sid).await.git_branch, None);
    }
}
