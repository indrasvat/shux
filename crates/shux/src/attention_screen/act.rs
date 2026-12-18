//! Carrying out a confirmed detach, stop or kill. Every plan's daemon is
//! read again before any of them acts: a different instance, or anything
//! that would end beyond (or short of) what the dialog listed, and nothing
//! is done. Each plan acts on the connection it was read on, so a daemon
//! that restarted in between is never the one acted on. Kills carry each
//! entity's version and the panes they may end; a stop carries every
//! session, version and pane; the daemon checks them as it acts.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::UnixStream;

use super::everything::{Action, Plan, Scope, ends};
use super::{feed, words};
use crate::cli::rpc::RpcClientError;
use crate::overview::{Overview, Session};

/// How long a stopping daemon may take to exit before the screen says so.
const STOP_WITHIN: Duration = Duration::from_secs(20);
const CALL: Duration = Duration::from_secs(5);

/// Reads a daemon as it is now, refusing a restarted one.
pub async fn read_overview(
    socket: &std::path::Path,
    instance: &str,
    label: &str,
) -> Result<Overview, String> {
    let label = words::clean(label);
    let mut s = feed::connect(socket)
        .await
        .map_err(|lost| silent(&label, &lost.why()))?;
    read_on(&mut s, instance, &label).await
}

fn silent(label: &str, why: &str) -> String {
    format!("{label} is not answering ({why}); nothing was done")
}

async fn read_on(s: &mut UnixStream, instance: &str, label: &str) -> Result<Overview, String> {
    feed::overview_on(s, instance, CALL)
        .await
        .map_err(|why| match why.as_str() {
            "another daemon now answers on its socket" => {
                format!("{label} has restarted since; nothing was done")
            }
            _ => silent(label, &why),
        })
}

/// `params` with only what a build of `caps` takes: `None` when it does not
/// serve `method` at all.
fn fit(caps: Option<&crate::overview::Caps>, method: &str, mut params: Value) -> Option<Value> {
    let Some(caps) = caps else {
        return Some(params);
    };
    let takes = caps.get(method)?;
    if let Some(m) = params.as_object_mut() {
        // A version nobody read (0) is no check at all.
        m.retain(|k, v| takes.contains(k) && !(k == "expected_version" && v == 0));
    }
    Some(params)
}

/// Runs this shux's own `daemon <verb>` against `socket`: the path every
/// build honours, through its pidfile or its own upgrade call. Its JSON.
async fn own_cli(socket: &std::path::Path, args: &[&str]) -> Result<Value, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this shux: {e}"))?;
    let out = tokio::time::timeout(
        STOP_WITHIN + CALL,
        tokio::process::Command::new(exe)
            .arg("--socket")
            .arg(socket)
            .args(["--format", "json", "daemon"])
            .args(args)
            .env_remove("SHUX_SOCKET")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "it did not finish in time; look again".to_string())?
    .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).map_err(|_| {
        let err = String::from_utf8_lossy(&out.stderr);
        let why = err
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("no answer");
        words::clean(why.trim())
    })
}

/// Stops a daemon of another build with `daemon stop`, which signals the
/// pid its pidfile names once that is a shux daemon on this socket, and
/// waits for it to exit. `Ok(false)`: none was running.
async fn stop_other_build(plan: &Plan, label: &str) -> Result<bool, String> {
    let r = own_cli(&plan.socket, &["stop"])
        .await
        .map_err(|why| format!("{label} did not stop: {why}"))?;
    match r["stopped"].as_bool() {
        Some(true) => Ok(true),
        Some(false) if r["reason"] == "not_running" => Ok(false),
        _ => Err(format!("{label} did not stop; look again")),
    }
}

