//! Window CRUD methods.

use std::path::PathBuf;
use std::sync::Arc;

use shux_rpc::{Policy, Sensitivity};
use tokio::sync::Mutex;

use crate::pane_command;
use crate::pane_io::PaneIoState;
use crate::pane_spawn::{
    create_window_noting_focus, ensure_window_noting_focus, spawn_failure, spawn_pane_pty,
    undo_window_create,
};
use crate::rpc::convert::{graph_error_to_rpc, window_to_json};
use crate::rpc::params::{
    parse_expected_panes, parse_expected_version, required_str, resolve_session_ref,
    resolve_window_ref,
};

/// Register window CRUD methods on the router builder.
pub(crate) fn register_window_methods(
    builder: shux_rpc::RouterBuilder,
    graph: shux_core::graph::GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    cancel: tokio_util::sync::CancellationToken,
) -> shux_rpc::RouterBuilder {
    let g1 = graph.clone();
    let g2 = graph.clone();
    let g_layout = graph.clone();
    let g3 = graph.clone();
    let g4 = graph.clone();
    let g5 = graph.clone();
    let g6 = graph.clone();
    let g7 = graph.clone();

    let io_create = io_state.clone();
    let io_ensure = io_state.clone();
    let io_focus = io_state.clone();
    let io_kill = io_state;
    let cancel_create = cancel.clone();
    let cancel_ensure = cancel.clone();

    builder
        .register_to_completion(
            "window.create",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g1.clone();
                let io = io_create.clone();
                let ct = cancel_create.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let session_id_str = required_str(&params, "session_id")?;
                    let session_id = resolve_session_ref(&gh, session_id_str, "session_id")?;

                    let name = params.get("name").and_then(|v| v.as_str());

                    let cwd = params
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
                        });

                    let command = pane_command::parse_pane_command(&params)?;

                    // `_with_command` persists the argv on the window's initial
                    // pane, so `pane list` and `PaneCreated` report what is really
                    // running instead of a blank (issue #125).
                    let created = create_window_noting_focus(
                        &gh,
                        session_id,
                        name.map(str::to_string),
                        cwd.clone(),
                        command.clone(),
                    )
                    .await
                    .map_err(graph_error_to_rpc)?;
                    let (window_id, pane_id) = (created.window, created.pane);

                    // Spawn PTY for the new pane. A window whose only pane
                    // never started is not a window — surface the failure and
                    // undo the create rather than returning success on a
                    // phantom (issue #125 follow-up).
                    if let Err(e) = spawn_pane_pty(
                        pane_id,
                        cwd,
                        command,
                        shux_pty::handle::PtySize::default(),
                        Vec::new(),
                        false,
                        io,
                        ct,
                        gh.clone(),
                    )
                    .await
                    {
                        undo_window_create(&gh, created).await;
                        return Err(spawn_failure(&e));
                    }

                    let snap = gh.snapshot();
                    let window = snap.windows.get(&window_id).ok_or_else(|| {
                        shux_rpc::RpcError::not_found("window", &window_id.to_string())
                    })?;
                    let session = snap
                        .sessions
                        .get(&window.session_id)
                        .ok_or_else(|| shux_rpc::RpcError::not_found("session", session_id_str))?;
                    let index = session
                        .windows
                        .iter()
                        .position(|id| *id == window_id)
                        .unwrap_or(0);
                    let is_active = session.active_window == window_id;
                    let mut result = window_to_json(window, index, is_active, &snap);
                    // Include pane_id at top level for convenience
                    result["pane_id"] = serde_json::Value::String(pane_id.to_string());

                    Ok(result)
                }
            },
        )
        // A window's split tree and where each pane sits in a `cols`×`rows`
        // window, from the layout engine itself. The tree is unzoomed, as a
        // flat node table: a nested one could be deeper than a JSON reader takes.
        .register_with_policy(
            "window.layout",
            Policy::fixed(Sensitivity::Public),
            move |params: Option<serde_json::Value>| {
                let gh = g_layout.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let id = required_str(&params, "id")?;
                    let window_id = resolve_window_ref(&gh, id, "id")?;
                    let size = |key: &str| -> Result<u16, shux_rpc::RpcError> {
                        params
                            .get(key)
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|n| u16::try_from(n).ok())
                            .filter(|n| (1..=10_000).contains(n))
                            .ok_or_else(|| {
                                shux_rpc::RpcError::invalid_params(&format!(
                                    "`{key}` is required: a whole number from 1 to 10000"
                                ))
                            })
                    };
                    let (cols, rows) = (size("cols")?, size("rows")?);
                    let snap = gh.snapshot();
                    let window = snap
                        .windows
                        .get(&window_id)
                        .ok_or_else(|| shux_rpc::RpcError::not_found("window", id))?;
                    let (tree, zoomed) = match &window.layout.zoom {
                        Some(z) => (&z.saved_layout, Some(z.zoomed_pane)),
                        None => (&window.layout.tree, None),
                    };
                    let mut nodes = Vec::new();
                    let root = shux_core::persist::flatten(tree, &mut nodes);
                    let mut panes: Vec<serde_json::Value> = window
                        .layout
                        .compute_rects(shux_core::layout::Rect::new(0, 0, cols, rows))
                        .into_iter()
                        .map(|(pane, r)| {
                            serde_json::json!({
                                "pane_id": pane,
                                "x": r.x, "y": r.y, "cols": r.width, "rows": r.height,
                            })
                        })
                        .collect();
                    panes.sort_by_key(|p| (p["y"].as_u64(), p["x"].as_u64()));
                    Ok(serde_json::json!({
                        "window_id": window_id,
                        "cols": cols,
                        "rows": rows,
                        "zoomed_pane": zoomed,
                        "active_pane": window.active_pane,
                        "root": root,
                        "nodes": nodes,
                        "panes": panes,
                    }))
                }
            },
        )
        .register_with_policy(
            "window.list",
            Policy::fixed(Sensitivity::Public),
            move |params: Option<serde_json::Value>| {
                let gh = g2.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let session_id_str = required_str(&params, "session_id")?;
                    let session_id = resolve_session_ref(&gh, session_id_str, "session_id")?;

                    let snap = gh.snapshot();
                    let session = snap
                        .sessions
                        .get(&session_id)
                        .ok_or_else(|| shux_rpc::RpcError::not_found("session", session_id_str))?;

                    let windows: Vec<serde_json::Value> = session
                        .windows
                        .iter()
                        .enumerate()
                        .filter_map(|(index, wid)| {
                            snap.windows.get(wid).map(|w| {
                                window_to_json(w, index, session.active_window == *wid, &snap)
                            })
                        })
                        .collect();

                    Ok(serde_json::json!(windows))
                }
            },
        )
        .register_to_completion(
            "window.ensure",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g3.clone();
                let io = io_ensure.clone();
                let ct = cancel_ensure.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let session_id_str = required_str(&params, "session_id")?;
                    let session_id = resolve_session_ref(&gh, session_id_str, "session_id")?;

                    let name = params
                        .get("name")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("missing 'name' parameter")
                        })?
                        .to_string();

                    // Validate BEFORE the already-exists shortcut. Parsing after
                    // it made `window.ensure` the one spawning RPC that accepted
                    // `{"command": 42}` without complaint whenever the window
                    // happened to exist — the same input it rejects when the
                    // window does not (issue #125 follow-up). `session.ensure`
                    // has always parsed first; this matches it.
                    let command = pane_command::parse_pane_command(&params)?;

                    let cwd = params
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| {
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
                        });
                    let created = ensure_window_noting_focus(
                        &gh,
                        session_id,
                        name.clone(),
                        cwd.clone(),
                        command.clone(),
                    )
                    .await
                    .map_err(graph_error_to_rpc)?;
                    let (window_id, is_new) = match created {
                        Err(window) => (window, false),
                        Ok(created) => {
                            let window = created.window;
                            // Spawn PTY for the new pane. A window whose only pane
                            // never started is not a window — surface the failure and
                            // undo the create rather than returning success on a
                            // phantom (issue #125 follow-up).
                            if let Err(e) = spawn_pane_pty(
                                created.pane,
                                cwd,
                                command,
                                shux_pty::handle::PtySize::default(),
                                Vec::new(),
                                false,
                                io,
                                ct,
                                gh.clone(),
                            )
                            .await
                            {
                                undo_window_create(&gh, created).await;
                                return Err(spawn_failure(&e));
                            }
                            (window, true)
                        }
                    };

                    let snap = gh.snapshot();
                    let window = snap
                        .windows
                        .get(&window_id)
                        .ok_or_else(|| shux_rpc::RpcError::not_found("window", &name))?;
                    let session = snap
                        .sessions
                        .get(&session_id)
                        .ok_or_else(|| shux_rpc::RpcError::not_found("session", session_id_str))?;
                    let index = session
                        .windows
                        .iter()
                        .position(|id| *id == window_id)
                        .unwrap_or(0);
                    let is_active = session.active_window == window_id;
                    let mut result = window_to_json(window, index, is_active, &snap);
                    result["created"] = serde_json::Value::Bool(is_new);
                    Ok(result)
                }
            },
        )
        .register_with_policy(
            "window.rename",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g4.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let window_id = resolve_window_ref(&gh, required_str(&params, "id")?, "id")?;

                    let new_title = params
                        .get("name")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("missing 'name' parameter")
                        })?
                        .to_string();

                    let expected_version = parse_expected_version(&params)?;

                    gh.rename_window(window_id, new_title, expected_version)
                        .await
                        .map_err(graph_error_to_rpc)?;

                    let snap = gh.snapshot();
                    let window = snap.windows.get(&window_id).ok_or_else(|| {
                        shux_rpc::RpcError::internal("window vanished after rename")
                    })?;
                    let session = snap
                        .sessions
                        .get(&window.session_id)
                        .ok_or_else(|| shux_rpc::RpcError::internal("session not in snapshot"))?;
                    let index = session
                        .windows
                        .iter()
                        .position(|id| *id == window_id)
                        .unwrap_or(0);
                    let is_active = session.active_window == window_id;
                    Ok(window_to_json(window, index, is_active, &snap))
                }
            },
        )
        .register_with_policy(
            "window.focus",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g5.clone();
                let io = io_focus.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let window_id = resolve_window_ref(&gh, required_str(&params, "id")?, "id")?;

                    let expected_version = parse_expected_version(&params)?;

                    let previous = gh
                        .focus_window(window_id, expected_version)
                        .await
                        .map_err(graph_error_to_rpc)?;

                    let snap = gh.snapshot();
                    let window = snap.windows.get(&window_id).ok_or_else(|| {
                        shux_rpc::RpcError::internal("window vanished after focus")
                    })?;
                    io.lock()
                        .await
                        .reconcile_session_focus(&snap, window.session_id);
                    let session = snap
                        .sessions
                        .get(&window.session_id)
                        .ok_or_else(|| shux_rpc::RpcError::internal("session not in snapshot"))?;
                    let index = session
                        .windows
                        .iter()
                        .position(|id| *id == window_id)
                        .unwrap_or(0);
                    let mut result = window_to_json(window, index, true, &snap);
                    result["previous_window_id"] = match previous {
                        Some(id) => serde_json::Value::String(id.to_string()),
                        None => serde_json::Value::Null,
                    };
                    Ok(result)
                }
            },
        )
        .register_with_policy(
            "window.reorder",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g6.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let window_id = resolve_window_ref(&gh, required_str(&params, "id")?, "id")?;

                    // Windows are numbered from 1, so `new_index` is too.
                    let new_index = params
                        .get("new_index")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("missing 'new_index' parameter")
                        })?
                        .checked_sub(1)
                        .ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params(
                                "'new_index' is a window number, counted from 1",
                            )
                        })? as usize;

                    let expected_version = parse_expected_version(&params)?;

                    gh.reorder_window(window_id, new_index, expected_version)
                        .await
                        .map_err(graph_error_to_rpc)?;

                    let snap = gh.snapshot();
                    let window = snap.windows.get(&window_id).ok_or_else(|| {
                        shux_rpc::RpcError::internal("window vanished after reorder")
                    })?;
                    let session = snap
                        .sessions
                        .get(&window.session_id)
                        .ok_or_else(|| shux_rpc::RpcError::internal("session not in snapshot"))?;
                    let index = session
                        .windows
                        .iter()
                        .position(|id| *id == window_id)
                        .unwrap_or(0);
                    let is_active = session.active_window == window_id;
                    Ok(window_to_json(window, index, is_active, &snap))
                }
            },
        )
        .register_to_completion(
            "window.kill",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g7.clone();
                let io = io_kill.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let window_id = resolve_window_ref(&gh, required_str(&params, "id")?, "id")?;

                    let expected_version = parse_expected_version(&params)?;

                    // Snapshot pane IDs BEFORE mutation so we can tear down IO
                    // after the destroy succeeds. Mutate the graph first so a
                    // stale `expected_version` (or LastWindow refusal) errors
                    // out without leaving the window with orphaned VTs/PTYs.
                    let pane_ids: Vec<_> = {
                        let snap = gh.snapshot();
                        snap.panes
                            .values()
                            .filter(|p| p.window_id == window_id)
                            .map(|p| p.id)
                            .collect()
                    };

                    gh.destroy_window_exactly(
                        window_id,
                        expected_version,
                        parse_expected_panes(&params)?,
                    )
                    .await
                    .map_err(graph_error_to_rpc)?;

                    {
                        let mut state = io.lock().await;
                        let mut gone = state.panes_gone_from(&gh.snapshot());
                        gone.extend(pane_ids);
                        let pulse = state.teardown_panes(&gone, true);
                        drop(state);
                        pulse.bump();
                    }

                    Ok(serde_json::json!({ "killed": window_id.to_string() }))
                }
            },
        )
}

