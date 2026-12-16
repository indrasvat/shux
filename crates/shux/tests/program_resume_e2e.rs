//! Program resume (#322), end to end: a real daemon, a real bash pane, the
//! shipped reporter run by a process named `claude`, `kill -9` of the daemon,
//! and the real next daemon handing the rebuilt command to the restored shell.
//! The `claude` the restore launches is a stub on PATH that records its argv,
//! so the test proves what runs without needing Claude Code itself.

mod pane_e2e;

use std::io::Write as _;

use pane_e2e::{COLOUR_PROBE, Env};
use serde_json::Value;

const ID: &str = "015d3962-6f9e-45c3-92bc-c7cef5068215";
const OUTER: &str = "outer-terminal-token-must-not-leak";

/// Every call carries the stub's PATH and an outer terminal's token: whichever
/// call starts a daemon gives it both. Only system directories follow the
/// stub, so a real `claude` on this machine can never be the one that runs.
fn shux(env: &Env, args: &[&str]) -> std::process::Output {
    let path = format!(
        "{}:/usr/bin:/bin:/usr/sbin:/sbin",
        env.path("bin").display()
    );
    env.shux()
        .env("PATH", path)
        .env("OSC7577_TOKEN", OUTER)
        .args(args)
        .output()
        .expect("spawn shux")
}