/// `daemon upgrade --when-idle`: never ends a session.
async fn upgrade(plan: &Plan, label: &str) -> Result<String, String> {
    let r = own_cli(&plan.socket, &["upgrade", "--when-idle"])
        .await
        .map_err(|why| format!("{label} was not upgraded: {why}"))?;
    let detail = words::clean(r["detail"].as_str().unwrap_or("no word on how it went"));
    match r["done"].as_bool() {
        Some(true) => Ok(format!("{label}: {detail}")),
        _ => Err(format!("{label} was not upgraded: {detail}")),
    }
}

/// Every session `action` can end: a stop ends scratch sessions too.
pub fn reached(action: Action, ov: &Overview) -> Vec<Session> {
    let scratch = if action == Action::Stop {
        &ov.scratch[..]
    } else {
        &[]
    };
    ov.sessions.iter().chain(scratch).cloned().collect()
}

/// Checks every plan, then does them in order, stopping at the first
/// failure; the words say what happened.
pub async fn run_all(plans: &[Plan]) -> Result<String, String> {
    let mut read = Vec::with_capacity(plans.len());
    for plan in plans {
        let label = words::clean(&plan.label);
        let mut s = feed::connect(&plan.socket)
            .await
            .map_err(|lost| silent(&label, &lost.why()))?;
        let ov = read_on(&mut s, &plan.instance, &label).await?;
        if ends(plan.action, &plan.scope, &reached(plan.action, &ov)) != plan.ends {
            return Err(format!(
                "{label} changed since you confirmed; nothing was done, look again"
            ));
        }
        read.push((s, ov));
    }
    let mut said = Vec::new();
    for (plan, (s, ov)) in plans.iter().zip(&mut read) {
        match run(plan, s, ov).await {
            Ok(words) => said.push(words),
            Err(why) if said.is_empty() => return Err(why),
            Err(why) => return Err(format!("{}; then: {why}", said.join("; "))),
        }
    }
    Ok(said.join("; "))
}

/// Why a call has no answer to act on.
enum Failed {
    /// The daemon answered no: nothing was done.
    Refused { code: i64, why: String },
    /// It never reached the daemon.
    NotSent(String),
    /// Sent, and no answer came: it may have been done.
    Unknown(String),
}

async fn ask(s: &mut UnixStream, method: &str, params: Value) -> Result<Value, Failed> {
    match tokio::time::timeout(CALL, crate::cli::rpc::call_once(s, method, &params)).await {
        Err(_) => Err(Failed::Unknown(format!(
            "no answer within {}s",
            CALL.as_secs()
        ))),
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e @ RpcClientError::Rpc { code, .. })) => Err(Failed::Refused {
            code,
            why: e.to_string(),
        }),
        Ok(Err(RpcClientError::NotSent(e))) => Err(Failed::NotSent(e.to_string())),
        Ok(Err(e)) => Err(Failed::Unknown(e.to_string())),
    }
}

/// The pane ids of `sessions` that `keep` selects, as `expected_panes`.
fn pane_ids<'a>(
    sessions: impl IntoIterator<Item = &'a Session>,
    keep: impl Fn(&crate::overview::Window) -> bool,
) -> Value {
    sessions
        .into_iter()
        .flat_map(|s| &s.windows)
        .filter(|w| keep(w))
        .flat_map(|w| &w.panes)
        .map(|p| p.id.clone())
        .collect()
}

