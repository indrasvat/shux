//! Session CRUD methods.

use std::path::PathBuf;
use std::sync::Arc;

use shux_rpc::{Policy, Sensitivity};
use tokio::sync::Mutex;

use crate::pane_io::PaneIoState;
use crate::pane_spawn::{spawn_failure, spawn_pane_pty};
use crate::rpc::convert::{graph_error_to_rpc, session_to_json};
use crate::rpc::params::{
    optional_ref_param, parse_expected_panes, parse_expected_version, parse_initial_pane_title,
    resolve_session_ref, set_initial_pane_title,
};
use crate::{lens_scratch, pane_command, session_meta, session_persist};

/// Register session CRUD methods on the router builder.
///
/// These methods use a `GraphHandle` to interact with the SessionGraph.
/// They are registered here (in the binary crate) because shux-rpc
/// intentionally does not depend on shux-core.
pub(crate) fn register_session_methods(
    builder: shux_rpc::RouterBuilder,
    graph: shux_core::graph::GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    cancel: tokio_util::sync::CancellationToken,
    meta_cache: session_meta::SessionMetaCache,
    scratch_registry: lens_scratch::ScratchRegistry,
) -> shux_rpc::RouterBuilder {
    let g1 = graph.clone();
    let g2 = graph.clone();
    let g3 = graph.clone();
    let g4 = graph.clone();
    let g5 = graph.clone();
    let g6 = graph.clone();
    let g7 = graph.clone();

    let io_list = io_state.clone();
    let io_create = io_state.clone();
    let io_kill = io_state.clone();
    let io_ensure = io_state;
    let cancel_create = cancel.clone();
    let cancel_ensure = cancel.clone();
    let cancel_retire = cancel;

    let meta_create = meta_cache.clone();
    let meta_kill = meta_cache.clone();
    let meta_ensure = meta_cache;

    let scratch_list = scratch_registry.clone();
    let scratch_kill = scratch_registry;

    builder
        .register_with_policy(
            "session.list",
            Policy::fixed(Sensitivity::Public),
            move |params: Option<serde_json::Value>| {
                let gh = g1.clone();
                let registry = scratch_list.clone();
                let io = io_list.clone();
                async move {
                    let clients = io.lock().await.clients.clone();
                    // LENS-R-041: scratch sessions are excluded from the
                    // default listing; `include_scratch: true` reveals them
                    // flagged `scratch: true`. Visibility is not
                    // authorization — an id is always resolvable directly
                    // (session.kill/snapshot/etc. never consult this filter).
                    let include_scratch = params
                        .as_ref()
                        .and_then(|p| p.get("include_scratch"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let scratch_ids = registry.ids();

                    let snap = gh.snapshot();
                    let sessions: Vec<serde_json::Value> = by_creation(&snap)
                        .iter()
                        .filter(|s| include_scratch || !scratch_ids.contains(&s.id))
                        .map(|s| {
                            let mut json = session_to_json(s, &snap);
                            json["attached"] = clients.count_for(s.id).into();
                            if include_scratch {
                                json["scratch"] =
                                    serde_json::Value::Bool(scratch_ids.contains(&s.id));
                            }
                            json
                        })
                        .collect();
                    Ok(serde_json::json!({ "sessions": sessions }))
                }
            },
        )
        .register_to_completion(
            "session.create",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g2.clone();
                let io = io_create.clone();
                let ct = cancel_create.clone();
                let meta = meta_create.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let name = params
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());

                    // Optional pane command — see `pane_command` for the
                    // contract every spawning RPC shares (issue #125).
                    let command = pane_command::parse_pane_command(&params)?;
                    let pane_title = parse_initial_pane_title(&params)?;

                    // Auto-generate name if not provided (None).
                    // Explicit empty string (Some("")) flows through to validation.
                    let name = match name {
                        Some(n) => n,
                        None => {
                            let snap = gh.snapshot();
                            let mut idx = snap.sessions.len();
                            loop {
                                let candidate = format!("session-{idx}");
                                if !snap.session_name_exists(&candidate) {
                                    break candidate;
                                }
                                idx += 1;
                            }
                        }
                    };

                    let cwd = params
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
                        });

                    // PR followup (codex P2 #10): persist `command` onto
                    // the initial pane so subscribers + auto-title see
                    // the truth. Pre-followup this RPC stored an empty
                    // `Pane.command` and only the PTY layer knew about
                    // the user's --cmd arg.
                    match gh
                        .create_session_with_command(name, cwd.clone(), command.clone())
                        .await
                    {
                        Ok(session_id) => {
                            set_initial_pane_title(&gh, session_id, pane_title).await?;

                            // Populate session-meta cache: git branch from
                            // the spawn cwd, SSH context from the daemon
                            // env. spawn_blocking because detect_git_branch
                            // shells out to `git`; using async tokio for
                            // this would force the runtime to wait for git.
                            let meta_cache_clone = meta.clone();
                            let cwd_for_meta = cwd.clone();
                            tokio::task::spawn_blocking(move || {
                                let branch = session_meta::detect_git_branch(&cwd_for_meta);
                                let over_ssh = session_meta::detect_over_ssh();
                                let snapshot = session_meta::SessionMeta {
                                    git_branch: branch,
                                    over_ssh,
                                };
                                // Tiny tokio block to write the cache —
                                // SessionMetaCache.set is async because the
                                // inner RwLock is tokio::sync.
                                tokio::runtime::Handle::current().block_on(async move {
                                    meta_cache_clone.set(session_id, snapshot).await;
                                });
                            });

                            let snap = gh.snapshot();
                            // Spawn PTY for the initial pane. A session whose
                            // only pane never started is not a session — the
                            // CLI printed "✓ Created session" over a phantom
                            // that answered "pane VT not found" to everything
                            // afterwards (issue #125 follow-up).
                            if let Some(s) = snap.sessions.get(&session_id) {
                                if let Some(wid) = s.windows.first()
                                    && let Some(w) = snap.windows.get(wid)
                                    && let Err(e) = spawn_pane_pty(
                                        w.active_pane,
                                        cwd,
                                        command.clone(),
                                        shux_pty::handle::PtySize::default(),
                                        Vec::new(),
                                        false,
                                        io,
                                        ct,
                                        gh.clone(),
                                    )
                                    .await
                                {
                                    let _ = gh.destroy_session(session_id, None).await;
                                    meta.remove(session_id).await;
                                    return Err(spawn_failure(&e));
                                }
                                Ok(session_to_json(s, &snap))
                            } else {
                                Ok(serde_json::json!({
                                    "id": session_id.to_string(),
                                }))
                            }
                        }
                        Err(e) => Err(graph_error_to_rpc(e)),
                    }
                }
            },
        )
        .register_to_completion(
            "session.kill",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g3.clone();
                let io = io_kill.clone();
                let meta = meta_kill.clone();
                let registry = scratch_kill.clone();
                async move {
                    let params = params.unwrap_or_default();

                    // Accept name or id — try UUID parse first, fall back to name lookup
                    let session_id = if let Some(id_str) = optional_ref_param(&params, "id")? {
                        let parsed = resolve_session_ref(&gh, id_str, "id")?;
                        // Verify it exists
                        let snap = gh.snapshot();
                        if !snap.sessions.contains_key(&parsed) {
                            return Err(shux_rpc::RpcError::not_found("session", id_str));
                        }
                        parsed
                    } else if let Some(name) = optional_ref_param(&params, "name")? {
                        let snap = gh.snapshot();
                        let session = snap
                            .find_session_by_name(name)
                            .ok_or_else(|| shux_rpc::RpcError::not_found("session", name))?;
                        session.id
                    } else {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "missing 'name' or 'id' parameter",
                        ));
                    };

                    // Snapshot the session BEFORE destroying it so we know
                    // which panes belong to it. After destroy_session the
                    // graph entries are gone; without this snapshot we'd
                    // have no way to find the orphaned PTY tasks to clean up.
                    let pre_snap = gh.snapshot();
                    let name = pre_snap
                        .sessions
                        .get(&session_id)
                        .map(|s| s.name.clone())
                        .unwrap_or_default();
                    let pane_ids: Vec<shux_core::model::PaneId> = pre_snap
                        .sessions
                        .get(&session_id)
                        .map(|s| {
                            s.windows
                                .iter()
                                .flat_map(|wid| {
                                    pre_snap
                                        .windows
                                        .get(wid)
                                        .map(|w| w.layout.tree.pane_ids())
                                        .unwrap_or_default()
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    drop(pre_snap);

                    let expected_version = parse_expected_version(&params)?;
                    let expected_panes = parse_expected_panes(&params)?;

                    // Mutate the graph FIRST. If destroy_session errors, we
                    // leave PTY/VT state untouched (otherwise we'd kill PTYs
                    // for a session that's still in the graph). Same applies
                    // to a stale `expected_version` — the check inside
                    // destroy_session rejects the request before IO teardown.
                    gh.destroy_session_exactly(session_id, expected_version, expected_panes)
                        .await
                        .map_err(graph_error_to_rpc)?;

                    // Tear down every pane that belonged to the session.
                    // The explicit per-pane shutdown token is the hard
                    // lifecycle contract; writer/resizer removal is only
                    // bookkeeping. The PTY task prioritizes cancellation
                    // and signals the pane's process group before reaping,
                    // so rich TUIs do not survive as unreachable children.
                    {
                        let mut state = io.lock().await;
                        let mut gone = state.panes_gone_from(&gh.snapshot());
                        gone.extend(pane_ids);
                        let pulse = state.teardown_panes(&gone, true);
                        drop(state);
                        pulse.bump();
                    }

                    meta.remove(session_id).await;

                    // LENS-R-042c: explicit session.kill reaps a scratch
                    // session IMMEDIATELY (no post_exit_ttl_ms wait) — this
                    // is a no-op for ordinary sessions (registry lookup
                    // misses). For scratch it waits for the teardown to have
                    // ended the group before the registry row is dropped
                    // (P5 round-1 codex B3).
                    lens_scratch::on_session_killed(&registry, session_id).await;

                    Ok(serde_json::json!({ "killed": name }))
                }
            },
        )
        .register_to_completion(
            "session.ensure",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g4.clone();
                let io = io_ensure.clone();
                let ct = cancel_ensure.clone();
                let meta = meta_ensure.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let name = params
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("default")
                        .to_string();

                    // Optional pane command (same contract as session.create).
                    let command = pane_command::parse_pane_command(&params)?;
                    let pane_title = parse_initial_pane_title(&params)?;

                    // Check if session already exists
                    let snap = gh.snapshot();
                    if let Some(s) = snap.find_session_by_name(&name) {
                        let mut json = session_to_json(s, &snap);
                        json["created"] = serde_json::Value::Bool(false);
                        return Ok(json);
                    }

                    let cwd = params
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
                        });

                    match gh
                        .create_session_with_command(name, cwd.clone(), command.clone())
                        .await
                    {
                        Ok(session_id) => {
                            set_initial_pane_title(&gh, session_id, pane_title).await?;

                            // Populate session-meta cache (git branch, SSH).
                            // Same pattern as session.create above.
                            let meta_cache_clone = meta.clone();
                            let cwd_for_meta = cwd.clone();
                            tokio::task::spawn_blocking(move || {
                                let branch = session_meta::detect_git_branch(&cwd_for_meta);
                                let over_ssh = session_meta::detect_over_ssh();
                                let snapshot = session_meta::SessionMeta {
                                    git_branch: branch,
                                    over_ssh,
                                };
                                tokio::runtime::Handle::current().block_on(async move {
                                    meta_cache_clone.set(session_id, snapshot).await;
                                });
                            });

                            let snap = gh.snapshot();
                            // Spawn PTY for the initial pane. Same contract as
                            // session.create: a failed spawn is an error, not a
                            // session (issue #125 follow-up).
                            if let Some(s) = snap.sessions.get(&session_id) {
                                if let Some(wid) = s.windows.first()
                                    && let Some(w) = snap.windows.get(wid)
                                    && let Err(e) = spawn_pane_pty(
                                        w.active_pane,
                                        cwd,
                                        command.clone(),
                                        shux_pty::handle::PtySize::default(),
                                        Vec::new(),
                                        false,
                                        io,
                                        ct,
                                        gh.clone(),
                                    )
                                    .await
                                {
                                    let _ = gh.destroy_session(session_id, None).await;
                                    meta.remove(session_id).await;
                                    return Err(spawn_failure(&e));
                                }
                                let mut json = session_to_json(s, &snap);
                                json["created"] = serde_json::Value::Bool(true);
                                Ok(json)
                            } else {
                                Ok(serde_json::json!({
                                    "id": session_id.to_string(),
                                    "created": true,
                                }))
                            }
                        }
                        Err(e) => Err(graph_error_to_rpc(e)),
                    }
                }
            },
        )
        .register_with_policy(
            "session.export_template",
            Policy::fixed(Sensitivity::Public),
            move |params: Option<serde_json::Value>| {
                let gh = g6.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let snap = gh.snapshot();
                    let session_id = if let Some(id) = optional_ref_param(&params, "id")? {
                        resolve_session_ref(&gh, id, "id")?
                    } else if let Some(name) = optional_ref_param(&params, "name")? {
                        snap.find_session_by_name(name)
                            .ok_or_else(|| shux_rpc::RpcError::not_found("session", name))?
                            .id
                    } else {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "missing 'name' or 'id' parameter",
                        ));
                    };
                    let template = session_persist::export_session_template(&snap, session_id)
                        .map_err(|e| shux_rpc::RpcError::internal(&format!("{e}")))?;
                    Ok(serde_json::json!({ "template": template }))
                }
            },
        )
        .register_with_policy(
            "session.rename",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g5.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let new_name = params
                        .get("new_name")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("missing 'new_name' parameter")
                        })?
                        .to_string();

                    // Resolve session by name or id
                    let session_id = if let Some(name) = optional_ref_param(&params, "name")? {
                        let snap = gh.snapshot();
                        let session = snap
                            .find_session_by_name(name)
                            .ok_or_else(|| shux_rpc::RpcError::not_found("session", name))?;
                        session.id
                    } else if let Some(id_str) = optional_ref_param(&params, "id")? {
                        resolve_session_ref(&gh, id_str, "id")?
                    } else {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "missing 'name' or 'id' parameter",
                        ));
                    };

                    let expected_version = parse_expected_version(&params)?;

                    gh.rename_session(session_id, new_name, expected_version)
                        .await
                        .map_err(graph_error_to_rpc)?;

                    let snap = gh.snapshot();
                    if let Some(s) = snap.sessions.get(&session_id) {
                        Ok(session_to_json(s, &snap))
                    } else {
                        Err(shux_rpc::RpcError::internal(
                            "session vanished after rename",
                        ))
                    }
                }
            },
        )
        // To completion: a caller that hangs up after the graph step must not
        // leave a daemon that refuses every session and never exits.
        .register_to_completion(
            shux_rpc::RETIRE_IF_IDLE,
            Policy::fixed(Sensitivity::PluginsForbidden),
            move |params: Option<serde_json::Value>| {
                let newer = crate::rpc::daemon::note_client(params.as_ref());
                let gh = g7.clone();
                let cancel = cancel_retire.clone();
                async move {
                    // One graph step: no session lands between the check
                    // and the refusal of every later one. A newer caller that
                    // finds it busy after all arms the upgrade instead.
                    match gh
                        .atomically(move |g| {
                            if newer {
                                g.retire_when_empty()
                            } else {
                                g.retire_if_empty()
                            }
                        })
                        .await
                        .map_err(graph_error_to_rpc)?
                    {
                        Ok(()) => {
                            let _ =
                                tokio::task::spawn_blocking(crate::kept_build::mark_retiring).await;
                            cancel.cancel();
                            Ok(serde_json::json!({ "retired": true, "sessions": 0 }))
                        }
                        Err(n) => Ok(serde_json::json!({ "retired": false, "sessions": n })),
                    }
                }
            },
        )
}

