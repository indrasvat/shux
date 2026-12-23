//! Each pane's scrollback after a daemon restart (#330), end to end: a real
//! daemon is killed or stopped, and the real next one lays every pane's old
//! rows back, in colour, above a fresh shell. Every wait is for a condition
//! the daemon or the disk shows, never for time.

mod pane_e2e;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use pane_e2e::{COLOUR_PROBE, Env};
use serde_json::Value;

const NOTICE: &str = "shux: restored after a daemon restart";

fn json(env: &Env, args: &[&str]) -> Value {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let out = env.ok(&full);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}: {out}"))
}

fn pane_ids(env: &Env, session: &str) -> Vec<String> {
    json(env, &["pane", "list", "-s", session])
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| p["id"].as_str().unwrap().to_string())
        .collect()
}

/// SIGKILL the daemon and wait until it is gone: no final save happens.
fn kill_daemon(env: &Env) {
    let pid: i32 = std::fs::read_to_string(env.path("runtime/shux/shux.pid"))
        .expect("pidfile")
        .trim()
        .parse()
        .expect("pid");
    // SAFETY: plain kill(2) on a pid this fixture's pidfile names.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    shux_testkit::wait_until("the killed daemon to go", || unsafe {
        libc::kill(pid, 0) != 0
    });
}

fn server_dir(env: &Env) -> PathBuf {
    let servers = env.path("state/shux/servers");
    std::fs::read_dir(servers)
        .expect("a state dir")
        .next()
        .expect("a server dir")
        .unwrap()
        .path()
}

fn history_path(env: &Env, pane: &str) -> PathBuf {
    server_dir(env).join(format!("history-{pane}.jsonl"))
}

fn history_files(env: &Env) -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(env.path("state/shux/servers")) else {
        return Vec::new();
    };
    dir.filter_map(Result::ok)
        .flat_map(|server| std::fs::read_dir(server.path()).into_iter().flatten())
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().contains("history-"))
        })
        .collect()
}

/// Wait until `pane`'s saved scrollback holds `needle`.
fn wait_saved(env: &Env, pane: &str, needle: &str) {
    shux_testkit::wait_until(&format!("{needle} saved"), || {
        std::fs::read_to_string(history_path(env, pane)).is_ok_and(|s| s.contains(needle))
    });
}

/// Restart the daemon (the next command does) and wait until `pane` shows
/// its restore notice.
fn restored(env: &Env, pane: &str) -> Vec<String> {
    shux_testkit::wait_until("the restored pane's notice", || {
        env.glance_rows(pane).iter().any(|r| r.contains(NOTICE))
    });
    env.glance_rows(pane)
}

fn notices(rows: &[String]) -> usize {
    rows.iter().filter(|r| r.contains(NOTICE)).count()
}

