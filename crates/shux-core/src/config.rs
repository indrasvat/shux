//! TOML-driven user configuration with hot reload.
//!
//! Loaded once at daemon start from `${XDG_CONFIG_HOME:-$HOME/.config}/shux/config.toml`.
//! When that file changes on disk, a tokio task watching via `notify`
//! parses the new contents and atomically swaps the live config behind
//! an `ArcSwap`. Readers (status-bar builder, attach handler) call
//! `ConfigHandle::current()` to get a snapshot — no locks, never stale
//! beyond one render tick.
//!
//! Schema:
//!
//! ```toml
//! [appearance]
//! border_style = "rounded"  # thin|thick|double|rounded|ascii|none
//!
//! [keys]
//! prefix = "ctrl-space"     # any "<mod>-<key>" combo crossterm understands
//!
//! [shell]
//! # By default: spawn `$SHELL -l -i`. Override with explicit argv.
//! command = ["zsh", "-l", "-i"]
//! # Extra env injected into every spawned pane.
//! env = { LC_ALL = "en_US.UTF-8" }
//!
//! [statusbar]
//! left  = " ◆ #S "          # tmux-like format strings (#S = session, etc.)
//! right = " %H:%M:%S "
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

/// Top-level config struct. Every section is optional; defaults match
/// the daemon's hardcoded behavior so an empty/missing file is always
/// valid.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub appearance: AppearanceConfig,
    #[serde(default)]
    pub clipboard: ClipboardConfig,
    #[serde(default)]
    pub keys: KeysConfig,
    #[serde(default)]
    pub keybindings: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub program_status: ProgramStatusConfig,
    #[serde(default)]
    pub restore: RestoreConfig,
    #[serde(default)]
    pub scrollback: ScrollbackConfig,
    #[serde(default)]
    pub resume: ResumeConfig,
    #[serde(default)]
    pub shell: ShellConfig,
    #[serde(default)]
    pub snapshot: SnapshotConfig,
    #[serde(default)]
    pub statusbar: StatusBarConfig,
    #[serde(default)]
    pub theme: crate::theme::ThemeConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotConfig {
    pub fonts: SnapshotFontLoading,
    pub idle_seconds: std::num::NonZeroU32,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            fonts: SnapshotFontLoading::Lazy,
            idle_seconds: std::num::NonZeroU32::new(60).expect("positive idle period"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotFontLoading {
    Lazy,
    Eager,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppearanceConfig {
    /// Pane border style. One of: thin, thick, double, rounded, ascii, none.
    #[serde(default = "default_border_style")]
    pub border_style: String,
    /// Whether the status bar uses Nerd Font icons (true) or a curated
    /// Unicode-only set (false). Default ON — shux bundles the full
    /// JetBrains Mono Nerd Font Mono Regular (2.4 MB) so the PNG
    /// rasterizer resolves every NF codepoint out of the box. In live
    /// attach mode the user's terminal font is what decides; if you
    /// see tofu (◻) in your terminal because your terminal font lacks
    /// NF coverage, flip this to false here for the ASCII fallback
    /// (◆ ± ▶ @).
    #[serde(default = "default_nerd_fonts")]
    pub nerd_fonts: bool,

    /// Optional path to a custom primary text font (`.ttf` or `.otf`)
    /// used by the PNG rasterizer (window.snapshot / pane.snapshot /
    /// session.snapshot). When unset, shux uses the bundled
    /// JetBrains Mono Nerd Font Mono Regular. When set, your font
    /// becomes primary and the bundled NF JBM stays in the fallback
    /// chain so any NF glyph your font lacks still resolves via the
    /// bundled font, unless `font_fallbacks` is set explicitly. This is
    /// the only appearance key that changes snapshot cell metrics.
    ///
    /// Doesn't affect live attach rendering (that's whatever font your
    /// terminal is configured to use).
    #[serde(default)]
    pub font: Option<std::path::PathBuf>,

    /// Optional ordered fallback font chain used only by the PNG
    /// rasterizer. Entries are file paths or builtin tokens such as
    /// `builtin:nerd-font`, `builtin:math`, `builtin:symbols`,
    /// `builtin:symbols-legacy`, and `builtin:emoji`. When omitted, shux
    /// uses its default builtin fallback chain. When present, the
    /// configured non-empty list is used exactly after the primary font.
    /// If `font` is unset, bundled JetBrains Mono remains the metrics
    /// anchor and this list only affects fallback glyph coverage.
    #[serde(default)]
    pub font_fallbacks: Option<Vec<String>>,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            border_style: default_border_style(),
            nerd_fonts: default_nerd_fonts(),
            font: None,
            font_fallbacks: None,
        }
    }
}

fn default_border_style() -> String {
    "rounded".to_string()
}
fn default_nerd_fonts() -> bool {
    true
}

/// Built-in root (leaderless) keybinding preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyPreset {
    /// Leader-only: no keys are intercepted without the leader.
    #[default]
    Default,
    /// Restores the legacy bare `Alt-*` root bindings (`Alt-Enter`, `Alt-h/j/k/l`,
    /// `Alt-arrows`, `Alt-|`, `Alt-\`, `Alt--`, `Alt-z`, `Alt-x`, `Alt-Tab`,
    /// `Alt-n/p`, `Alt-1..9`).
    Alt,
}

