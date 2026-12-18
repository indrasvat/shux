//! The daemon's own build: what it tells a client of another build, and how
//! it hands over to the build a newer client asks for.

use std::sync::Mutex;

use serde_json::{Value, json};
use shux_rpc::{Policy, RpcError, Sensitivity};

use crate::rpc::convert::graph_error_to_rpc;

/// The newest release of a CLI that has talked to this daemon, when it is a
/// newer release than the daemon: the status bar shows it.
static SUPERSEDED_BY: Mutex<Option<String>> = Mutex::new(None);

/// See [`SUPERSEDED_BY`].
pub(crate) fn superseded_by() -> Option<String> {
    SUPERSEDED_BY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Notes the build a call's `client` param names, if it is a newer release:
/// `true` then.
pub(crate) fn note_client(params: Option<&Value>) -> bool {
    let Some(version) = params
        .and_then(|p| p.get("client"))
        .and_then(|c| c.get("version"))
        .and_then(|v| v.as_str())
    else {
        return false;
    };
    let Some(seen) = crate::client::semver(version) else {
        return false;
    };
    // As this daemon says it is: clients compare against the same answer.
    let answer = shux_rpc::server::version_answer();
    let ours = answer
        .get("version")
        .and_then(|v| v.as_str())
        .and_then(crate::client::semver);
    if ours.is_none_or(|ours| seen <= ours) {
        return false;
    }
    let mut newest = SUPERSEDED_BY.lock().unwrap_or_else(|e| e.into_inner());
    let newer = newest
        .as_deref()
        .and_then(crate::client::semver)
        .is_none_or(|was| seen > was);
    if newer {
        // Only the numbers: what any caller sends is not shown verbatim.
        let (major, minor, patch) = seen;
        *newest = Some(format!("{major}.{minor}.{patch}"));
    }
    true
}

pub(crate) fn register_daemon_methods(
    builder: shux_rpc::RouterBuilder,
    graph: shux_core::graph::GraphHandle,
    io_state: std::sync::Arc<tokio::sync::Mutex<crate::pane_io::PaneIoState>>,
    cancel: tokio_util::sync::CancellationToken,
) -> shux_rpc::RouterBuilder {
    let g_version = graph.clone();
    let g_workspace = graph.clone();
    let (g_stop, cancel_stop) = (graph.clone(), cancel.clone());
    builder
        // How the workspace is being saved (#329): `durable_version` is the
        // graph version the saved file holds, `graph_version` the live one.
        .register_with_policy(
            "daemon.workspace",
            Policy::fixed(Sensitivity::Public),
            move |_params: Option<Value>| {
                let io = io_state.clone();
                let graph = g_workspace.clone();
                async move {
                    let status = io.lock().await.persist.status();
                    let mut answer = serde_json::to_value(&status)
                        .map_err(|e| RpcError::internal(&e.to_string()))?;
                    answer["graph_version"] = json!(graph.snapshot().version);
                    Ok(answer)
                }
            },
        )
        // Replaces the builtin: a client of another build learns what this
        // build serves, and whether it is on its way out.
        .register_with_policy(
            "system.version",
            Policy::fixed(Sensitivity::Public),
            move |params: Option<Value>| {
                // Only the daemon's own socket speaks for a CLI: not a plugin.
                let owner = shux_rpc::current_transport() == Some(shux_rpc::Transport::Uds);
                let newer = owner && note_client(params.as_ref());
                let graph = g_version.clone();
                async move {
                    // A newer CLI exists: switch to it once this build's sessions end.
                    if newer {
                        graph
                            .atomically(|g| g.retire_when_empty_if_busy())
                            .await
                            .map_err(graph_error_to_rpc)?;
                    }
                    let snap = graph.snapshot();
                    let mut answer = shux_rpc::server::version_answer();
                    if answer.get("version").is_some() {
                        let capabilities: serde_json::Map<String, Value> =
                            crate::rpc::accepts::ACCEPTS
                                .iter()
                                .map(|(m, keys)| ((*m).to_string(), json!(keys)))
                                .collect();
                        answer["capabilities"] = Value::Object(capabilities);
                        answer["superseded_by"] = json!(superseded_by());
                        answer["upgrade_pending"] = json!(snap.retire_pending && !snap.retired);
                        answer["build"] = crate::kept_build::advertised();
                    }
                    Ok(answer)
                }
            },
        )
        .register_to_completion(
            shux_rpc::UPGRADE,
            Policy::fixed(Sensitivity::PluginsForbidden),
            move |params: Option<Value>| {
                let gh = graph.clone();
                let cancel = cancel.clone();
                async move {
                    let newer = note_client(params.as_ref());
                    let when = params
                        .as_ref()
                        .and_then(|p| p.get("when"))
                        .and_then(|w| w.as_str())
                        .unwrap_or("now");
                    // A newer CLI arms it anyway, as `system.version` does.
                    let deferred = match when {
                        "now" => newer,
                        "idle" => true,
                        other => {
                            return Err(RpcError::invalid_params(&format!(
                                "'when' is \"now\" or \"idle\", not {other:?}"
                            )));
                        }
                    };
                    // One graph step: no session lands between the count and
                    // the refusal of every later one.
                    let (outcome, pending) = gh
                        .atomically(move |g| {
                            let outcome = if deferred {
                                g.retire_when_empty()
                            } else {
                                g.retire_if_empty()
                            };
                            (outcome, g.current().retire_pending)
                        })
                        .await
                        .map_err(graph_error_to_rpc)?;
                    Ok(match outcome {
                        Ok(()) => {
                            let _ =
                                tokio::task::spawn_blocking(crate::kept_build::mark_retiring).await;
                            cancel.cancel();
                            json!({ "retired": true, "pending": false, "sessions": 0 })
                        }
                        Err(n) => json!({ "retired": false, "pending": pending, "sessions": n }),
                    })
                }
            },
        )
        .owner_local(shux_rpc::UPGRADE)
        .register_to_completion(
            "daemon.stop",
            Policy::fixed(Sensitivity::PluginsForbidden),
            move |params: Option<Value>| {
                let gh = g_stop.clone();
                let cancel = cancel_stop.clone();
                async move { stop(&gh, cancel, &params.unwrap_or_default()).await }
            },
        )
        .owner_local("daemon.stop")
}

/// `daemon.stop`: as `shux daemon stop` does, but only while this is the
/// instance named and it holds exactly the sessions (ids and versions,
/// scratch included) and panes named. The check, the refusal of every later
/// session and the start of the shutdown are one graph step.
async fn stop(
    graph: &shux_core::graph::GraphHandle,
    cancel: tokio_util::sync::CancellationToken,
    params: &Value,
) -> Result<Value, RpcError> {
    use shux_core::model::SessionId;
    use std::collections::{HashMap, HashSet};
    let changed = |what: &str| {
        RpcError::with_data(
            shux_rpc::ErrorCode::VersionConflict,
            json!({
                "resource": "daemon",
                "id": crate::registry::instance(),
                "detail": format!("its {what} changed since they were listed"),
                "hint": "Re-read daemon.overview and confirm again",
            }),
        )
    };
    let instance = params
        .get("instance")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("missing 'instance'"))?;
    if instance != crate::registry::instance() {
        return Err(RpcError::with_data(
            shux_rpc::ErrorCode::VersionConflict,
            json!({
                "resource": "daemon",
                "id": instance,
                "detail": "another instance of the daemon serves this socket",
            }),
        ));
    }
    let bad = || RpcError::invalid_params("'sessions' must be an array of {id, version}");
    let sessions: HashMap<SessionId, u64> = params
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or_else(bad)?
        .iter()
        .map(|s| {
            let id = s
                .get("id")
                .and_then(Value::as_str)
                .and_then(|i| i.parse().ok());
            Some((id?, s.get("version")?.as_u64()?))
        })
        .collect::<Option<_>>()
        .ok_or_else(bad)?;
    let panes = crate::rpc::params::parse_expected_panes(params)?
        .ok_or_else(|| RpcError::invalid_params("missing 'expected_panes'"))?;
    let refused = graph
        .atomically(move |g| {
            let now = g.current();
            let now_sessions: HashMap<SessionId, u64> =
                now.sessions.values().map(|s| (s.id, s.version)).collect();
            if now_sessions != sessions {
                return Some("sessions");
            }
            if now.panes.keys().copied().collect::<HashSet<_>>() != panes {
                return Some("panes");
            }
            g.refuse_new_sessions();
            cancel.cancel();
            None
        })
        .await
        .map_err(graph_error_to_rpc)?;
    match refused {
        Some(what) => Err(changed(what)),
        None => Ok(json!({ "stopping": true, "pid": std::process::id() })),
    }
}