/// The frame's cell rows, as `pane glance --cells` gives them.
fn cell_rows(env: &Env, pane: &str) -> Vec<Value> {
    env.cells(pane)["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Truecolor, 256-colour and basic colour, styles, an underline with its own
/// colour, CJK, an emoji, a link and a long soft-wrapped line.
const WORKLOAD: &str = concat!(
    "printf '",
    "\\033[38;2;120;220;180mTRUECOLOR\\033[0m \\033[38;5;208mINDEXED\\033[0m \\033[34mBASIC\\033[0m",
    "\\n'\n",
    "printf '\\033[1mbold\\033[0m \\033[3mitalic\\033[0m \\033[4:3m\\033[58;2;0;200;0mwavy\\033[0m\\n'\n",
    "printf '漢字テスト 👍 \\033]8;;https://example.com\\033\\\\link\\033]8;;\\033\\\\\\n'\n",
    "i=0; while [ $i -lt 30 ]; do printf 'SOFTWRAP'; i=$((i+1)); done; printf '\\n'\n",
    "printf 'hard-one\\nhard-two\\n'\n",
    "echo WORKLOAD-END\n",
);

/// A pane at 80x30 that printed [`WORKLOAD`], saved.
fn printed(env: &mut Env, session: &str) -> String {
    let pane = env.pane_running(session, WORKLOAD);
    env.wait_for(session, &pane, "WORKLOAD-END");
    wait_saved(env, &pane, "WORKLOAD-END");
    pane
}

fn png(env: &Env, session: &str, pane: &str) -> image::RgbaImage {
    let path = env.work(&format!("{pane}.png"));
    env.ok(&[
        "pane",
        "snapshot",
        "-s",
        session,
        "-p",
        pane,
        "-o",
        path.to_str().unwrap(),
    ]);
    image::open(&path).expect("decode png").to_rgba8()
}

fn shows_rgb(img: &image::RgbaImage, want: [u8; 3]) -> bool {
    img.pixels().any(|p| p.0[..3] == want)
}

/// A pane killed with its daemon comes back with every old row cell for
/// cell, in colour on the PNG too, and one notice above the new shell.
#[test]
fn coloured_scrollback_comes_back_cell_for_cell_after_kill_9() {
    let mut env = Env::new(80, 30);
    let pane = printed(&mut env, "h");
    let before = cell_rows(&env, &pane);
    let used = before
        .iter()
        .rposition(|r| !r["runs"].as_array().unwrap().is_empty())
        .unwrap()
        + 1;
    assert!(
        shows_rgb(&png(&env, "h", &pane), [120, 220, 180]),
        "control: the probe colour was drawn before"
    );

    kill_daemon(&env);
    assert_eq!(pane_ids(&env, "h"), vec![pane.clone()]);
    let rows = restored(&env, &pane);
    let after = cell_rows(&env, &pane);
    assert_eq!(&after[..used], &before[..used], "the old rows changed");
    assert_eq!(notices(&rows), 1, "{rows:#?}");
    assert!(
        rows[used].contains(NOTICE),
        "the notice is not right below them: {rows:#?}"
    );
    env.assert_colour_probe(&pane);
    assert!(
        shows_rgb(&png(&env, "h", &pane), [120, 220, 180]),
        "the restored PNG lost the colour"
    );
    // On screen, yet not this shell's output: a wait reads it as absent.
    env.ok(&[
        "pane",
        "wait-for",
        "-s",
        "h",
        "-p",
        &pane,
        "--absent",
        "--text",
        "WORKLOAD-END",
        "--timeout-ms",
        "60000",
    ]);
}

/// A wide pane comes back at the size it was saved at, so its rows are never
/// squeezed through a narrower default and lost to the scrollback cap.
#[test]
fn a_wide_pane_keeps_its_oldest_rows() {
    let mut env = Env::new(200, 30);
    let pad = "W".repeat(150);
    let pane = env.pane_running(
        "w",
        &format!("i=0; while [ $i -lt 5050 ]; do printf '%05d {pad}\\n' $i; i=$((i+1)); done; echo WIDE-END"),
    );
    env.wait_for("w", &pane, "WIDE-END");
    wait_saved(&env, &pane, "WIDE-END");
    let oldest = std::fs::read_to_string(history_path(&env, &pane))
        .unwrap()
        .lines()
        .nth(1)
        .and_then(|l| l.get(l.find('"')? + 1..)?.get(..6).map(str::to_owned))
        .unwrap();
    kill_daemon(&env);
    restored(&env, &pane);
    let glance = json(&env, &["pane", "glance", &pane, "--text-only"]);
    assert_eq!(glance["result"]["cols"], 200, "{glance}");
    env.ok(&[
        "pane",
        "run",
        "-s",
        "w",
        "-p",
        &pane,
        "--boundaries",
        "markers",
        "-c",
        "echo AFTER-RESTORE",
    ]);
    wait_saved(&env, &pane, "AFTER-RESTORE");
    let resaved = std::fs::read_to_string(history_path(&env, &pane)).unwrap();
    assert!(
        resaved.contains(&oldest),
        "the oldest row {oldest:?} was lost"
    );
}

/// A start deletes what no pane will use: the file of a pane the workspace
/// no longer has, and one a killed daemon left half-written.
#[test]
fn a_start_deletes_orphans_and_half_written_files() {
    let mut env = Env::new(60, 20);
    let pane = env.pane_running("s", "echo KEPT");
    env.wait_for("s", &pane, "KEPT");
    wait_saved(&env, &pane, "KEPT");
    env.ok(&["daemon", "stop"]);
    let dir = server_dir(&env);
    let orphan = dir.join("history-00000000-0000-4000-8000-000000000000.jsonl");
    let half = dir.join(format!(".history-{pane}.jsonl.tmp"));
    std::fs::write(&orphan, "x").unwrap();
    std::fs::write(&half, "x").unwrap();
    restored(&env, &pane);
    assert!(
        !orphan.exists() && !half.exists(),
        "{:?}",
        history_files(&env)
    );
    assert!(history_path(&env, &pane).exists());
}

/// Restored at a narrower and a wider size, the soft-wrapped line rewraps to
/// the same text and the hard lines stay apart.
#[test]
fn restored_rows_reflow_at_a_new_width() {
    let mut env = Env::new(80, 30);
    let pane = printed(&mut env, "h");
    kill_daemon(&env);
    restored(&env, &pane);
    let joined = || {
        env.glance_rows(&pane)
            .iter()
            .map(|r| r.trim_end().to_owned())
            .collect::<Vec<_>>()
    };
    for cols in ["37", "130"] {
        env.ok(&[
            "pane", "set-size", "-s", "h", "-p", &pane, "--cols", cols, "--rows", "30",
        ]);
        let rows = joined();
        let soft: String = rows
            .iter()
            .filter(|r| r.contains("SOFT") || r.contains("WRAP"))
            .cloned()
            .collect();
        assert_eq!(soft, "SOFTWRAP".repeat(30), "at {cols} columns: {rows:#?}");
        assert!(rows.iter().any(|r| r == "hard-one"), "at {cols}: {rows:#?}");
        assert!(
            rows.iter().any(|r| r == "hard-two"),
            "a hard newline was joined at {cols}: {rows:#?}"
        );
    }
}

/// A clear (`clear`'s ED 3, or RIS) shown on screen is gone from disk by the
/// time anyone sees it: a daemon killed right then brings none of it back.
#[test]
fn a_clear_just_before_a_kill_leaves_no_trace() {
    for (how, seq) in [("ED 3", "\\033[H\\033[2J\\033[3J"), ("RIS", "\\033c")] {
        let mut env = Env::new(80, 30);
        let session = "c";
        let pane = env.pane_running(
            session,
            &format!(
                "echo SECRET-TOKEN-1; echo SECRET-TOKEN-2\n\
                 while [ ! -e '{go}' ]; do sleep 0.05; done\n\
                 printf '{seq}'; echo AFTER-CLEAR",
                go = env.work("clear.go").display()
            ),
        );
        env.wait_for(session, &pane, "SECRET-TOKEN-2");
        wait_saved(&env, &pane, "SECRET-TOKEN-2");
        std::fs::write(env.work("clear.go"), b"go").unwrap();
        env.wait_for(session, &pane, "AFTER-CLEAR");
        kill_daemon(&env);
        let rows = restored(&env, &pane);
        assert!(
            !rows.iter().any(|r| r.contains("SECRET")),
            "{how}: {rows:#?}"
        );
        for f in history_files(&env) {
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            assert!(!text.contains("SECRET"), "{how}: {} kept it", f.display());
        }
    }
}

/// A pane sitting in vim when its daemon died comes back with the shell
/// lines from behind vim, not vim's frame.
#[test]
fn the_shell_behind_vim_comes_back_not_vims_frame() {
    let mut env = Env::new(80, 24);
    let pane = env.pane_running(
        "v",
        "echo BEHIND-VIM\nexec vim -u NONE -N -n -c 'call setline(1, \"VIM-BUFFER\")'",
    );
    env.wait_for("v", &pane, "VIM-BUFFER");
    wait_saved(&env, &pane, "BEHIND-VIM");
    kill_daemon(&env);
    let rows = restored(&env, &pane);
    assert!(rows.iter().any(|r| r.contains("BEHIND-VIM")), "{rows:#?}");
    assert!(
        !rows.iter().any(|r| r.contains("VIM-BUFFER")),
        "vim's frame was saved: {rows:#?}"
    );
}

/// A history file it cannot trust costs only its own pane its rows: that
/// pane says why, the file is set aside, the others come back whole.
#[test]
fn a_bad_history_file_affects_only_its_pane() {
    let mut env = Env::new(60, 20);
    let mut panes = Vec::new();
    for name in ["good", "cut", "junk", "future", "huge"] {
        let pane = env.pane_running(name, &format!("echo ROW-OF-{name}"));
        env.wait_for(name, &pane, &format!("ROW-OF-{name}"));
        wait_saved(&env, &pane, &format!("ROW-OF-{name}"));
        panes.push((name, pane));
    }
    env.ok(&["daemon", "stop"]);
    for (name, pane) in &panes {
        let path = history_path(&env, pane);
        let text = std::fs::read_to_string(&path).unwrap();
        let bad = match *name {
            "cut" => text[..text.len() - 3].to_owned(),
            "junk" => text.replacen("[[", "[[\"\u{1b}[2J\",", 1),
            "future" => {
                let (header, body) = text.split_once('\n').expect("history header and rows");
                let mut header: Value = serde_json::from_str(header).expect("JSON history header");
                header["schema"] = 99.into();
                assert_eq!(header["schema"], 99, "future fixture must change schema");
                format!("{header}\n{body}")
            }
            "huge" => text.replacen("\"cols\":60", "\"cols\":5000", 1),
            _ => continue,
        };
        std::fs::write(&path, bad).unwrap();
    }
    for (name, pane) in &panes {
        let rows = restored(&env, pane);
        let kept = rows.iter().any(|r| r.contains(&format!("ROW-OF-{name}")));
        if *name == "good" {
            assert!(kept, "the good pane lost its rows: {rows:#?}");
        } else {
            assert!(!kept, "{name}: {rows:#?}");
            assert!(
                rows.iter().any(|r| r.contains("scrollback not restored")),
                "{name} says nothing: {rows:#?}"
            );
        }
    }
    let set_aside = std::fs::read_dir(server_dir(&env).join("quarantine"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("-history-")
        })
        .count();
    assert_eq!(set_aside, 4);
}

/// A pane closed on purpose leaves no history file, by the time the close
/// returns.
#[test]
fn a_closed_pane_leaves_no_history_file() {
    let mut env = Env::new(60, 20);
    let keep = env.pane_running("keep", "echo KEEP");
    let gone = env.pane_running("gone", "echo GONE");
    for (s, p, n) in [("keep", &keep, "KEEP"), ("gone", &gone, "GONE")] {
        env.wait_for(s, p, n);
        wait_saved(&env, p, n);
    }
    env.ok(&["session", "kill", "gone"]);
    assert!(
        !history_path(&env, &gone).exists(),
        "the closed pane's file is left"
    );
    assert!(history_path(&env, &keep).exists());
}

/// `scrollback = false`, or the workspace off: no history file exists once
/// the daemon has started, and restored panes are blank shells.
#[test]
fn turning_it_off_deletes_what_was_saved() {
    for config in [
        "[restore]\nscrollback = false\n",
        "[restore]\nworkspace = false\n",
    ] {
        let mut env = Env::new(60, 20);
        let pane = env.pane_running("s", "echo SAVED-ROW");
        env.wait_for("s", &pane, "SAVED-ROW");
        wait_saved(&env, &pane, "SAVED-ROW");
        env.ok(&["daemon", "stop"]);
        std::fs::write(env.path("config/shux/config.toml"), config).unwrap();
        let _ = json(&env, &["session", "list"]);
        assert!(
            history_files(&env).is_empty(),
            "{config}: {:?}",
            history_files(&env)
        );
        if config.contains("scrollback") {
            let rows = restored(&env, &pane);
            assert!(!rows.iter().any(|r| r.contains("SAVED-ROW")), "{rows:#?}");
        }
    }
}

/// `daemon stop --discard` forgets every pane's scrollback too.
#[test]
fn discard_forgets_the_scrollback() {
    let mut env = Env::new(60, 20);
    let pane = env.pane_running("s", "echo SAVED-ROW");
    env.wait_for("s", &pane, "SAVED-ROW");
    wait_saved(&env, &pane, "SAVED-ROW");
    env.ok(&["daemon", "stop", "--discard"]);
    assert!(history_files(&env).is_empty(), "{:?}", history_files(&env));
}

/// The old output is never replayed: its status report, command marks and
/// title reach nothing in the restored pane.
#[test]
fn old_output_is_laid_back_not_replayed() {
    let mut env = Env::new(80, 24);
    let pane = env.pane_running(
        "r",
        "printf '\\033]0;OLD-TITLE\\007\\033]7501;state=blocked:id=old\\033\\\\\\033]133;A\\007$ \\033]133;C\\007OLD-OUTPUT\\n\\033]133;D;0\\007'",
    );
    env.wait_for("r", &pane, "OLD-OUTPUT");
    wait_saved(&env, &pane, "OLD-OUTPUT");
    kill_daemon(&env);
    restored(&env, &pane);
    let status = json(&env, &["pane", "status", &pane]);
    let result = &status["result"];
    let records = result["records"].as_array().cloned().unwrap_or_default();
    assert!(
        !records.iter().any(|r| r["id"] == "old"),
        "an old status report came back: {status}"
    );
    // The restored shell is `sh`, which marks no commands: any mark is old.
    assert_eq!(
        result["commands"]["seen"], false,
        "an old command mark came back: {status}"
    );
    let title = &json(&env, &["pane", "list", "-s", "r"])[0]["title"];
    assert_ne!(title, "OLD-TITLE", "the old title was replayed");
}

/// History files are 0600 in a 0700 directory.
#[test]
fn history_files_are_private() {
    let mut env = Env::new(60, 20);
    let pane = env.pane_running("p", "echo PRIVATE");
    env.wait_for("p", &pane, "PRIVATE");
    wait_saved(&env, &pane, "PRIVATE");
    let mode = |p: &PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&history_path(&env, &pane)), 0o600);
    assert_eq!(mode(&server_dir(&env)), 0o700);
}