#[cfg(test)]
mod tests {
    use crate::rpc::test_harness::{RpcHarness, dispatch_err, dispatch_ok};
    use shux_core::layout::Direction;

    /// A zoomed window reports its real tree, unzoomed, with the zoomed pane
    /// covering the whole window; unzoomed, each pane gets its own share. A
    /// size the layout cannot use is refused.
    #[tokio::test]
    async fn layout_reports_the_real_tree_and_where_each_pane_sits() {
        let h = RpcHarness::new();
        let (_, window, left) = h.seed_session("lay").await;
        let right = h
            .graph
            .split_pane(left, Direction::Vertical, 0.25)
            .await
            .unwrap();
        h.graph.zoom_pane(right, None).await.unwrap();
        let ask = || serde_json::json!({"id": window.to_string(), "cols": 100, "rows": 20});

        let zoomed = dispatch_ok(&h.router, "window.layout", ask()).await;
        assert_eq!(zoomed["zoomed_pane"], right.to_string());
        let root = &zoomed["nodes"][zoomed["root"].as_u64().unwrap() as usize];
        assert_eq!(
            root["t"], "split",
            "the unzoomed tree, not the zoom leaf: {zoomed}"
        );
        assert_eq!(root["dir"], "vertical");
        assert_eq!(
            zoomed["panes"],
            serde_json::json!([{"pane_id": right.to_string(), "x": 0, "y": 0, "cols": 100, "rows": 20}])
        );

        h.graph.zoom_pane(right, None).await.unwrap();
        let split = dispatch_ok(&h.router, "window.layout", ask()).await;
        assert!(split["zoomed_pane"].is_null());
        let panes = split["panes"].as_array().unwrap();
        assert_eq!(panes.len(), 2, "{split}");
        let cols = |p: &str| {
            panes
                .iter()
                .find(|x| x["pane_id"] == p)
                .and_then(|x| x["cols"].as_u64())
                .unwrap()
        };
        assert!(
            cols(&left.to_string()) < cols(&right.to_string()),
            "{split}"
        );

        for bad in [0, 10_001] {
            let err = dispatch_err(
                &h.router,
                "window.layout",
                serde_json::json!({"id": window.to_string(), "cols": bad, "rows": 20}),
            )
            .await;
            let detail = err
                .data
                .as_ref()
                .and_then(|d| d["detail"].as_str())
                .unwrap_or("");
            assert!(detail.contains("cols"), "{bad}: {err:?}");
        }
        h.stop().await;
    }
}
