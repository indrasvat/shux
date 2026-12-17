//! Carrying out a confirmed detach, stop or kill. Every plan's daemon is
//! read again before any of them acts: a different instance, or anything
//! that would end beyond (or short of) what the dialog listed, and nothing
//! is done. Kills also carry each entity's version, which the daemon checks.

use std::time::Duration;

use serde_json::{Value, json};

use super::everything::{Action, Plan, Scope, ends};
use super::{feed, words};
use crate::overview::Overview;

/// How long `daemon stop` may take before the screen says so.
const STOP_WITHIN: Duration = Duration::from_secs(20);
const CALL: Duration = Duration::from_secs(5);

/// Reads a daemon as it is now, refusing a restarted one.
pub async fn read_overview(
    socket: &std::path::Path,
    instance: &str,
    label: &str,
) -> Result<Overview, String> {
    let silent = |why: String| format!("{label} is not answering ({why}); nothing was done");
    let mut s = feed::connect(socket)
        .await
        .map_err(|lost| silent(lost.why()))?;
    let v = feed::call(&mut s, "daemon.overview", json!({}), CALL)
        .await
        .map_err(silent)?;
    let ov: Overview = serde_json::from_value(v).map_err(|e| silent(e.to_string()))?;
    if ov.instance != instance {
        return Err(format!("{label} has restarted since; nothing was done"));
    }
    Ok(ov)
}

/// Checks every plan, then does them in order, stopping at the first
/// failure; the words say what happened.
pub async fn run_all(plans: &[Plan]) -> Result<String, String> {
    let mut read = Vec::with_capacity(plans.len());
    for plan in plans {
        let label = words::clean(&plan.label);
        let ov = read_overview(&plan.socket, &plan.instance, &label).await?;
        if ends(plan.action, &plan.scope, &ov.sessions) != plan.ends {
            return Err(format!(
                "{label} changed since you confirmed; nothing was done, look again"
            ));
        }
        read.push(ov);
    }
    let mut said = Vec::new();
    for (plan, ov) in plans.iter().zip(&read) {
        match run(plan, ov).await {
            Ok(words) => said.push(words),
            Err(why) if said.is_empty() => return Err(why),
            Err(why) => return Err(format!("{}; then: {why}", said.join("; "))),
        }
    }
    Ok(said.join("; "))
}

async fn run(plan: &Plan, ov: &Overview) -> Result<String, String> {
    let label = words::clean(&plan.label);
    let name_of = |id: &str| {
        ov.sessions
            .iter()
            .find(|s| s.id == id)
            .map_or_else(|| id.to_owned(), |s| words::clean(&s.name))
    };
    let n = |k: usize, one: &str| format!("{k} {one}{}", if k == 1 { "" } else { "s" });
    match (plan.action, &plan.scope) {
        (Action::Stop, Scope::Daemon) => {
            stop(plan).await?;
            Ok(if ov.restores {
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
            let mut s = connect(plan, &label).await?;
            let mut done = 0;
            for id in &plan.ends.clients {
                match feed::call(&mut s, "client.detach", json!({ "id": id }), CALL).await {
                    Ok(_) => done += 1,
                    // Gone on its own meanwhile: what was asked holds.
                    Err(why) if why.contains("not found") || why.contains("not_found") => {}
                    Err(why) => {
                        return Err(format!("Detached {done}, then stopped: {why}"));
                    }
                }
            }
            Ok(format!("Detached {} on {label}", n(done, "client")))
        }
        (Action::Kill, Scope::Sessions(ids)) => {
            let mut s = connect(plan, &label).await?;
            let mut done = Vec::new();
            for (id, version) in ids {
                let name = name_of(id);
                kill(
                    &mut s,
                    "session.kill",
                    json!({ "id": id, "expected_version": version }),
                )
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
            let mut s = connect(plan, &label).await?;
            kill(
                &mut s,
                "window.kill",
                json!({ "id": id, "expected_version": version }),
            )
            .await?;
            Ok(format!(
                "Killed the window ({})",
                n(plan.ends.panes.len(), "pane")
            ))
        }
        (Action::Kill, Scope::Pane(id, version)) => {
            let mut s = connect(plan, &label).await?;
            kill(
                &mut s,
                "pane.kill",
                json!({ "pane_id": id, "expected_version": version }),
            )
            .await?;
            Ok("Killed the pane".into())
        }
        (Action::Stop, _) | (Action::Kill, Scope::Daemon) => Err(format!(
            "Nothing was done: {:?} cannot act on that row",
            plan.action
        )),
    }
}

/// One kill call. A timeout is not a refusal: the kill may have happened.
async fn kill(
    s: &mut tokio::net::UnixStream,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    feed::call(s, method, params, CALL).await.map_err(|why| {
        if why.contains("no answer within") {
            format!("{why}; it may still have happened, look again")
        } else if why.contains("version") {
            "it changed since you confirmed, so it was left alone".into()
        } else {
            why
        }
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

async fn connect(plan: &Plan, label: &str) -> Result<tokio::net::UnixStream, String> {
    feed::connect(&plan.socket).await.map_err(|lost| {
        format!(
            "{label} stopped answering ({}); nothing more was done",
            lost.why()
        )
    })
}

/// `shux daemon stop` against the plan's daemon, as typed in a terminal.
async fn stop(plan: &Plan) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find shux itself: {e}"))?;
    let (args, env) = super::standalone::reach(&plan.socket, &plan.runtime_dir);
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args).args(["daemon", "stop"]);
    cmd.env_remove("SHUX_SOCKET");
    if let Some((var, value)) = env {
        if var == "TMPDIR" {
            cmd.env_remove("XDG_RUNTIME_DIR");
        }
        cmd.env(var, value);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let label = words::clean(&plan.label);
    let child = cmd
        .spawn()
        .map_err(|e| format!("could not run shux daemon stop: {e}"))?;
    let out = tokio::time::timeout(STOP_WITHIN, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "{label} did not stop within {}s; it may still be stopping, look again",
                STOP_WITHIN.as_secs()
            )
        })?
        .map_err(|e| format!("shux daemon stop: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = words::clean(why.lines().last().unwrap_or("it failed"));
    Err(format!("{label} did not stop: {why}"))
}