/// Two restarts in a row still show one notice: notices are never saved.
#[test]
fn a_second_restart_shows_one_notice() {
    let mut env = Env::new(80, 30);
    let pane = printed(&mut env, "h");
    kill_daemon(&env);
    restored(&env, &pane);
    env.ok(&[
        "pane",
        "run",
        "-s",
        "h",
        "-p",
        &pane,
        "--boundaries",
        "markers",
        "-c",
        &format!("printf '{COLOUR_PROBE}\\n'; echo SECOND-RUN"),
    ]);
    wait_saved(&env, &pane, "SECOND-RUN");
    kill_daemon(&env);
    let rows = restored(&env, &pane);
    assert_eq!(notices(&rows), 1, "{rows:#?}");
    assert!(
        rows.iter().any(|r| r.contains("WORKLOAD-END")),
        "the first history went: {rows:#?}"
    );
    env.assert_colour_probe(&pane);
}

/// A pane whose shell cannot start again still shows its old rows above
/// why, and keeps them for the restart after.
#[test]
fn a_shell_that_cannot_start_keeps_the_scrollback() {
    let mut env = Env::new(80, 30);
    let pane = printed(&mut env, "h");
    kill_daemon(&env);
    let out = env
        .shux()
        .env("SHELL", "/nonexistent/shell")
        .args(["--format", "json", "pane", "list", "-s", "h"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    shux_testkit::wait_until("the pane to be marked exited", || {
        json(&env, &["pane", "list", "-s", "h"])[0]["exit_status"] == 127
    });
    let rows = env.glance_rows(&pane);
    assert!(rows.iter().any(|r| r.contains("WORKLOAD-END")), "{rows:#?}");
    assert!(
        rows.iter().any(|r| r.contains("could not restart")),
        "{rows:#?}"
    );
    // The final save runs while that pane holds only its failure.
    env.ok(&["daemon", "stop"]);
    let rows = restored(&env, &pane);
    assert!(
        rows.iter().any(|r| r.contains("WORKLOAD-END")),
        "scrollback lost: {rows:#?}"
    );
    assert!(
        !rows.iter().any(|r| r.contains("could not restart")),
        "{rows:#?}"
    );
}
