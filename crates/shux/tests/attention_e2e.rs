//! The attention plumbing against real daemons: the instance id that tells a
//! watcher its daemon restarted.

mod pane_e2e;

use pane_e2e::Env;

fn rpc(env: &Env, method: &str, params: &str) -> serde_json::Value {
    let out = env.ok(&[
        "--format", "json", "rpc", "call", method, "--params", params,
    ]);
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    v.get("result").cloned().unwrap_or(v)
}

/// One daemon answers every events reply with one instance; a restarted
/// daemon, whose `seq` starts again, with another.
#[test]
fn events_replies_name_the_daemon_instance() {
    let env = Env::new(80, 24);
    let history = rpc(&env, "events.history", "{}");
    let watch = rpc(&env, "events.watch", r#"{"timeout_ms":0}"#);
    let first = history["instance"].as_str().expect("instance").to_owned();
    assert_eq!(first.len(), 36, "{history}");
    assert_eq!(watch["instance"], first.as_str(), "{watch}");

    env.ok(&["daemon", "stop"]);
    let again = rpc(&env, "events.history", "{}");
    assert_ne!(again["instance"], first.as_str(), "{again}");
    assert!(again["instance"].is_string(), "{again}");
}

/// `daemon list --format json`, as (instance, state) pairs.
fn listed(env: &Env) -> Vec<(String, String)> {
    let out = env.ok(&["--format", "json", "daemon", "list"]);
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    v["daemons"]
        .as_array()
        .unwrap_or_else(|| panic!("no daemons: {v}"))
        .iter()
        .map(|d| {
            (
                d["instance"].as_str().unwrap_or_default().to_owned(),
                d["state"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn instance_of(env: &Env) -> String {
    rpc(env, "events.history", r#"{"count":1}"#)["instance"]
        .as_str()
        .expect("instance")
        .to_owned()
}

/// Two daemons in two runtime directories find each other through the
/// registry; one that stops leaves it, and listing never starts a daemon.
#[test]
fn daemon_list_shows_every_daemon_of_this_user() {
    let a = Env::new(80, 24);
    let mut b = Env::new(80, 24);
    b.share_registry(&a);
    let (ia, ib) = (instance_of(&a), instance_of(&b));
    let both = |l: &[(String, String)]| {
        [&ia, &ib]
            .iter()
            .all(|i| l.contains(&((*i).clone(), "live".to_owned())))
    };
    shux_testkit::wait_until("both daemons listed", || both(&listed(&a)));

    b.ok(&["daemon", "stop"]);
    let after = listed(&b);
    assert_eq!(after, [(ia.clone(), "live".to_owned())], "{after:?}");
    assert!(
        !b.path("runtime/shux/shux.pid").exists(),
        "daemon list started a daemon"
    );
    let row = a.ok(&["daemon", "list"]);
    assert!(row.contains("runtime") && row.contains("live"), "{row}");
}

fn rows(env: &Env) -> Vec<serde_json::Value> {
    rpc(env, "attention.list", "{}")["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn row_of<'a>(rows: &'a [serde_json::Value], session: &str) -> Option<&'a serde_json::Value> {
    rows.iter().find(|r| r["session"] == session)
}

/// A question reworded under the same record shows its new words, though
/// the change moves no bus event, only the terminal's status.
#[test]
fn a_reworded_question_shows_its_new_words() {
    let mut env = Env::new(80, 24);
    let next = env.work("reword.next");
    env.pane_running(
        "ask",
        &format!(
            "printf '\\033]7501;state=blocked:id=q:msg=Zmlyc3Q=\\033\\\\'\n\
             while [ ! -e '{}' ]; do sleep 0.05; done\n\
             printf '\\033]7501;state=blocked:id=q:msg=c2Vjb25k\\033\\\\'",
            next.display()
        ),
    );
    let text = |env: &Env| row_of(&rows(env), "ask").map(|r| r["text"].clone());
    shux_testkit::wait_until("the first words", || text(&env) == Some("first".into()));
    std::fs::write(&next, "").expect("write the go file");
    shux_testkit::wait_until("the new words", || text(&env) == Some("second".into()));
}

/// Real panes reporting through the real protocols each give the row the
/// design names, or none; a dismissal hides one episode and is undone.
#[test]
fn attention_rows_follow_what_panes_report() {
    let mut env = Env::new(80, 24);
    // An agent blocked on a permission, with its words (base64, per OSC 7501).
    env.pane_running(
        "need",
        r"printf '\033]7501;state=blocked:kind=permission:app=claude-code:msg=YXBwcm92ZSBCYXNoOiBtYWtlIHJlbGVhc2U=\033\\'",
    );
    // A shell whose last command failed, named by its cmdline_url.
    env.pane_running(
        "cmd",
        r"printf '\033]133;A\007$ \033]133;C;cmdline_url=make%%20test\007boom\n\033]133;D;2\007\033]133;A\007$ '",
    );
    // Ctrl-C is the person's own act, and a missing code is no failure.
    env.pane_running(
        "quit",
        r"printf '\033]133;C\007\033]133;D;130\007\033]133;C\007\033]133;D\007'",
    );
    env.pane_running("done", r"printf '\033]7501;state=done:app=codex\033\\'");
    env.ok(&[
        "session", "create", "dead", "-d", "--", "sh", "-c", "exit 3",
    ]);
    env.owns("dead");

    let all = shux_testkit::wait_for("four rows", || {
        let r = rows(&env);
        (r.len() == 4
            && ["need", "cmd", "done", "dead"]
                .iter()
                .all(|s| row_of(&r, s).is_some()))
        .then_some(r)
    });
    let need = row_of(&all, "need").unwrap();
    assert_eq!(
        (&need["group"], &need["kind"], &need["app"], &need["text"]),
        (
            &"need".into(),
            &"permission".into(),
            &"claude-code".into(),
            &"approve Bash: make release".into()
        ),
        "{need}"
    );
    let cmd = row_of(&all, "cmd").unwrap();
    assert_eq!(
        (
            &cmd["group"],
            &cmd["kind"],
            &cmd["command"],
            &cmd["exit_code"]
        ),
        (
            &"fail".into(),
            &"command".into(),
            &"make test".into(),
            &2.into()
        ),
        "{cmd}"
    );
    let dead = row_of(&all, "dead").unwrap();
    assert_eq!(
        (
            &dead["group"],
            &dead["kind"],
            &dead["exit_code"],
            &dead["command"]
        ),
        (
            &"fail".into(),
            &"program".into(),
            &3.into(),
            &"sh -c exit 3".into()
        ),
        "{dead}"
    );
    let done = row_of(&all, "done").unwrap();
    assert_eq!(
        (&done["group"], &done["app"]),
        (&"done".into(), &"codex".into()),
        "{done}"
    );
    // The queue: needs, then failures, then finishes.
    let groups: Vec<_> = all.iter().map(|r| r["group"].as_str().unwrap()).collect();
    assert_eq!(groups, ["need", "fail", "fail", "done"]);

    let key = need["key"].as_str().unwrap().to_owned();
    let dismiss = |k: &str| rpc(&env, "attention.dismiss", &format!(r#"{{"key":"{k}"}}"#));
    let restore = |k: &str| rpc(&env, "attention.restore", &format!(r#"{{"key":"{k}"}}"#));
    // A reply means it is done: the next list already shows it.
    assert_eq!(dismiss(&key)["dismissed"], true);
    assert!(row_of(&rows(&env), "need").is_none());
    assert_eq!(rpc(&env, "attention.list", "{}")["counts"]["need"], 0);
    assert_eq!(dismiss("no:such:key:1")["dismissed"], false);
    assert_eq!(restore(&key)["restored"], true);
    assert!(row_of(&rows(&env), "need").is_some());

    env.ok(&["session", "kill", "dead"]);
    shux_testkit::wait_until("a killed pane's row gone", || {
        row_of(&rows(&env), "dead").is_none()
    });

    // The registry carries the counts the status bar of another daemon reads.
    shux_testkit::wait_until("the registry's counts follow", || {
        let out = env.ok(&["--format", "json", "daemon", "list"]);
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        v["daemons"][0]["counts"] == serde_json::json!({"need": 1, "fail": 1, "done": 1})
    });
}