#[track_caller]
fn ok(env: &Env, args: &[&str]) -> String {
    let out = shux(env, args);
    assert!(
        out.status.success(),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[track_caller]
fn json(env: &Env, args: &[&str]) -> Value {
    let mut full = vec!["--format", "json"];
    full.extend_from_slice(args);
    let out = ok(env, &full);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}: {out}"))
}

fn pane(env: &Env, session: &str) -> String {
    json(env, &["pane", "list", "-s", session])[0]["id"]
        .as_str()
        .expect("pane id")
        .to_owned()
}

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

fn saved(env: &Env) -> String {
    std::fs::read_dir(env.path("state/shux/servers"))
        .ok()
        .and_then(|mut d| d.next())
        .and_then(|e| std::fs::read_to_string(e.ok()?.path().join("workspace.json")).ok())
        .unwrap_or_default()
}

fn run(env: &Env, session: &str, pane: &str, cmd: &str) -> String {
    let args = [
        "pane",
        "run",
        "-s",
        session,
        "-p",
        pane,
        "--timeout",
        "60s",
        "--boundaries",
        "markers",
        "-c",
        cmd,
    ];
    json(env, &args)["stdout"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// Panes run interactive bash; a `claude` stub on PATH appends its
/// argv to `stub.log` and waits for input.
fn fixture() -> Env {
    let env = Env::new(100, 30);
    let bin = env.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = env.path("stub.log");
    // It goes on running as `claude`, as the real one would.
    let stub = format!(
        "#!/bin/bash\necho \"$*\" >> '{}'\nexec -a claude cat\n",
        log.display()
    );
    std::fs::write(bin.join("claude"), stub).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let rc = env.path("bash.rc");
    std::fs::write(
        &rc,
        r#"if ((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404)); then
    bind 'set enable-bracketed-paste on'
else
    PROMPT_COMMAND='printf "\033]133;A;shux-editor=readline\007"'
fi
"#,
    )
    .unwrap();
    std::fs::write(
        env.path("config/shux/config.toml"),
        format!(
            "[shell]\ncommand = [\"bash\", \"--noprofile\", \"--rcfile\", \"{}\", \"-i\"]\n",
            rc.display()
        ),
    )
    .unwrap();
    env
}

fn start(env: &mut Env, session: &str) -> String {
    ok(env, &["session", "create", session, "-d"]);
    env.owns(session);
    pane(env, session)
}

/// What a fake agent runs after reporting, to stay alive as itself: a builtin
/// read of a FIFO. Never an external command: the daemon reads the agent's
/// command line when the report arrives, and bash 5 execs the last command
/// of `bash -c` in place.
fn stay(env: &Env) -> String {
    let hold = env.path("hold");
    if !hold.exists() {
        let made = std::process::Command::new("mkfifo")
            .arg(&hold)
            .status()
            .unwrap();
        assert!(made.success(), "mkfifo {}", hold.display());
    }
    format!("read -r _ <> '{}'", hold.display())
}

/// From the pane's shell, a process named `claude` runs the shipped reporter
/// with a hook's JSON, then stays alive: the record's owner. It ignores HUP
/// and TERM and, with job control off, leads no group of its own, so after
/// `kill -9` only an end by its own pid stops it.
fn report(env: &Env, session: &str, pane: &str) {
    let shux = env!("CARGO_BIN_EXE_shux");
    let script = format!(
        "trap \"\" HUP TERM; printf '{{\"session_id\":\"{ID}\"}}' | '{shux}' __report-resume claude && {}",
        stay(env)
    );
    let line = format!(
        "set +m; (exec -a claude bash -c '{}') &",
        script.replace('\'', r"'\''")
    );
    ok(
        env,
        &[
            "pane",
            "send-keys",
            "-s",
            session,
            "-p",
            pane,
            "--text",
            &line,
        ],
    );
    ok(
        env,
        &[
            "pane",
            "send-keys",
            "-s",
            session,
            "-p",
            pane,
            "--data",
            "Cg==",
        ],
    );
}

fn resume(env: &Env, pane: &str) -> Value {
    json(env, &["pane", "status", pane])["result"]["resume"].clone()
}

fn stub_runs(env: &Env) -> Vec<String> {
    std::fs::read_to_string(env.path("stub.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn recorded(env: &Env, session: &str, pane: &str) -> i32 {
    report(env, session, pane);
    shux_testkit::wait_until("the report to be accepted", || {
        resume(env, pane)["trusted"] == true
    });
    assert_eq!(resume(env, pane)["program"], "claude");
    shux_testkit::wait_until("the record to be saved", || saved(env).contains(ID));
    resume(env, pane)["pid"].as_i64().expect("owner pid") as i32
}

#[test]
fn a_reported_agent_comes_back_once_after_kill_9_and_quitting_it_leaves_the_shell() {
    let mut env = fixture();
    let p = start(&mut env, "rz");
    // Every pane gets its own token; the outer terminal's never reaches it.
    // Read into a file, never onto the screen: the capture check below would
    // otherwise find this test's own print.
    run(&env, "rz", &p, "printf %s \"$OSC7577_TOKEN\" > token.txt");
    let token = std::fs::read_to_string(env.work("token.txt")).unwrap();
    assert!(token.len() >= 22, "pane token {token:?}");
    assert_ne!(token, OUTER);

    let owner = recorded(&env, "rz", &p);
    let status = ok(&env, &["--format", "json", "pane", "status", &p]);
    let screen = ok(&env, &["pane", "capture", "-s", "rz", "-p", &p]);
    for (what, text) in [
        ("pane status", status),
        ("capture", screen),
        ("workspace.json", saved(&env)),
    ] {
        assert!(!text.contains(&token), "the token is in {what}");
    }

    kill_daemon(&env);
    // The next command starts a daemon that restores the pane and resumes it.
    let p2 = pane(&env, "rz");
    shux_testkit::wait_until("the stub to be launched", || !stub_runs(&env).is_empty());
    assert_eq!(
        stub_runs(&env),
        [format!("--resume {ID}")],
        "rebuilt from the rule, nothing else"
    );
    shux_testkit::wait_until("the old claude to be gone", || unsafe {
        libc::kill(owner, 0) != 0
    });

    // After the handoff, automation is admitted against what holds the pane:
    // the resumed program, so a line for the shell is refused, not typed.
    let held = shux(
        &env,
        &[
            "--format",
            "json",
            "pane",
            "run",
            "-s",
            "rz",
            "-p",
            &p2,
            "--timeout",
            "5s",
            "-c",
            "true",
        ],
    );
    let held: Value = serde_json::from_slice(&held.stdout).expect("json");
    assert_eq!(held["error"]["data"]["reason"], "other_program", "{held}");

    // The resumed program has not reported for itself (Codex reports only at
    // its first message): a second restart still brings it back.
    shux_testkit::wait_until("the resumed program to be recorded", || {
        resume(&env, &p2)["trusted"] == true && saved(&env).contains(ID)
    });
    kill_daemon(&env);
    let p2 = pane(&env, "rz");
    shux_testkit::wait_until("a second resume", || stub_runs(&env).len() == 2);
    assert_eq!(stub_runs(&env)[1], format!("--resume {ID}"));

    // Quitting it (EOF to the stub) leaves the shell, in the pane's directory.
    ok(
        &env,
        &["pane", "send-keys", "-s", "rz", "-p", &p2, "--data", "BA=="],
    );
    let back = run(
        &env,
        "rz",
        &p2,
        &format!("printf '{COLOUR_PROBE}\\n'; pwd -P"),
    );
    let work = env.path("work").canonicalize().unwrap();
    assert!(back.ends_with(work.to_str().unwrap()), "{back}");
    env.assert_colour_probe(&p2);

    // Quit, it is not brought back: the next restart gives a shell.
    shux_testkit::wait_until("the quit program's record to go", || {
        resume(&env, &p2).is_null() && !saved(&env).contains(ID)
    });
    kill_daemon(&env);
    let p3 = pane(&env, "rz");
    assert_eq!(run(&env, "rz", &p3, "echo sh\"\"ell-$((6*7))"), "shell-42");
    assert_eq!(stub_runs(&env).len(), 2, "a quit program stays quit");
}

/// A resume whose program cannot start is not tried again on a later restart.
#[test]
fn a_resume_that_fails_to_start_is_never_retried() {
    let mut env = fixture();
    let p = start(&mut env, "rf");
    recorded(&env, "rf", &p);
    kill_daemon(&env);
    std::fs::remove_file(env.path("bin/claude")).unwrap();
    let p2 = pane(&env, "rf");
    shux_testkit::wait_until("the failed start to be reported", || {
        ok(&env, &["pane", "capture", "-s", "rf", "-p", &p2]).contains("could not resume")
    });
    assert_eq!(run(&env, "rf", &p2, "echo sh\"\"ell-$((6*7))"), "shell-42");
    let last = &json(&env, &["pane", "status", &p2])["result"]["last_restore"];
    assert_eq!(last["resumed"], false, "{last}");
    assert!(
        last["reason"].as_str().is_some_and(|r| !r.is_empty()),
        "{last}"
    );
    kill_daemon(&env);
    let p3 = pane(&env, "rf");
    assert_eq!(run(&env, "rf", &p3, "echo sh\"\"ell-$((6*7))"), "shell-42");
    let screen = ok(&env, &["pane", "capture", "-s", "rf", "-p", &p3]);
    assert!(
        !screen.contains("could not resume"),
        "tried again: {screen}"
    );
}

#[test]
fn a_broken_config_at_start_resumes_nothing_and_says_why() {
    let mut env = fixture();
    let p = start(&mut env, "rb");
    recorded(&env, "rb", &p);
    kill_daemon(&env);
    std::fs::write(
        env.path("config/shux/config.toml"),
        "[resume]\nprograms = tru\n",
    )
    .unwrap();
    let p2 = pane(&env, "rb");
    assert_eq!(
        run(&env, "rb", &p2, "echo sh\"\"ell-$((6*7))"),
        "shell-42",
        "a working shell"
    );
    assert!(stub_runs(&env).is_empty(), "nothing resumed");
    // Drawn after the shell's first prompt.
    shux_testkit::wait_until("why it was not resumed, on screen", || {
        ok(&env, &["pane", "capture", "-s", "rb", "-p", &p2]).contains("config_invalid")
    });
}

/// A daemon started any way, not only by a client's auto-start, passes no
/// inherited token to what it runs: a status-bar segment sees none.
#[test]
fn a_daemon_started_directly_passes_no_inherited_token_on() {
    let env = Env::new(80, 24);
    let seen = env.path("segment-env.txt");
    std::fs::write(
        env.path("config/shux/config.toml"),
        format!(
            "[[statusbar.segment]]\nzone = \"left\"\ninterval_ms = 1000\ncommand = [\"sh\", \"-c\", \"printf %s \\\"${{OSC7577_TOKEN:-none}}\\\" > '{}'\"]\n",
            seen.display()
        ),
    )
    .unwrap();
    let out = env
        .shux()
        .env("OSC7577_TOKEN", OUTER)
        .arg("__daemon")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = shux_testkit::wait_for("the segment to run", || {
        std::fs::read_to_string(&seen)
            .ok()
            .filter(|s| !s.is_empty())
    });
    assert_eq!(got, "none");
}

/// A shell whose startup file execs another program is no longer a shell: the
/// handoff line is never typed into what replaced it.
#[test]
fn the_handoff_is_never_typed_into_a_program_that_replaced_the_shell() {
    let mut env = fixture();
    let p = start(&mut env, "rx");
    recorded(&env, "rx", &p);
    kill_daemon(&env);
    let rc = env.path("bash.rc");
    std::fs::write(
        rc,
        format!(
            "stty -icanon -echo\nprintf '{COLOUR_PROBE} startup\\n'\n{}\nexec cat\n",
            stay(&env)
        ),
    )
    .unwrap();
    let p2 = pane(&env, "rx");
    env.wait_for("rx", &p2, "BASIC startup");
    let mut release = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(env.path("hold"))
        .unwrap();
    release.write_all(b"\n").unwrap();
    let last = shux_testkit::wait_for("the handoff to refuse", || {
        let last = json(&env, &["pane", "status", &p2])["result"]["last_restore"].clone();
        (!last.is_null()).then_some(last)
    });
    assert_eq!(last["resumed"], false, "{last}");
    assert!(
        last["reason"].as_str().unwrap().contains("not a shell"),
        "{last}"
    );
    // With TTY echo off, this can only appear after cat has read all prior input.
    ok(
        &env,
        &[
            "pane",
            "send-keys",
            "-s",
            "rx",
            "-p",
            &p2,
            "--text",
            "cat-input-probe",
        ],
    );
    env.wait_for("rx", &p2, "cat-input-probe");
    let screen = ok(&env, &["pane", "capture", "-s", "rx", "-p", &p2]);
    assert!(
        !screen.contains("__resume-exec"),
        "the line reached cat: {screen}"
    );
    assert!(stub_runs(&env).is_empty());
}

/// An agent that was a pane's first process comes back as that, and is still
/// brought back by a second restart before it reports for itself.
#[test]
fn a_first_process_agent_comes_back_as_the_pane_and_again() {
    let mut env = fixture();
    let shux = env!("CARGO_BIN_EXE_shux");
    let script = format!(
        "printf '{{\"session_id\":\"{ID}\"}}' | '{shux}' __report-resume claude && {}",
        stay(&env)
    );
    let first = format!("exec -a claude bash -c '{}'", script.replace('\'', r"'\''"));
    ok(
        &env,
        &["session", "create", "rp", "-d", "--", "bash", "-c", &first],
    );
    env.owns("rp");
    let p = pane(&env, "rp");
    shux_testkit::wait_until("the report to be accepted", || {
        resume(&env, &p)["trusted"] == true
    });
    shux_testkit::wait_until("the record to be saved", || saved(&env).contains(ID));
    kill_daemon(&env);
    // A real agent's UI reads its terminal in raw mode, as a shell's prompt
    // does. This one never takes the agent's name, as a launcher that sets the
    // mode first and then runs the agent as a child does not: what shux started
    // is recorded whatever it calls itself.
    let stub = format!(
        "#!/bin/bash\necho \"$*\" >> '{}'\nstty raw -echo\nexec cat\n",
        env.path("stub.log").display()
    );
    std::fs::write(env.path("bin/claude"), stub).unwrap();
    let p2 = pane(&env, "rp");
    shux_testkit::wait_until("the first resume", || stub_runs(&env).len() == 1);
    shux_testkit::wait_until("the resumed program to be recorded", || {
        resume(&env, &p2)["trusted"] == true && saved(&env).contains(ID)
    });
    // The pane's program is the agent, not a shell: `pane run` types nothing.
    let out = env
        .shux()
        .args(["--format", "json", "pane", "run", "-s", "rp", "-p", &p2])
        .args(["--timeout", "20s", "-c", "true"])
        .output()
        .unwrap();
    let refused: Value = serde_json::from_slice(&out.stdout).expect("a JSON reply");
    assert_eq!(
        refused["error"]["data"]["reason"], "not_a_shell",
        "{refused}"
    );
    kill_daemon(&env);
    pane(&env, "rp");
    shux_testkit::wait_until("a second resume", || stub_runs(&env).len() == 2);
}

/// A shell that clears the screen as it starts (ble.sh, starship) erases the
/// notice drawn above its prompt; `pane status` still says why the pane's
/// program was not resumed.
#[test]
fn why_a_resume_was_refused_survives_a_shell_that_clears_the_screen() {
    let mut env = fixture();
    let p = start(&mut env, "rc");
    recorded(&env, "rc", &p);
    kill_daemon(&env);
    let rc = env.path("clears.rc");
    std::fs::write(&rc, "printf '\\033[H\\033[2J'\n").unwrap();
    std::fs::write(
        env.path("config/shux/config.toml"),
        format!(
            "[shell]\ncommand = [\"bash\", \"--noprofile\", \"--rcfile\", \"{}\", \"-i\"]\n[resume]\nprograms = false\n",
            rc.display()
        ),
    )
    .unwrap();
    let p2 = pane(&env, "rc");
    assert_eq!(run(&env, "rc", &p2, "echo sh\"\"ell-$((6*7))"), "shell-42");
    let last = &json(&env, &["pane", "status", &p2])["result"]["last_restore"];
    assert_eq!(last["program"], "claude", "{last}");
    assert_eq!(last["resumed"], false);
    assert!(
        last["reason"]
            .as_str()
            .unwrap_or_default()
            .starts_with("resume_off"),
        "{last}"
    );
    assert!(stub_runs(&env).is_empty());
}

/// `resume install` speaks JSON when asked, and says when it changed nothing.
#[test]
fn resume_install_reports_in_json_and_whether_it_changed_anything() {
    let env = Env::new(80, 24);
    let home = env.path("home");
    std::fs::create_dir_all(&home).unwrap();
    let install = || {
        let out = env
            .shux()
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .args(["--format", "json", "resume", "install", "claude"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).expect("JSON on stdout")
    };
    let first = install();
    assert_eq!(first["changed"], true);
    assert_eq!(first["agent"], "claude");
    assert_eq!(
        install()["changed"],
        false,
        "installing again changes nothing"
    );
    // A file it cannot read is left alone, and the error is JSON too.
    let settings = home.join(".claude/settings.json");
    std::fs::write(&settings, "{\"hooks\": [").unwrap();
    let out = env
        .shux()
        .env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .args(["--format", "json", "resume", "install", "claude"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error: Value = serde_json::from_slice(&out.stdout).expect("a JSON error on stdout");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not valid JSON"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{\"hooks\": [");
    // In text, the same error reads as itself: no daemon or RPC was involved.
    let out = env
        .shux()
        .env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .args(["resume", "install", "claude"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("not valid JSON"), "{text}");
    assert!(!text.contains("RPC"), "{text}");
}