async fn run(plan: &Plan, s: &mut UnixStream, ov: &Overview) -> Result<String, String> {
    let label = words::clean(&plan.label);
    let name_of = |id: &str| {
        ov.sessions
            .iter()
            .find(|s| s.id == id)
            .map_or_else(|| id.to_owned(), |s| words::clean(&s.name))
    };
    let n = |k: usize, one: &str| format!("{k} {one}{}", if k == 1 { "" } else { "s" });
    let caps = ov.legacy.as_ref();
    // What its build cannot do is said, and nothing is sent.
    let cannot = |method: &str| {
        format!(
            "{label} ({}) has no {method}: stop it (S) or upgrade it (U) instead",
            feed::build_word(&ov.version)
        )
    };
    let fit = |method: &str, params: Value| fit(caps, method, params).ok_or_else(|| cannot(method));
    match (plan.action, &plan.scope) {
        (Action::Upgrade, Scope::Daemon) => upgrade(plan, &label).await,
        (Action::Stop, Scope::Daemon) => {
            let stopped = if caps.is_some() {
                stop_other_build(plan, &label).await?
            } else {
                stop(s, plan, ov, &label).await?
            };
            if !stopped {
                return Ok(format!("{label} had already stopped"));
            }
            Ok(if ov.sessions.is_empty() {
                format!("Stopped {label}")
            } else if ov.restores {
                let k = ov.sessions.len();
                format!(
                    "Stopped {label}; its {} {} back when a shux command next reaches it",
                    n(k, "session"),
                    if k == 1 { "comes" } else { "come" }
                )
            } else {
                format!("Stopped {label}; it saves nothing, so nothing comes back")
            })
        }
        (Action::Detach, _) => {
            let mut done = 0;
            for id in &plan.ends.clients {
                let params = fit("client.detach", json!({ "id": id }))?;
                match ask(s, "client.detach", params).await {
                    Ok(_) => done += 1,
                    // Gone on its own meanwhile: what was asked holds.
                    Err(Failed::Refused { code, .. })
                        if code == shux_rpc::ErrorCode::NotFound.code() => {}
                    Err(Failed::Refused { why, .. } | Failed::NotSent(why)) => {
                        return Err(format!("Detached {done}, then stopped: {why}"));
                    }
                    Err(Failed::Unknown(why)) => {
                        return Err(format!(
                            "Detached {done}, and one more may have been detached ({why}); look again"
                        ));
                    }
                }
            }
            Ok(format!("Detached {} on {label}", n(done, "client")))
        }
        (Action::Kill, Scope::Sessions(ids)) => {
            let mut done = Vec::new();
            for (id, version) in ids {
                let name = name_of(id);
                let panes = pane_ids(ov.sessions.iter().filter(|s| s.id == *id), |_| true);
                let params = fit(
                    "session.kill",
                    json!({ "id": id, "expected_version": version, "expected_panes": panes }),
                )?;
                kill(s, "session.kill", params)
                    .await
                    .map_err(|why| killed_then(&done, &name, &why))?;
                done.push(name);
            }
            Ok(match done.as_slice() {
                [one] => format!(
                    "Killed session {one} ({})",
                    n(plan.ends.panes.len(), "pane")
                ),
                many => format!(
                    "Killed {} on {label}: {}",
                    n(many.len(), "session"),
                    many.join(", ")
                ),
            })
        }
        (Action::Kill, Scope::Window(id, version)) => {
            let panes = pane_ids(&ov.sessions, |w| w.id == *id);
            let params = fit(
                "window.kill",
                json!({ "id": id, "expected_version": version, "expected_panes": panes }),
            )?;
            kill(s, "window.kill", params).await?;
            Ok(format!(
                "Killed the window ({})",
                n(plan.ends.panes.len(), "pane")
            ))
        }
        (Action::Kill, Scope::Pane(id, version)) => {
            let params = fit(
                "pane.kill",
                json!({ "pane_id": id, "expected_version": version }),
            )?;
            kill(s, "pane.kill", params).await?;
            Ok("Killed the pane".into())
        }
        (Action::Stop | Action::Upgrade, _) | (Action::Kill, Scope::Daemon) => Err(format!(
            "Nothing was done: {:?} cannot act on that row",
            plan.action
        )),
    }
}

/// One kill call. No answer is not a refusal: the kill may have happened.
async fn kill(s: &mut UnixStream, method: &str, params: Value) -> Result<Value, String> {
    ask(s, method, params).await.map_err(|failed| match failed {
        Failed::Refused { code, .. } if code == shux_rpc::ErrorCode::VersionConflict.code() => {
            "it changed since you confirmed, so it was left alone".into()
        }
        Failed::Refused { why, .. } | Failed::NotSent(why) => why,
        Failed::Unknown(why) => format!("{why}; it may still have happened, look again"),
    })
}