/// Sessions in the order they were created.
fn by_creation(snap: &shux_core::graph::SessionGraphSnapshot) -> Vec<&shux_core::model::Session> {
    let mut sessions: Vec<_> = snap.sessions.values().collect();
    sessions.sort_by_key(|s| (s.created_seq, s.created_at));
    sessions
}

#[cfg(test)]
mod tests {

    use crate::rpc::test_harness::{RpcHarness, dispatch_err, dispatch_ok};
    use shux_core::layout::Direction;

    /// A split leaves the session's version as it was; the panes a kill
    /// names still refuse it, and nothing is killed.
    #[tokio::test]
    async fn a_session_kill_refuses_a_pane_its_caller_never_listed() {
        let h = RpcHarness::new();
        let (session, _, listed) = h.seed_session("s").await;
        let version = h.graph.snapshot().sessions[&session].version;
        let split = h
            .graph
            .split_pane(listed, Direction::Vertical, 0.5)
            .await
            .unwrap();
        assert_eq!(h.graph.snapshot().sessions[&session].version, version);

        let err = dispatch_err(
            &h.router,
            "session.kill",
            serde_json::json!({
                "id": session.to_string(),
                "expected_version": version,
                "expected_panes": [listed.to_string()],
            }),
        )
        .await;
        assert_eq!(
            err.code,
            shux_rpc::ErrorCode::VersionConflict.code(),
            "{err:?}"
        );
        let snap = h.graph.snapshot();
        assert!(
            snap.panes.contains_key(&split) && snap.sessions.contains_key(&session),
            "killed a pane it was never told about"
        );

        dispatch_ok(
            &h.router,
            "session.kill",
            serde_json::json!({
                "id": session.to_string(),
                "expected_version": version,
                "expected_panes": [listed.to_string(), split.to_string()],
            }),
        )
        .await;
        assert!(h.graph.snapshot().sessions.is_empty());
        h.stop().await;
    }

