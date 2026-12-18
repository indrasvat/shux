//! The everything view against a real daemon: what `daemon.overview` reports
//! of real panes, and kills that act only on what was confirmed.

mod pane_e2e;

use pane_e2e::{COLOUR_PROBE, Env};
use shux::attention_screen::act;
use shux::attention_screen::everything::{Action, Plan, Scope, ends};
use shux::overview::Overview;

fn overview(env: &Env) -> Overview {
    let out = env.ok(&[
        "--format",
        "json",
        "rpc",
        "call",
        "daemon.overview",
        "--params",
        "{}",
    ]);
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    serde_json::from_value(v["result"].clone()).unwrap_or_else(|e| panic!("{e}: {v}"))
}

/// The overview once every pane's script has exec'd its last program: a plan
/// read earlier lists a program about to change, and is rightly refused.
fn steady(env: &Env) -> Overview {
    shux_testkit::wait_for("every pane at its last program", || {
        let ov = overview(env);
        let settled = ov
            .sessions
            .iter()
            .flat_map(|s| s.panes())
            .all(|p| p.program.starts_with("sleep"));
        settled.then_some(ov)
    })
}

/// A kill of session `name` as the dialog would confirm it now.
fn kill_plan(env: &Env, name: &str) -> Plan {
    let ov = steady(env);
    let s = ov
        .sessions
        .iter()
        .find(|s| s.name == name)
        .expect("the session");
    let scope = Scope::Sessions(vec![(s.id.clone(), s.version)]);
    Plan {
        action: Action::Kill,
        instance: ov.instance.clone(),
        label: ov.label.clone(),
        socket: env.path("runtime/shux/shux.sock"),
        runtime_dir: env.path("runtime"),
        ends: ends(Action::Kill, &scope, &ov.sessions),
        scope,
    }
}

fn run(plans: &[Plan]) -> Result<String, String> {
    tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(act::run_all(plans))
}

fn sessions(env: &Env) -> Vec<String> {
    overview(env).sessions.into_iter().map(|s| s.name).collect()
}

/// A busy program's pane reads as running, with its program, memory and,
/// from a second read on, its CPU; the JSON and plain outputs carry it.
#[test]
fn the_overview_describes_real_panes() {
    let mut env = Env::new(80, 24);
    let pane = env.pane_running(
        "busy",
        &format!("printf '{COLOUR_PROBE}\\n'; while :; do :; done"),
    );
    env.wait_for("busy", &pane, "BASIC");
    env.assert_colour_probe(&pane);

    let first = overview(&env);
    let p = first.sessions[0].panes().next().expect("a pane").clone();
    assert_eq!(p.id, pane);
    assert!(p.program.starts_with("sh "), "{p:?}");
    assert!(p.runs_command() && p.busy(), "{p:?}");
    assert!(p.rss_bytes > 0, "{p:?}");
    assert!(p.version > 0 && first.sessions[0].version > 0, "{first:?}");
    let cpu = shux_testkit::wait_for("the busy loop's CPU", || {
        let ov = overview(&env);
        ov.sessions[0]
            .panes()
            .next()
            .and_then(|p| p.cpu_pct)
            .filter(|c| *c > 1.0)
    });
    assert!(cpu > 1.0);

    let all: serde_json::Value =
        serde_json::from_str(&env.ok(&["--format", "json", "attention", "--all"])).expect("json");
    assert_eq!(all["view"], "all", "{all}");
    let d = &all["daemons"][0];
    assert_eq!(d["state"], "live", "{all}");
    assert_eq!(
        d["sessions"][0]["windows"][0]["panes"][0]["id"],
        pane.as_str(),
        "{all}"
    );
    let plain = env.ok(&["--format", "plain", "attention", "--all"]);
    let line = plain
        .lines()
        .find(|l| l.contains(&pane))
        .unwrap_or_else(|| panic!("{plain}"));
    assert!(
        line.contains("\tbusy\t") && line.contains("\trunning\t"),
        "{line}"
    );
}

