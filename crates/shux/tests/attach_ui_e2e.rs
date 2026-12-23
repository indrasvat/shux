//! End-to-end: what the attach UI draws for the help overlay and the copy-mode
//! cursor (issue #224).
//!
//! The real attach client runs inside a host shux pane, so its output is the
//! host pane's screen, read back with `pane capture`. Real daemon, real config
//! file, real PTYs, real keystrokes. The target pane prints the colour probe
//! (truecolor + 256-indexed + basic ANSI) so a monochrome regression cannot pass.

use std::path::PathBuf;
use std::process::{Command, Output};

use shux_testkit::wait_until;

/// The probe, then a wide-character line, then park.
const TARGET_SCRIPT: &str = "printf '\\033[38;2;120;220;180mTRUECOLOR\\033[0m \
    \\033[38;5;208mINDEXED\\033[0m \\033[34mBASIC\\033[0m\\n\\346\\274\\242\\345\\255\\227WIDE\\n'; \
    exec sleep 900";

/// `ctrl-a`, because the default `ctrl-space` is NUL, the one byte
/// `pane send-keys` will not carry into a pane.
fn keys_config(prefix: &str) -> String {
    format!("[keys]\nprefix = \"{prefix}\"\n")
}

struct Env {
    bin: PathBuf,
    root: tempfile::TempDir,
    sessions: Vec<String>,
    host_pane: String,
}

impl Env {
    /// A target session running the probe, and a 100x40 host pane with the
    /// attach client running in it, attached and drawing.
    fn attached(config_toml: &str) -> Self {
        Self::attached_with(config_toml, "", "")
    }

    /// [`Self::attached`], with `env_vars` before the client's command line
    /// and `redirect` after it, `{root}` in it naming the test's root.
    fn attached_with(config_toml: &str, env_vars: &str, redirect: &str) -> Self {
        Self::attached_with_target(
            config_toml,
            env_vars,
            redirect,
            &["/bin/sh", "-c", TARGET_SCRIPT],
            Some("INDEXED"),
        )
    }

    fn attached_with_target(
        config_toml: &str,
        env_vars: &str,
        redirect: &str,
        target_argv: &[&str],
        wait_needle: Option<&str>,
    ) -> Self {
        let root = tempfile::tempdir().expect("temp root");
        for sub in ["runtime", "config/shux", "state", "work"] {
            std::fs::create_dir_all(root.path().join(sub)).expect("mkdir");
        }
        let mut env = Self {
            bin: PathBuf::from(env!("CARGO_BIN_EXE_shux")),
            root,
            sessions: Vec::new(),
            host_pane: String::new(),
        };
        env.write_config(config_toml);
        env.host_pane = env.session_with_argv("host", &["/bin/sh"]);
        // Wide enough that the status bar never truncates the pane count the
        // wait below needs: it also carries the git branch and window name.
        env.ok(&[
            "pane", "set-size", "-s", "host", "--cols", "100", "--rows", "40",
        ]);
        env.session_with_argv("target", target_argv);

        let bin = env.bin.display().to_string();
        let root = env.root.path().display().to_string();
        let redirect = redirect.replace("{root}", &root);
        // Job control off: under load the host shell's setpgid for the client
        // can fail, leaving it outside the terminal's foreground group.
        env.send_keys(&format!(
            "set +m; XDG_RUNTIME_DIR={root}/runtime XDG_CONFIG_HOME={root}/config {env_vars} \
             {bin} session attach target {redirect}\n"
        ));
        // Only the attached UI draws the pane count; the shell's echo of the
        // command line cannot contain it.
        env.wait_for("1 pane");
        if let Some(needle) = wait_needle {
            env.wait_for(needle);
        }
        env
    }

