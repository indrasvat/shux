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

const ASKING: &str =
    r"printf '\033]7501;state=blocked:kind=question:app=codex:msg=U2hvdWxkIGl0IHNheSBoaT8=\033\\'";
const FAILING: &str = r"printf '\033]133;A\007$ \033]133;C;cmdline_url=make%%20test\007boom\n\033]133;D;2\007\033]133;A\007$ '";

/// `shux attention --format json`, as `env`'s user runs it.
fn attention(env: &Env) -> serde_json::Value {
    let out = env.ok(&["--format", "json", "attention"]);
    serde_json::from_str(&out).expect("json")
}

/// One queue from every daemon of this user, read without starting one.
#[test]
fn shux_attention_lists_every_daemon_in_one_queue() {
    let mut a = Env::new(80, 24);
    let mut b = Env::new(80, 24);
    b.share_registry(&a);
    b.pane_running("tests", FAILING);
    a.pane_running("ask", ASKING);
    let mut reader = Env::new(80, 24);
    reader.share_registry(&a);

    let v = shux_testkit::wait_for("rows from both daemons", || {
        let v = attention(&reader);
        (v["rows"].as_array().map_or(0, Vec::len) == 2).then_some(v)
    });
    let row = |i: usize, k: &str| v["rows"][i][k].as_str().unwrap_or_default().to_owned();
    assert_eq!(
        [row(0, "session"), row(0, "group"), row(0, "title")],
        ["ask", "need", "Should it say hi?"],
        "{v}"
    );
    assert_eq!(
        [row(1, "session"), row(1, "group"), row(1, "title")],
        ["tests", "fail", "make test failed"],
        "{v}"
    );
    assert_ne!(row(0, "instance"), row(1, "instance"), "{v}");
    let states: Vec<_> = v["daemons"]
        .as_array()
        .expect("daemons")
        .iter()
        .map(|d| d["state"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(states, ["live", "live"], "{v}");
    assert!(
        !reader.path("runtime/shux/shux.pid").exists(),
        "shux attention started a daemon"
    );

    // A daemon that stops answering is named, not silently left out.
    // Frozen, not moved aside: a running daemon rebinds a missing socket.
    let b_pid: i32 = std::fs::read_to_string(b.path("runtime/shux/shux.pid"))
        .expect("b's pidfile")
        .trim()
        .parse()
        .expect("a pid");
    // SAFETY: kill(2) on the daemon this test started.
    assert_eq!(unsafe { libc::kill(b_pid, libc::SIGSTOP) }, 0);
    let out = reader.run(&["--format", "plain", "attention"]);
    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(b_pid, libc::SIGCONT) }, 0);
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let warned: Vec<_> = stderr.lines().collect();
    assert_eq!(warned.len(), 1, "stderr: {stderr}");
    assert!(warned[0].contains("not answering"), "stderr: {stderr}");
}

/// `--socket` narrows both readers to the one daemon serving it, and a socket
/// no daemon of yours serves is an error, not an empty answer.
#[test]
fn socket_names_the_one_daemon_to_read() {
    let mut a = Env::new(80, 24);
    let mut b = Env::new(80, 24);
    b.share_registry(&a);
    b.pane_running("tests", FAILING);
    a.pane_running("ask", ASKING);
    let ib = instance_of(&b);
    instance_of(&a);
    shux_testkit::wait_until("both daemons listed", || listed(&a).len() == 2);
    let b_socket = b.path("runtime/shux/shux.sock");
    let b_socket = b_socket.to_str().expect("a UTF-8 path");

    let out = a.ok(&["--format", "json", "--socket", b_socket, "daemon", "list"]);
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    let only: Vec<_> = v["daemons"]
        .as_array()
        .expect("daemons")
        .iter()
        .map(|d| d["instance"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(only, [ib.as_str()], "{v}");

    let v = shux_testkit::wait_for("b's row alone", || {
        let out = a.ok(&["--format", "json", "--socket", b_socket, "attention"]);
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        (v["rows"].as_array().map_or(0, Vec::len) == 1).then_some(v)
    });
    assert_eq!(v["rows"][0]["session"], "tests", "{v}");
    assert_eq!(v["daemons"].as_array().map_or(0, Vec::len), 1, "{v}");

    // SHUX_SOCKET picks a daemon to talk to; it never narrows these readers.
    for command in [&["daemon", "list"][..], &["attention"]] {
        let out = a
            .shux()
            .env("SHUX_SOCKET", b_socket)
            .args([&["--format", "json"], command].concat())
            .output()
            .expect("spawn shux");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("{command:?}: {e}: {}", String::from_utf8_lossy(&out.stderr))
        });
        assert_eq!(
            v["daemons"].as_array().map_or(0, Vec::len),
            2,
            "{command:?}: {v}"
        );
    }

    let nobody = a.path("nobody.sock");
    let nobody = nobody.to_str().expect("a UTF-8 path");
    // Through a directory that does not exist: the kernel's no, not a lexical yes.
    let through_nothing = b.path("nothing/../runtime/shux/shux.sock");
    let through_nothing = through_nothing.to_str().expect("a UTF-8 path");
    for (command, path) in [
        (&["daemon", "list"][..], nobody),
        (&["attention"], nobody),
        (&["daemon", "list"], through_nothing),
        (&["attention"], through_nothing),
    ] {
        let out = a.run(&[&["--format", "json", "--socket", path], command].concat());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{command:?} accepted {path}");
        assert!(
            stderr.contains("no running daemon of yours serves"),
            "{command:?}: {stderr}"
        );
    }
}