/// A pane that appears after the confirmation means the session no longer
/// holds what was listed: nothing is killed. Confirmed again, it goes.
#[test]
fn a_kill_does_nothing_when_more_would_end_than_was_listed() {
    let mut env = Env::new(80, 24);
    env.pane_running("s", "printf 'one\\n'");
    let plan = kill_plan(&env, "s");
    env.ok(&[
        "pane", "split", "-s", "s", "-d", "vertical", "--", "sleep", "900",
    ]);

    let refused = run(std::slice::from_ref(&plan)).expect_err("acted on a changed session");
    assert!(refused.contains("changed since you confirmed"), "{refused}");
    assert_eq!(sessions(&env), ["s"]);

    let again = kill_plan(&env, "s");
    assert_eq!(again.ends.panes.len(), 2);
    let done = run(&[again]).expect("the kill");
    assert!(done.contains("Killed session s (2 panes)"), "{done}");
    assert!(sessions(&env).is_empty());
}

/// A session changed in a way the listing cannot see is still refused, by
/// the daemon, from the version the kill carries.
#[test]
fn a_kill_carries_the_version_it_was_confirmed_at() {
    let mut env = Env::new(80, 24);
    env.pane_running("old", "printf 'one\\n'");
    let plan = kill_plan(&env, "old");
    env.ok(&["session", "rename", "-s", "old", "--name", "new"]);

    let refused = run(&[plan]).expect_err("killed a changed session");
    assert!(refused.contains("changed since you confirmed"), "{refused}");
    assert_eq!(sessions(&env), ["new"]);
    env.owns("new");
}

/// The screen gets the list a kill left before the kill's result, so the
/// killed row never shows under "Killed …".
#[test]
fn the_screen_hears_what_a_kill_left_before_its_result() {
    use shux::attention_screen::feed::{Feed, Update};
    let mut env = Env::new(80, 24);
    env.pane_running("keep", "printf 'one\\n'");
    env.pane_running("gone", "printf 'two\\n'");
    let plan = kill_plan(&env, "gone");
    let socket = plan.socket.clone();
    tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(async {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut feed = Feed::start(tx, Some(socket));
            feed.act(vec![plan]);
            let mut listed: Option<Vec<String>> = None;
            loop {
                match rx.recv().await.expect("the feed ended first") {
                    Update::Overview { result: Ok(ov), .. } => {
                        listed = Some(ov.sessions.iter().map(|s| s.name.clone()).collect());
                    }
                    Update::Acted(done) => {
                        done.expect("the kill");
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(listed, Some(vec!["keep".to_string()]));
            feed.finish().await;
        });
}

/// A stop of the daemon as the dialog would confirm it now.
fn stop_plan(env: &Env, sessions: impl Fn(&Overview) -> Vec<shux::overview::Session>) -> Plan {
    let ov = steady(env);
    Plan {
        action: Action::Stop,
        instance: ov.instance.clone(),
        label: ov.label.clone(),
        socket: env.path("runtime/shux/shux.sock"),
        runtime_dir: env.path("runtime"),
        ends: ends(Action::Stop, &Scope::Daemon, &sessions(&ov)),
        scope: Scope::Daemon,
    }
}

/// A stop ends `lens run` sessions too: the overview reports them apart
/// from the tree, a stop confirmed without them is refused, and one
/// confirmed with them stops the daemon.
#[test]
fn a_stop_counts_the_scratch_sessions_it_ends() {
    let mut env = Env::new(80, 24);
    env.pane_running("s", "printf 'one\\n'");
    env.ok(&["lens", "run", "--", "sleep", "900"]);
    let ov = overview(&env);
    assert_eq!(sessions(&env), ["s"]);
    assert_eq!(ov.scratch.len(), 1, "{ov:?}");
    assert!(ov.scratch[0].scratch, "{ov:?}");

    let blind = stop_plan(&env, |ov| ov.sessions.clone());
    let refused = run(&[blind]).expect_err("stopped with an unlisted lens run");
    assert!(refused.contains("changed since you confirmed"), "{refused}");
    assert_eq!(sessions(&env), ["s"]);

    let seen = stop_plan(&env, |ov| act::reached(Action::Stop, ov));
    let done = run(&[seen]).expect("the stop");
    assert!(done.starts_with("Stopped "), "{done}");
}