/// Default leader timeout in milliseconds before an armed leader clears.
pub const DEFAULT_PREFIX_TIMEOUT_MS: u64 = 2000;

/// Default single key that leaves lock mode when `[keys].unlock` is unset.
pub const DEFAULT_UNLOCK_KEY: &str = "f12";

/// Default maximum decoded OSC 52 clipboard write size (1 MiB).
pub const DEFAULT_OSC52_MAX_BYTES: usize = 1_048_576;

/// Hard upper bound for decoded OSC 52 clipboard writes (4 MiB), well inside
/// one attach wire frame after double base64 encoding.
pub const MAX_OSC52_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Policy for OSC 52 clipboard writes emitted by programs running in panes.
/// Clipboard reads (`?`) are always refused regardless of policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Osc52Policy {
    /// Forward validated clipboard writes from the focused pane to the client.
    #[default]
    Write,
    /// Ignore all OSC 52 sequences from pane programs.
    Off,
}

/// `[clipboard]`: OSC 52 clipboard policy for pane programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    /// `"write"` (default) or `"off"`. Reads are always refused.
    pub osc52: Osc52Policy,
    /// Maximum decoded byte size of a single OSC 52 write.
    pub max_bytes: usize,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            osc52: Osc52Policy::Write,
            max_bytes: DEFAULT_OSC52_MAX_BYTES,
        }
    }
}

impl ClipboardConfig {
    /// Effective decoded byte cap, clamped to `[1, MAX_OSC52_MAX_BYTES]`.
    pub fn effective_max_bytes(self) -> usize {
        self.max_bytes.clamp(1, MAX_OSC52_MAX_BYTES)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeysConfig {
    /// Primary leader key, e.g. "ctrl-space", "ctrl-b", "alt-w".
    #[serde(default = "default_prefix")]
    pub prefix: String,
    /// Optional second leader key, e.g. "ctrl-b".
    #[serde(default)]
    pub prefix2: Option<String>,
    /// Milliseconds before an armed leader clears on its own. `0` disables timeout.
    #[serde(default = "default_prefix_timeout_ms")]
    pub prefix_timeout_ms: u64,
    /// Built-in root keybinding preset: `"default"` (leader-only) or `"alt"`.
    #[serde(default)]
    pub preset: KeyPreset,
    /// Single key that leaves lock mode (defaults to `"f12"`, falling back if
    /// `"f12"` is already configured as a leader).
    #[serde(default)]
    pub unlock: Option<String>,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            prefix: default_prefix(),
            prefix2: None,
            prefix_timeout_ms: default_prefix_timeout_ms(),
            preset: KeyPreset::Default,
            unlock: None,
        }
    }
}

fn default_prefix() -> String {
    "ctrl-space".to_string()
}

fn default_prefix_timeout_ms() -> u64 {
    DEFAULT_PREFIX_TIMEOUT_MS
}

/// OSC 7501 program status: programs in a pane report idle / working / done /
/// blocked / error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgramStatusConfig {
    /// Off: no probe reply, no records, nothing published; the terminal
    /// behaves as if the protocol did not exist.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// A status badge leading each pane's border title.
    #[serde(default = "default_true")]
    pub border: bool,
    /// The "N waiting" status-bar segment: panes blocked on you.
    #[serde(default = "default_true")]
    pub status_bar: bool,
}