/// A screen narrowed by `--socket` lets go of its daemon when it stops, as
/// the unnarrowed screen does.
#[test]
fn a_narrowed_screen_lets_go_of_a_daemon_that_stops() {
    let a = Env::new(80, 24);
    let mut b = Env::new(80, 24);
    b.share_registry(&a);
    b.pane_running("ask", ASKING);
    instance_of(&b);
    let b_socket = b.path("runtime/shux/shux.sock");
    let mut host = Env::new(100, 30);
    let pane = run_in(
        &mut host,
        "term",
        &a,
        &format!("--socket '{}' attention", b_socket.display()),
    );
    host.wait_for("term", &pane, "WAITING ON");
    b.ok(&["daemon", "stop"]);
    host.wait_for("term", &pane, "has stopped");
    assert!(
        !host.capture("term", &pane).contains("WAITING ON"),
        "{}",
        host.capture("term", &pane)
    );
}

/// The sessions `env`'s daemon has clients attached to.
fn attached(env: &Env) -> Vec<String> {
    env.ok(&["--format", "plain", "client", "list"])
        .lines()
        .filter_map(|l| l.split('\t').nth(1).map(str::to_owned))
        .collect()
}

/// A real attach, in a pane of `host`'s daemon, to `session` on `target`'s.
fn attach_in(host: &mut Env, target: &Env, session: &str, flags: &str) -> String {
    run_in(
        host,
        "term",
        target,
        &format!("session attach {flags} {session}"),
    )
}

/// `shux <args>` as `target`'s user, in a terminal: a pane of `host`'s daemon,
/// in its session `term`.
fn run_in(host: &mut Env, term: &str, target: &Env, args: &str) -> String {
    let script = format!(
        "unset SHUX SHUX_SOCKET SHUX_PANE_ID\n\
         export XDG_RUNTIME_DIR='{}' XDG_STATE_HOME='{}' XDG_CONFIG_HOME='{}' SHUX_REGISTRY_DIR='{}'\n\
         exec '{}' {args}",
        target.path("runtime").display(),
        target.path("state").display(),
        target.path("config").display(),
        target.path("registry").display(),
        env!("CARGO_BIN_EXE_shux"),
    );
    host.pane_running(term, &script)
}

/// Enter on the standalone screen, on a row of another daemon: the terminal
/// it ran in is now attached there.
#[test]
fn enter_on_shux_attention_attaches_to_a_pane_on_another_daemon() {
    let mut a = Env::new(100, 30);
    let mut b = Env::new(100, 30);
    b.share_registry(&a);
    a.pane_running("home", "echo home-pane");
    b.pane_running("far", ASKING);
    let mut host = Env::new(120, 34);
    let pane = run_in(&mut host, "term", &a, "attention");
    host.wait_for("term", &pane, "WAITING ON");
    keys(&host, &pane, "--data", "DQ==");

    let landed = shux_testkit::poll_until(shux_testkit::BUDGET, || attached(&b) == ["far"]);
    assert!(
        landed,
        "Enter never attached to far; screen:\n{}",
        host.capture("term", &pane)
    );
    assert!(attached(&a).is_empty(), "{:?}", attached(&a));
}

