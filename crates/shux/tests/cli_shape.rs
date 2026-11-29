//! The CLI's shape is what an agent learns from `--help`: every pane verb
//! names its pane with `-p`, every wait takes `--timeout <duration>`, and the
//! JSON paths a verb's `--help` documents are the ones its output carries.

mod pane_e2e;

use pane_e2e::{COLOUR_PROBE, Env};
use serde_json::Value;
use std::process::{Command, Output};

const PROBE_SCRIPT: &str = "printf '%b\\n' \"shape-ready $PROBE\"";

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "not json ({e}): {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[track_caller]
fn exit(out: &Output) -> i32 {
    out.status.code().expect("exited, not signalled")
}

/// A session `name` whose pane printed the colour probe; returns the pane id.
fn probe_pane(env: &mut Env, name: &str) -> String {
    let pane = env.pane_running(name, &format!("PROBE='{COLOUR_PROBE}'\n{PROBE_SCRIPT}"));
    env.wait_for(name, &pane, "shape-ready");
    env.assert_colour_probe(&pane);
    pane
}

fn pane_ids(env: &Env, session: &str, window: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(&env.ok(&[
        "--format", "json", "pane", "list", "-s", session, "-w", window,
    ]))
    .expect("json");
    v.as_array()
        .expect("array")
        .iter()
        .map(|p| p["id"].as_str().expect("id").to_string())
        .collect()
}

// ── one way to name a pane ───────────────────────────────────────────────────