/// `[restore]`: what comes back after the daemon restarts (issue #329).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreConfig {
    /// Save the workspace and bring it back on the next start: sessions,
    /// windows, the layout, titles, focus, and a fresh shell in each pane's
    /// last directory. Read when the daemon starts. Off neither restores nor
    /// saves, and leaves what was saved for `daemon stop --discard`.
    #[serde(default = "default_true")]
    pub workspace: bool,
    /// Save each pane's scrollback with the workspace and lay it back, in
    /// colour, above the restored shell. Off deletes what was saved.
    #[serde(default = "default_true")]
    pub scrollback: bool,
}

impl Default for RestoreConfig {
    fn default() -> Self {
        Self {
            workspace: true,
            scrollback: true,
        }
    }
}

/// `[scrollback]` limits for history above live viewports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrollbackConfig {
    pub pane_bytes: usize,
    pub total_bytes: usize,
}

impl Default for ScrollbackConfig {
    fn default() -> Self {
        Self {
            pane_bytes: 50_000_000,
            total_bytes: 512_000_000,
        }
    }
}

/// `[resume]`: which programs come back running after a restart (OSC 7577,
/// issue #322). Separate from `[restore]`, which brings back the panes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeConfig {
    /// Resume trusted programs when the workspace is restored. Off, panes come
    /// back as shells; reports are still recorded, so turning it back on
    /// resumes them on the next restart.
    #[serde(default = "default_true")]
    pub programs: bool,
    /// Accept reports while the daemon runs as root.
    #[serde(default)]
    pub allow_root: bool,
    /// Changes to the built-in rules, by rule name (`claude`, `codex`, …).
    #[serde(default)]
    pub trust: std::collections::BTreeMap<String, TrustConfig>,
}

impl Default for ResumeConfig {
    fn default() -> Self {
        Self {
            programs: true,
            allow_root: false,
            trust: Default::default(),
        }
    }
}

/// `[resume.trust.<rule>]`: one change to a built-in rule.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrustConfig {
    /// False: never resume this program.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// The directories it may be resumed in (and below); empty means any.
    #[serde(default)]
    pub dir: Vec<String>,
    /// One flag's action: `"keep"`, `"drop"` or `"refuse"`.
    #[serde(default)]
    pub flags: std::collections::BTreeMap<String, String>,
}

impl Default for ProgramStatusConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            border: true,
            status_bar: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShellConfig {
    /// Override the default shell argv. When empty, the daemon uses
    /// `$SHELL -l -i`.
    ///
    /// This is the *default* — it governs panes that asked for no command of
    /// their own. An explicit argv (`shux new -- vim a.rs`) still runs that.
    /// The program (`command[0]`) is also the shell that interprets a
    /// string-form `command` RPC parameter / `--cmd` line, so a pane opened by
    /// hand and a `--cmd` line cannot end up speaking different shell dialects.
    #[serde(default)]
    pub command: Vec<String>,
    /// Extra env vars to inject into every spawned pane (in addition to
    /// the daemon's TERM_PROGRAM/SHUX/COLORTERM defaults).
    ///
    /// Layered *under* the caller's own environment plan: a pane spawned with
    /// an explicit value for the same variable keeps its value.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatusBarConfig {
    /// Left zone format string. tmux-like placeholders (reserved for a
    /// future format-string interpreter; not yet consumed).
    #[serde(default)]
    pub left: Option<String>,
    #[serde(default)]
    pub center: Option<String>,
    #[serde(default)]
    pub right: Option<String>,
    /// Script-driven segments. Each entry runs `command` (with optional
    /// `env`) every `interval_ms` and uses the captured stdout as a
    /// status-bar segment. Use this with `starship prompt` for
    /// rich prompts, or with any shell snippet for one-shot info.
    #[serde(default)]
    pub segment: Vec<SegmentDef>,
}