/// A writable attach counts the panes waiting on every daemon; a read-only
/// one only its own session's.
#[test]
fn only_a_writable_attach_counts_waiting_panes_on_other_daemons() {
    let mut a = Env::new(100, 30);
    let mut b = Env::new(100, 30);
    b.share_registry(&a);
    a.pane_running("home", ASKING);
    b.pane_running("far", ASKING);
    let mut host = Env::new(120, 34);
    let writer = attach_in(&mut host, &a, "home", "");
    host.wait_for("term", &writer, "2 waiting (1 here)");
    let watcher = run_in(&mut host, "watch", &a, "session attach --read-only home");
    // Drawn after the writer saw both daemons' counts.
    host.wait_for("watch", &watcher, " 1 waiting ");
    let bar = host.capture("watch", &watcher);
    assert!(!bar.contains("2 waiting"), "{bar}");
}

fn keys(host: &Env, pane: &str, how: &str, what: &str) {
    host.ok(&["pane", "send-keys", "-s", "term", "-p", pane, how, what]);
}

/// Prefix a, then Enter on a row of another daemon: the same terminal is now
/// attached there, and the daemon it left has no client.
#[test]
fn prefix_a_takes_an_attach_to_a_pane_on_another_daemon() {
    let mut a = Env::new(100, 30);
    let mut b = Env::new(100, 30);
    b.share_registry(&a);
    a.pane_running("home", "echo home-pane");
    b.pane_running("far", ASKING);
    let mut host = Env::new(120, 34);
    let pane = attach_in(&mut host, &a, "home", "");
    host.wait_for("term", &pane, "home-pane");
    // The status bar counts the other daemon's pane too.
    host.wait_for("term", &pane, "1 waiting elsewhere");

    keys(&host, &pane, "--data", "AA=="); // the default prefix, Ctrl-Space
    keys(&host, &pane, "--text", "a");
    host.wait_for("term", &pane, "WAITING ON");
    keys(&host, &pane, "--data", "DQ==");

    let moved = shux_testkit::poll_until(shux_testkit::BUDGET, || {
        attached(&b) == ["far"] && attached(&a).is_empty()
    });
    assert!(
        moved,
        "the attach never moved; screen:\n{}",
        host.capture("term", &pane)
    );
    keys(&host, &pane, "--data", "AA==");
    keys(&host, &pane, "--text", "d");
    host.wait_for("term", &pane, "detached from session 'far'");
}

/// A jump to an attach socket that accepts and never answers gives the
/// screen back, and the attach stays where it was.
#[test]
fn a_jump_to_an_attach_socket_that_never_answers_gives_the_screen_back() {
    let mut a = Env::new(100, 30);
    let mut b = Env::new(100, 30);
    b.share_registry(&a);
    a.pane_running("home", "echo home-pane");
    b.pane_running("far", ASKING);
    let mut host = Env::new(120, 34);
    let pane = attach_in(&mut host, &a, "home", "");
    host.wait_for("term", &pane, "home-pane");
    keys(&host, &pane, "--data", "AA==");
    keys(&host, &pane, "--text", "a");
    host.wait_for("term", &pane, "WAITING ON");
    let sock = b.path("runtime/shux/attach.sock");
    std::fs::remove_file(&sock).expect("remove b's attach socket");
    let _mute = std::os::unix::net::UnixListener::bind(&sock).expect("bind a mute socket");
    keys(&host, &pane, "--data", "DQ==");
    host.wait_for("term", &pane, "Stayed here");
    assert_eq!(attached(&a), ["home"]);
}