/// `-p` (with `-s`, `-w`, a short id, or `-s -w` alone for that window's active
/// pane) names the same pane as the positional form, on every verb that took
/// only that, in a session where the active pane is another one.
#[test]
fn every_pane_verb_takes_the_pane_as_dash_p() {
    let mut env = Env::new(80, 24);
    let pane = probe_pane(&mut env, "a");
    let short = &pane[..8];
    // Window 2 is active afterwards, so `-s a` alone names its pane, not `pane`.
    env.ok(&["window", "create", "-s", "a", "--", "sleep", "900"]);
    let other = pane_ids(&env, "a", "2").remove(0);

    let rev = |args: &[&str]| -> u64 {
        let v: Value =
            serde_json::from_str(&env.ok(&[&["--format", "json", "pane"], args].concat()))
                .expect("json");
        v["result"]["revision"]
            .as_u64()
            .unwrap_or_else(|| panic!("{v}"))
    };
    let checkpoint = rev(&["checkpoint", "-p", &pane]).to_string();
    rev(&["wait-settled", "-s", "a", "-p", short, "--timeout", "10s"]);
    env.ok(&[
        "pane",
        "diff",
        "-s",
        "a",
        "-w",
        "1",
        "-p",
        short,
        "--since",
        &checkpoint,
    ]);
    let glance = |target: &[&str]| env.ok(&[&["pane", "glance", "--text-only"], target].concat());
    assert!(glance(&["-s", "a", "-w", "1"]).contains("shape-ready"));
    assert!(
        !glance(&["-s", "a"]).contains("shape-ready"),
        "-s alone is window 2's pane"
    );

    // Each wait reports the pane it resolved; the id must be the full one.
    let targets: [(&[&str], &str); 5] = [
        (&[pane.as_str()], &pane),
        (&["-p", &pane], &pane),
        (&["-s", "a", "-w", "1", "-p", short], &pane),
        (&["-s", "a", "-w", "1"], &pane),
        (&["-s", "a"], &other),
    ];
    for (target, want) in targets {
        let status = env.run(&[&["--format", "json", "pane", "status"], target].concat());
        assert_eq!(exit(&status), 0, "pane status {target:?}");
        assert_eq!(
            json_of(&status)["result"]["pane_id"],
            want,
            "status {target:?}"
        );
        for wait in [
            &["wait-exit", "--timeout", "0"][..],
            &["wait-command", "--timeout", "10ms"],
            &["wait-status", "--state", "blocked", "--timeout", "10ms"],
        ] {
            let args = [&["--format", "json", "pane", wait[0]], target, &wait[1..]].concat();
            let out = env.run(&args);
            // Exit 1 is the wait's own timeout: the pane was found and waited on.
            assert_eq!(
                exit(&out),
                1,
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert_eq!(json_of(&out)["result"]["pane_id"], want, "{args:?}");
        }
    }
}

/// Two names for the pane must agree, and `-s`/`-w` must hold it: a usage
/// error is 2, no such pane is 2 for a wait and 3 for a lens verb, as an
/// unknown pane id already was.
#[test]
fn a_pane_named_two_ways_must_name_one_pane() {
    let mut env = Env::new(80, 24);
    let a = probe_pane(&mut env, "a");
    let b = probe_pane(&mut env, "b");
    env.ok(&["window", "create", "-s", "a", "--", "sleep", "900"]);

    env.ok(&["pane", "status", &a, "-p", &a]);
    for (args, want) in [
        (vec!["pane", "status", &a, "-p", &b], 2),
        (
            vec!["pane", "wait-command", &a, "-p", &b, "--timeout", "1s"],
            2,
        ),
        (vec!["pane", "status", "-s", "b", "-p", &a], 2),
        (vec!["pane", "status", "-s", "a", "-w", "2", "-p", &a], 2),
        (
            vec![
                "pane",
                "wait-for",
                "-s",
                "b",
                "-p",
                &a,
                "--text",
                "shape-ready",
            ],
            2,
        ),
        (
            vec!["pane", "glance", "--text-only", "-s", "b", "-p", &a],
            3,
        ),
        (vec!["pane", "glance", "--text-only", "-p", "ffffffff"], 3),
        (vec!["pane", "status", "-p", "ffffffff"], 2),
    ] {
        let out = env.run(&args);
        assert_eq!(
            exit(&out),
            want,
            "{args:?}:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// A pane that is not named, or named twice, is refused before a daemon is
/// started for it.
#[test]
fn a_refused_target_starts_no_daemon() {
    let env = Env::new(80, 24);
    for args in [
        &["pane", "checkpoint"][..],
        &["pane", "wait-exit", "-w", "1"],
        &["pane", "status", "aaaa1111", "-p", "bbbb2222"],
        &[
            "--format",
            "json",
            "pane",
            "wait-command",
            "aaaa1111",
            "-p",
            "bbbb2222",
        ],
    ] {
        let out = env.run(args);
        assert_eq!(
            exit(&out),
            2,
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let pidfile = env.path("runtime/shux/shux.pid");
    assert!(!pidfile.exists(), "a refused command started a daemon");
}

/// A `lens run` scratch session is named by its name as well as its id, as
/// before `-s` was checked against `-p`.
#[test]
fn a_scratch_session_is_found_by_name() {
    let mut env = Env::new(80, 24);
    let run: Value =
        serde_json::from_str(&env.ok(&["--format", "json", "lens", "run", "--", "sleep", "900"]))
            .expect("json");
    let sid = run["result"]["session_id"].as_str().expect("session_id");
    let pane = run["result"]["pane_id"].as_str().expect("pane_id");
    let list: Value = serde_json::from_str(&env.ok(&[
        "--format",
        "json",
        "session",
        "list",
        "--include-scratch",
    ]))
    .expect("json");
    let name = list["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .find(|s| s["id"] == sid)
        .and_then(|s| s["name"].as_str())
        .expect("scratch name")
        .to_string();
    env.owns(&name);
    for verb in [&["status"][..], &["wait-exit", "--timeout", "0"]] {
        let args = [
            &["--format", "json", "pane", verb[0], "-s", &name, "-p", pane],
            &verb[1..],
        ]
        .concat();
        let out = env.run(&args);
        assert_ne!(
            exit(&out),
            2,
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(json_of(&out)["result"]["pane_id"], pane, "{args:?}");
    }
}

/// A daemon that cannot be reached is exit 3 on every wait, never 1, which
/// is each wait's timeout.
#[test]
fn an_unreachable_daemon_is_not_a_timeout() {
    let env = Env::new(80, 24);
    for wait in ["wait-settled", "wait-exit", "wait-command"] {
        let out = env.run(&[
            "--socket",
            "/dev/null/shux.sock",
            "pane",
            wait,
            "-p",
            "ffffffff",
            "--timeout",
            "1s",
        ]);
        assert_eq!(
            exit(&out),
            3,
            "{wait}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ── one timeout format ───────────────────────────────────────────────────────

/// `wait-for` takes `--timeout <duration>` like every other wait, and the
/// value reaches the daemon; the old `--timeout-ms` still works but is no
/// longer what `--help` teaches.
#[test]
fn wait_for_takes_a_duration_timeout() {
    let mut env = Env::new(80, 24);
    let pane = probe_pane(&mut env, "a");
    let never = [
        "--format",
        "json",
        "pane",
        "wait-for",
        "-s",
        "a",
        "-p",
        &pane,
        "--text",
        "never-on-screen",
    ];

    for (timeout, ms) in [
        (&["--timeout", "50ms"][..], 50),
        (&["--timeout", "1s"], 1000),
        (&["--timeout-ms", "70"], 70),
    ] {
        let out = env.run(&[&never[..], timeout].concat());
        assert_eq!(exit(&out), 1, "{timeout:?} did not time out as a wait");
        assert_eq!(
            json_of(&out)["error"]["data"]["timeout_ms"],
            ms,
            "{timeout:?}"
        );
    }
    for refused in [
        &["--timeout", "2h"][..],
        &["--timeout", "1s", "--timeout-ms", "50"],
    ] {
        let out = env.run(&[&never[..], refused].concat());
        assert_eq!(exit(&out), 2, "{refused:?} was not refused");
    }

    let help = env.ok(&["pane", "wait-for", "--help"]);
    assert!(help.contains("--timeout <DURATION>"), "{help}");
    assert!(
        !help.contains("timeout-ms"),
        "the hidden alias is in --help:\n{help}"
    );
}

// ── output shapes in --help ──────────────────────────────────────────────────

/// Paths each verb's help must keep: the ones agents guessed wrong most.
const REQUIRED: &[(&str, &str)] = &[
    ("session create", ".id"),
    ("session create", ".window_id"),
    ("session create", ".pane_id"),
    ("session list", ".sessions[].id"),
    ("window create", ".pane_id"),
    ("window list", ".[].id"),
    ("pane list", ".[].id"),
    ("pane split", ".pane.id"),
    ("pane run", ".exit_code"),
    ("pane run", ".stdout"),
    ("pane capture", ".text"),
    ("pane status", ".result.as_of"),
    ("pane wait-command", ".result.exit_code"),
    ("pane wait-exit", ".result.exit_code"),
    ("pane wait-exit", ".result.signal"),
];

/// The paths a verb's `--help` lists under "Output (--format json):", each
/// with the condition that adds it (`(--wait)`, `(signal)`), if any.
fn documented_paths(help: &str) -> Vec<(Option<String>, String)> {
    let section = help
        .split_once("Output (--format json):")
        .unwrap_or_else(|| panic!("no output section in:\n{help}"))
        .1;
    let lines: Vec<&str> = section
        .lines()
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .collect();
    for line in &lines {
        // A longer line is two run together, or wraps: either hides a path.
        assert!(
            line.chars().count() <= 80,
            "output line over 80 columns: {line:?}"
        );
    }
    let paths: Vec<_> = lines
        .iter()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let path = words.next().filter(|w| w.starts_with('.'))?;
            let variant = words
                .next()
                .filter(|w| w.starts_with('(') && w.ends_with(')'))
                .map(|w| w.trim_matches(['(', ')']).to_string());
            Some((variant, path.to_string()))
        })
        .collect();
    assert!(
        !paths.is_empty(),
        "output section lists no path:\n{section}"
    );
    paths
}

/// Whether `.a.b`, `.a[]` (every element) and `.[]` are all present and non-null.
fn present(v: &Value, segs: &[&str]) -> bool {
    let Some((seg, rest)) = segs.split_first() else {
        return !v.is_null();
    };
    let (field, each) = match seg.strip_suffix("[]") {
        Some(f) => (f, true),
        None => (*seg, false),
    };
    let v = if field.is_empty() {
        Some(v)
    } else {
        v.get(field)
    };
    match (v, each) {
        (None, _) => false,
        (Some(v), false) => present(v, rest),
        (Some(v), true) => v
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(|e| present(e, rest))),
    }
}

/// A bash that sources the shell integration (needs 4.4+ for PS0).
fn integrated_shell(env: &mut Env, name: &str) -> String {
    let bash = [
        "bash",
        "/opt/homebrew/bin/bash",
        "/usr/local/bin/bash",
        "/bin/bash",
    ]
    .into_iter()
    .find(|b| {
        Command::new(b)
            .args(["-c", "((BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 404))"])
            .status()
            .is_ok_and(|s| s.success())
    })
    .expect("these tests need bash 4.4 or newer");
    let rc = env.work(&format!("{name}.rc"));
    let path = std::env::var("PATH").expect("PATH");
    std::fs::write(
        &rc,
        format!(
            "export PATH='{path}'\nPS1='shape-prompt $ '\neval \"$('{}' shell-integration bash)\"\n",
            env!("CARGO_BIN_EXE_shux")
        ),
    )
    .expect("rc");
    let rc = rc.to_str().expect("utf-8 path").to_string();
    env.ok(&[
        "session",
        "create",
        name,
        "-d",
        "--",
        bash,
        "--noprofile",
        "--rcfile",
        &rc,
        "-i",
    ]);
    env.owns(name);
    let pane = pane_ids(env, name, "1").remove(0);
    env.wait_for(name, &pane, "shape-prompt");
    pane
}

fn as_of(env: &Env, pane: &str) -> String {
    let v: Value =
        serde_json::from_str(&env.ok(&["--format", "json", "pane", "status", "-p", pane]))
            .expect("json");
    v["result"]["as_of"].as_u64().expect("as_of").to_string()
}

fn type_line(env: &Env, session: &str, pane: &str, line: &str) {
    for keys in [["--text", line], ["--data", "DQ=="]] {
        env.ok(&[&["pane", "send-keys", "-s", session, "-p", pane], &keys[..]].concat());
    }
}

/// Every path a listed verb's `--help` promises is non-null in what the real
/// command prints, so the help cannot drift from the output.
#[test]
fn help_names_the_json_paths_the_output_carries() {
    let mut env = Env::new(80, 24);
    let pane = probe_pane(&mut env, "a");
    let sh = integrated_shell(&mut env, "sh");
    for s in ["c", "cw", "sig"] {
        env.owns(s);
    }

    // Each run: the condition its paths need (None: the plain run), its JSON.
    // The verb is the run's first two words.
    let mut runs: Vec<(String, Option<&str>, Value)> = Vec::new();
    let mut run = |variant: Option<&'static str>, args: &[&str]| {
        let out = env.run(&[&["--format", "json"], args].concat());
        assert_eq!(
            exit(&out),
            0,
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v = json_of(&out);
        runs.push((args[..2].join(" "), variant, v.clone()));
        v
    };

    run(
        None,
        &["session", "create", "c", "-d", "--", "sleep", "900"],
    );
    run(
        Some("--wait"),
        &["session", "create", "cw", "-d", "--wait", "--", "true"],
    );
    run(None, &["session", "list"]);
    run(None, &["window", "create", "-s", "c", "--", "sleep", "900"]);
    run(
        Some("--wait"),
        &["window", "create", "-s", "c", "--wait", "--", "true"],
    );
    run(None, &["window", "list", "-s", "c"]);
    run(None, &["pane", "list", "-s", "c"]);
    run(None, &["pane", "split", "-s", "c", "--", "sleep", "900"]);
    let split = run(
        Some("--wait"),
        &["pane", "split", "-s", "c", "--wait", "--", "true"],
    );
    run(None, &["pane", "capture", "-s", "a", "-p", &pane]);
    run(
        None,
        &[
            "pane",
            "wait-for",
            "-s",
            "a",
            "-p",
            &pane,
            "--text",
            "shape-ready",
        ],
    );
    run(
        None,
        &["pane", "wait-settled", "-p", &pane, "--timeout", "10s"],
    );
    let exited = split["result"]["pane_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{split}"))
        .to_string();
    run(
        None,
        &["pane", "wait-exit", "-p", &exited, "--timeout", "1m"],
    );
    let killed = run(
        None,
        &[
            "session",
            "create",
            "sig",
            "-d",
            "--",
            "sh",
            "-c",
            "kill -TERM $$",
        ],
    );
    let killed = killed["pane_id"].as_str().expect("pane_id").to_string();
    run(
        Some("signal"),
        &["pane", "wait-exit", "-p", &killed, "--timeout", "1m"],
    );
    run(
        None,
        &[
            "pane",
            "run",
            "-s",
            "sh",
            "-p",
            &sh,
            "--timeout",
            "1m",
            "-c",
            "echo shape-run",
        ],
    );
    let before_async = as_of(&env, &sh);
    let started = run(
        Some("--async"),
        &[
            "pane", "run", "-s", "sh", "-p", &sh, "--async", "-c", "true",
        ],
    );
    assert_eq!(started["state"], "running", "{started}");
    run(None, &["pane", "status", "-p", &sh]);

    // The async run must end before the floor for the typed command is read.
    let waited = env.run(&[
        "pane",
        "wait-command",
        "-p",
        &sh,
        "--after",
        &before_async,
        "--timeout",
        "1m",
    ]);
    assert_eq!(
        exit(&waited),
        0,
        "{}",
        String::from_utf8_lossy(&waited.stderr)
    );
    let after = as_of(&env, &sh);
    type_line(&env, "sh", &sh, "echo shape-typed");
    let cmd = run(
        Some("--output"),
        &[
            "pane",
            "wait-command",
            "-p",
            &sh,
            "--after",
            &after,
            "--timeout",
            "1m",
            "--output",
        ],
    );
    type_line(
        &env,
        "sh",
        &sh,
        "printf '\\033]7501;state=done:id=shape-1\\033\\\\'",
    );
    let status = run(
        Some("--id"),
        &[
            "pane",
            "wait-status",
            "-p",
            &sh,
            "--id",
            "shape-1",
            "--state",
            "done",
            "--timeout",
            "1m",
        ],
    );
    // `--output` and `--id` only add fields: one run covers both.
    let typed = cmd["result"]["stdout"].as_str().unwrap_or_default();
    assert!(
        typed.contains("shape-typed"),
        "waited for another command: {cmd}"
    );
    runs.push(("pane wait-command".into(), None, cmd));
    runs.push(("pane wait-status".into(), None, status));

    let mut verbs: Vec<&str> = runs.iter().map(|r| r.0.as_str()).collect();
    verbs.sort_unstable();
    verbs.dedup();
    for (verb, path) in REQUIRED {
        assert!(verbs.contains(verb), "{verb} is required but never run");
        let help = env.ok(&[verb.split(' ').collect::<Vec<_>>(), vec!["--help"]].concat());
        assert!(
            documented_paths(&help).iter().any(|(_, p)| p == path),
            "`{verb} --help` no longer documents {path}"
        );
    }
    for verb in verbs {
        let help = env.ok(&[verb.split(' ').collect::<Vec<_>>(), vec!["--help"]].concat());
        for (variant, path) in documented_paths(&help) {
            let (_, _, out) = runs
                .iter()
                .find(|r| r.0 == verb && r.1 == variant.as_deref())
                .unwrap_or_else(|| {
                    panic!("`{verb} --help` documents {path} for {variant:?}, which no run covers")
                });
            let segs: Vec<&str> = path.trim_start_matches('.').split('.').collect();
            assert!(
                present(out, &segs),
                "`{verb} --help` says {path} ({variant:?}), but the output has none:\n{out:#}"
            );
        }
    }
}