/// One script-driven status-bar segment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentDef {
    /// Where to place the segment: "left", "center", or "right".
    #[serde(default = "default_zone")]
    pub zone: String,
    /// argv to spawn. e.g. `["starship", "prompt"]` or `["bash", "-c", "..."]`.
    pub command: Vec<String>,
    /// Extra env vars for the spawn. Useful for one-off overrides.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Inline starship config (TOML text). When set, the runner writes
    /// this into the daemon's private runtime directory at startup (mode
    /// 0600, created with exclusive/no-follow semantics) and exports
    /// `STARSHIP_CONFIG=<that file>` for the spawned command. Lets the
    /// status-bar starship be configured **inside the same shux config
    /// file** as everything else — no second `~/.config/shux/statusbar.toml`
    /// to maintain. The user's actual PS1 starship (`~/.config/starship.toml`)
    /// is unaffected because shux only sets this env for its own spawns.
    /// The status-bar runner also defaults Starship spawns to raw ANSI
    /// output (`STARSHIP_SHELL=cmd`, `TERM=xterm-256color`) unless the
    /// segment's `env` overrides those keys.
    #[serde(default)]
    pub starship_config: Option<String>,
    /// Refresh interval (ms). Lower bound is 100ms; the runner clamps to
    /// avoid spawn storms. Default 2000.
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,
    /// Optional fallback text if the command fails / is missing. Lets
    /// the bar stay pretty even if starship isn't installed. Defaults
    /// to empty (segment renders blank).
    #[serde(default)]
    pub fallback: Option<String>,
}

fn default_zone() -> String {
    "left".to_string()
}
fn default_interval_ms() -> u64 {
    2000
}

/// A live, hot-reloadable handle to the current config. Cheap to clone.
#[derive(Clone, Debug)]
pub struct ConfigHandle {
    inner: Arc<ArcSwap<Config>>,
    notify: Arc<Notify>,
    /// Some load read the file the user wrote (or found none). False while
    /// only the defaults a broken file fell back to are in force.
    loaded: Arc<std::sync::atomic::AtomicBool>,
}

impl ConfigHandle {
    /// Load config from `path`. If the file doesn't exist, returns
    /// `Config::default()`. If it exists but parses incorrectly, returns
    /// `Config::default()` and logs a warning.
    pub fn load_or_default(path: &Path) -> Self {
        let (cfg, loaded) = match try_read_config(path) {
            Ok(cfg) => (cfg, true),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "config: load failed, using defaults");
                (Config::default(), false)
            }
        };
        Self {
            inner: Arc::new(ArcSwap::from(Arc::new(cfg))),
            notify: Arc::new(Notify::new()),
            loaded: Arc::new(std::sync::atomic::AtomicBool::new(loaded)),
        }
    }

    /// Current snapshot. Lock-free.
    pub fn current(&self) -> Arc<Config> {
        self.inner.load_full()
    }

    /// Whether the config in force came from a successful load. A setting
    /// that must fail closed (resuming programs) reads this.
    pub fn loaded(&self) -> bool {
        self.loaded.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Replace the config in-place. Used by the hot-reload watcher.
    pub fn replace(&self, new: Config) {
        self.inner.store(Arc::new(new));
        self.loaded
            .store(true, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Notification fires every time the config is replaced. Consumers
    /// (e.g. the attach render loop) can `.notified().await` and force
    /// a redraw on changes so users see the new border style or status
    /// bar segments instantly.
    pub fn change_notify(&self) -> Arc<Notify> {
        self.notify.clone()
    }
}

/// Default config file path: `$XDG_CONFIG_HOME/shux/config.toml` or
/// `$HOME/.config/shux/config.toml`.
pub fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("shux").join("config.toml");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("shux")
            .join("config.toml");
    }
    PathBuf::from("config.toml")
}

/// A file that exists but cannot be read or parsed.
type LoadError = String;

/// One look at the config file.
enum ConfigFile {
    /// Missing or empty: the defaults, unless an editor is mid-save.
    Absent,
    Present(Result<Box<Config>, LoadError>),
}

fn read_config_file(path: &Path) -> ConfigFile {
    match std::fs::read_to_string(path) {
        Ok(contents) if contents.is_empty() => ConfigFile::Absent,
        Ok(contents) => ConfigFile::Present(
            toml::from_str::<Config>(&contents)
                .map(Box::new)
                .map_err(|e| e.to_string()),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConfigFile::Absent,
        Err(e) => ConfigFile::Present(Err(e.to_string())),
    }
}

/// A missing file is the defaults; anything unreadable is an error.
fn try_read_config(path: &Path) -> Result<Config, LoadError> {
    match read_config_file(path) {
        ConfigFile::Absent => {
            tracing::debug!(path = %path.display(), "config: not present, using defaults");
            Ok(Config::default())
        }
        ConfigFile::Present(read) => read.map(|c| *c),
    }
}

/// How long a missing or empty config file may stay that way before it
/// counts as deleted or emptied. Editors that save by delete-then-write or
/// truncate-then-write leave a short gap.
const DELETE_GRACE: std::time::Duration = std::time::Duration::from_millis(150);

/// [`reload`], but a missing or empty file gets [`DELETE_GRACE`] to be
/// rewritten before it installs the defaults.
async fn reload_settled(path: &Path, handle: &ConfigHandle) {
    let mut file = read_config_file(path);
    if matches!(file, ConfigFile::Absent) {
        #[expect(
            clippy::disallowed_methods,
            reason = "an editor's delete-then-write gap has no event that marks its end"
        )]
        tokio::time::sleep(DELETE_GRACE).await;
        file = read_config_file(path);
    }
    apply_reload(path, file, handle);
}