/// Esc while the attach handshake hangs gives up at once and keeps the screen.
#[test]
fn esc_gives_up_on_an_attach_handshake_that_hangs() {
    let mut a = Env::new(100, 30);
    let mut b = Env::new(100, 30);
    b.share_registry(&a);
    a.pane_running("home", "echo home-pane");
    b.pane_running("far", ASKING);
    let mut host = Env::new(120, 34);
    let pane = attach_in(&mut host, &a, "home", "");
    host.wait_for("term", &pane, "home-pane");
    keys(&host, &pane, "--data", "AA==");
    keys(&host, &pane, "--text", "a");
    host.wait_for("term", &pane, "WAITING ON");
    let sock = b.path("runtime/shux/attach.sock");
    std::fs::remove_file(&sock).expect("remove b's attach socket");
    let _mute = std::os::unix::net::UnixListener::bind(&sock).expect("bind a mute socket");
    keys(&host, &pane, "--data", "DQ==");
    host.wait_for("term", &pane, "Esc stays here");
    keys(&host, &pane, "--data", "Gw==");
    host.wait_for("term", &pane, "Stayed here");
    let screen = host.capture("term", &pane);
    assert!(
        screen.contains("WAITING ON") && !screen.contains("Stayed here:"),
        "{screen}"
    );
    assert_eq!(attached(&a), ["home"]);
}

/// A watcher has no attention screen: Prefix a there opens nothing, and the
/// next prefix key still works.
#[test]
fn a_read_only_attach_has_no_attention_screen() {
    let mut a = Env::new(100, 30);
    a.pane_running("home", "echo home-pane");
    a.pane_running("ask", ASKING);
    let mut host = Env::new(120, 34);
    let pane = attach_in(&mut host, &a, "home", "--read-only");
    host.wait_for("term", &pane, "home-pane");

    keys(&host, &pane, "--data", "AA==");
    keys(&host, &pane, "--text", "a");
    keys(&host, &pane, "--data", "AA==");
    keys(&host, &pane, "--text", "?");
    host.wait_for("term", &pane, "read-only (prefix");
    let screen = host.capture("term", &pane);
    assert!(!screen.contains("need you"), "{screen}");
}

/// A jump the other daemon refuses leaves the terminal attached where it was,
/// with the screen still open saying why.
#[test]
fn a_refused_jump_leaves_the_attach_where_it_was() {
    let mut a = Env::new(100, 30);
    let mut b = Env::new(100, 30);
    b.share_registry(&a);
    a.pane_running("home", "echo home-pane");
    b.pane_running("far", ASKING);
    let mut host = Env::new(120, 34);
    let pane = attach_in(&mut host, &a, "home", "");
    host.wait_for("term", &pane, "home-pane");
    keys(&host, &pane, "--data", "AA==");
    keys(&host, &pane, "--text", "a");
    host.wait_for("term", &pane, "WAITING ON");

    // Its RPC socket still answers, so only the attach is refused. A dead
    // socket file, not a missing one: the daemon rebinds a missing path.
    let attach_sock = b.path("runtime/shux/attach.sock");
    std::fs::remove_file(&attach_sock).expect("remove attach socket");
    drop(std::os::unix::net::UnixListener::bind(&attach_sock).expect("bind a dead socket"));
    keys(&host, &pane, "--data", "DQ==");
    host.wait_for("term", &pane, "Stayed here");
    assert_eq!(attached(&a), ["home"]);
    assert!(attached(&b).is_empty());
}

/// Enter on a row whose pane went away says so; nothing is focused.
#[test]
fn going_to_a_pane_that_has_gone_says_so() {
    use shux::attention_screen::{focus, screen, words};
    let mut a = Env::new(80, 24);
    a.pane_running("ask", ASKING);
    let listed = shux_testkit::wait_for("the row", || {
        let v = rpc(&a, "attention.list", "{}");
        (v["rows"].as_array().map_or(0, Vec::len) == 1).then_some(v)
    });
    let row: words::Row = serde_json::from_value(listed["rows"][0].clone()).expect("row");
    let daemon = screen::Daemon {
        instance: listed["instance"].as_str().expect("instance").to_owned(),
        label: "a".into(),
        socket: a.path("runtime/shux/shux.sock"),
        runtime_dir: a.path("runtime/shux"),
        counts: Default::default(),
        reach: screen::Reach::Live,
        rows: Vec::new(),
        overview: None,
        overview_fresh: false,
        overview_why: None,
        pid: 0,
        started_at_ms: 0,
    };
    a.ok(&["session", "kill", "ask"]);

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let went = rt.block_on(focus(&daemon, &row));
    assert_eq!(went, Err("That pane has gone away".to_string()));
}