/// Ends the daemon once a pending upgrade has retired the graph: the step
/// that removed the last session set `retired`, and its event wakes this.
pub(crate) async fn retire_when_idle(
    graph: shux_core::graph::GraphHandle,
    bus: shux_core::bus::EventBus,
    cancel: tokio_util::sync::CancellationToken,
) {
    let mut events = bus.subscribe_filtered(vec!["session.killed".to_string()]);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            event = events.recv() => {
                if event.is_none() {
                    return;
                }
                // A lagged subscription is still a wake: the graph decides.
                if graph.snapshot().retired {
                    tracing::info!("last session ended with an upgrade pending; retiring");
                    let _ = tokio::task::spawn_blocking(crate::kept_build::mark_retiring).await;
                    cancel.cancel();
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::rpc::test_harness::RpcHarness;
    use serde_json::{Value, json};
    use shux_core::layout::Direction;

    async fn stop_with(h: &RpcHarness, params: Value) -> Result<Value, shux_rpc::RpcError> {
        let call = h.router.dispatch("daemon.stop", Some(params));
        shux_rpc::with_transport(shux_rpc::Transport::Uds, call).await
    }

    /// What the caller saw: the instance, every session with its version,
    /// every pane.
    fn listed(h: &RpcHarness) -> Value {
        let snap = h.graph.snapshot();
        let sessions: Vec<Value> = snap
            .sessions
            .values()
            .map(|s| json!({ "id": s.id.to_string(), "version": s.version }))
            .collect();
        let panes: Vec<String> = snap.panes.keys().map(ToString::to_string).collect();
        json!({
            "instance": crate::registry::instance(),
            "sessions": sessions,
            "expected_panes": panes,
        })
    }

    /// A stop begins only for the instance, sessions (at their versions)
    /// and panes it names; a refusal begins no shutdown.
    #[tokio::test]
    async fn a_stop_ends_only_what_was_listed() {
        let h = RpcHarness::new();
        let (_, _, pane) = h.seed_session("a").await;
        let seen = listed(&h);

        let mut other = seen.clone();
        other["instance"] = json!("another");
        let refused = stop_with(&h, other).await.expect_err("another instance");
        assert_eq!(refused.code, shux_rpc::ErrorCode::VersionConflict.code());

        h.graph
            .split_pane(pane, Direction::Vertical, 0.5)
            .await
            .unwrap();
        let refused = stop_with(&h, seen).await.expect_err("an unlisted pane");
        assert_eq!(refused.code, shux_rpc::ErrorCode::VersionConflict.code());

        let seen = listed(&h);
        h.seed_session("b").await;
        let refused = stop_with(&h, seen).await.expect_err("an unlisted session");
        assert_eq!(refused.code, shux_rpc::ErrorCode::VersionConflict.code());

        let (b, _, _) = h.seed_session("c").await;
        let seen = listed(&h);
        h.graph
            .rename_session(b, "renamed".into(), None)
            .await
            .unwrap();
        let refused = stop_with(&h, seen)
            .await
            .expect_err("a session at another version");
        assert_eq!(refused.code, shux_rpc::ErrorCode::VersionConflict.code());
        assert!(!h.cancel.is_cancelled(), "a refused stop began a shutdown");

        let answer = stop_with(&h, listed(&h)).await.expect("the stop");
        assert_eq!(answer["stopping"], true, "{answer}");
        assert!(h.cancel.is_cancelled());
    }
}