/// One hot-reload step: re-read `path` and store the result behind `handle`.
/// A file that no longer parses keeps the running config, so a half-saved
/// edit cannot reset every other section to its default.
#[cfg(test)]
fn reload(path: &Path, handle: &ConfigHandle) {
    apply_reload(path, read_config_file(path), handle);
}

fn apply_reload(path: &Path, file: ConfigFile, handle: &ConfigHandle) {
    let read = match file {
        ConfigFile::Absent => Ok(Config::default()),
        ConfigFile::Present(read) => read.map(|c| *c),
    };
    match read {
        Ok(cfg) => {
            handle.replace(cfg);
            tracing::info!("config: reloaded");
        }
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "config: reload failed, keeping the running config");
        }
    }
}

/// A hot-reload watcher armed on a config file: every edit from the moment
/// [`watch_config`] returns is seen, and [`ConfigWatch::run`] applies it.
pub struct ConfigWatch {
    path: PathBuf,
    handle: ConfigHandle,
    rx: tokio::sync::mpsc::Receiver<()>,
    _watcher: notify::RecommendedWatcher,
}

/// Arm a hot-reload watcher for `path`, or `None`, logged, when it cannot be.
/// Armed before returning, so a caller that arms it before it starts serving
/// misses no edit made once it serves.
pub fn watch_config(path: PathBuf, handle: ConfigHandle) -> Option<ConfigWatch> {
    use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

    // Watch the parent directory because editors typically write to a
    // tempfile and atomic-rename it over the real file; watching the
    // file directly would miss the rename event.
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => {
            tracing::warn!("config hot-reload: no parent dir, skipping watcher");
            return None;
        }
    };
    if !parent.exists()
        && let Err(e) = std::fs::create_dir_all(&parent)
    {
        tracing::warn!(error = %e, "config hot-reload: failed to create parent");
        return None;
    }

    // Bridge from notify (sync callback) to a tokio mpsc.
    let (tx, rx) = tokio::sync::mpsc::channel::<()>(8);
    let watch_path = path.clone();
    let mut watcher = match RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                let touches_target = event
                    .paths
                    .iter()
                    .any(|p| p.file_name() == watch_path.file_name());
                if touches_target
                    && matches!(
                        event.kind,
                        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                    )
                {
                    let _ = tx.try_send(());
                }
            }
        },
        notify::Config::default(),
    ) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(error = %e, "config hot-reload: watcher init failed");
            return None;
        }
    };
    if let Err(e) = watcher.watch(&parent, RecursiveMode::NonRecursive) {
        tracing::warn!(error = %e, "config hot-reload: watch attach failed");
        return None;
    }
    tracing::info!(path = %path.display(), "config hot-reload: watching");
    Some(ConfigWatch {
        path,
        handle,
        rx,
        _watcher: watcher,
    })
}