    /// A caller that hangs up mid-retire does not leave a daemon that refuses
    /// every new session and never exits: the retire runs to its end.
    #[tokio::test]
    async fn a_retire_whose_caller_hangs_up_still_ends_the_daemon() {
        let h = RpcHarness::new();
        let mut call = Box::pin(h.router.dispatch(shux_rpc::RETIRE_IF_IDLE, None));
        assert!(futures::poll!(&mut call).is_pending());
        drop(call);
        shux_testkit::wait_until_async("the retire to end the daemon", || {
            let ended = h.cancel.is_cancelled();
            async move { ended }
        })
        .await;
    }

    /// The listing follows creation even when the wall clock does not: it
    /// stepped back between creates, or read the same instant for two.
    #[test]
    fn sessions_list_in_creation_order_whatever_the_wall_clock_says() {
        use shux_core::model::{Session, WindowId};
        // why: creation times handed in as data; the listing reads no clock
        // ast-grep-ignore: test-wall-clock-unit
        let t = std::time::SystemTime::now();
        for (name, step) in [("stepped back", 1), ("same instant", 0)] {
            let mut snap = shux_core::graph::SessionGraphSnapshot::default();
            let names: Vec<String> = (0..16).map(|i| format!("s{i}")).collect();
            for (i, n) in names.iter().enumerate() {
                let mut s = Session::new(n.clone(), WindowId::new());
                s.created_at = t - std::time::Duration::from_secs(i as u64 * step);
                snap.sessions.insert(s.id, s);
            }
            let listed: Vec<&str> = super::by_creation(&snap)
                .iter()
                .map(|s| s.name.as_str())
                .collect();
            assert_eq!(listed, names, "{name}");
        }
    }