    /// Validated: a config that does not parse is loaded as defaults with a
    /// warning nobody reads, and every assertion here would then be about
    /// `ctrl-space`.
    #[track_caller]
    fn write_config(&self, config_toml: &str) {
        let config = self.root.path().join("config/shux/config.toml");
        let pending = config.with_extension("toml.new");
        std::fs::write(&pending, config_toml).expect("write config update");
        std::fs::rename(pending, config).expect("publish config update");
        let out = self.run(&["config", "validate"]);
        assert!(
            out.status.success(),
            "fixture config.toml is invalid:\n{}\n--- config.toml ---\n{config_toml}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn shux(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.env("XDG_RUNTIME_DIR", self.root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env_remove("SHUX_SOCKET")
            .env("NO_COLOR", "1")
            .env("SHELL", "/bin/sh")
            .current_dir(self.root.path().join("work"));
        // A git hook exports these, and the status bar's git segment would then
        // describe this repository instead of the test's scratch directory.
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
        ] {
            cmd.env_remove(var);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.shux().args(args).output().expect("spawn shux")
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    #[track_caller]
    fn session_with_argv(&mut self, name: &str, argv: &[&str]) -> String {
        let mut args = vec!["session", "create", name, "-d", "--"];
        args.extend_from_slice(argv);
        self.ok(&args);
        self.sessions.push(name.to_string());
        let v: serde_json::Value =
            serde_json::from_str(&self.ok(&["--format", "json", "pane", "list", "-s", name]))
                .expect("pane list json");
        v[0]["id"].as_str().expect("pane id").to_string()
    }

    #[track_caller]
    fn send_keys(&self, text: &str) {
        self.ok(&["pane", "send-keys", "-s", "host", "-t", text]);
    }

    fn screen(&self) -> String {
        self.ok(&["pane", "capture", "-s", "host", "-p", &self.host_pane])
    }

    #[track_caller]
    fn wait_for(&self, needle: &str) {
        let out = self.run(&[
            "pane",
            "wait-for",
            "-s",
            "host",
            "-p",
            &self.host_pane,
            "-t",
            needle,
            "--timeout-ms",
            "30000",
        ]);
        assert!(
            out.status.success(),
            "the attached UI never showed {needle:?}; screen was:\n{}",
            self.screen()
        );
    }

    /// Whether the host pane's terminal cursor is showing.
    fn cursor_visible(&self) -> bool {
        self.cursor().2
    }

    /// The host pane's terminal cursor: `(row, col, visible)`.
    fn cursor(&self) -> (u64, u64, bool) {
        let v: serde_json::Value = serde_json::from_str(&self.ok(&[
            "--format",
            "json",
            "pane",
            "capture",
            "-s",
            "host",
            "-p",
            &self.host_pane,
        ]))
        .expect("capture json");
        let c = &v["cursor"];
        (
            c["row"].as_u64().expect("cursor.row"),
            c["col"].as_u64().expect("cursor.col"),
            c["visible"].as_bool().expect("cursor.visible"),
        )
    }

    /// Where the target pane's cursor lands on the host: its one pane sits
    /// inside a one-cell border.
    fn pane_cursor_on_host(&self) -> (u64, u64, bool) {
        let v: serde_json::Value = serde_json::from_str(
            &self.ok(&["--format", "json", "pane", "capture", "-s", "target"]),
        )
        .expect("capture json");
        let c = &v["cursor"];
        (
            c["row"].as_u64().expect("cursor.row") + 1,
            c["col"].as_u64().expect("cursor.col") + 1,
            true,
        )
    }

    /// The host screen row holding `needle`.
    #[track_caller]
    fn row_with(&self, needle: &str) -> String {
        let screen = self.screen();
        screen
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no row holds {needle:?}:\n{screen}"))
            .to_string()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for session in std::mem::take(&mut self.sessions) {
            let _ = self.run(&["session", "kill", &session]);
        }
        let _ = self.run(&["daemon", "stop"]);
        let pidfile = self.root.path().join("runtime/shux/shux.pid");
        if let Some(pid) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            && !shux_testkit::terminate(pid)
            && !std::thread::panicking()
        {
            panic!("daemon {pid} outlived the test");
        }
    }
}

/// The help overlay names the prefix the client is using, and follows it when
/// a hot-reload changes it. The last step presses the NEW prefix: a label that
/// moved while the client kept the old key would name a key that does nothing.
#[test]
fn the_help_overlay_names_the_configured_prefix_through_a_reload() {
    let env = Env::attached(&keys_config("ctrl-a"));

    env.send_keys("\x01?");
    env.wait_for("keybindings (prefix = ^A)");
    assert!(
        !env.screen().contains("Ctrl+Space"),
        "the overlay still names the default prefix:\n{}",
        env.screen()
    );

    // The client arms its config watcher before it draws anything, so with
    // the overlay up an edit is seen.
    env.write_config(&keys_config("ctrl-b"));
    env.wait_for("keybindings (prefix = ^B)");

    // `prefix ?` toggles the overlay; only a client that took the new prefix
    // can close it this way.
    env.send_keys("\x02?");
    wait_until("the new prefix to close the help overlay", || {
        !env.screen().contains("keybindings (prefix")
    });
}

/// The client's logs never land on the terminal its UI is drawing on: they
/// are held while attached and written once the terminal is restored.
///
/// The watcher logs `watching` before it reads any change, so by the time
/// the reloaded prefix is on screen that line has been written, wherever
/// the client writes it.
#[test]
fn the_attached_client_logs_after_the_terminal_is_restored() {
    let env = Env::attached_with(
        &keys_config("ctrl-a"),
        "RUST_LOG=info",
        "2>{root}/client.err",
    );
    let log = env.root.path().join("client.err");
    let read_log = || std::fs::read_to_string(&log).unwrap_or_default();

    env.send_keys("\x01?");
    env.wait_for("keybindings (prefix = ^A)");
    env.write_config(&keys_config("ctrl-b"));
    env.wait_for("keybindings (prefix = ^B)");
    assert_eq!(
        read_log(),
        "",
        "the client logged onto the attached terminal"
    );

    env.send_keys("\x02?");
    wait_until("the help overlay to close", || {
        !env.screen().contains("keybindings (prefix")
    });
    env.send_keys("\x02d");
    env.wait_for("[detached from session 'target']");
    wait_until("the held logs to be written", || {
        read_log().contains("config hot-reload: watching")
    });
}

/// Copy mode draws its own cursor and the help overlay covers the pane, so
/// the terminal's cursor stays hidden under both: left showing, it sits
/// wherever the overlay's last write ended, a second block beside the copy
/// cursor or at the edge of the help box.
#[test]
fn copy_mode_and_the_help_overlay_hide_the_terminal_cursor() {
    let env = Env::attached(&keys_config("ctrl-a"));
    wait_until("the shell's cursor to show", || env.cursor_visible());

    env.send_keys("\x01[");
    env.wait_for("PgUp/PgDn");
    assert!(
        !env.cursor_visible(),
        "copy mode left the terminal cursor showing"
    );
    env.send_keys("q");
    wait_until("the cursor to come back after copy mode", || {
        env.cursor_visible()
    });

    env.send_keys("\x01?");
    env.wait_for("keybindings (prefix = ^A)");
    assert!(
        !env.cursor_visible(),
        "the help overlay left the terminal cursor showing"
    );
    env.send_keys("\x01?");
    wait_until("the cursor to come back after help", || {
        env.cursor_visible()
    });
}

/// The selection overlay and its menu are written after the frame too, and
/// must leave the terminal cursor on the pane's cursor, not where their last
/// write ended.
///
/// The host pane can be read while a frame is still arriving, so each check
/// waits for the cursor to settle on the pane's cursor; a frame that leaves
/// it at the overlay never does.
#[test]
fn a_mouse_selection_leaves_the_terminal_cursor_on_the_pane_cursor() {
    let env = Env::attached(&keys_config("ctrl-a"));
    let parked = env.pane_cursor_on_host();
    let on_pane_cursor = |what| wait_until(what, || env.cursor() == parked);
    on_pane_cursor("the terminal cursor to sit on the pane's cursor");

    env.send_keys("\x1b[<0;3;2M\x1b[<32;8;2M\x1b[<0;8;2m");
    env.wait_for("copied selection");
    on_pane_cursor("the selection to leave the terminal cursor on the pane's cursor");

    env.send_keys("\x1b[<2;5;2M\x1b[<2;5;2m");
    env.wait_for("Copy");
    on_pane_cursor("the selection menu to leave the terminal cursor on the pane's cursor");
}

/// The copy-mode cursor shows the character under it, in the cursor colours,
/// narrow and wide alike: with the cursor on its `T`, the probe still reads
/// `TRUECOLOR`.
#[test]
fn the_copy_mode_cursor_keeps_the_character_under_it() {
    let env = Env::attached(&keys_config("ctrl-a"));

    // Copy mode starts with the cursor on the pane's top-left cell.
    env.send_keys("\x01[");
    env.wait_for("COPY");
    let row = env.row_with("INDEXED");
    assert!(
        row.contains("TRUECOLOR INDEXED BASIC"),
        "the cursor blanked the glyph under it: {row:?}"
    );

    // Down onto the wide character, then anchor: the anchored hint is the
    // proof that both keys were handled before the screen is read.
    env.send_keys("jv");
    env.wait_for("n/N next");
    let row = env.row_with("WIDE");
    assert!(
        row.contains("漢字WIDE"),
        "the cursor blanked the wide glyph under it: {row:?}"
    );
}

/// Real attach client + real daemon: leader shows `LEADER ^A` within one frame
/// and cancels on `Esc`, lock mode shows `LOCKED · F12 to unlock` and passes
/// leader keys straight through until `F12`, and `Prefix x` on a busy pane
/// prompts `[y/N]`, cancels on `n`, and closes on `y`.
#[test]
fn leader_lock_mode_and_busy_kill_confirm_e2e() {
    let env = Env::attached(
        "[keys]\nprefix = \"ctrl-a\"\nprefix_timeout_ms = 0\n[keybindings]\n\"alt-g\" = \"lock\"\n",
    );

    // 1. Leader armed shows in status bar; Esc cancels cleanly.
    env.send_keys("\x01");
    env.wait_for("LEADER ^A");
    env.send_keys("\x1b");
    wait_until("LEADER badge to clear on Esc", || {
        !env.screen().contains("LEADER ^A")
    });

    // 2. Lock mode shows LOCKED + unlock hint, passes leader through, F12 leaves.
    env.send_keys("\x01g");
    env.wait_for("LOCKED");
    assert!(
        env.screen().contains("F12"),
        "lock badge missing unlock key:\n{}",
        env.screen()
    );
    // While locked, Ctrl+A ? must NOT open the help overlay.
    env.send_keys("\x01?");
    // Unlock with F12, then confirm help wasn't opened while locked.
    env.send_keys("\x1b[24~");
    wait_until("LOCKED badge to clear on F12", || {
        !env.screen().contains("LOCKED")
    });
    assert!(
        !env.screen().contains("keybindings (prefix"),
        "leader opened help while locked:\n{}",
        env.screen()
    );

    // 3. Busy pane (running `sleep 900`) prompts on Prefix x; n cancels; y closes.
    env.send_keys("\x01x");
    env.wait_for("[y/N]");
    env.send_keys("n");
    wait_until("confirm prompt to clear on n", || {
        !env.screen().contains("[y/N]")
    });
    assert!(
        env.screen().contains("INDEXED"),
        "pane closed even though user pressed n"
    );

    // Locking with the prompt open drops it: the next `y` is the pane's.
    env.send_keys("\x01x");
    env.wait_for("[y/N]");
    env.send_keys("\x1bg");
    env.wait_for("LOCKED");
    env.send_keys("y");
    env.send_keys("\x1b[24~");
    wait_until("LOCKED badge to clear on F12", || {
        !env.screen().contains("LOCKED")
    });
    env.send_keys("\x01?");
    env.wait_for("keybindings (prefix");
    env.send_keys("q");
    wait_until("help to close", || !env.screen().contains("keybindings"));

    env.send_keys("\x01x");
    env.wait_for("[y/N]");
    env.send_keys("y");
    env.wait_for("[session 'target' ended]");
}

/// Default config passes Alt+x and Alt+Enter through without killing or
/// splitting; hot-reloading `[keys] preset = "alt"` restores them.
#[test]
fn default_keys_pass_alt_through_and_alt_preset_restores_them_e2e() {
    let env = Env::attached("[keys]\nprefix = \"ctrl-a\"\n");

    // Alt+x and Alt+Enter do nothing to shux under default preset.
    env.send_keys("\x1bx\x1b\r");
    // Fence behind help toggle so those keys were processed by the attach client.
    env.send_keys("\x01?");
    env.wait_for("keybindings (prefix = ^A)");
    assert!(
        !env.screen().contains("Alt preset active"),
        "default preset advertised Alt preset"
    );
    env.send_keys("q");
    wait_until("help to close", || !env.screen().contains("keybindings"));
    assert!(
        env.screen().contains("1 pane"),
        "Alt+Enter or Alt+x acted under default preset:\n{}",
        env.screen()
    );

    // Enable the opt-in Alt preset via hot reload: Alt+Enter now splits.
    env.write_config("[keys]\nprefix = \"ctrl-a\"\npreset = \"alt\"\n");
    env.send_keys("\x01?");
    env.wait_for("Alt preset active");
    env.send_keys("q");
    wait_until("help to close", || !env.screen().contains("keybindings"));

    env.send_keys("\x1b\r");
    env.wait_for("2 panes");
}

/// A `sleep` argument no other test process uses, so `ps` finds only ours.
fn unique_sleep(n: u32) -> String {
    (1_000_000 + std::process::id() * 2 + n).to_string()
}

/// Waits until `sleep {secs}` runs in its terminal's foreground and, when it is
/// not its group's leader, until the leader has exited. The shell's echo of the
/// typed command proves neither.
fn wait_for_foreground_sleep(secs: &str) {
    wait_until("sleep to be the live foreground job", || {
        let out = Command::new("ps")
            .args(["-axo", "pid=,pgid=,stat=,command="])
            .output()
            .expect("ps");
        let table = String::from_utf8_lossy(&out.stdout);
        let rows: Vec<Vec<&str>> = table
            .lines()
            .map(|l| l.split_whitespace().collect())
            .collect();
        rows.iter().any(|r| {
            r.len() == 5
                && r[2].contains('+')
                && r[3..] == ["sleep", secs]
                && (r[0] == r[1] || !rows.iter().any(|l| l[0] == r[1] && !l[2].starts_with('Z')))
        })
    });
}

/// An idle shell closes at once on `Prefix x`, while a pane with a Ctrl-Z
/// stopped job, a shell running a script, or an `exec`ed program asks first.
#[test]
fn idle_shell_closes_at_once_and_stopped_job_prompts_e2e() {
    let env = Env::attached_with_target(
        "[keys]\nprefix = \"ctrl-a\"\n",
        "",
        "",
        &["/bin/bash", "--norc", "--noprofile", "-i"],
        None,
    );

    // Split to create a second idle shell pane, then close it immediately with Prefix x.
    env.send_keys("\x01|");
    env.wait_for("2 panes");
    // Wait for the new shell to be ready before closing it at once.
    env.send_keys("printf 'ID%sLE\\n' ''\n");
    env.wait_for("IDLE");
    env.send_keys("\x01x");
    env.wait_for("1 pane");
    assert!(
        !env.screen().contains("[y/N]"),
        "idle shell prompted before closing:\n{}",
        env.screen()
    );

    // Start a sleep and suspend it with Ctrl-Z; Prefix x MUST prompt.
    let stopped = unique_sleep(0);
    env.send_keys(&format!("sleep {stopped}\n"));
    wait_for_foreground_sleep(&stopped);
    env.send_keys("\x1a");
    env.wait_for("Stopped");
    env.send_keys("\x01x");
    env.wait_for("[y/N]");
    env.send_keys("n");
    wait_until("prompt dismissed", || !env.screen().contains("[y/N]"));

    // Running a shell script (non-interactive shell with script operand) MUST prompt.
    let script = env.root.path().join("work/job.sh");
    std::fs::write(&script, "printf 'SCR%sIPT\\n' ''; exec sleep 300\n").expect("write script");
    let script_s = script.display().to_string();
    env.ok(&["pane", "split", "-s", "target", "--", "/bin/sh", &script_s]);
    env.wait_for("2 panes");
    env.wait_for("SCRIPT");
    env.send_keys("\x01x");
    env.wait_for("[y/N]");
    env.send_keys("y");
    env.wait_for("1 pane");

    // Replacing the shell with `exec sleep 300` keeps leader in front, MUST still prompt.
    let execed = unique_sleep(1);
    env.send_keys(&format!("exec sleep {execed}\n"));
    wait_for_foreground_sleep(&execed);
    env.send_keys("\x01x");
    env.wait_for("[y/N]");
    env.send_keys("y");
    env.wait_for("[session 'target' ended]");
}

/// Real-pane OSC 52 coverage:
/// 1. Two selections (`c` and `p`) written in one chunk both reach the attached client.
/// 2. An unfocused pane's OSC 52 write is dropped and never reaches the client.
/// 3. With `[clipboard] osc52 = "off"`, even a focused pane's OSC 52 write is dropped.
#[test]
fn osc52_real_pane_multi_selection_focus_and_off_policy_e2e() {
    let env =
        Env::attached_with_target("[keys]\nprefix = \"ctrl-a\"\n", "", "", &["/bin/sh"], None);

    // Record raw PTY bytes emitted by the attached client on the host pane.
    let raw_path = env.root.path().join("raw.bin");
    let mut recorder = env
        .shux()
        .args([
            "pane",
            "record",
            "-s",
            "host",
            "-p",
            &env.host_pane,
            "--to",
            &raw_path.display().to_string(),
            "--force",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn pane record");

    // Wait until the recorder is actively capturing output.
    wait_until("recorder file created", || raw_path.exists());
    env.send_keys("printf 'REC%sRDY\\n' ''\n");
    wait_until("recorder streaming bytes", || {
        std::fs::read(&raw_path)
            .map(|b| b.windows(6).any(|w| w == b"RECRDY"))
            .unwrap_or(false)
    });

    // Split into 2 panes: pane_a (unfocused) and pane_b (focused).
    let pane_a = env
        .ok(&["--format", "json", "pane", "list", "-s", "target"])
        .pipe_json_first_id();
    env.ok(&["pane", "split", "-s", "target", "--", "/bin/sh"]);
    env.wait_for("2 panes");

    // 1. Focused pane writes BOTH `c` and `p` selections in one chunk -> both must arrive.
    env.send_keys("printf '\\033]52;c;Y2xpcA==\\007\\033]52;p;cHJpbQ==\\007MULTI%sOK\\n' ''\n");
    env.wait_for("MULTIOK");
    wait_until("both OSC 52 selections recorded", || {
        let bytes = std::fs::read(&raw_path).unwrap_or_default();
        let has_c = bytes
            .windows(b"\x1b]52;c;Y2xpcA==\x07".len())
            .any(|w| w == b"\x1b]52;c;Y2xpcA==\x07");
        let has_p = bytes
            .windows(b"\x1b]52;p;cHJpbQ==\x07".len())
            .any(|w| w == b"\x1b]52;p;cHJpbQ==\x07");
        has_c && has_p
    });

    // 2. Unfocused pane_a writes OSC 52 -> MUST be dropped.
    // Split the base64 argument so shell echo never contains the payload or OSC 52 bytes.
    env.ok(&[
        "pane",
        "send-keys",
        "-s",
        "target",
        "-p",
        &pane_a,
        "--text",
        "printf '\\033]52;c;%s%s\\007UNFOC%sDONE\\n' dW5mb2 N1c2Vk ''",
    ]);
    env.ok(&[
        "pane",
        "send-keys",
        "-s",
        "target",
        "-p",
        &pane_a,
        "--data",
        "Cg==",
    ]);
    wait_until("unfocused pane finished printing", || {
        env.ok(&["pane", "capture", "-s", "target", "-p", &pane_a])
            .contains("UNFOCDONE")
    });
    // Fence behind a focused-pane marker so any leaked event would have flushed.
    env.send_keys("printf 'FENCE%sONE\\n' ''\n");
    wait_until("fence recorded", || {
        std::fs::read(&raw_path)
            .map(|b| b.windows(8).any(|w| w == b"FENCEONE"))
            .unwrap_or(false)
    });
    let raw = std::fs::read(&raw_path).expect("read raw");
    let unfoc_seq = b"\x1b]52;c;dW5mb2N1c2Vk\x07";
    assert!(
        !raw.windows(unfoc_seq.len()).any(|w| w == unfoc_seq),
        "unfocused pane leaked OSC 52 bytes to client"
    );

    let _ = recorder.kill();
    let _ = recorder.wait();

    // 3. Policy `osc52 = "off"`: focused pane writes OSC 52 -> MUST be dropped.
    let env_off = Env::attached_with_target(
        "[keys]\nprefix = \"ctrl-a\"\n[clipboard]\nosc52 = \"off\"\n",
        "",
        "",
        &["/bin/sh"],
        None,
    );
    let raw_off = env_off.root.path().join("raw-off.bin");
    let mut rec_off = env_off
        .shux()
        .args([
            "pane",
            "record",
            "-s",
            "host",
            "-p",
            &env_off.host_pane,
            "--to",
            &raw_off.display().to_string(),
            "--force",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn pane record off");
    wait_until("off recorder file created", || raw_off.exists());
    env_off.send_keys("printf 'OFF%sRDY\\n' ''\n");
    wait_until("off recorder streaming", || {
        std::fs::read(&raw_off)
            .map(|b| b.windows(6).any(|w| w == b"OFFRDY"))
            .unwrap_or(false)
    });
    env_off.send_keys("printf '\\033]52;c;%s%s\\007OFF%sDONE\\n' b2ZmcG 9saWN5 ''\n");
    wait_until("off marker recorded", || {
        std::fs::read(&raw_off)
            .map(|b| b.windows(7).any(|w| w == b"OFFDONE"))
            .unwrap_or(false)
    });
    let raw_off_bytes = std::fs::read(&raw_off).expect("read raw off");
    let off_seq = b"\x1b]52;c;b2ZmcG9saWN5\x07";
    assert!(
        !raw_off_bytes.windows(off_seq.len()).any(|w| w == off_seq),
        "osc52 = off leaked OSC 52 bytes to client"
    );
    let _ = rec_off.kill();
    let _ = rec_off.wait();
}

/// Pipeline where the group leader exits immediately (`true | sleep 300`) while
/// the pane title is a folder name: the close prompt must name the live group
/// member (`sleep`), never the pane title or shell.
#[test]
fn pipeline_close_prompt_names_live_group_member_not_title_e2e() {
    let env = Env::attached_with_target(
        "[keys]\nprefix = \"ctrl-a\"\n",
        "",
        "",
        &["/bin/bash", "--norc", "--noprofile", "-i"],
        None,
    );

    // Set the pane's OSC title to a directory name (as prompts/starship do).
    env.send_keys("printf '\\033]2;my-folder\\007TIT%sSET\\n' ''\n");
    env.wait_for("TITSET");

    // Start a pipeline whose leader (`true`) exits at once while `sleep` stays alive.
    let secs = unique_sleep(0);
    env.send_keys(&format!("true | sleep {secs}\n"));
    wait_for_foreground_sleep(&secs);

    env.send_keys("\x01x");
    env.wait_for("[y/N]");
    let screen = env.screen();
    assert!(
        screen.contains("'sleep'"),
        "expected prompt to name live group member 'sleep', got:\n{screen}"
    );
    assert!(
        !screen.contains("Close 'my-folder'") && !screen.contains("Close pane running 'my-folder'"),
        "prompt used pane title instead of live group member:\n{screen}"
    );
    env.send_keys("y");
    env.wait_for("[session 'target' ended]");
}

impl Env {
    /// Give the attach client's terminal this size, as a window resize does.
    fn resize_terminal(&self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.to_string(), rows.to_string());
        self.ok(&[
            "pane", "set-size", "-s", "host", "--cols", &cols, "--rows", &rows,
        ]);
    }

    /// The first column without a background after `needle` on the host.
    fn fill_end(&self, needle: &str) -> Option<u64> {
        let glance = self.ok(&[
            "--format",
            "json",
            "pane",
            "glance",
            "-p",
            &self.host_pane,
            "--cells",
        ]);
        let glance: serde_json::Value = serde_json::from_str(&glance).expect("glance json");
        let rows = glance["result"]["cells"]["rows"].as_array().expect("rows");
        rows.iter().find_map(|row| {
            let mut runs = row["runs"].as_array().expect("runs").iter().map(|run| {
                let text = run[1].as_str().unwrap_or_default();
                let at = run[0].as_u64().expect("run column");
                (at, text, !run[2]["bg"].is_null())
            });
            let (start, text, true) = runs.find(|(_, text, _)| text.contains(needle))? else {
                return None;
            };
            let mut end = start + text.chars().count() as u64;
            for (at, text, filled) in runs {
                if !filled || at != end {
                    break;
                }
                end += text.chars().count() as u64;
            }
            Some(end)
        })
    }
}

/// Growing the terminal at the end of copy mode fills the new rows with older
/// lines, and shrinking it back returns to the rows shown before.
#[test]
fn growing_the_terminal_at_the_end_of_copy_mode_shows_older_rows() {
    let env = Env::attached_with_target(
        &keys_config("ctrl-a"),
        "",
        "",
        &[
            "/bin/sh",
            "-c",
            "i=1; while [ $i -le 90 ]; do printf 'ROW%03d\\n' $i; i=$((i+1)); done; exec sleep 900",
        ],
        Some("ROW090"),
    );
    env.resize_terminal(100, 20);
    let top_row = || env.screen().lines().nth(1).unwrap_or_default().to_string();
    wait_until("the pane to take 17 rows", || top_row().contains("ROW075"));
    env.send_keys("\x01[");
    env.wait_for("PgUp/PgDn");

    env.resize_terminal(100, 34);
    env.wait_for("ROW062");
    let screen = env.screen();
    let shown = screen.lines().filter(|l| l.contains("ROW")).count();
    assert_eq!(shown, 29, "blank rows below the last line:\n{screen}");

    env.resize_terminal(100, 20);
    wait_until("the rows held before the grow", || {
        top_row().contains("ROW075")
    });
}

/// iTerm2 gets no right border and a prompt no wider than its text. The prompt
/// covers the spaces typed at the end of a query, and the copy menu covers
/// only the columns a click on it reaches.
#[test]
fn iterm2_overlays_are_as_wide_as_what_they_stand_for() {
    let env = Env::attached_with(
        &keys_config("ctrl-a"),
        "NO_COLOR= TMUX= STY= ZELLIJ= TERM=xterm-256color TERM_PROGRAM=iTerm.app",
        "",
    );

    // The menu opens at the click unless that runs it off the screen: here it
    // ends on the pane's last column, beside the border that is not drawn.
    env.send_keys("\x1b[<0;3;2M\x1b[<32;95;2M\x1b[<0;95;2m");
    env.wait_for("copied selection");
    env.send_keys("\x1b[<2;90;2M\x1b[<2;90;2m");
    env.wait_for("Clear");
    let menu = ["Copy", "Clear"].map(|label| env.fill_end(label));
    assert_eq!(menu, [Some(99), Some(99)], "{}", env.screen());

    env.send_keys("\x1b[<0;2;30M\x1b[<0;2;30m");
    wait_until("the menu to close", || !env.screen().contains("Clear"));
    env.send_keys("\x01[/ab   ");
    wait_until("the prompt to cover the query's trailing spaces", || {
        env.fill_end("/ab") == Some(1 + " /ab   ".len() as u64)
    });
}

trait FirstPaneId {
    fn pipe_json_first_id(&self) -> String;
}

impl FirstPaneId for str {
    fn pipe_json_first_id(&self) -> String {
        let v: serde_json::Value = serde_json::from_str(self).expect("pane list json");
        v.as_array()
            .and_then(|a| a.first())
            .and_then(|p| p.get("id"))
            .and_then(|s| s.as_str())
            .expect("first pane id")
            .to_string()
    }
}
