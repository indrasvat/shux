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

// ── one way to name a pane ───────────────────────────────────────────────────

/// `-p` (with `-s`, with a short id, or `-s` alone for the active pane) names
/// the same pane as the positional form, on every verb that took only that.
#[test]
fn every_pane_verb_takes_the_pane_as_dash_p() {
    let mut env = Env::new(80, 24);
    let pane = probe_pane(&mut env, "a");
    let short = &pane[..8];

    let rev = |args: &[&str]| -> u64 {
        let mut full = vec!["--format", "json", "pane"];
        full.extend_from_slice(args);
        let v: Value = serde_json::from_str(&env.ok(&full)).expect("json");
        v["result"]["revision"]
            .as_u64()
            .unwrap_or_else(|| panic!("{v}"))
    };
    let checkpoint = rev(&["checkpoint", "-p", &pane]);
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
        &checkpoint.to_string(),
    ]);
    let text = env.ok(&["pane", "glance", "-s", "a", "--text-only"]);
    assert!(
        text.contains("shape-ready"),
        "glance -s a named another pane:\n{text}"
    );

    // Each wait reports the pane it resolved; the id must be the full one.
    let targets: [&[&str]; 3] = [
        &["-p", &pane],
        &["-s", "a", "-p", short],
        &["-s", "a", "-w", "1"],
    ];
    for target in targets {
        let status = env.run(&[&["--format", "json", "pane", "status"], target].concat());
        assert_eq!(exit(&status), 0, "pane status {target:?}");
        assert_eq!(
            json_of(&status)["result"]["pane_id"],
            pane.as_str(),
            "status {target:?}"
        );
        for wait in [
            &["wait-exit", "--timeout", "0"][..],
            &["wait-command", "--timeout", "10ms"],
            &["wait-status", "--state", "blocked", "--timeout", "10ms"],
        ] {
            let mut args = vec!["--format", "json", "pane", wait[0]];
            args.extend_from_slice(target);
            args.extend_from_slice(&wait[1..]);
            let out = env.run(&args);
            // Exit 1 is the wait's own timeout: the pane was found and waited on.
            assert_eq!(
                exit(&out),
                1,
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert_eq!(
                json_of(&out)["result"]["pane_id"],
                pane.as_str(),
                "{args:?}"
            );
        }
    }
}