/// Enter on a pane that closed while its window lives on leaves the window
/// the person was in.
#[test]
fn going_to_a_closed_pane_keeps_the_window_you_were_in() {
    use shux::attention_screen::{focus, screen, words};
    let mut a = Env::new(80, 24);
    a.pane_running("ask", ASKING);
    a.ok(&["pane", "split", "-s", "ask", "-w", "1"]);
    a.ok(&["window", "create", "-s", "ask", "-n", "other"]);
    let listed = shux_testkit::wait_for("the row", || {
        let v = rpc(&a, "attention.list", "{}");
        (v["rows"].as_array().map_or(0, Vec::len) == 1).then_some(v)
    });
    let row: words::Row = serde_json::from_value(listed["rows"][0].clone()).expect("row");
    let daemon = screen::Daemon {
        instance: listed["instance"].as_str().expect("instance").to_owned(),
        label: "a".into(),
        socket: a.path("runtime/shux/shux.sock"),
        runtime_dir: a.path("runtime/shux"),
        counts: Default::default(),
        reach: screen::Reach::Live,
        rows: Vec::new(),
        overview: None,
        overview_fresh: false,
        overview_why: None,
        pid: 0,
        started_at_ms: 0,
    };
    a.ok(&["pane", "kill", "-s", "ask", "-p", &row.pane_id]);

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let went = rt.block_on(focus(&daemon, &row));
    assert_eq!(went, Err("That pane has gone away".to_string()));
    let windows: serde_json::Value =
        serde_json::from_str(&a.ok(&["--format", "json", "window", "list", "-s", "ask"]))
            .expect("window list");
    let active: Vec<_> = windows
        .as_array()
        .expect("windows")
        .iter()
        .filter(|w| w["is_active"] == true)
        .map(|w| w["title"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(active, ["other"]);
}

/// `shux attention` running in a pane of `env`'s daemon; its pid is written
/// to `screen.pid` before it starts.
fn screen_in(env: &mut Env) -> String {
    let script = format!(
        "unset SHUX SHUX_SOCKET SHUX_PANE_ID\necho $$ > '{}'\nexec '{}' attention",
        env.path("screen.pid").display(),
        env!("CARGO_BIN_EXE_shux"),
    );
    let pane = env.pane_running("screen", &script);
    env.wait_for("screen", &pane, "need you");
    pane
}

/// Killed, the standalone screen still gives the terminal back.
#[test]
fn a_killed_screen_gives_the_terminal_back() {
    let mut a = Env::new(100, 30);
    a.pane_running("ask", ASKING);
    let pane = screen_in(&mut a);
    let pid: i32 = std::fs::read_to_string(a.path("screen.pid"))
        .expect("pid")
        .trim()
        .parse()
        .expect("a pid");
    // SAFETY: kill(2) on a pid this test started.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    a.ok(&["pane", "wait-exit", &pane, "--timeout", "30s"]);
    let glance = rpc(&a, "pane.glance", &format!(r#"{{"pane_id":"{pane}"}}"#));
    assert_eq!(glance["alt_screen"], false, "{glance}");
}

/// The screen redraws in a theme edited while it is open.
#[test]
fn the_screen_follows_a_theme_edit_while_open() {
    let mut a = Env::new(120, 34);
    a.pane_running("ask", ASKING);
    let script = format!(
        "unset NO_COLOR SHUX\nexport XDG_CONFIG_HOME='{}'\nexec '{}' attention",
        a.path("config").display(),
        env!("CARGO_BIN_EXE_shux"),
    );
    let pane = a.pane_running("screen", &script);
    a.wait_for("screen", &pane, "need you");
    let need_colour = |a: &Env| {
        let cells = a.cells(&pane);
        cells["rows"][0]["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r[1].as_str().is_some_and(|t| t.contains("need you")))
            .map(|r| r[2]["fg"].clone())
    };
    let d = shux_core::theme::Theme::DEFAULT.status_attention;
    assert_eq!(
        need_colour(&a),
        Some(serde_json::json!({"rgb": [d.r, d.g, d.b]})),
        "the default theme first"
    );

    let config = a.path("config/shux/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).expect("config dir");
    std::fs::write(&config, "[theme]\nstatus_attention = \"#ff0000\"\n").expect("write config");
    shux_testkit::wait_until("the edited colour", || {
        need_colour(&a) == Some(serde_json::json!({"rgb": [255, 0, 0]}))
    });
}