fn killed_then(done: &[String], name: &str, why: &str) -> String {
    match done {
        [] => format!("Could not kill {name}: {why}"),
        _ => format!(
            "Killed {}, then could not kill {name}: {why}",
            done.join(", ")
        ),
    }
}

/// `daemon.stop` on the connection the plan was read on, naming every
/// session and pane it ends; then waits for the daemon to close it.
/// `Ok(false)`: it had already gone, so this stop did nothing.
async fn stop(s: &mut UnixStream, plan: &Plan, ov: &Overview, label: &str) -> Result<bool, String> {
    use tokio::io::AsyncReadExt;
    let all = reached(Action::Stop, ov);
    let sessions: Vec<Value> = all
        .iter()
        .map(|s| json!({ "id": s.id, "version": s.version }))
        .collect();
    let params = json!({
        "instance": plan.instance,
        "sessions": sessions,
        "expected_panes": pane_ids(&all, |_| true),
    });
    match ask(s, "daemon.stop", params).await {
        Ok(_) => {}
        Err(Failed::Refused { code, .. })
            if code == shux_rpc::ErrorCode::VersionConflict.code() =>
        {
            return Err(format!(
                "{label} changed since you confirmed; nothing was done, look again"
            ));
        }
        Err(Failed::Refused { why, .. }) => return Err(format!("{label} did not stop: {why}")),
        Err(Failed::NotSent(_)) => return Ok(false),
        Err(Failed::Unknown(why)) => {
            return Err(format!(
                "{label} did not answer the stop ({why}); it may have stopped, look again"
            ));
        }
    }
    // It hangs up before its teardown ends: stopped is its process gone.
    let gone = async {
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest).await;
        while ov.pid != 0 && {
            let (pid, socket) = (ov.pid, plan.socket.clone());
            tokio::task::spawn_blocking(move || {
                crate::daemon_boot::is_live_shux_daemon(pid, &socket)
            })
            .await
            .unwrap_or(false)
        } {
            #[expect(
                clippy::disallowed_methods,
                reason = "another process's exit has no event to wait on; poll its identity"
            )]
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    match tokio::time::timeout(STOP_WITHIN, gone).await {
        Ok(()) => Ok(true),
        Err(_) => Err(format!(
            "{label} did not stop within {}s; it may still be stopping, look again",
            STOP_WITHIN.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attention_screen::everything::tests::{pane, session};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    /// One request a fake daemon read: on which connection, what, with what.
    #[derive(Debug)]
    struct Seen {
        conn: usize,
        method: String,
        params: Value,
    }

    /// How a fake daemon answers, and whether it then hangs up; `None`
    /// hangs up unanswered.
    type Answer = fn(conn: usize, method: &str) -> Option<(Value, bool)>;

    /// A daemon on a socket of its own; every request it reads is sent on.
    fn fake(
        answer: Answer,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        mpsc::UnboundedReceiver<Seen>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("d.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut conn = 0;
            while let Ok((mut s, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    loop {
                        let mut len = [0u8; 4];
                        if s.read_exact(&mut len).await.is_err() {
                            return;
                        }
                        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
                        if s.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        let req: Value = serde_json::from_slice(&body).expect("JSON");
                        let method = req["method"].as_str().unwrap_or_default().to_owned();
                        let _ = tx.send(Seen {
                            conn,
                            method: method.clone(),
                            params: req["params"].clone(),
                        });
                        let Some((result, hang_up)) = answer(conn, &method) else {
                            return;
                        };
                        // `{"error": …}` answers as an RPC error.
                        let reply = match result.get("error") {
                            Some(e) => json!({ "jsonrpc": "2.0", "id": req["id"], "error": e }),
                            None => json!({ "jsonrpc": "2.0", "id": req["id"], "result": result }),
                        };
                        let reply = serde_json::to_vec(&reply).expect("reply");
                        if s.write_all(&(reply.len() as u32).to_be_bytes())
                            .await
                            .is_err()
                            || s.write_all(&reply).await.is_err()
                            || hang_up
                        {
                            return;
                        }
                    }
                });
                conn += 1;
            }
        });
        (dir, socket, rx)
    }

    /// Instance `A`, holding session `s` (two panes, two clients).
    fn overview_a() -> Overview {
        Overview {
            instance: "A".into(),
            label: "d".into(),
            sessions: vec![session(
                "s",
                vec![pane("p1", false, 0), pane("p2", false, 0)],
                2,
            )],
            ..Overview::default()
        }
    }

    fn plan(action: Action, scope: Scope, socket: std::path::PathBuf) -> Plan {
        let ov = overview_a();
        Plan {
            action,
            instance: ov.instance.clone(),
            label: ov.label.clone(),
            socket,
            runtime_dir: "/nonexistent".into(),
            ends: ends(action, &scope, &reached(action, &ov)),
            scope,
        }
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<Seen>) -> Vec<Seen> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// Every connection after the first reaches a daemon that restarted
    /// (same socket, same session ids): nothing may be acted on there.
    fn restarted_after_the_first(conn: usize, method: &str) -> Option<(Value, bool)> {
        let answer = match method {
            "daemon.overview" => {
                let mut ov = overview_a();
                if conn > 0 {
                    ov.instance = "B".into();
                }
                serde_json::to_value(ov).expect("overview")
            }
            _ => json!({}),
        };
        Some((answer, false))
    }

    /// A kill or a detach acts only on the connection that proved, by its
    /// overview, that it is the instance confirmed; and a session kill names
    /// the panes it may end.
    #[tokio::test]
    async fn an_act_reaches_only_the_daemon_instance_it_read() {
        for (action, method) in [
            (Action::Kill, "session.kill"),
            (Action::Detach, "client.detach"),
        ] {
            let (_dir, socket, mut seen) = fake(restarted_after_the_first);
            let scope = Scope::Sessions(vec![("s".into(), 1)]);
            run_all(&[plan(action, scope, socket)])
                .await
                .unwrap_or_else(|e| panic!("{method}: {e}"));
            let seen = drain(&mut seen);
            let proved: Vec<usize> = seen
                .iter()
                .filter(|s| s.method == "daemon.overview" && s.conn == 0)
                .map(|s| s.conn)
                .collect();
            let acts: Vec<&Seen> = seen.iter().filter(|s| s.method == method).collect();
            assert!(!acts.is_empty(), "{method} never sent: {seen:?}");
            for a in &acts {
                assert!(
                    proved.contains(&a.conn),
                    "{method} reached connection {}, which never proved it was instance A: {seen:?}",
                    a.conn
                );
            }
            if action == Action::Kill {
                assert_eq!(
                    acts[0].params["expected_panes"],
                    json!(["p1", "p2"]),
                    "{seen:?}"
                );
            }
        }
    }

    /// A build from before `daemon.overview`, answering as 0.73.4 did: its
    /// calls take no `expected_panes`, and its sessions carry no version.
    fn old_build(_: usize, method: &str) -> Option<(Value, bool)> {
        let answer = match method {
            "daemon.overview" => json!({ "error": {
                "code": -32601, "message": "method_not_found",
                "data": { "method": "daemon.overview" } } }),
            "system.version" => json!({
                "version": "0.70.1",
                "capabilities": {
                    "session.list": ["include_scratch"],
                    "window.list": ["session_id"],
                    "pane.list": ["session_id", "window_id"],
                    "client.list": [],
                    "session.kill": ["expected_version", "id", "name"],
                    "daemon.workspace": [],
                },
            }),
            "session.list" => json!({ "sessions": [{
                "id": "s", "name": "w1", "created_at": 1_797_565_719u64, "attached": 1,
                "window_count": 1, "windows": ["w"] }] }),
            "window.list" => json!([{
                "id": "w", "index": 1, "title": "bash", "is_active": true,
                "pane_count": 2, "session_id": "s", "version": 2 }]),
            "pane.list" => json!([
                { "id": "p1", "command": ["bash", "-l"], "cwd": "/w", "exit_status": null,
                  "exit_signal": null, "is_focused": false, "title": "bash", "version": 2,
                  "window_id": "w" },
                { "id": "p2", "command": ["sleep", "300"], "cwd": "/w", "exit_status": 0,
                  "exit_signal": null, "is_focused": true, "title": "sleep", "version": 3,
                  "window_id": "w" },
            ]),
            "client.list" => json!({ "clients": [{
                "id": "c1", "session_id": "s", "cols": 80, "rows": 24,
                "read_only": false, "share": false }] }),
            "daemon.workspace" => json!({ "state": "ok" }),
            _ => json!({}),
        };
        Some((answer, false))
    }

    /// A daemon of a build without `daemon.overview` is read through the
    /// calls it has: its sessions, windows, panes and who is attached.
    #[tokio::test]
    async fn an_older_build_is_read_through_its_own_calls() {
        let (_dir, socket, _seen) = fake(old_build);
        let ov = read_overview(&socket, "A", "old")
            .await
            .expect("an older build's tree");
        assert_eq!(ov.version, "0.70.1");
        assert!(ov.restores, "its workspace is on");
        let [s] = ov.sessions.as_slice() else {
            panic!("one session: {ov:?}");
        };
        assert_eq!(
            (s.name.as_str(), s.created_at_ms),
            ("w1", 1_797_565_719_000)
        );
        assert_eq!(s.clients.len(), 1, "c1 is attached to it");
        let programs: Vec<(&str, bool)> = s
            .panes()
            .map(|p| (p.program.as_str(), p.exited.is_some()))
            .collect();
        assert_eq!(programs, [("bash -l", false), ("sleep 300", true)]);
        assert_eq!(
            crate::attention_screen::feed::build_word(&ov.version),
            "older build 0.70.1"
        );
    }

    /// A kill on an older build sends only the params its build takes: an
    /// unknown one would have it refuse the whole call.
    #[tokio::test]
    async fn an_older_build_is_killed_with_only_the_params_it_takes() {
        let (_dir, socket, mut seen) = fake(old_build);
        let ov = read_overview(&socket, "A", "old").await.expect("read");
        let scope = Scope::Sessions(vec![("s".into(), 0)]);
        let plan = Plan {
            action: Action::Kill,
            instance: "A".into(),
            label: "old".into(),
            socket,
            runtime_dir: "/nonexistent".into(),
            ends: ends(Action::Kill, &scope, &reached(Action::Kill, &ov)),
            scope,
        };
        let said = run_all(&[plan]).await.expect("killed");
        assert!(said.starts_with("Killed session w1"), "{said}");
        let kills: Vec<Value> = drain(&mut seen)
            .into_iter()
            .filter(|s| s.method == "session.kill")
            .map(|s| s.params)
            .collect();
        assert_eq!(kills, [json!({ "id": "s" })]);
    }

    fn hangs_up_on_detach(_: usize, method: &str) -> Option<(Value, bool)> {
        (method == "daemon.overview")
            .then(|| (serde_json::to_value(overview_a()).expect("overview"), false))
    }

    /// A detach sent and never answered may have happened: the words do not
    /// count it as not done.
    #[tokio::test]
    async fn a_detach_without_an_answer_may_have_happened() {
        let (_dir, socket, _seen) = fake(hangs_up_on_detach);
        let scope = Scope::Sessions(vec![("s".into(), 1)]);
        let why = run_all(&[plan(Action::Detach, scope, socket)])
            .await
            .expect_err("the detach was never answered");
        assert!(why.contains("may have"), "{why}");
    }

    /// Answers the overview, then exits.
    fn overview_then_gone(_: usize, method: &str) -> Option<(Value, bool)> {
        (method == "daemon.overview")
            .then(|| (serde_json::to_value(overview_a()).expect("overview"), true))
    }

    /// A daemon hangs up before its teardown ends: the stop is done only
    /// once the daemon's process is gone.
    #[tokio::test]
    async fn a_stop_ends_with_the_daemon_process_not_its_hang_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("d.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        // A process that is the daemon for `socket` by its argv, and lives
        // until its stdin closes.
        std::fs::write(
            dir.path().join("__daemon"),
            "printf 'ready\\n'; read -r _ || :\n",
        )
        .expect("script");
        let mut daemon = tokio::process::Command::new("sh")
            .args([
                "-c",
                "IFS= read -r socket; exec /bin/sh __daemon --socket \"$socket\"",
            ])
            .current_dir(dir.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("a daemon");
        let pid = daemon.id().expect("a pid");
        // Withhold the socket from the launcher so the old immediate probe
        // deterministically sees a process that has not execed the daemon.
        assert!(!crate::daemon_boot::is_live_shux_daemon(pid, &socket));
        daemon
            .stdin
            .as_mut()
            .expect("launcher stdin")
            .write_all(format!("{}\n", socket.display()).as_bytes())
            .await
            .expect("release the launcher");
        let mut stdout = BufReader::new(daemon.stdout.take().expect("daemon stdout")).lines();
        let ready = shux_testkit::Deadline::start()
            .run(stdout.next_line())
            .await
            .expect("the fake daemon never reached its script")
            .expect("read daemon stdout");
        assert_eq!(ready.as_deref(), Some("ready"));
        assert!(crate::daemon_boot::is_live_shux_daemon(pid, &socket));

        let plan = plan(Action::Stop, Scope::Daemon, socket.clone());
        let ov = Overview {
            pid,
            ..overview_a()
        };
        let mut s = feed::connect(&socket)
            .await
            .map_err(feed::Lost::why)
            .expect("connect");
        let (log, mut order) = mpsc::unbounded_channel();
        let said = log.clone();
        let stopping = tokio::spawn(async move {
            let r = stop(&mut s, &plan, &ov, "d").await;
            let _ = said.send("stop ended");
            r
        });
        let (mut conn, _) = listener.accept().await.expect("the stop's connection");
        let mut len = [0u8; 4];
        conn.read_exact(&mut len).await.expect("a request");
        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
        conn.read_exact(&mut body).await.expect("its body");
        let req: Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(req["method"], "daemon.stop");
        let reply = serde_json::to_vec(
            &json!({ "jsonrpc": "2.0", "id": req["id"], "result": { "stopping": true } }),
        )
        .expect("reply");
        conn.write_all(&(reply.len() as u32).to_be_bytes())
            .await
            .expect("write");
        conn.write_all(&reply).await.expect("write");
        drop(conn);
        // The stop sees the hang-up (yield_now lets the I/O driver run);
        // only then does the process end.
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        log.send("daemon ends").expect("log");
        drop(daemon.stdin.take());
        assert!(daemon.wait().await.expect("the daemon exits").success());
        assert_eq!(stopping.await.expect("joined"), Ok(true));
        let seen: Vec<_> = std::iter::from_fn(|| order.try_recv().ok()).collect();
        assert_eq!(seen, ["daemon ends", "stop ended"]);
    }

    /// A daemon gone by the time the stop is sent was not stopped by it,
    /// and the words say so.
    #[tokio::test]
    async fn a_stop_that_finds_the_daemon_gone_says_so() {
        let (_dir, socket, _seen) = fake(overview_then_gone);
        let plan = plan(Action::Stop, Scope::Daemon, socket);
        let mut s = feed::connect(&plan.socket)
            .await
            .map_err(feed::Lost::why)
            .expect("connect");
        let ov = read_on(&mut s, "A", "d").await.expect("the overview");
        // Its end of the connection is closed: it has gone.
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).await.expect("the hang-up");
        let said = run(&plan, &mut s, &ov)
            .await
            .expect("a daemon already gone is stopped");
        assert_eq!(said, "d had already stopped");
    }
}