/// Two names for the pane must agree, `-s` must hold it, and a pane must be
/// named somehow: each is a usage error, exit 2, before anything is waited on.
#[test]
fn a_pane_named_two_ways_must_name_one_pane() {
    let mut env = Env::new(80, 24);
    let a = probe_pane(&mut env, "a");
    let b = probe_pane(&mut env, "b");

    env.ok(&["pane", "status", &a, "-p", &a]);
    for args in [
        vec!["pane", "status", &a, "-p", &b],
        vec!["pane", "wait-command", &a, "-p", &b, "--timeout", "1s"],
        vec!["pane", "glance", "--text-only", "-s", "b", "-p", &a],
        vec!["pane", "checkpoint"],
        vec!["pane", "wait-exit", "-w", "1"],
    ] {
        let out = env.run(&args);
        assert_eq!(
            exit(&out),
            2,
            "{args:?} was not refused:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ── one timeout format ───────────────────────────────────────────────────────

/// `wait-for` takes `--timeout <duration>` like every other wait; the old
/// `--timeout-ms` still works but is no longer what `--help` teaches.
#[test]
fn wait_for_takes_a_duration_timeout() {
    let mut env = Env::new(80, 24);
    let pane = probe_pane(&mut env, "a");
    let never = [
        "pane",
        "wait-for",
        "-s",
        "a",
        "-p",
        &pane,
        "--text",
        "never-on-screen",
    ];

    for timeout in [&["--timeout", "50ms"][..], &["--timeout-ms", "50"]] {
        let out = env.run(&[&never[..], timeout].concat());
        assert_eq!(exit(&out), 1, "{timeout:?} did not time out as a wait");
    }
    let found = env.run(&[
        "pane",
        "wait-for",
        "-s",
        "a",
        "-p",
        &pane,
        "--text",
        "shape-ready",
        "--timeout",
        "1m",
    ]);
    assert_eq!(
        exit(&found),
        0,
        "{}",
        String::from_utf8_lossy(&found.stderr)
    );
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

/// The paths a verb's `--help` lists under "Output (--format json):", each
/// with the flag that adds it (`(--wait)`), if any.
fn documented_paths(help: &str) -> Vec<(Option<String>, String)> {
    let section = help
        .split_once("Output (--format json):")
        .unwrap_or_else(|| panic!("no output section in:\n{help}"))
        .1;
    let paths: Vec<_> = section
        .lines()
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let path = words.next().filter(|w| w.starts_with('.'))?;
            let variant = words
                .next()
                .filter(|w| w.starts_with("(--"))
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

/// Walk `.a.b`, `.a[]` (first element) and `.[]`; `None` when absent or null.
fn lookup<'v>(v: &'v Value, path: &str) -> Option<&'v Value> {
    let mut cur = v;
    for seg in path.trim_start_matches('.').split('.') {
        let (field, each) = match seg.strip_suffix("[]") {
            Some(f) => (f, true),
            None => (seg, false),
        };
        if !field.is_empty() {
            cur = cur.get(field)?;
        }
        if each {
            cur = cur.as_array()?.first()?;
        }
    }
    (!cur.is_null()).then_some(cur)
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
    let v: Value = serde_json::from_str(&env.ok(&["--format", "json", "pane", "list", "-s", name]))
        .expect("json");
    let pane = v[0]["id"].as_str().expect("pane id").to_string();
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
    env.ok(&[
        "pane",
        "send-keys",
        "-s",
        session,
        "-p",
        pane,
        "--text",
        line,
    ]);
    env.ok(&[
        "pane",
        "send-keys",
        "-s",
        session,
        "-p",
        pane,
        "--data",
        "DQ==",
    ]);
}

/// Every path a listed verb's `--help` promises is non-null in what the real
/// command prints, so the help cannot drift from the output.
#[test]
fn help_names_the_json_paths_the_output_carries() {
    let mut env = Env::new(80, 24);
    let pane = probe_pane(&mut env, "a");
    let sh = integrated_shell(&mut env, "sh");

    // Each run: verb, the flag its paths need (None: the plain run), its JSON.
    let mut runs: Vec<(&str, Option<&str>, Value)> = Vec::new();
    let mut run = |verb: &'static str, variant: Option<&'static str>, args: &[&str], want: i32| {
        let out = env.run(&[&["--format", "json"], args].concat());
        assert_eq!(
            exit(&out),
            want,
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v = json_of(&out);
        runs.push((verb, variant, v.clone()));
        v
    };

    run(
        "session create",
        None,
        &["session", "create", "c", "-d", "--", "sleep", "900"],
        0,
    );
    run(
        "session create",
        Some("--wait"),
        &["session", "create", "cw", "-d", "--wait", "--", "true"],
        0,
    );
    run("session list", None, &["session", "list"], 0);
    run(
        "window create",
        None,
        &["window", "create", "-s", "c", "--", "sleep", "900"],
        0,
    );
    run("window list", None, &["window", "list", "-s", "c"], 0);
    run("pane list", None, &["pane", "list", "-s", "c"], 0);
    run(
        "pane split",
        None,
        &["pane", "split", "-s", "c", "--", "sleep", "900"],
        0,
    );
    let split = run(
        "pane split",
        Some("--wait"),
        &["pane", "split", "-s", "c", "--wait", "--", "true"],
        0,
    );
    run(
        "pane capture",
        None,
        &["pane", "capture", "-s", "a", "-p", &pane],
        0,
    );
    run(
        "pane wait-for",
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
        0,
    );
    run(
        "pane wait-settled",
        None,
        &["pane", "wait-settled", "-p", &pane, "--timeout", "10s"],
        0,
    );
    let exited = split["result"]["pane_id"].as_str().map(str::to_string);
    let exited = exited.unwrap_or_else(|| panic!("split --wait gave no pane: {split}"));
    run(
        "pane wait-exit",
        None,
        &["pane", "wait-exit", "-p", &exited, "--timeout", "1m"],
        0,
    );
    run(
        "pane run",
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
        0,
    );
    run("pane status", None, &["pane", "status", "-p", &sh], 0);

    let after = as_of(&env, &sh);
    type_line(&env, "sh", &sh, "echo shape-typed");
    let cmd = run(
        "pane wait-command",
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
        0,
    );

    type_line(
        &env,
        "sh",
        &sh,
        "printf '\\033]7501;state=done:id=shape-1\\033\\\\'",
    );
    let status = run(
        "pane wait-status",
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
        0,
    );
    runs.push(("pane wait-status", None, status));
    // `--output` only adds `stdout`: one run covers both.
    runs.push(("pane wait-command", None, cmd));
    for s in ["c", "cw"] {
        env.owns(s);
    }

    let verbs: Vec<&str> = {
        let mut v: Vec<&str> = runs.iter().map(|r| r.0).collect();
        v.dedup();
        v
    };
    for verb in verbs {
        let help = env.ok(&[verb.split(' ').collect::<Vec<_>>(), vec!["--help"]].concat());
        for (variant, path) in documented_paths(&help) {
            let (_, _, out) = runs
                .iter()
                .find(|r| r.0 == verb && r.1 == variant.as_deref())
                .unwrap_or_else(|| {
                    panic!("`{verb} --help` documents {path} for {variant:?}, which no run covers")
                });
            assert!(
                lookup(out, &path).is_some(),
                "`{verb} --help` says {path} ({variant:?}), but the output has none:\n{out:#}"
            );
        }
    }
}