impl ConfigWatch {
    /// Re-parse the file on each edit and store it behind the handle, until
    /// `cancel` fires.
    pub async fn run(mut self, cancel: tokio_util::sync::CancellationToken) {
        // Debounce: editors often emit a flurry of events for a single save.
        // Coalesce to one reload per ~150ms quiet window.
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                ev = self.rx.recv() => {
                    if ev.is_none() { break; }
                    // Drain any extra events that arrived in the same burst.
                    #[expect(clippy::disallowed_methods, reason = "debounce window for one save's burst of events")]
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    while self.rx.try_recv().is_ok() {}
                    reload_settled(&self.path, &self.handle).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_default_config_is_valid() {
        let cfg = Config::default();
        assert_eq!(cfg.appearance.border_style, "rounded");
        assert_eq!(cfg.keys.prefix, "ctrl-space");
        assert_eq!(cfg.keys.prefix2, None);
        assert_eq!(cfg.keys.prefix_timeout_ms, DEFAULT_PREFIX_TIMEOUT_MS);
        assert_eq!(cfg.keys.preset, KeyPreset::Default);
        assert_eq!(cfg.keys.unlock, None);
        assert_eq!(cfg.clipboard.osc52, Osc52Policy::Write);
        assert_eq!(cfg.clipboard.max_bytes, DEFAULT_OSC52_MAX_BYTES);
        assert!(cfg.shell.command.is_empty());
    }

    #[test]
    fn test_parse_keys_and_clipboard_options() {
        let toml = r#"
            [keys]
            prefix = "ctrl-space"
            prefix2 = "ctrl-b"
            prefix_timeout_ms = 1500
            preset = "alt"
            unlock = "ctrl-g"

            [clipboard]
            osc52 = "off"
            max_bytes = 65536
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.keys.prefix, "ctrl-space");
        assert_eq!(cfg.keys.prefix2.as_deref(), Some("ctrl-b"));
        assert_eq!(cfg.keys.prefix_timeout_ms, 1500);
        assert_eq!(cfg.keys.preset, KeyPreset::Alt);
        assert_eq!(cfg.keys.unlock.as_deref(), Some("ctrl-g"));
        assert_eq!(cfg.clipboard.osc52, Osc52Policy::Off);
        assert_eq!(cfg.clipboard.max_bytes, 65536);
    }

    #[test]
    fn test_parse_full_config() {
        let toml = r#"
            [appearance]
            border_style = "double"

            [keys]
            prefix = "ctrl-b"

            [shell]
            command = ["zsh", "-l"]
            env = { LC_ALL = "en_US.UTF-8" }

            [statusbar]
            left = " ◆ #S "
            right = " %H:%M "
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.appearance.border_style, "double");
        assert_eq!(cfg.keys.prefix, "ctrl-b");
        assert_eq!(cfg.shell.command, vec!["zsh", "-l"]);
        assert_eq!(
            cfg.shell.env.get("LC_ALL"),
            Some(&"en_US.UTF-8".to_string())
        );
        assert_eq!(cfg.statusbar.left.as_deref(), Some(" ◆ #S "));
    }

