//! `shux config validate` — line-numbered diagnostics for the user
//! `~/.config/shux/config.toml` plus every inline `starship_config`
//! string nested under `[[statusbar.segment]]`.
//!
//! Exit code is 0 when the file is empty / valid, 1 when at least one
//! diagnostic was emitted. The CLI dispatcher in `main.rs` translates
//! that into `std::process::exit(1)` so shell pipelines can branch on
//! validation status.

use std::path::{Path, PathBuf};

use crate::style;

// ─── Strict mirror schema ────────────────────────────────────────────
//
// The runtime `Config` in shux-core is intentionally lenient — extra
// keys are silently ignored so a typo never bricks a user's daemon
// startup. The validator wants the *opposite* discipline: a field
// like `[appearence]` (typo) or `borderstyle = "rounded"` (missing
// underscore) MUST surface, otherwise `shux config validate` cheerfully
// reports success while the user's intent is being thrown away.
//
// We keep the strict mirror here, in the binary crate, so the daemon's
// schema stays lenient. Both shapes share the toml file format; the
// strict variant adds `deny_unknown_fields` everywhere AND keeps the
// same `#[serde(default)]` so missing sections still parse.
#[expect(
    dead_code,
    reason = "the strict schema is only deserialized into, never read"
)]
mod strict {
    use serde::Deserialize;
    use std::collections::HashMap;

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Config {
        #[serde(default)]
        pub appearance: Appearance,
        #[serde(default)]
        pub clipboard: Clipboard,
        #[serde(default)]
        pub keys: Keys,
        #[serde(default)]
        pub keybindings: HashMap<String, String>,
        #[serde(default)]
        pub program_status: ProgramStatus,
        #[serde(default)]
        pub restore: Restore,
        #[serde(default)]
        pub scrollback: Scrollback,
        #[serde(default)]
        pub resume: Resume,
        #[serde(default)]
        pub shell: Shell,
        #[serde(default)]
        pub snapshot: Snapshot,
        #[serde(default)]
        pub statusbar: StatusBar,
        #[serde(default)]
        pub theme: Theme,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct Snapshot {
        pub fonts: Option<shux_core::config::SnapshotFontLoading>,
        pub idle_seconds: Option<std::num::NonZeroU32>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Restore {
        #[serde(default)]
        pub workspace: Option<bool>,
        #[serde(default)]
        pub scrollback: Option<bool>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct Scrollback {
        pub pane_bytes: Option<usize>,
        pub total_bytes: Option<usize>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Resume {
        #[serde(default)]
        pub programs: Option<bool>,
        #[serde(default)]
        pub allow_root: Option<bool>,
        #[serde(default)]
        pub trust: std::collections::BTreeMap<String, Trust>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Trust {
        #[serde(default)]
        pub enabled: Option<bool>,
        #[serde(default)]
        pub dir: Vec<String>,
        #[serde(default)]
        pub flags: std::collections::BTreeMap<String, FlagAction>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum FlagAction {
        Keep,
        Drop,
        Refuse,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ProgramStatus {
        #[serde(default)]
        pub enabled: Option<bool>,
        #[serde(default)]
        pub border: Option<bool>,
        #[serde(default)]
        pub status_bar: Option<bool>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Appearance {
        #[serde(default)]
        pub border_style: Option<String>,
        #[serde(default)]
        pub nerd_fonts: Option<bool>,
        #[serde(default)]
        pub font: Option<String>,
        #[serde(default)]
        pub font_fallbacks: Option<Vec<String>>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Clipboard {
        #[serde(default)]
        pub osc52: Option<shux_core::config::Osc52Policy>,
        #[serde(default)]
        pub max_bytes: Option<usize>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Keys {
        #[serde(default)]
        pub prefix: Option<String>,
        #[serde(default)]
        pub prefix2: Option<String>,
        #[serde(default)]
        pub prefix_timeout_ms: Option<u64>,
        #[serde(default)]
        pub preset: Option<shux_core::config::KeyPreset>,
        #[serde(default)]
        pub unlock: Option<String>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Shell {
        #[serde(default)]
        pub command: Vec<String>,
        #[serde(default)]
        pub env: HashMap<String, String>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct StatusBar {
        #[serde(default)]
        pub left: Option<String>,
        #[serde(default)]
        pub center: Option<String>,
        #[serde(default)]
        pub right: Option<String>,
        #[serde(default)]
        pub segment: Vec<Segment>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Segment {
        #[serde(default)]
        pub zone: Option<String>,
        // `command` is REQUIRED in the runtime schema
        // (`SegmentDef::command: Vec<String>` with no `#[serde(default)]`),
        // so a strict-mirror default would let `shux config validate`
        // pass a config the daemon rejects at startup. Council review,
        // PR #46.
        pub command: Vec<String>,
        #[serde(default)]
        pub env: HashMap<String, String>,
        #[serde(default)]
        pub starship_config: Option<String>,
        #[serde(default)]
        pub interval_ms: Option<u64>,
        #[serde(default)]
        pub fallback: Option<String>,
    }

    #[derive(Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Theme {
        #[serde(default)]
        pub border_focused: Option<HexColor>,
        #[serde(default)]
        pub border_unfocused: Option<HexColor>,
        #[serde(default)]
        pub status_bg: Option<HexColor>,
        #[serde(default)]
        pub status_fg: Option<HexColor>,
        #[serde(default)]
        pub status_accent: Option<HexColor>,
        #[serde(default)]
        pub status_muted: Option<HexColor>,
        #[serde(default)]
        pub status_branch: Option<HexColor>,
        #[serde(default)]
        pub status_ok: Option<HexColor>,
        #[serde(default)]
        pub status_error: Option<HexColor>,
        #[serde(default)]
        pub status_attention: Option<HexColor>,
        #[serde(default)]
        pub status_shared: Option<HexColor>,
    }

    /// A `#rrggbb` colour. The daemon falls back to the default for anything
    /// else, so this is where a typo has to be caught.
    #[derive(Debug)]
    pub struct HexColor;

    impl<'de> Deserialize<'de> for HexColor {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            let s = String::deserialize(d)?;
            shux_core::theme::parse_hex(&s)
                .map(|_| HexColor)
                .ok_or_else(|| {
                    serde::de::Error::custom(format!("{s:?} is not a hex colour like #74c7ec"))
                })
        }
    }
}

/// One diagnostic, ready to print.
#[derive(Debug, Clone)]
pub struct Diagnostic {
    /// Display path of the file the error came from.
    pub file: PathBuf,
    /// 1-based line number; `None` when the error has no span (rare).
    pub line: Option<usize>,
    /// 1-based column number; only meaningful when `line.is_some()`.
    pub column: Option<usize>,
    /// Free-form context string ("appearance" / "statusbar.segment[2]
    /// .starship_config") describing where in the document the error
    /// surfaced. Empty for top-level errors.
    pub context: String,
    /// Human-readable message.
    pub message: String,
}

/// Convert a byte offset inside `content` into a 1-based (line, column)
/// pair. Used to translate `toml::de::Error` spans into editor-friendly
/// coordinates. Tab characters count as one column — matching what
/// most editors show.
fn byte_to_line_col(content: &str, byte_offset: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut col = 1usize;
    let bytes = content.as_bytes();
    let target = byte_offset.min(bytes.len());
    for &b in &bytes[..target] {
        if b == b'\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn validate_font_fallbacks(path: &Path, fallbacks: &[String], diags: &mut Vec<Diagnostic>) {
    if fallbacks.is_empty() {
        diags.push(Diagnostic {
            file: path.to_path_buf(),
            line: None,
            column: None,
            context: "appearance.font_fallbacks".to_string(),
            message: "font_fallbacks must not be empty; omit it to use the default fallback chain"
                .to_string(),
        });
        return;
    }

    for spec in fallbacks {
        if shux_raster::builtin_font_bytes(spec).is_some() {
            continue;
        }
        if spec.starts_with("builtin:") {
            diags.push(Diagnostic {
                file: path.to_path_buf(),
                line: None,
                column: None,
                context: "appearance.font_fallbacks".to_string(),
                message: format!(
                    "unknown builtin font token {spec:?}; expected one of {}",
                    shux_raster::DEFAULT_FALLBACK_FONT_SPECS.join(", ")
                ),
            });
        } else if !Path::new(spec).is_file() {
            diags.push(Diagnostic {
                file: path.to_path_buf(),
                line: None,
                column: None,
                context: "appearance.font_fallbacks".to_string(),
                message: format!("fallback font path does not exist or is not a file: {spec}"),
            });
        }
    }
}

/// Locate the `starship_config = """..."""` block belonging to the
/// `segment_index`-th `[[statusbar.segment]]` header in the file.
/// Returns the 1-based outer line on which the triple-quoted string
/// body STARTS — i.e. the line after the opening `"""`.
///
/// This is a deliberately small heuristic — a line scanner rather than
/// a full TOML round-trip — but it tracks the **segment** index, not
/// the count of starship blocks. Counting blocks would be wrong when
/// an earlier segment has no `starship_config`: index 1 would target
/// the only block in the document instead of returning `None` for an
/// orphan inner-TOML error.
///
/// Returns `None` when the segment has no inline `starship_config` (or
/// uses a non-multiline form) — the caller falls back to reporting
/// without an outer line.
fn find_starship_config_start_line(content: &str, segment_index: usize) -> Option<usize> {
    // -1 means "before any [[statusbar.segment]] header has been seen".
    let mut current_segment: i64 = -1;
    for (line_idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        // A new statusbar.segment table header bumps the segment cursor.
        if trimmed == "[[statusbar.segment]]" {
            current_segment += 1;
            continue;
        }
        // `starship_config = """` lines belong to whatever segment we
        // are currently inside.
        if current_segment >= 0 && (current_segment as usize) == segment_index {
            let lstripped = line.trim_start();
            if lstripped.starts_with("starship_config")
                && let Some(eq_pos) = lstripped.find('=')
            {
                let after = lstripped[eq_pos + 1..].trim_start();
                if after.starts_with("\"\"\"") {
                    // 0-based line index → 1-based line + skip opener.
                    return Some(line_idx + 2);
                }
            }
        }
    }
    None
}

/// Validate one config file. Returns the collected diagnostics; the
/// caller decides how to render them and what exit code to use.
pub fn validate(path: &Path) -> std::io::Result<Vec<Diagnostic>> {
    let mut diags = Vec::new();
    let content = std::fs::read_to_string(path)?;

    // ----- Stage 1: parse the outer config (strict — denies unknown keys) -----
    match toml::from_str::<strict::Config>(&content) {
        Ok(cfg) => {
            // Stage 2 only runs if the outer parse succeeded — there's
            // no point validating inner snippets when we cannot even
            // locate them.
            for (idx, segment) in cfg.statusbar.segment.iter().enumerate() {
                let Some(starship_text) = segment.starship_config.as_deref() else {
                    continue;
                };
                if let Err(err) = toml::from_str::<toml::Value>(starship_text) {
                    let outer_line_offset =
                        find_starship_config_start_line(&content, idx).unwrap_or(0);
                    let (inner_line, inner_col) = err
                        .span()
                        .map(|s| byte_to_line_col(starship_text, s.start))
                        .unwrap_or((1, 1));
                    let line = if outer_line_offset > 0 {
                        // Map inner (line, col) into outer file. Inner
                        // line 1 lands on outer_line_offset.
                        Some(outer_line_offset + inner_line - 1)
                    } else {
                        None
                    };
                    diags.push(Diagnostic {
                        file: path.to_path_buf(),
                        line,
                        column: line.map(|_| inner_col),
                        context: format!("statusbar.segment[{idx}].starship_config"),
                        message: err.message().to_string(),
                    });
                }
            }
            let mut keys = shux_core::config::KeysConfig::default();
            if let Some(prefix) = cfg.keys.prefix.as_ref() {
                keys.prefix = prefix.clone();
            }
            keys.prefix2 = cfg.keys.prefix2.clone();
            if let Some(timeout) = cfg.keys.prefix_timeout_ms {
                keys.prefix_timeout_ms = timeout;
            }
            if let Some(preset) = cfg.keys.preset {
                keys.preset = preset;
            }
            if let Some(unlock) = cfg.keys.unlock.as_ref() {
                keys.unlock = unlock.clone();
            }
            if let Err(err) = shux_ui::KeybindingRegistry::from_config(&keys, &cfg.keybindings) {
                diags.push(Diagnostic {
                    file: path.to_path_buf(),
                    line: None,
                    column: None,
                    context: "keybindings".to_string(),
                    message: format!("{err:?}"),
                });
            }
            if let Some(max_bytes) = cfg.clipboard.max_bytes
                && (max_bytes == 0 || max_bytes > shux_core::config::MAX_OSC52_MAX_BYTES)
            {
                diags.push(Diagnostic {
                    file: path.to_path_buf(),
                    line: None,
                    column: None,
                    context: "clipboard.max_bytes".to_string(),
                    message: format!(
                        "max_bytes must be between 1 and {}",
                        shux_core::config::MAX_OSC52_MAX_BYTES
                    ),
                });
            }
            if let Some(fallbacks) = cfg.appearance.font_fallbacks.as_ref() {
                validate_font_fallbacks(path, fallbacks, &mut diags);
            }
            for (name, trust) in &cfg.resume.trust {
                let flags = trust.flags.keys();
                for message in crate::program_resume::trust_mistakes(name, &trust.dir, flags) {
                    diags.push(Diagnostic {
                        file: path.to_path_buf(),
                        line: None,
                        column: None,
                        context: format!("resume.trust.{name}"),
                        message,
                    });
                }
            }
        }
        Err(err) => {
            let (line, col) = err
                .span()
                .map(|s| byte_to_line_col(&content, s.start))
                .map(|(l, c)| (Some(l), Some(c)))
                .unwrap_or((None, None));
            diags.push(Diagnostic {
                file: path.to_path_buf(),
                line,
                column: col,
                context: String::new(),
                message: err.message().to_string(),
            });
        }
    }

    Ok(diags)
}

/// Render diagnostics to stderr in the canonical `path:line:col:
/// context: message` shape. Returns 0 if no diagnostics, 1 otherwise.
pub fn print_diagnostics(diags: &[Diagnostic], path: &Path) -> Result<i32, style::OutputError> {
    use std::io::Write;
    let mut err = std::io::stderr().lock();

    if diags.is_empty() {
        // Use stdout for the "ok" message — pairs nicely with `&&`.
        style::print_success("Config valid:", path.display().to_string().as_str(), None)?;
        return Ok(0);
    }

    for d in diags {
        let mut prefix = format!("{}", d.file.display());
        if let (Some(l), Some(c)) = (d.line, d.column) {
            prefix.push_str(&format!(":{l}:{c}"));
        }
        if !d.context.is_empty() {
            prefix.push_str(&format!(": [{}]", d.context));
        }
        let _ = writeln!(
            err,
            "{} {}: {}",
            style::error("\u{2717}"),
            prefix,
            d.message,
        );
    }

    let n = diags.len();
    let _ = writeln!(
        err,
        "\n{} {} {} found.",
        style::error("\u{2717}"),
        n,
        if n == 1 { "error" } else { "errors" }
    );
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use tempfile::NamedTempFile;

    fn write_tmp(contents: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        f
    }

    #[test]
    fn validate_empty_file_is_ok() {
        let f = write_tmp("");
        let diags = validate(f.path()).unwrap();
        assert!(diags.is_empty());
    }

    #[test]
    fn validate_default_config_is_ok() {
        // The DEFAULT_CONFIG_TOML in cli.rs is the canonical happy
        // path — the validator must accept it. We pull a minimal
        // representative subset here so the test does not depend on
        // the cli module.
        let f = write_tmp(
            r#"
[appearance]
border_style = "rounded"

[keys]
prefix = "ctrl-space"

[[statusbar.segment]]
zone = "left"
command = ["echo", "hi"]
interval_ms = 2000
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }

    #[test]
    fn validate_accepts_keybinding_overrides() {
        let f = write_tmp(
            r#"
[keys]
prefix = "ctrl-a"

[keybindings]
"alt-left" = "focus-left"
"prefix c" = "new-window"
"ctrl-a [" = "copy-mode"
"prefix d" = "detach"
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }

    #[test]
    fn validate_accepts_new_keys_and_clipboard_sections() {
        let f = write_tmp(
            r#"
[keys]
prefix = "ctrl-space"
prefix2 = "ctrl-b"
prefix_timeout_ms = 1500
preset = "alt"
unlock = "ctrl-g"

[keybindings]
"alt-x" = "none"
"prefix g" = "lock"

[clipboard]
osc52 = "write"
max_bytes = 262144
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }

    #[test]
    fn validate_rejects_bad_clipboard_and_duplicate_leader() {
        let bad_cap = write_tmp("[clipboard]\nmax_bytes = 0\n");
        assert_eq!(validate(bad_cap.path()).unwrap().len(), 1);
        let huge_cap = write_tmp("[clipboard]\nmax_bytes = 99999999\n");
        assert_eq!(validate(huge_cap.path()).unwrap().len(), 1);
        let dup_leader = write_tmp("[keys]\nprefix = \"ctrl-b\"\nprefix2 = \"ctrl-b\"\n");
        assert_eq!(validate(dup_leader.path()).unwrap().len(), 1);
    }

    #[test]
    fn validate_rejects_unknown_keybinding_action() {
        let f = write_tmp(
            r#"
[keybindings]
"alt-x" = "launch-moon"
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].context, "keybindings");
        assert!(diags[0].message.contains("UnknownAction"));
    }

    /// End-to-end regression: the exact bytes emitted by
    /// `shux config init` (via `cli::DEFAULT_CONFIG_TOML`) must validate
    /// cleanly. Caught the original PR #46 drift where `nerd_fonts` was
    /// in the template + runtime schema but missing from the strict
    /// mirror, so users running `shux config validate` against an
    /// `init`-generated file saw spurious "unknown field" errors.
    /// Future fields added to the template MUST also be added to
    /// `strict::Appearance` or this test fails.
    #[test]
    fn validate_emitted_default_config_is_ok() {
        let f = write_tmp(crate::cli::DEFAULT_CONFIG_TOML);
        let diags = validate(f.path()).unwrap();
        assert!(
            diags.is_empty(),
            "DEFAULT_CONFIG_TOML emitted by `shux config init` failed validation. \
             Strict mirror in config_validate.rs has drifted from the template. \
             Diagnostics: {diags:?}",
        );
    }

    #[test]
    fn emitted_default_starship_segment_requests_raw_ansi_output() {
        let cfg: strict::Config = toml::from_str(crate::cli::DEFAULT_CONFIG_TOML)
            .expect("DEFAULT_CONFIG_TOML should parse through strict mirror");
        let segment = cfg
            .statusbar
            .segment
            .iter()
            .find(|segment| segment.command == ["starship", "prompt"])
            .expect("default config should include a starship prompt segment");

        assert_eq!(
            segment.env.get("STARSHIP_SHELL").map(String::as_str),
            Some("cmd")
        );
        assert_eq!(
            segment.env.get("TERM").map(String::as_str),
            Some("xterm-256color")
        );
    }

    /// Feature-maxed `[appearance]`: every documented key set. Asserts
    /// the strict mirror accepts the full schema surface, not just the
    /// minimal happy path.
    #[test]
    fn validate_maximal_appearance_block_is_ok() {
        let f = write_tmp(
            r#"
[appearance]
border_style = "rounded"
nerd_fonts = true
font = "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf"
font_fallbacks = ["builtin:nerd-font", "builtin:math", "builtin:symbols", "builtin:symbols-legacy", "builtin:emoji"]
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert!(diags.is_empty(), "diagnostics: {diags:?}");
    }

    #[test]
    fn validate_rejects_invalid_font_fallbacks_type() {
        let f = write_tmp(
            r#"
[appearance]
font_fallbacks = "builtin:symbols"
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].context, "");
        assert!(
            diags[0].message.contains("invalid type")
                || diags[0].message.contains("expected a sequence"),
            "unexpected diagnostic: {:?}",
            diags[0]
        );
    }

    #[test]
    fn validate_rejects_empty_font_fallbacks() {
        let f = write_tmp(
            r#"
[appearance]
font_fallbacks = []
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].context, "appearance.font_fallbacks");
        assert!(
            diags[0].message.contains("must not be empty"),
            "unexpected diagnostic: {:?}",
            diags[0]
        );
    }

    #[test]
    fn validate_rejects_unknown_builtin_font_fallback() {
        let f = write_tmp(
            r#"
[appearance]
font_fallbacks = ["builtin:symbol"]
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].context, "appearance.font_fallbacks");
        assert!(
            diags[0].message.contains("unknown builtin font token"),
            "unexpected diagnostic: {:?}",
            diags[0]
        );
    }

    #[test]
    fn validate_rejects_missing_font_fallback_path() {
        let f = write_tmp(
            r#"
[appearance]
font_fallbacks = ["/tmp/this-shux-font-fallback-does-not-exist.ttf"]
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].context, "appearance.font_fallbacks");
        assert!(
            diags[0].message.contains("does not exist"),
            "unexpected diagnostic: {:?}",
            diags[0]
        );
    }

    #[test]
    fn validate_program_status_block() {
        let ok = write_tmp("[program_status]\nenabled = true\nborder = false\nstatus_bar = true\n");
        let diags = validate(ok.path()).unwrap();
        assert!(diags.is_empty(), "diagnostics: {diags:?}");
        for bad in [
            "[program_status]\nborder = \"yes\"\n",
            "[program_status]\nstale_guard = true\n",
        ] {
            let f = write_tmp(bad);
            assert!(!validate(f.path()).unwrap().is_empty(), "accepted: {bad}");
        }
    }

    /// The daemon falls back to the default for a colour it cannot parse, so
    /// validate is the only place a typo surfaces.
    #[test]
    fn validate_rejects_theme_colours_that_are_not_hex() {
        for bad in ["#zz", "#12345", "red", "#74c7ecff"] {
            for key in ["border_focused", "status_attention", "status_ok"] {
                let f = write_tmp(&format!("[theme]\n{key} = \"{bad}\"\n"));
                let diags = validate(f.path()).unwrap();
                assert!(!diags.is_empty(), "accepted {key} = {bad:?}");
            }
        }
    }

    /// Same audit for `[theme]`: `status_muted` and `status_branch`
    /// landed in the runtime schema after the strict mirror was
    /// written and silently drifted.
    #[test]
    fn validate_maximal_theme_block_is_ok() {
        let f = write_tmp(
            r##"
[theme]
border_focused   = "#74c7ec"
border_unfocused = "#5b6078"
status_bg        = "#1e2030"
status_fg        = "#cad3f5"
status_accent    = "#74c7ec"
status_muted     = "#6e738d"
status_branch    = "#c6a0f6"
status_ok        = "#a6da95"
status_error     = "#ed8796"
status_attention = "#eed49f"
status_shared    = "#f5a97f"
"##,
        );
        let diags = validate(f.path()).unwrap();
        assert!(diags.is_empty(), "diagnostics: {diags:?}");
    }

    /// Council review caught: the strict mirror had
    /// `#[serde(default)] command: Vec<String>` but the runtime
    /// `SegmentDef::command: Vec<String>` is REQUIRED (no default).
    /// `shux config validate` was accepting segments the daemon would
    /// reject at startup. With the default removed, a segment missing
    /// `command` must now fail validation.
    #[test]
    fn validate_rejects_segment_without_required_command() {
        let f = write_tmp(
            r#"
[[statusbar.segment]]
zone = "left"
interval_ms = 2000
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert_eq!(
            diags.len(),
            1,
            "missing `command` should produce exactly one diagnostic, got: {diags:?}"
        );
    }

    #[test]
    fn validate_rejects_nerd_fonts_type_error() {
        // Defensive: validator must still catch wrong types, not just
        // accept any value under the now-known field name.
        let f = write_tmp(
            r#"
[appearance]
nerd_fonts = "yes"
"#,
        );
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1, "diags: {diags:?}");
    }

    #[test]
    fn validate_top_level_typo_reports_line_col() {
        let f = write_tmp("[appearance]\nborder_style 42\n");
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert!(diags[0].line.is_some());
        assert!(diags[0].column.is_some());
        // Error lives on line 2 ("border_style 42" — missing `=`).
        assert_eq!(diags[0].line, Some(2));
    }

    #[test]
    fn validate_unknown_field_with_invalid_value() {
        let f = write_tmp("[appearance]\nborder_style = 42\n");
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        // `42` is on line 2 — the integer is at column 16.
        assert_eq!(diags[0].line, Some(2));
    }

    #[test]
    fn validate_inner_starship_config_with_bad_toml() {
        let cfg = r#"
[[statusbar.segment]]
zone = "left"
command = ["starship", "prompt"]
interval_ms = 1000
starship_config = """
[character]
this is not valid toml
"""
"#;
        let f = write_tmp(cfg);
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1, "expected one inner-TOML diagnostic");
        let d = &diags[0];
        assert!(
            d.context.contains("statusbar.segment[0].starship_config"),
            "context: {}",
            d.context
        );
        // Layout of the test config (1-based outer lines):
        //   1: (blank)
        //   2: [[statusbar.segment]]
        //   3: zone = ...
        //   4: command = ...
        //   5: interval_ms = ...
        //   6: starship_config = """          <- opening fence
        //   7: [character]                    <- inner line 1
        //   8: this is not valid toml         <- inner line 2 (error)
        //   9: """
        // outer_line_offset for segment 0 is 7 (line after the fence),
        // inner_line is 2, mapped → 7 + 2 - 1 = 8.
        assert_eq!(d.line, Some(8), "diag: {d:?}");
    }

    #[test]
    fn validate_two_segments_only_one_invalid_inner() {
        let cfg = r#"
[[statusbar.segment]]
zone = "left"
command = ["echo", "first"]
starship_config = """
[character]
success_symbol = "❯"
"""

[[statusbar.segment]]
zone = "right"
command = ["echo", "second"]
starship_config = """
not = ok
not = ok
"""
"#;
        let f = write_tmp(cfg);
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert!(
            diags[0]
                .context
                .contains("statusbar.segment[1].starship_config")
        );
    }

    #[test]
    fn print_diagnostics_returns_correct_exit_code() {
        let f = write_tmp("");
        let path = f.path();
        let none: Vec<Diagnostic> = Vec::new();
        assert_eq!(print_diagnostics(&none, path).unwrap(), 0);

        let one = vec![Diagnostic {
            file: path.to_path_buf(),
            line: Some(1),
            column: Some(1),
            context: String::new(),
            message: "fake".to_string(),
        }];
        assert_eq!(print_diagnostics(&one, path).unwrap(), 1);
    }

    #[test]
    fn byte_to_line_col_basic() {
        let s = "hello\nworld\n!";
        assert_eq!(byte_to_line_col(s, 0), (1, 1));
        assert_eq!(byte_to_line_col(s, 5), (1, 6));
        assert_eq!(byte_to_line_col(s, 6), (2, 1));
        assert_eq!(byte_to_line_col(s, 12), (3, 1));
    }

    #[test]
    fn find_starship_block_handles_multiple_segments() {
        let cfg = "\n[[statusbar.segment]]\nstarship_config = \"\"\"\nx\n\"\"\"\n\n[[statusbar.segment]]\nstarship_config = \"\"\"\ny\n\"\"\"\n";
        // First segment opens on line 3 → content line 4
        assert_eq!(find_starship_config_start_line(cfg, 0), Some(4));
        // Second segment opens on line 8 → content line 9
        assert_eq!(find_starship_config_start_line(cfg, 1), Some(9));
        // Out of range
        assert_eq!(find_starship_config_start_line(cfg, 2), None);
    }

    /// Regression for codex P2 finding: when an EARLIER segment lacks
    /// `starship_config`, the per-occurrence counting heuristic would
    /// either point at the wrong segment or return None spuriously. The
    /// fixed implementation tracks segment index by counting
    /// `[[statusbar.segment]]` headers, so it correctly resolves the
    /// later segment's block.
    #[test]
    fn find_starship_block_skips_starship_less_segments() {
        let cfg = "\
[[statusbar.segment]]
zone = \"left\"
command = [\"echo\", \"first\"]

[[statusbar.segment]]
zone = \"right\"
command = [\"starship\", \"prompt\"]
starship_config = \"\"\"
[character]
\"\"\"
";
        // Segment 0 has no inline starship — should be None.
        assert_eq!(find_starship_config_start_line(cfg, 0), None);
        // Segment 1's `"""` opens on line 8 → content starts at line 9.
        assert_eq!(find_starship_config_start_line(cfg, 1), Some(9));
    }

    /// Validator must reject typo'd top-level sections, e.g. the user
    /// types `[appearence]` instead of `[appearance]`. The lenient
    /// runtime parser silently ignores such keys, so the validator's
    /// strict mirror is the only thing that catches it.
    #[test]
    fn validate_unknown_top_level_section_is_rejected() {
        let f = write_tmp("[appearence]\nborder_style = \"thick\"\n");
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1, "expected one diagnostic");
        assert!(
            diags[0].message.contains("appearence"),
            "diag message should name the offending key: {}",
            diags[0].message
        );
    }

    /// Same as above but for a typo'd field inside a known section
    /// (`borderstyle` missing the underscore). Without
    /// `deny_unknown_fields` this would parse cleanly and the daemon
    /// would silently use the default border style.
    #[test]
    fn validate_unknown_field_in_section_is_rejected() {
        let f = write_tmp("[appearance]\nborderstyle = \"thick\"\n");
        let diags = validate(f.path()).unwrap();
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("borderstyle"));
    }
}