    /// Dispatches `method` while the pane IO lock is held, so the handler
    /// parks between its graph change and its IO teardown; hangs up there;
    /// then asserts the teardown still happens.
    async fn hang_up_after_the_graph_change(
        h: &RpcHarness,
        method: &str,
        params: serde_json::Value,
        pane: shux_core::model::PaneId,
    ) {
        let held = h.io.lock().await;
        let mut call = Box::pin(h.router.dispatch(method, Some(params)));
        let deadline = shux_testkit::Deadline::start();
        deadline
            .run(async {
                while h.graph.snapshot().panes.contains_key(&pane) {
                    assert!(
                        tokio::time::timeout(std::time::Duration::ZERO, &mut call)
                            .await
                            .is_err(),
                        "{method} finished while its IO teardown was blocked"
                    );
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|| panic!("{method} never changed the graph"));
        drop(call);
        drop(held);
        deadline
            .run(async {
                while h.io.lock().await.vts.contains_key(&pane) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|| {
                panic!("{method} whose caller hung up left its pane's IO, and program, behind")
            });
    }

    /// Dispatches `method` while the pane IO lock is held, so the handler
    /// parks between adding a pane to the graph and starting its PTY; hangs
    /// up there; then asserts every pane ends up with a PTY or out of the
    /// graph, never listed with nothing behind it.
    async fn hang_up_after_the_graph_grows(
        h: &RpcHarness,
        method: &str,
        params: serde_json::Value,
    ) {
        let before: std::collections::HashSet<_> =
            h.graph.snapshot().panes.keys().copied().collect();
        let held = h.io.lock().await;
        let mut call = Box::pin(h.router.dispatch(method, Some(params)));
        let deadline = shux_testkit::Deadline::start();
        let added = deadline
            .run(async {
                loop {
                    let added: Vec<_> = h
                        .graph
                        .snapshot()
                        .panes
                        .keys()
                        .copied()
                        .filter(|p| !before.contains(p))
                        .collect();
                    if !added.is_empty() {
                        break added;
                    }
                    assert!(
                        tokio::time::timeout(std::time::Duration::ZERO, &mut call)
                            .await
                            .is_err(),
                        "{method} finished while its PTY start was blocked"
                    );
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|| panic!("{method} never changed the graph"));
        drop(call);
        drop(held);
        for pane in added {
            deadline
                .run(async {
                    while h.graph.snapshot().panes.contains_key(&pane)
                        && !h.io.lock().await.vts.contains_key(&pane)
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap_or_else(|| {
                    panic!("{method} whose caller hung up left a pane in the graph with no PTY")
                });
        }
    }

    #[tokio::test]
    async fn a_create_whose_caller_hangs_up_leaves_no_phantom_pane() {
        let h = RpcHarness::new();
        let (session_id, _, first_pane) = h.seed_session("base").await;
        let _first_rx = h.seed_io(first_pane, b"base\n").await;
        let sleeper = serde_json::json!(["sleep", "300"]);
        hang_up_after_the_graph_grows(
            &h,
            "pane.split",
            serde_json::json!({"pane_id": first_pane.to_string(), "command": sleeper, "cwd": "/tmp"}),
        )
        .await;
        hang_up_after_the_graph_grows(
            &h,
            "window.create",
            serde_json::json!({"session_id": session_id.to_string(), "command": sleeper, "cwd": "/tmp"}),
        )
        .await;
        hang_up_after_the_graph_grows(
            &h,
            "session.create",
            serde_json::json!({"name": "made", "command": sleeper, "cwd": "/tmp"}),
        )
        .await;
        hang_up_after_the_graph_grows(
            &h,
            "window.ensure",
            serde_json::json!({"session_id": session_id.to_string(), "name": "ensured",
                "command": sleeper, "cwd": "/tmp"}),
        )
        .await;
        hang_up_after_the_graph_grows(
            &h,
            "session.ensure",
            serde_json::json!({"name": "ensured", "command": sleeper, "cwd": "/tmp"}),
        )
        .await;
        hang_up_after_the_graph_grows(
            &h,
            "state.apply",
            serde_json::json!({"ops": [{"op": "create_session", "name": "applied",
                "cwd": "/tmp", "initial_command": sleeper}]}),
        )
        .await;
        // `state.apply` has no undo: its pane must stay, with a PTY.
        let snap = h.graph.snapshot();
        let applied = snap
            .find_session_by_name("applied")
            .expect("applied session kept");
        let pane = snap.windows[&applied.windows[0]].active_pane;
        assert!(
            h.io.lock().await.vts.contains_key(&pane),
            "the applied pane has no PTY"
        );
        let _ = h.io.lock().await.teardown_panes(
            &h.graph.snapshot().panes.keys().copied().collect::<Vec<_>>(),
            true,
        );
    }

    #[tokio::test]
    async fn a_kill_whose_caller_hangs_up_still_tears_its_panes_down() {
        let h = RpcHarness::new();
        let (session_id, _, first_pane) = h.seed_session("keep").await;
        let split = h
            .graph
            .split_pane(first_pane, Direction::Vertical, 0.5)
            .await
            .unwrap();
        let _split_rx = h.seed_io(split, b"split\n").await;
        hang_up_after_the_graph_change(
            &h,
            "pane.kill",
            serde_json::json!({"pane_id": split.to_string()}),
            split,
        )
        .await;

        let window = h
            .graph
            .create_window(
                session_id,
                "w".to_string(),
                std::path::PathBuf::from("/tmp"),
            )
            .await
            .unwrap();
        let window_pane = h.graph.snapshot().windows[&window].active_pane;
        let _window_rx = h.seed_io(window_pane, b"window\n").await;
        hang_up_after_the_graph_change(
            &h,
            "window.kill",
            serde_json::json!({"id": window.to_string()}),
            window_pane,
        )
        .await;

        let (gone, _, gone_pane) = h.seed_session("gone").await;
        let _gone_rx = h.seed_io(gone_pane, b"gone\n").await;
        hang_up_after_the_graph_change(
            &h,
            "session.kill",
            serde_json::json!({"id": gone.to_string()}),
            gone_pane,
        )
        .await;
    }

    #[tokio::test]
    async fn production_router_session_window_pane_routes_mutate_graph_and_cleanup_io() {
        let harness = RpcHarness::new();
        let (session_id, window_id, first_pane) = harness.seed_session("alpha").await;
        let second_pane = harness
            .graph
            .split_pane(first_pane, Direction::Vertical, 0.5)
            .await
            .unwrap();
        let second_window = harness
            .graph
            .create_window(
                session_id,
                "logs".to_string(),
                std::path::PathBuf::from("/tmp"),
            )
            .await
            .unwrap();
        let second_window_pane = {
            let snap = harness.graph.snapshot();
            snap.windows[&second_window].active_pane
        };
        let _first_rx = harness.seed_io(first_pane, b"alpha ready\n").await;
        let _second_rx = harness.seed_io(second_pane, b"beta ready\n").await;
        let _window_rx = harness.seed_io(second_window_pane, b"logs ready\n").await;

        let listed = dispatch_ok(&harness.router, "session.list", serde_json::json!({})).await;
        assert_eq!(listed["sessions"][0]["name"], "alpha");
        assert_eq!(listed["sessions"][0]["window_count"], 2);

        let renamed = dispatch_ok(
            &harness.router,
            "session.rename",
            serde_json::json!({"name": "alpha", "new_name": "beta"}),
        )
        .await;
        assert_eq!(renamed["name"], "beta");

        let _other = harness.seed_session("other").await;
        let conflict = dispatch_err(
            &harness.router,
            "session.rename",
            serde_json::json!({"id": session_id.to_string(), "new_name": "other"}),
        )
        .await;
        assert_eq!(conflict.code, shux_rpc::ErrorCode::NameConflict.code());

        let windows = dispatch_ok(
            &harness.router,
            "window.list",
            serde_json::json!({"session_id": session_id.to_string()}),
        )
        .await;
        assert_eq!(windows.as_array().unwrap().len(), 2);

        let renamed_window = dispatch_ok(
            &harness.router,
            "window.rename",
            serde_json::json!({"id": second_window.to_string(), "name": "ops"}),
        )
        .await;
        assert_eq!(renamed_window["title"], "ops");

        let refocused_first = dispatch_ok(
            &harness.router,
            "window.focus",
            serde_json::json!({"id": window_id.to_string()}),
        )
        .await;
        assert_eq!(
            refocused_first["previous_window_id"],
            second_window.to_string()
        );

        let focused_window = dispatch_ok(
            &harness.router,
            "window.focus",
            serde_json::json!({"id": second_window.to_string()}),
        )
        .await;
        assert_eq!(focused_window["previous_window_id"], window_id.to_string());

        let reordered = dispatch_ok(
            &harness.router,
            "window.reorder",
            serde_json::json!({"id": second_window.to_string(), "new_index": 1}),
        )
        .await;
        assert_eq!(reordered["index"], 1);

        let panes = dispatch_ok(
            &harness.router,
            "pane.list",
            serde_json::json!({"window_id": window_id.to_string()}),
        )
        .await;
        assert_eq!(panes.as_array().unwrap().len(), 2);

        let focused_pane = dispatch_ok(
            &harness.router,
            "pane.focus",
            serde_json::json!({"pane_id": second_pane.to_string()}),
        )
        .await;
        assert_eq!(focused_pane["pane_id"], second_pane.to_string());

        let titled = dispatch_ok(
            &harness.router,
            "pane.set_title",
            serde_json::json!({"pane_id": second_pane.to_string(), "title": "editor", "auto": false}),
        )
        .await;
        assert_eq!(titled["manual_title"], "editor");
        assert_eq!(titled["auto_title"], false);

        let zoomed = dispatch_ok(
            &harness.router,
            "pane.zoom",
            serde_json::json!({"pane_id": second_pane.to_string()}),
        )
        .await;
        assert_eq!(zoomed["is_zoomed"], true);
        let _ = dispatch_ok(
            &harness.router,
            "pane.zoom",
            serde_json::json!({"pane_id": second_pane.to_string()}),
        )
        .await;

        let swapped = dispatch_ok(
            &harness.router,
            "pane.swap",
            serde_json::json!({"pane_id": first_pane.to_string(), "target_pane_id": second_pane.to_string()}),
        )
        .await;
        assert_eq!(swapped["pane_a"], first_pane.to_string());

        let stale = dispatch_err(
            &harness.router,
            "pane.resize",
            serde_json::json!({"pane_id": second_pane.to_string(), "direction": "horizontal", "delta": 0.2, "expected_version": 999_999}),
        )
        .await;
        assert_eq!(stale.code, shux_rpc::ErrorCode::VersionConflict.code());
        assert!(
            harness.io.lock().await.vts.contains_key(&second_pane),
            "stale pane.resize must not tear down pane IO"
        );

        let killed_pane = dispatch_ok(
            &harness.router,
            "pane.kill",
            serde_json::json!({"pane_id": second_pane.to_string()}),
        )
        .await;
        assert_eq!(killed_pane["killed"], second_pane.to_string());
        assert!(!harness.io.lock().await.vts.contains_key(&second_pane));

        let killed_window = dispatch_ok(
            &harness.router,
            "window.kill",
            serde_json::json!({"id": second_window.to_string()}),
        )
        .await;
        assert_eq!(killed_window["killed"], second_window.to_string());
        assert!(
            !harness
                .io
                .lock()
                .await
                .vts
                .contains_key(&second_window_pane)
        );

        let killed_session = dispatch_ok(
            &harness.router,
            "session.kill",
            serde_json::json!({"id": session_id.to_string()}),
        )
        .await;
        assert_eq!(killed_session["killed"], "beta");
        assert!(!harness.io.lock().await.vts.contains_key(&first_pane));
        assert!(!harness.graph.snapshot().sessions.contains_key(&session_id));

        harness.stop().await;
    }
}