    #[test]
    fn test_load_missing_file_uses_default() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("does-not-exist.toml");
        let h = ConfigHandle::load_or_default(&path);
        let cfg = h.current();
        assert_eq!(cfg.appearance.border_style, "rounded");
    }

    #[test]
    fn only_a_successful_load_counts_as_loaded() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        assert!(
            ConfigHandle::load_or_default(&path).loaded(),
            "no file is a load"
        );
        std::fs::write(&path, "[resume]\nprograms = false\n").unwrap();
        let good = ConfigHandle::load_or_default(&path);
        assert!(good.loaded());
        assert!(!good.current().resume.programs);
        // A broken file falls back to defaults, which turn resume on: a
        // setting that must fail closed asks `loaded` first.
        std::fs::write(&path, "[resume]\nprograms = fals\n").unwrap();
        let broken = ConfigHandle::load_or_default(&path);
        assert!(!broken.loaded());
        assert!(broken.current().resume.programs);
        broken.replace(Config::default());
        assert!(broken.loaded(), "a later good reload counts");
    }

    #[test]
    fn test_replace_updates_snapshot() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let h = ConfigHandle::load_or_default(&path);

        let mut new_cfg = Config::default();
        new_cfg.appearance.border_style = "thick".into();
        h.replace(new_cfg);

        assert_eq!(h.current().appearance.border_style, "thick");
    }

    #[test]
    fn a_malformed_edit_during_hot_reload_keeps_the_running_config() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[keys]\nprefix = \"ctrl-b\"\n[appearance]\nborder_style = \"thin\"\n",
        )
        .unwrap();
        let h = ConfigHandle::load_or_default(&path);
        assert_eq!(h.current().keys.prefix, "ctrl-b");

        // A save mid-edit: one bad key must not reset every other section.
        std::fs::write(
            &path,
            "[keys]\nprefix = \"ctrl-b\"\n[appearance]\nborder_style = 7\n",
        )
        .unwrap();
        reload(&path, &h);
        assert_eq!(h.current().keys.prefix, "ctrl-b");
        assert_eq!(h.current().appearance.border_style, "thin");

        std::fs::write(&path, "[appearance]\nborder_style = \"double\"\n").unwrap();
        reload(&path, &h);
        assert_eq!(h.current().appearance.border_style, "double");
        assert_eq!(
            h.current().keys.prefix,
            "ctrl-space",
            "a valid file still replaces"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_recreated_inside_the_grace_window_never_reads_as_deleted() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[keys]\nprefix = \"ctrl-b\"\n").unwrap();
        let h = ConfigHandle::load_or_default(&path);

        // An editor that saves by delete-then-write.
        std::fs::remove_file(&path).unwrap();
        let (p, hh) = (path.clone(), h.clone());
        let task = tokio::spawn(async move { reload_settled(&p, &hh).await });
        tokio::task::yield_now().await;
        assert_eq!(h.current().keys.prefix, "ctrl-b", "defaults leaked in");
        std::fs::write(&path, "[keys]\nprefix = \"ctrl-a\"\n").unwrap();
        tokio::time::advance(DELETE_GRACE).await;
        task.await.unwrap();
        assert_eq!(
            h.current().keys.prefix,
            "ctrl-a",
            "the recreated file was not read"
        );

        // Still gone after the grace window: that is a real deletion.
        std::fs::remove_file(&path).unwrap();
        let (p, hh) = (path.clone(), h.clone());
        let task = tokio::spawn(async move { reload_settled(&p, &hh).await });
        tokio::task::yield_now().await;
        assert_eq!(
            h.current().keys.prefix,
            "ctrl-a",
            "no grace before the defaults"
        );
        tokio::time::advance(DELETE_GRACE).await;
        task.await.unwrap();
        assert_eq!(h.current().keys.prefix, "ctrl-space");
    }

    /// An editor that saves by truncate-then-write leaves an empty file for a
    /// moment. It parses as all defaults, so it gets the same grace.
    #[tokio::test(start_paused = true)]
    async fn a_file_truncated_inside_the_grace_window_never_reads_as_empty() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[keys]\nprefix = \"ctrl-b\"\n").unwrap();
        let h = ConfigHandle::load_or_default(&path);

        std::fs::write(&path, "").unwrap();
        let (p, hh) = (path.clone(), h.clone());
        let task = tokio::spawn(async move { reload_settled(&p, &hh).await });
        tokio::task::yield_now().await;
        assert_eq!(
            h.current().keys.prefix,
            "ctrl-b",
            "the truncated file installed defaults"
        );
        std::fs::write(&path, "[keys]\nprefix = \"ctrl-a\"\n").unwrap();
        tokio::time::advance(DELETE_GRACE).await;
        task.await.unwrap();
        assert_eq!(h.current().keys.prefix, "ctrl-a");

        // Still empty after the grace window: the user emptied it.
        std::fs::write(&path, "").unwrap();
        let (p, hh) = (path.clone(), h.clone());
        let task = tokio::spawn(async move { reload_settled(&p, &hh).await });
        tokio::time::advance(DELETE_GRACE).await;
        task.await.unwrap();
        assert_eq!(h.current().keys.prefix, "ctrl-space");
    }

    #[test]
    fn deleting_the_config_during_hot_reload_restores_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[keys]\nprefix = \"ctrl-b\"\n").unwrap();
        let h = ConfigHandle::load_or_default(&path);
        std::fs::remove_file(&path).unwrap();
        reload(&path, &h);
        assert_eq!(h.current().keys.prefix, "ctrl-space");
    }

    #[tokio::test]
    async fn test_hot_reload_picks_up_file_change() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[appearance]\nborder_style = \"thin\"\n").unwrap();

        let h = ConfigHandle::load_or_default(&path);
        assert_eq!(h.current().appearance.border_style, "thin");

        let cancel = tokio_util::sync::CancellationToken::new();
        let watch = watch_config(path.clone(), h.clone()).expect("watcher armed");
        tokio::spawn(watch.run(cancel.clone()));

        // Armed once `watch_config` returns: the one save after it is seen.
        std::fs::write(&path, "[appearance]\nborder_style = \"double\"\n").unwrap();
        shux_testkit::wait_until_async("hot reload to pick up the file change", || {
            let landed = h.current().appearance.border_style == "double";
            async move { landed }
        })
        .await;
        cancel.cancel();
    }
}
