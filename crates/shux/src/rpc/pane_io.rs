//! Pane I/O methods: writes, capture, waits, recording and the lens reads.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use shux_rpc::{Policy, Sensitivity};
use shux_ui::keyboard::{self, KeyEncoding};
use tokio::sync::Mutex;

use crate::clients::PinGuard;
use crate::lens_render::{
    glance_row_text, lens_pixel_budget_check, parse_glance_masks, render_lens_heat_png,
};
use crate::pane_io::{CommandStart, PaneIoState, ResizeRequest, diff_lookup_checkpoint};
use crate::pane_record::{EndedBy, requested_length};

/// The pane's PTY task still takes input: it closes that channel before it
/// ends the pane's recordings, and drops its writer only later.
fn pane_takes_input(state: &PaneIoState, pane: shux_core::model::PaneId) -> bool {
    state.writers.get(&pane).is_some_and(|w| !w.is_closed())
}

fn recording_id_param(
    params: Option<&serde_json::Value>,
) -> Result<uuid::Uuid, shux_rpc::RpcError> {
    params
        .and_then(|p| p.get("recording_id"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| shux_rpc::RpcError::invalid_params("missing 'recording_id' parameter"))?
        .parse()
        .map_err(|_| shux_rpc::RpcError::invalid_params("invalid recording_id format"))
}
use crate::rpc::params::{
    required_str, resolve_pane_id_from_params, resolve_session_ref, resolve_window_id_from_params,
};
use crate::settle::{
    SettleWake, settle_decide, settle_is_quiet, settle_reacquire_watch, settle_remaining_quiet_ns,
    settle_u32_param, settle_u64_param, validate_stability_params, validate_wait_settled_params,
    wait_settled_frame_stability,
};
use crate::snapshot::{parse_snapshot_dims, preview_for_log, snapshot_window};
use crate::{lens_scratch, onboarding, pane_command, session_meta, statusbar_runner};

/// Writes `bytes` to the pane's program, ending an open paste first.
async fn send_to_pane(
    io: &Mutex<PaneIoState>,
    pane_id: shux_core::model::PaneId,
    bytes: Vec<u8>,
) -> Result<(), shux_rpc::RpcError> {
    let writer = io
        .lock()
        .await
        .writers
        .get(&pane_id)
        .cloned()
        .ok_or_else(|| shux_rpc::RpcError::not_found("pane PTY", &pane_id.to_string()))?;
    let permit = writer
        .reserve(bytes.len())
        .await
        .map_err(|_| shux_rpc::RpcError::internal("PTY write channel closed"))?;
    if io.lock().await.send_outside_paste(pane_id, permit, bytes) {
        Ok(())
    } else {
        Err(shux_rpc::RpcError::not_found(
            "pane PTY",
            &pane_id.to_string(),
        ))
    }
}

/// Register pane I/O methods (send_keys, run_command, command_status, command_cancel, capture).
#[expect(clippy::too_many_arguments, reason = "independent inputs")]
pub(crate) fn register_pane_io_methods(
    builder: shux_rpc::RouterBuilder,
    graph: shux_core::graph::GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    cancel: tokio_util::sync::CancellationToken,
    config: shux_core::config::ConfigHandle,
    meta_cache: session_meta::SessionMetaCache,
    onboarding: onboarding::OnboardingHandle,
    segments: statusbar_runner::SegmentCache,
    lens_audit: Arc<lens_scratch::LensAuditLog>,
) -> shux_rpc::RouterBuilder {
    // LENS-R-052 audit handles for the three lens observation methods
    // (glance / checkpoint / diff). `caller` comes from
    // `shux_rpc::current_caller()` — the task-local the plugin dispatch
    // wrapper scopes to `plugin:<uuid>`; UDS requests default to "uds"
    // (P5 round-1 claude N3, adjudicated IMPLEMENT).
    let audit_glance = lens_audit.clone();
    let audit_checkpoint = lens_audit.clone();
    let audit_diff = lens_audit;

    let g1 = graph.clone();
    let g2 = graph.clone();
    let g5 = graph.clone();
    let g6 = graph.clone();
    let g7 = graph.clone();
    let g8 = graph.clone();
    let g9 = graph.clone();
    let g10 = graph.clone();
    let g12 = graph.clone(); // pane.glance (LENS-R-010..016)
    let g13 = graph.clone(); // pane.wait_settled (LENS-R-020..025)
    let g14 = graph.clone(); // pane.checkpoint (LENS-R-030/031)
    let g15 = graph.clone(); // pane.diff_since (LENS-R-033..038)
    let g11 = graph;

    let io1 = io_state.clone();
    let io2 = io_state.clone();
    let io3 = io_state.clone();
    let io4 = io_state.clone();
    let io5 = io_state.clone();
    let io6 = io_state.clone();
    let io7 = io_state.clone();
    let io8 = io_state.clone();
    let io9 = io_state.clone();
    let io10 = io_state.clone();
    let io11 = io_state.clone();
    let io13 = io_state.clone(); // pane.glance
    let io14 = io_state.clone(); // pane.wait_settled
    let io15 = io_state.clone(); // pane.checkpoint
    let io16 = io_state.clone(); // pane.diff_since
    let io_wait = io_state.clone(); // pane.record.wait
    let io12 = io_state;

    let rasterizer = crate::snapshot_cache::SnapshotCache::start(config.clone(), cancel);
    let rasterizer_pane = rasterizer.clone();
    let rasterizer_window = rasterizer.clone();
    let rasterizer_session = rasterizer.clone();
    let rasterizer_glance = rasterizer.clone();
    let rasterizer_diff = rasterizer.clone();

    builder
        .register_with_policy(
            "pane.send_keys",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g1.clone();
                let io = io1.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;
                    refuse_own_pane(&params, pane_id)?;

                    let mut bytes = if let Some(text) = params.get("text").and_then(|v| v.as_str()) {
                        text.as_bytes().to_vec()
                    } else if let Some(b64) = params.get("data").and_then(|v| v.as_str()) {
                        use base64::Engine;
                        base64::engine::general_purpose::STANDARD
                            .decode(b64)
                            .map_err(|e| {
                                shux_rpc::RpcError::invalid_params(&format!("invalid base64: {e}"))
                            })?
                    } else {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "missing 'text' or 'data' parameter",
                        ));
                    };
                    let as_typed = match params.get("as_typed") {
                        None => false,
                        Some(v) => v.as_bool().ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("'as_typed' must be true or false")
                        })?,
                    };

                    // Not held while waiting for room: it is a second copy.
                    drop(params);
                    let len = bytes.len();
                    let patience = tokio::time::Instant::now() + crate::resume_restore::HANDOFF_PATIENCE;
                    crate::resume_restore::await_handoff(&io, pane_id, patience).await?;
                    if as_typed && let Some(vt) = io.lock().await.vts.get(&pane_id) {
                        keyboard::type_cursor_keys(&mut bytes, KeyEncoding::of(vt.modes()));
                    }
                    send_to_pane(&io, pane_id, bytes).await?;

                    Ok(serde_json::json!({
                        "pane_id": pane_id.to_string(),
                        "bytes_written": len,
                    }))
                }
            },
        )
        .register_with_policy(
            "pane.run_command",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g2.clone();
                let io = io2.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;

                    let command =
                        params
                            .get("command")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                shux_rpc::RpcError::invalid_params("missing 'command' parameter")
                            })?;

                    let args: Vec<String> = pane_command::parse_run_args(&params)?;
                    let wanted = parse_boundaries(&params)?;
                    // Typing into the pane the caller runs in would type into
                    // the caller, and wait on itself.
                    refuse_own_pane(&params, pane_id)?;
                    let multiline = check_typed_line(command, &args)?;

                    let timeout_secs = match params.get("timeout") {
                        None | Some(serde_json::Value::Null) => 30,
                        Some(v) => v
                            .as_u64()
                            .filter(|&s| s <= crate::rpc::program_status::WAIT_MAX_MS / 1000)
                            .ok_or_else(|| {
                                shux_rpc::RpcError::with_message_and_data(
                                    shux_rpc::ErrorCode::InvalidParams,
                                    "timeout must be at most 3600 (1h), in whole seconds",
                                    serde_json::json!({
                                        "field": "timeout",
                                        "max": crate::rpc::program_status::WAIT_MAX_MS / 1000,
                                        "hint": "to wait longer, wait for the command again when this run returns",
                                    }),
                                )
                            })?,
                    };
                    let timeout = Duration::from_secs(timeout_secs);

                    let is_async = params
                        .get("async")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);

                    let (mut completion_tx, completion_rx) = if !is_async {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        (Some(tx), Some(rx))
                    } else {
                        (None, None)
                    };

                    let requested_at = std::time::Instant::now();
                    let deadline = tokio::time::Instant::now() + timeout;
                    let command = command.to_string();
                    drop(params);
                    // A resumed program is still being handed to the shell:
                    // wait, then admit the line as always, against what now
                    // holds the pane.
                    crate::resume_restore::await_handoff(&io, pane_id, deadline).await?;
                    let pane_is_shell = gh
                        .snapshot()
                        .panes
                        .get(&pane_id)
                        .is_none_or(|p| crate::run_framing::runs_a_shell(&p.command));
                    let guard = crate::pane_io::Guard {
                        wanted,
                        multiline,
                        pane_is_shell,
                    };
                    let mut wake = io.lock().await.boundaries_moved.subscribe();
                    let start = loop {
                        let choice = {
                            let state = io.lock().await;
                            wake.borrow_and_update();
                            if let Some(running) = state.cmd_engine.holder(pane_id.0) {
                                let held = state.cmd_engine.get_status(running);
                                return Err(pane_busy(running, held.as_ref()));
                            }
                            let front = state.front(pane_id, pane_is_shell).ok_or_else(|| {
                                shux_rpc::RpcError::not_found("pane PTY", &pane_id.to_string())
                            })?;
                            match crate::run_framing::choose(wanted, &front, multiline) {
                                crate::run_framing::Choice::Use(b) => Ok(b),
                                crate::run_framing::Choice::Await(at_deadline) => Err((at_deadline, front)),
                                crate::run_framing::Choice::Refuse(r) => {
                                    return Err(pane_refusal(r, &front, timeout));
                                }
                                crate::run_framing::Choice::Invalid(why) => {
                                    return Err(shux_rpc::RpcError::invalid_params(why));
                                }
                            }
                        };
                        let boundaries = match choice {
                            Ok(b) => b,
                            Err((at_deadline, front)) => {
                                if tokio::time::Instant::now() >= deadline {
                                    return Err(pane_refusal(at_deadline, &front, timeout));
                                }
                                let wake_at = (tokio::time::Instant::now()
                                    + crate::rpc::program_status::WAIT_REPOLL)
                                    .min(deadline);
                                let _ = tokio::time::timeout_at(wake_at, wake.changed()).await;
                                continue;
                            }
                        };
                        // Room in the pane's input is reserved first, so tracking
                        // the command and queueing its line happen under one lock:
                        // nothing tracked was never sent, nothing sent is untracked.
                        let prepared = shux_pty::CommandEngine::prepare_as(boundaries, &command, &args);
                        let writer = io.lock().await.writers.get(&pane_id).cloned().ok_or_else(
                            || shux_rpc::RpcError::not_found("pane PTY", &pane_id.to_string()),
                        )?;
                        let permit = tokio::time::timeout_at(
                            deadline,
                            writer.reserve(prepared.line().len()),
                        )
                        .await
                        .map_err(|_| pane_input_full(timeout))?
                        .map_err(|_| shux_rpc::RpcError::internal("PTY write channel closed"))?;
                        let checked = (wanted != crate::run_framing::Wanted::Markers).then_some(guard);
                        match io.lock().await.start_command(
                            pane_id,
                            permit,
                            prepared,
                            (requested_at, timeout),
                            &mut completion_tx,
                            checked,
                        ) {
                            CommandStart::Changed => {}
                            other => break other,
                        }
                    };
                    let command_id = match start {
                        CommandStart::Started(id) => id,
                        CommandStart::Busy(running, _) => {
                            let held = io.lock().await.cmd_engine.get_status(running);
                            return Err(pane_busy(running, held.as_ref()));
                        }
                        CommandStart::PaneGone => {
                            return Err(shux_rpc::RpcError::not_found(
                                "pane PTY",
                                &pane_id.to_string(),
                            ));
                        }
                        CommandStart::Changed => unreachable!("chosen again in the loop above"),
                    };

                    if is_async {
                        return Ok(serde_json::json!({
                            "command_id": command_id.to_string(),
                            "state": "running",
                        }));
                    }

                    // Sync mode: wait for completion
                    let result = completion_rx
                        .unwrap() // safe: created above when !is_async
                        .await
                        .map_err(|_| {
                            shux_rpc::RpcError::internal("command completion channel dropped")
                        })?;

                    command_result_json(&result)
                }
            },
        )
        .register_with_policy(
            "pane.command_status",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let io = io3.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let cmd_id_str = params
                        .get("command_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("missing 'command_id' parameter")
                        })?;

                    let command_id: uuid::Uuid = cmd_id_str.parse().map_err(|_| {
                        shux_rpc::RpcError::invalid_params("invalid command_id format")
                    })?;

                    let state = io.lock().await;
                    let result = state
                        .command_status(command_id)
                        .ok_or_else(|| shux_rpc::RpcError::not_found("command", cmd_id_str))?;

                    command_result_json(&result)
                }
            },
        )
        .register_with_policy(
            "pane.command_cancel",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let io = io4.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let cmd_id_str = params
                        .get("command_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("missing 'command_id' parameter")
                        })?;

                    let command_id: uuid::Uuid = cmd_id_str.parse().map_err(|_| {
                        shux_rpc::RpcError::invalid_params("invalid command_id format")
                    })?;

                    let mut state = io.lock().await;
                    let Some(pane_uuid) = state.cancel_command(command_id) else {
                        // Ended already: nothing to cancel, and no Ctrl-C.
                        let ended = state
                            .cmd_engine
                            .get_status(command_id)
                            .ok_or_else(|| shux_rpc::RpcError::not_found("command", cmd_id_str))?;
                        return Ok(serde_json::json!({
                            "command_id": cmd_id_str,
                            "state": ended.state,
                        }));
                    };

                    // Ctrl-C, without waiting: a pane whose input is backed
                    // up must not hold this lock, and urgent input skips it.
                    let pane_id = shux_core::model::PaneId::from_uuid(pane_uuid);
                    if let Some(Err(_)) = state.try_send_outside_paste(
                        pane_id,
                        vec![0x03],
                        crate::pane_input::Lane::Urgent,
                    ) {
                        tracing::warn!(%pane_id, "pane is gone; Ctrl-C not delivered");
                    }
                    // A timed-out command keeps its frozen `timed_out`.
                    let cancelled = state.cmd_engine.get_status(command_id).map(|r| r.state);
                    drop(state);

                    Ok(serde_json::json!({
                        "command_id": cmd_id_str,
                        "state": cancelled,
                    }))
                }
            },
        )
        .register_with_policy(
            "pane.capture",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let gh = g5.clone();
                let io = io5.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;

                    // None → entire visible viewport (iTerm2 get_screen_contents
                    // shape). Some(N) → tail N non-blank rows.
                    let lines = params
                        .get("lines")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize);

                    let state = io.lock().await;
                    let vt = state.vts.get(&pane_id).ok_or_else(|| {
                        shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                    })?;

                    let text = vt.capture_text(lines);
                    let clean = shux_pty::strip_ansi(&text);
                    let cursor = vt.cursor();
                    let cols = vt.grid().cols();
                    let rows = vt.grid().rows();

                    let mut body = serde_json::json!({
                        "pane_id": pane_id.to_string(),
                        "text": clean,
                        "lines": clean.lines().count(),
                        "cols": cols,
                        "rows": rows,
                        "cursor": {
                            "row": cursor.row,
                            "col": cursor.col,
                            "visible": cursor.visible,
                        },
                    });
                    if let Some(requested) = lines {
                        body["requested_lines"] = serde_json::Value::from(requested);
                    }
                    Ok(body)
                }
            },
        )
        .register_with_policy(
            "pane.wait_for",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let gh = g10.clone();
                let io = io10.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;

                    let needle_text = params
                        .get("text")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let needle_regex_raw = params.get("regex").and_then(|v| v.as_str());
                    let absent = params
                        .get("absent")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let lines =
                        params.get("lines").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
                    let timeout_ms =
                        crate::rpc::program_status::parse_wait_timeout_or(&params, 10_000)?
                            .as_millis() as u64;
                    let poll_ms = match params.get("poll_ms") {
                        None | Some(serde_json::Value::Null) => 100,
                        Some(v) => v
                            .as_u64()
                            .filter(|ms| (20..=1_000).contains(ms))
                            .ok_or_else(|| {
                                shux_rpc::RpcError::invalid_params(
                                    "poll_ms must be a whole number from 20 to 1000",
                                )
                            })?,
                    };

                    if needle_text.is_none() && needle_regex_raw.is_none() {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "missing 'text' or 'regex' parameter",
                        ));
                    }
                    let needle_regex = match needle_regex_raw {
                        Some(r) => Some(regex::Regex::new(r).map_err(|e| {
                            shux_rpc::RpcError::invalid_params(&format!("invalid regex: {e}"))
                        })?),
                        None => None,
                    };

                    let start = std::time::Instant::now();
                    let deadline = start + std::time::Duration::from_millis(timeout_ms);
                    let mut last_capture;

                    loop {
                        last_capture = {
                            let state = io.lock().await;
                            let vt = state.vts.get(&pane_id).ok_or_else(|| {
                                shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                            })?;
                            // Rows laid back after a restart are not this
                            // program's output: they never satisfy a wait.
                            let raw = vt.capture_text_fresh(Some(lines));
                            shux_pty::strip_ansi(&raw)
                        };

                        let hit = if let Some(re) = needle_regex.as_ref() {
                            re.is_match(&last_capture)
                        } else if let Some(t) = needle_text.as_ref() {
                            last_capture.contains(t.as_str())
                        } else {
                            false
                        };
                        let matched = if absent { !hit } else { hit };

                        if matched {
                            let elapsed = start.elapsed().as_millis() as u64;
                            return Ok(serde_json::json!({
                                "pane_id": pane_id.to_string(),
                                "matched": true,
                                "elapsed_ms": elapsed,
                                "absent": absent,
                                "text_preview": preview_for_log(&last_capture, 240),
                            }));
                        }

                        if std::time::Instant::now() >= deadline {
                            return Err(shux_rpc::RpcError::with_message_and_data(
                                shux_rpc::ErrorCode::NotFound,
                                "wait_for timed out".to_string(),
                                serde_json::json!({
                                    "pane_id": pane_id.to_string(),
                                    "absent": absent,
                                    "timeout_ms": timeout_ms,
                                    "elapsed_ms": start.elapsed().as_millis() as u64,
                                    "last_capture_preview": preview_for_log(&last_capture, 480),
                                }),
                            ));
                        }
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "pane.wait_for re-captures every poll_ms until its own timeout"
                        )]
                        tokio::time::sleep(std::time::Duration::from_millis(poll_ms)).await;
                    }
                }
            },
        )
        .register_with_policy(
            "pane.record.start",
            Policy::fixed(Sensitivity::PluginsForbidden),
            move |params: Option<serde_json::Value>| {
                let gh = g11.clone();
                let io = io11.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;
                    let path_str =
                        params.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params("missing 'path' parameter")
                        })?;
                    if path_str.trim().is_empty() {
                        return Err(shux_rpc::RpcError::invalid_params(
                            "'path' parameter must not be empty",
                        ));
                    }
                    let path = PathBuf::from(path_str);
                    let overwrite = params
                        .get("overwrite")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let duration_ms = params.get("duration_ms").and_then(|v| v.as_u64());
                    // Task 083: `format` selects the on-disk shape. "raw" (default) is the
                    // pre-083 lossless byte stream; "cast" emits asciinema v2 (timestamped output
                    // + honest resize events, UTF-8-safe). Unknown values fail closed.
                    let format_str = params
                        .get("format")
                        .and_then(|v| v.as_str())
                        .unwrap_or("raw");
                    let cast = match format_str {
                        "raw" => false,
                        "cast" => true,
                        other => {
                            return Err(shux_rpc::RpcError::invalid_params(&format!(
                                "unknown record format {other:?} (expected \"raw\" or \"cast\")"
                            )));
                        }
                    };
                    if !overwrite {
                        match tokio::fs::try_exists(&path).await {
                            Ok(true) => {
                                return Err(shux_rpc::RpcError::invalid_params(
                                    "record file already exists; pass overwrite=true to replace it",
                                ));
                            }
                            Ok(false) => {}
                            Err(e) => {
                                return Err(shux_rpc::RpcError::internal(&format!(
                                    "failed to inspect record file {}: {e}",
                                    path.display()
                                )));
                            }
                        }
                    }

                    // Captured here: the connection's lifetime does not cross a spawn.
                    let owned = match params.get("owned_by_connection") {
                        None | Some(serde_json::Value::Null) => false,
                        Some(serde_json::Value::Bool(owned)) => *owned,
                        Some(_) => {
                            return Err(shux_rpc::RpcError::invalid_params(
                                "owned_by_connection must be a boolean",
                            ));
                        }
                    };
                    let owner = if owned {
                        Some(shux_rpc::current_connection().ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params(
                                "owned_by_connection needs a socket connection to own the recording",
                            )
                        })?)
                    } else {
                        None
                    };
                    let recordings = {
                        let state = io.lock().await;
                        if !pane_takes_input(&state, pane_id) {
                            return Err(shux_rpc::RpcError::not_found(
                                "live pane PTY",
                                &pane_id.to_string(),
                            ));
                        }
                        state.recordings.clone()
                    };
                    let prepared = recordings
                        .prepare(&path, overwrite, Some(pane_id))
                        .await
                        .map_err(|e| e.to_rpc(pane_id))?;
                    // Checked and committed under one lock: either the pane's
                    // input is seen closed here, or its PTY task, which needs
                    // this lock to end the pane's recordings, ends this one.
                    let (recording_id, path) = {
                        let state = io.lock().await;
                        if !pane_takes_input(&state, pane_id) {
                            return Err(shux_rpc::RpcError::not_found(
                                "live pane PTY",
                                &pane_id.to_string(),
                            ));
                        }
                        // A cast's header geometry is the pane's as output starts.
                        let cast_size = if cast {
                            let vt = state.vts.get(&pane_id).ok_or_else(|| {
                                shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                            })?;
                            Some((vt.grid().cols() as u16, vt.grid().rows() as u16))
                        } else {
                            None
                        };
                        prepared
                            .commit(pane_id, cast_size)
                            .map_err(|e| e.to_rpc(pane_id))?
                    };
                    if let Some(owner) = owner {
                        recordings.end_when(
                            recording_id,
                            owner.cancelled_owned(),
                            EndedBy::OwnerDisconnected,
                        );
                    }
                    if let Some(ms) = duration_ms {
                        recordings.end_when(
                            recording_id,
                            requested_length(std::time::Duration::from_millis(ms)),
                            EndedBy::Duration,
                        );
                    }

                    Ok(serde_json::json!({
                        "recording_id": recording_id.to_string(),
                        "pane_id": pane_id.to_string(),
                        "path": path.display().to_string(),
                        "duration_ms": duration_ms,
                        "lossless": true,
                        "backpressure": true,
                    }))
                }
            },
        )
        .register_with_policy(
            "pane.record.stop",
            Policy::fixed(Sensitivity::PluginsForbidden),
            move |params: Option<serde_json::Value>| {
                let io = io12.clone();
                async move {
                    let id = recording_id_param(params.as_ref())?;
                    // The stop is the caller's request and runs to completion;
                    // the wait for the finished file below is the caller's alone.
                    let (mut outcome, path) = shux_rpc::run_to_completion(async move {
                        let recordings = io.lock().await.recordings.clone();
                        let watched = recordings.watch(id).ok_or_else(|| {
                            shux_rpc::RpcError::not_found("pane recording", &id.to_string())
                        })?;
                        recordings.stop(id, EndedBy::Stop);
                        Ok(watched)
                    })
                    .await?;
                    // Half this process's patience, the caller's too when both
                    // read the same environment: room to reply `pending` (and be
                    // waited on) before a caller gives up.
                    let finished = tokio::time::timeout(
                        crate::patience::peer_patience() / 2,
                        outcome.wait_for(|o| o.finalized),
                    )
                    .await
                    .is_ok();
                    let mut reply = outcome.borrow().to_json(id, &path);
                    if !finished {
                        reply["pending"] = serde_json::json!(
                            "still finalizing; call pane.record.stop or pane.record.wait again"
                        );
                    }
                    Ok(reply)
                }
            },
        )
        .register_with_policy(
            "pane.record.wait",
            Policy::fixed(Sensitivity::PluginsForbidden),
            move |params: Option<serde_json::Value>| {
                let io = io_wait.clone();
                async move {
                    let id = recording_id_param(params.as_ref())?;
                    let recordings = io.lock().await.recordings.clone();
                    let (mut outcome, path) = recordings
                        .watch(id)
                        .ok_or_else(|| shux_rpc::RpcError::not_found("pane recording", &id.to_string()))?;
                    let done = outcome
                        .wait_for(|o| o.finalized)
                        .await
                        .map_err(|_| shux_rpc::RpcError::internal("recording abandoned"))?
                        .to_json(id, &path);
                    Ok(done)
                }
            },
        )
        .register_with_policy(
            "pane.snapshot",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let gh = g6.clone();
                let io = io6.clone();
                let rasterizer = rasterizer_pane.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;
                    let r = rasterizer.acquire().await?;

                    // Read visible dims FIRST, validate the pixel budget BEFORE
                    // any allocation, then clone only the visible viewport (not
                    // scrollback). Codex review (PR #16): cloning the full Grid
                    // under lock paid hundreds of MB of allocations even on
                    // snapshots that were about to be rejected by the cap,
                    // because the default 5000-line scrollback was being copied
                    // unconditionally.
                    let (cw, ch) = r.cell_size();
                    let (grid_snapshot, cursor_pos, snap_cols, snap_rows, default_colors) = {
                        let state = io.lock().await;
                        let vt = state.vts.get(&pane_id).ok_or_else(|| {
                            shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                        })?;
                        let cols = vt.grid().cols();
                        let rows = vt.grid().rows();
                        // 16 M output pixels (~64 MB RGBA, ~4000x4000 px).
                        let pixel_count = (cols as u64)
                            .saturating_mul(cw as u64)
                            .saturating_mul(rows as u64)
                            .saturating_mul(ch as u64);
                        const MAX_PIXELS: u64 = 16_000_000;
                        if pixel_count > MAX_PIXELS {
                            return Err(shux_rpc::RpcError::invalid_params(&format!(
                                "snapshot would be {pixel_count} pixels — exceeds cap of \
                            {MAX_PIXELS}; resize the pane first via pane.set_size"
                            )));
                        }
                        let cur = vt.cursor();
                        let cursor_pos = cur.visible.then_some((cur.row, cur.col, cur.shape));
                        let default_colors = vt.default_colors();
                        // Visible-only clone — does NOT copy scrollback.
                        let grid_clone = vt.grid().clone_visible();
                        (grid_clone, cursor_pos, cols, rows, default_colors)
                    };

                    // Rasterize + PNG-encode off the runtime worker. Both are
                    // pure-CPU and don't yield, so we route them to a blocking
                    // worker that won't starve other RPC handlers.
                    let (width, height, b64) = tokio::task::spawn_blocking(move || {
                        let opts = shux_raster::RasterOptions {
                            cursor: cursor_pos.map(|(row, col, _)| (row, col)),
                            cursor_shape: cursor_pos.map(|(_, _, shape)| shape).unwrap_or_default(),
                            cursor_color: default_colors.cursor,
                            fg_default: default_colors.fg.unwrap_or_else(|| {
                                shux_raster::RasterOptions::default().fg_default
                            }),
                            bg_default: default_colors.bg.unwrap_or_else(|| {
                                shux_raster::RasterOptions::default().bg_default
                            }),
                        };
                        let img = r.render(&grid_snapshot, &opts);
                        r.check_fonts()?;
                        let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                        {
                            use image::ImageEncoder;
                            let encoder = image::codecs::png::PngEncoder::new(&mut buf);
                            encoder
                                .write_image(
                                    img.as_raw(),
                                    img.width(),
                                    img.height(),
                                    image::ExtendedColorType::Rgba8,
                                )
                                .map_err(|e| format!("PNG encode failed: {e}"))?;
                        }
                        use base64::Engine;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
                        Ok::<_, String>((img.width(), img.height(), b64))
                    })
                    .await
                    .map_err(|e| shux_rpc::RpcError::internal(&format!("rasterize join: {e}")))?
                    .map_err(|e| shux_rpc::RpcError::internal(&e))?;

                    Ok(serde_json::json!({
                        "pane_id": pane_id.to_string(),
                        "png_base64": b64,
                        "width": width,
                        "height": height,
                        "cell_width": cw,
                        "cell_height": ch,
                        "cols": snap_cols,
                        "rows": snap_rows,
                        "format": "png",
                    }))
                }
            },
        )
        .register_with_policy(
            "pane.glance",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let gh = g12.clone();
                let io = io13.clone();
                let rasterizer = rasterizer_glance.clone();
                let audit = audit_glance.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;

                    let include_cursor = params
                        .get("include_cursor")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let include_png = params
                        .get("include_png")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let want_checkpoint = params
                        .get("checkpoint")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    // Lens-gate capture emission (task 080): `include_cells` returns the
                    // canonical `FrameEnvelope` (078 schema) for the current viewport;
                    // `masks` are redaction rects applied BEFORE serialize/hash — and,
                    // when present, ALSO to the returned `text`/`png` so a secret never
                    // leaks (council D4). Default (no masks) leaves text/png byte-
                    // identical to today.
                    let include_cells = params
                        .get("include_cells")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let masks = parse_glance_masks(&params)?;

                    // LENS-R-010: ONE atomic clone under the pane's state
                    // lock — grid, cursor {row,col,visible}, size,
                    // alt_screen, dynamic default colors, ContentRevision —
                    // all read from the same critical section. Render + text
                    // extraction happen from THIS clone, outside the lock
                    // (LENS-R-011): same revision guaranteed for both.
                    let renderer = if include_png { Some(rasterizer.acquire().await?) } else { None };
                    let (
                        revision,
                        cursor_row,
                        cursor_col,
                        cursor_visible,
                        cursor_shape,
                        alt_screen,
                        snap_cols,
                        snap_rows,
                        default_colors,
                        palette_overridden,
                        grid_snapshot,
                    ) = {
                        let state = io.lock().await;
                        let vt = state.vts.get(&pane_id).ok_or_else(|| {
                            shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                        })?;
                        let cols = vt.grid().cols();
                        let rows = vt.grid().rows();
                        // Pre-render pixel budget (codex PR #89 P1): reject
                        // over-budget panes BEFORE any clone/render/encode —
                        // same 16M-pixel cap as `pane.snapshot`, but mapped
                        // to PAYLOAD_TOO_LARGE (-32013) per §5.2. Without
                        // this, a 1000×1000 pane forced the daemon to
                        // allocate + encode hundreds of MB of RGBA before
                        // the post-encode 8 MiB check could fire. Text-only
                        // glances skip it: no PNG payload exists to cap.
                        // Shared with the diff heat path (PR #91 codex P1).
                        if let Some(r) = &renderer {
                            let (cw, ch) = r.cell_size();
                            lens_pixel_budget_check(
                                cols,
                                rows,
                                cw,
                                ch,
                                "shrink the pane (pane.set_size) or set include_png=false",
                            )?;
                        }
                        let cur = vt.cursor();
                        let default_colors = vt.default_colors();
                        // Sticky OSC-4 override bit (task 080): read in the SAME critical
                        // section as the grid so the emitted `cells` envelope is
                        // revision-consistent (glance did not read it before — council Q5).
                        let palette_overridden = vt.palette_overridden();
                        // Visible-only clone — no scrollback (LENS-R-012).
                        let grid_clone = vt.grid().clone_visible();
                        (
                            vt.content_revision(),
                            cur.row,
                            cur.col,
                            cur.visible,
                            cur.shape,
                            vt.is_alternate_screen(),
                            cols,
                            rows,
                            default_colors,
                            palette_overridden,
                            grid_clone,
                        )
                    };

                    // Lens-gate capture (task 080): build the canonical envelope from
                    // the SAME clone when `cells` are requested OR masks must redact the
                    // emitted content. Masks are applied in `from_snapshot` — before any
                    // serialize/hash (council D4).
                    let capture_env = if include_cells || !masks.is_empty() {
                        Some(shux_vt::FrameEnvelope::from_snapshot(
                            &grid_snapshot,
                            cursor_row as u16,
                            cursor_col as u16,
                            cursor_visible,
                            cursor_shape,
                            default_colors,
                            alt_screen,
                            palette_overridden,
                            &masks,
                        ))
                    } else {
                        None
                    };

                    // When masks apply, present the MASKED reconstruction to text + PNG
                    // so a secret never reaches `text`/`png` either (council D4). Owns a
                    // Grid only on the masked path; the default path is byte-unchanged.
                    let masked_present = if !masks.is_empty() {
                        Some(capture_env.as_ref().expect("built when masked").to_grid())
                    } else {
                        None
                    };

                    // The cursor column to PRESENT (rendered PNG + response field): clamp
                    // to the mask origin when the cursor sits inside a redacted rect, so a
                    // masked secret's LENGTH does not leak via the drawn/reported cursor
                    // (council impl-review BLOCKER — the `cells` envelope clamps in
                    // `from_snapshot`, but the daemon's own render + response bypassed it).
                    // Checkpoints keep the RAW cursor (internal state, never a golden).
                    let present_cursor_col = masks
                        .cursor_redaction_col(cursor_row as u16, cursor_col as u16)
                        .map(|c| c as usize)
                        .unwrap_or(cursor_col);

                    // Text extraction (LENS-R-012), outside the lock: ANSI-free,
                    // full-width rows (no trim), joined by `\n`, no scrollback.
                    let text = match &masked_present {
                        Some(g) => g.glance_text(),
                        None => grid_snapshot.glance_text(),
                    };

                    // Checkpoints feed `pane.diff_since` (internal state, never a
                    // golden), so they store the REAL (unmasked) clone. Clone first so
                    // the render source can then MOVE the appropriate grid.
                    let checkpoint_grid = want_checkpoint.then(|| grid_snapshot.clone());
                    // Render source: the masked reconstruction when masks apply, else the
                    // raw clone (moved — checkpoint already cloned it if needed).
                    let render_grid: Option<shux_vt::Grid> = if include_png {
                        Some(masked_present.unwrap_or(grid_snapshot))
                    } else {
                        None
                    };

                    // PNG rendering (LENS-R-013): reuses shux-raster
                    // unchanged, cursor drawn iff visible AND include_cursor
                    // (default true) — identical policy to `pane.snapshot`.
                    //
                    // `default_colors` below comes from OSC 10/11/12 — the
                    // exact same wiring `pane.snapshot` already uses
                    // (vt.default_colors() → RasterOptions.{fg,bg,cursor}
                    // _default). Per the P2 re-adjudication of §4.2's OSC
                    // row, dynamic-default-color changes are Class A (they
                    // bump ContentRevision — revision tracks the PRESENTED
                    // frame), so a revision-watching caller can no longer
                    // miss a color-only repaint. Residual known limitation:
                    // OSC 4 palette redefinition remains Class B.
                    let png_base64 = if let Some((render_grid, r)) = render_grid.zip(renderer) {
                        let render_cursor = include_cursor && cursor_visible;
                        let cursor_pos = render_cursor.then_some((cursor_row, present_cursor_col));
                        let cursor_shape = if render_cursor {
                            cursor_shape
                        } else {
                            shux_vt::CursorShape::default()
                        };
                        let opts = shux_raster::RasterOptions {
                            cursor: cursor_pos,
                            cursor_shape,
                            cursor_color: default_colors.cursor,
                            fg_default: default_colors.fg.unwrap_or_else(|| {
                                shux_raster::RasterOptions::default().fg_default
                            }),
                            bg_default: default_colors.bg.unwrap_or_else(|| {
                                shux_raster::RasterOptions::default().bg_default
                            }),
                        };
                        let png_buf = tokio::task::spawn_blocking(move || {
                            let img = r.render(&render_grid, &opts);
                            r.check_fonts()?;
                            let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                            {
                                use image::ImageEncoder;
                                let encoder = image::codecs::png::PngEncoder::new(&mut buf);
                                encoder
                                    .write_image(
                                        img.as_raw(),
                                        img.width(),
                                        img.height(),
                                        image::ExtendedColorType::Rgba8,
                                    )
                                    .map_err(|e| format!("PNG encode failed: {e}"))?;
                            }
                            Ok::<_, String>(buf)
                        })
                        .await
                        .map_err(|e| shux_rpc::RpcError::internal(&format!("rasterize join: {e}")))?
                        .map_err(|e| shux_rpc::RpcError::internal(&e))?;

                        // §5.2: PAYLOAD_TOO_LARGE at 8 MiB DECODED (before
                        // base64, which would inflate it further).
                        const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
                        if png_buf.len() > MAX_PNG_BYTES {
                            return Err(shux_rpc::RpcError::payload_too_large(
                                png_buf.len(),
                                MAX_PNG_BYTES,
                            ));
                        }

                        use base64::Engine;
                        Some(base64::engine::general_purpose::STANDARD.encode(&png_buf))
                    } else {
                        None
                    };

                    // Checkpoint storage (§7 LENS-R-030/031): a second, short
                    // lock acquisition — keyed by `revision`, the SAME value
                    // read alongside the clone above (not re-read here); that
                    // clone IS the checkpoint (LENS-R-014). store_checkpoint
                    // refuses if the pane was torn down between the two lock
                    // windows (codex P2 review major: no resurrection of
                    // checkpoint state for a dead pane); `checkpointed` then
                    // honestly reports false.
                    let (checkpointed, evicted_revision) = if let Some(grid) = checkpoint_grid {
                        let mut state = io.lock().await;
                        state.store_checkpoint(
                            pane_id,
                            revision,
                            grid,
                            (cursor_row, cursor_col, cursor_visible),
                            // The §5.1 clone's OSC defaults (LENS-R-038b) —
                            // read in the SAME critical section as the grid.
                            default_colors,
                        )
                    } else {
                        (false, None)
                    };

                    // LENS-R-052: audit the successful glance (P5 round-1
                    // codex M2a — the spec's field list: ts, caller, method,
                    // pane_id, revision(s), bytes_returned). bytes_returned
                    // counts the DECODED payload (viewport text + PNG bytes
                    // before base64).
                    let png_decoded_len = png_base64
                        .as_ref()
                        .map(|b64| lens_scratch::b64_decoded_len(b64))
                        .unwrap_or(0);
                    audit.append(serde_json::json!({
                        "ts": lens_scratch::iso_now(),
                        "caller": shux_rpc::current_caller(),
                        "method": "pane.glance",
                        "pane_id": pane_id.to_string(),
                        "revision": revision,
                        "bytes_returned": text.len() + png_decoded_len,
                    }))
                    .await;

                    let mut result = serde_json::json!({
                        "revision": revision,
                        "cols": snap_cols,
                        "rows": snap_rows,
                        "cursor": {
                            "row": cursor_row,
                            // Clamped col (BLOCKER): the reported cursor must not leak a
                            // masked secret's length either.
                            "col": present_cursor_col,
                            "visible": cursor_visible,
                        },
                        "alt_screen": alt_screen,
                        "text": text,
                        "png_base64": png_base64,
                        "checkpointed": checkpointed,
                        "evicted_revision": evicted_revision,
                    });
                    // Emit the canonical `FrameEnvelope` ONLY when requested (task 080);
                    // absent by default keeps the frozen glance response byte-stable.
                    if include_cells && let Some(env) = &capture_env {
                        result["cells"] =
                            serde_json::to_value(env).unwrap_or(serde_json::Value::Null);
                    }
                    Ok(result)
                }
            },
        )
        .register_with_policy(
            // `pane.wait_settled` (§6 SPEC-C, LENS-R-020..025): block until the
            // pane has been quiet for `quiet_ms`, or return `settled=false` on
            // the server-side timeout deadline. Pure observation — same read
            // sensitivity as glance.
            "pane.wait_settled",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let gh = g13.clone();
                let io = io14.clone();
                async move {
                    let params = params.unwrap_or_default();

                    // LENS-R-025 + codex P3 M2: strict typing first (absent →
                    // default; wrong type → INVALID_PARAMS, never a silent
                    // default), then bounds. CLI maps -32602 to exit 2 (§10).
                    let quiet_ms = settle_u64_param(&params, "quiet_ms", 300)?;
                    let timeout_ms = settle_u64_param(&params, "timeout_ms", 10_000)?;
                    validate_wait_settled_params(quiet_ms, timeout_ms)?;
                    // Task 083 frame-stability opt-ins (default 0/1 = off ⇒ pure quiet mode,
                    // backward compatible). `masks` scopes the stability hash to the same
                    // masked domain the golden compare uses (council #4).
                    let hold_ms = settle_u64_param(&params, "hold_ms", 0)?;
                    let stable_frames = settle_u32_param(&params, "stable_frames", 1)?;
                    validate_stability_params(hold_ms, stable_frames, timeout_ms)?;
                    let stability_masks = parse_glance_masks(&params)?;

                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;

                    // LENS-R-003/021: subscribe to the pane's revision watch.
                    // `subscribe()` seeds the receiver with the CURRENT published
                    // value AND catches every value published after — no
                    // lost-edge race (this is why the substrate is a `watch`,
                    // not a `Notify`). Clone the receiver out UNDER the io lock,
                    // then drop the lock before any `.await` (never hold the io
                    // mutex across an await — the daemon's cardinal deadlock).
                    let mut rx = {
                        let state = io.lock().await;
                        state
                            .revisions
                            .get(&pane_id)
                            .map(|tx| tx.subscribe())
                            .ok_or_else(|| {
                                shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                            })?
                    };

                    // LENS-R-022: server-side monotonic deadline measured from
                    // request acceptance. `waited_ms` is elapsed against the
                    // SAME instant. LENS-R-023: `rx` and every sleep below live
                    // inside this future, so a client disconnect (the router
                    // drops the future) drops the waiter — no daemon growth.
                    let accept = tokio::time::Instant::now();
                    let timeout_deadline = accept + std::time::Duration::from_millis(timeout_ms);
                    let waited_ms = |now: tokio::time::Instant| -> u64 {
                        now.saturating_duration_since(accept)
                            .as_millis()
                            .min(u128::from(u32::MAX)) as u64
                    };

                    // Task 083: frame-CONTENT stability modes (hold_ms / stable_frames). Default
                    // quiet mode (both off) falls through to the UNCHANGED loop below so S1..S5
                    // stay byte-identical. In stability mode quiet_ms never independently settles
                    // (council #1); it is unused here — the criteria are the frame-hash hold and
                    // the contiguous-revision run.
                    if hold_ms > 0 || stable_frames >= 2 {
                        return wait_settled_frame_stability(
                            &io,
                            pane_id,
                            &mut rx,
                            &stability_masks,
                            hold_ms,
                            stable_frames,
                            accept,
                            timeout_deadline,
                        )
                        .await;
                    }

                    // Event-driven loop (LENS-R-021): no polling, and each sleep
                    // is exactly the remaining quiet interval (capped by the
                    // timeout), woken early only by a genuine Class-A revision.
                    //
                    // Every wake — sleep expiry, watch wake, or a late
                    // scheduler wake — re-enters the top of this loop, so the
                    // quiet condition is ALWAYS re-evaluated before the
                    // timeout can fire (`settle_decide` precedence — codex P3
                    // B1: timeout returns only when quiet is still false at
                    // the deadline).
                    loop {
                        // `borrow_and_update` copies the latest (revision, ns)
                        // and marks it seen, so the next `changed()` fires only
                        // on a strictly newer Class-A batch (Class-B never
                        // publishes — LENS-R-024, S5 comes free).
                        let rev = *rx.borrow_and_update();
                        let now_ns = shux_vt::monotonic_now_ns();
                        let quiet = settle_is_quiet(now_ns, rev.last_mutation_ns, quiet_ms);
                        // TOCTOU guard (claude P3 review): a revision published
                        // AFTER the snapshot above must restart the evaluation
                        // — returning `settled:true` from the stale snapshot
                        // would report a pane as still that has already
                        // mutated again.
                        let pending = match rx.has_changed() {
                            Ok(p) => p,
                            Err(_) => {
                                // codex P3 M1: sender dropped ⇒ pane torn down
                                // mid-wait → NOT_FOUND (never settle on a
                                // frozen value); re-subscribe if a publisher
                                // somehow lives again (defensive).
                                rx = settle_reacquire_watch(&io, pane_id).await?;
                                continue;
                            }
                        };
                        let past_timeout = tokio::time::Instant::now() >= timeout_deadline;
                        match settle_decide(quiet, past_timeout, pending) {
                            SettleWake::Settled => {
                                return Ok(serde_json::json!({
                                    "settled": true,
                                    "revision": rev.content_revision,
                                    "waited_ms": waited_ms(tokio::time::Instant::now()),
                                }));
                            }
                            SettleWake::TimedOut => {
                                return Ok(serde_json::json!({
                                    "settled": false,
                                    "revision": rev.content_revision,
                                    "waited_ms": waited_ms(tokio::time::Instant::now()),
                                }));
                            }
                            SettleWake::KeepWaiting => {}
                        }
                        if pending {
                            // Fresh revision already queued — restart on it
                            // immediately (no sleep, no select).
                            continue;
                        }

                        let remaining = std::time::Duration::from_nanos(settle_remaining_quiet_ns(
                            now_ns,
                            rev.last_mutation_ns,
                            quiet_ms,
                        ));
                        let quiet_deadline = tokio::time::Instant::now() + remaining;
                        let wake = quiet_deadline.min(timeout_deadline);

                        #[expect(
                            clippy::disallowed_methods,
                            reason = "settling IS a quiet window: wake when it or the timeout ends"
                        )]
                        let woken = tokio::time::sleep_until(wake);
                        tokio::select! {
                            changed = rx.changed() => {
                                if changed.is_err() {
                                    // codex P3 M1 (same rule as above): pane
                                    // teardown mid-wait → NOT_FOUND.
                                    rx = settle_reacquire_watch(&io, pane_id).await?;
                                }
                                // Loop re-evaluates on the fresh value.
                            }
                            _ = woken => {
                                // Loop re-evaluates: quiet first, then
                                // timeout (settle_decide precedence).
                            }
                        }
                    }
                }
            },
        )
        .register_with_policy(
            // `pane.checkpoint` (§7 SPEC-D, LENS-R-030/031, DEC-22): capture the
            // pane's current visible grid clone keyed by its `content_revision`
            // for a later `pane.diff_since`. Cap 4 per pane, FIFO by creation
            // revision; re-checkpointing the same revision is a no-op
            // (`evicted_revision: null`). Pure observation of pane content plus
            // bounded daemon-side storage — same read sensitivity as glance.
            "pane.checkpoint",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let gh = g14.clone();
                let io = io15.clone();
                let audit = audit_checkpoint.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;

                    // One lock: verify the VT exists (PANE_NOT_FOUND otherwise),
                    // clone the current visible grid + cursor keyed by the
                    // revision read in the SAME critical section, and store.
                    // store_checkpoint dedups the same-revision no-op and evicts
                    // the FIFO-oldest past the cap (LENS-R-030/031).
                    let (revision, evicted) = {
                        let mut state = io.lock().await;
                        let (revision, grid, cursor, default_colors) = {
                            let vt = state.vts.get(&pane_id).ok_or_else(|| {
                                shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                            })?;
                            let cur = vt.cursor();
                            (
                                vt.content_revision(),
                                vt.grid().clone_visible(),
                                (cur.row, cur.col, cur.visible),
                                // OSC defaults at capture time (LENS-R-038b),
                                // same critical section as the grid clone.
                                vt.default_colors(),
                            )
                        };
                        let (_stored, evicted) =
                            state.store_checkpoint(pane_id, revision, grid, cursor, default_colors);
                        (revision, evicted)
                    };

                    // LENS-R-052: audit the checkpoint. A checkpoint returns
                    // no pane content, so bytes_returned is 0 by definition.
                    audit.append(serde_json::json!({
                        "ts": lens_scratch::iso_now(),
                        "caller": shux_rpc::current_caller(),
                        "method": "pane.checkpoint",
                        "pane_id": pane_id.to_string(),
                        "revision": revision,
                        "bytes_returned": 0,
                    }))
                    .await;

                    Ok(serde_json::json!({
                        "revision": revision,
                        "evicted_revision": evicted,
                    }))
                }
            },
        )
        .register_with_policy(
            // `pane.diff_since` (§7 SPEC-D, LENS-R-033..038): diff the pane's
            // current visible grid against a checkpointed revision. Existence
            // FIRST — a missing pane is PANE_NOT_FOUND before any checkpoint
            // lookup; then the LENS-R-033 rule (exact checkpoint → diff; else
            // ≤ invalidation marker → RESIZE_INVALIDATED -32011; else
            // STALE_REVISION -32010 with `available`). Pure observation.
            "pane.diff_since",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<serde_json::Value>| {
                let gh = g15.clone();
                let io = io16.clone();
                let rasterizer = rasterizer_diff.clone();
                let audit = audit_diff.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;

                    // `since_revision` is required; strict typing (missing /
                    // wrong type → INVALID_PARAMS, CLI exit 2).
                    let since_revision = match params.get("since_revision") {
                        Some(v) => v.as_u64().ok_or_else(|| {
                            shux_rpc::RpcError::invalid_params(
                                "since_revision must be a non-negative integer",
                            )
                        })?,
                        None => {
                            return Err(shux_rpc::RpcError::invalid_params(
                                "since_revision is required",
                            ));
                        }
                    };
                    let want_row_text = params
                        .get("changed_row_text")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let want_heat = params
                        .get("heat_png")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);

                    // One lock: existence check, checkpoint lookup (LENS-R-033),
                    // and the atomic current-grid clone all in one critical
                    // section so `to_revision`/grid/cursor agree.
                    let renderer = if want_heat { Some(rasterizer.acquire().await?) } else { None };
                    let (
                        cp_grid,
                        cp_cursor,
                        cp_defaults,
                        cur_grid,
                        cur_cursor,
                        to_revision,
                        default_colors,
                    ) = {
                        let state = io.lock().await;
                        let vt = state.vts.get(&pane_id).ok_or_else(|| {
                            shux_rpc::RpcError::not_found("pane VT", &pane_id.to_string())
                        })?;
                        // Existence-first lookup runs AFTER the pane check.
                        let (cp_grid, cp_cursor, cp_defaults) =
                            diff_lookup_checkpoint(&state, &pane_id, since_revision)?;
                        // Pre-render pixel budget for the heat path (PR #91
                        // codex P1): the SAME 16M-pixel cap glance enforces,
                        // checked BEFORE any RGBA allocation/rasterization —
                        // a 1000×1000 pane (valid per pane.set_size) would
                        // otherwise allocate hundreds of MB in
                        // render_lens_heat_png before the post-encode 8 MiB
                        // check could fire. Runs AFTER the LENS-R-033 lookup
                        // so stale/invalidated (more actionable) wins over
                        // the payload error; heat-less diffs skip it — the
                        // cell-level diff never rasterizes.
                        if let Some(r) = &renderer {
                            let (cw, ch) = r.cell_size();
                            lens_pixel_budget_check(
                                vt.grid().cols(),
                                vt.grid().rows(),
                                cw,
                                ch,
                                "shrink the pane (pane.set_size) or set heat_png=false",
                            )?;
                        }
                        let cur = vt.cursor();
                        (
                            cp_grid,
                            cp_cursor,
                            cp_defaults,
                            vt.grid().clone_visible(),
                            (cur.row, cur.col, cur.visible),
                            vt.content_revision(),
                            vt.default_colors(),
                        )
                    };

                    // Diff computation outside the lock (LENS-R-034..036;
                    // LENS-R-038b: Default colors resolve against each
                    // side's own defaults — the checkpoint's captured
                    // defaults vs the pane's CURRENT defaults).
                    // Thin adapter over the shux-vt comparator (task 079). Both
                    // frames are the same pane at equal dims (resize/alt-screen
                    // invalidate the checkpoint first), and pane.diff_since has no
                    // palette field, so `palette_overridden` is false on both sides:
                    // `geometry_changed` / `palette_overridden_differs` stay false and
                    // are never serialized — output byte-identical to pre-refactor.
                    let diff = {
                        let cp_view = shux_vt::GridFrame::new(
                            &cp_grid,
                            cp_defaults,
                            shux_vt::CursorState {
                                row: cp_cursor.0,
                                col: cp_cursor.1,
                                visible: cp_cursor.2,
                            },
                            false,
                        );
                        let cur_view = shux_vt::GridFrame::new(
                            &cur_grid,
                            default_colors,
                            shux_vt::CursorState {
                                row: cur_cursor.0,
                                col: cur_cursor.1,
                                visible: cur_cursor.2,
                            },
                            false,
                        );
                        shux_vt::diff_frames(&cp_view, &cur_view)
                    };

                    let regions: Vec<serde_json::Value> = diff
                        .regions
                        .iter()
                        .map(|s| {
                            serde_json::json!({
                                "row": s.row,
                                "col_start": s.col_start,
                                "col_end": s.col_end,
                            })
                        })
                        .collect();

                    let changed_row_text = if want_row_text {
                        let mut map = serde_json::Map::new();
                        for &row in &diff.changed_rows {
                            map.insert(
                                row.to_string(),
                                serde_json::Value::String(glance_row_text(&cur_grid, row)),
                            );
                        }
                        serde_json::Value::Object(map)
                    } else {
                        serde_json::Value::Object(serde_json::Map::new())
                    };

                    // Heat PNG (LENS-R-037): render off the runtime worker.
                    // The base frame uses the pane's CURRENT defaults
                    // (`default_colors`, read in the lock above) — the heat
                    // map depicts the PRESENTED current frame, never the
                    // checkpoint's colors (LENS-R-038b test c). The mask is
                    // MOVED into the closure — nothing reads it afterwards
                    // (greptile PR #91: the clone was a needless heap copy
                    // of rows×cols booleans).
                    let heat_png_base64 = if let Some(r) = renderer {
                        let changed_mask = diff.changed_mask;
                        let (rows, cols) = (diff.rows, diff.cols);
                        let heat = tokio::task::spawn_blocking(move || {
                            let heat = render_lens_heat_png(
                                &r,
                                &cur_grid,
                                default_colors,
                                &changed_mask,
                                rows,
                                cols,
                            )?;
                            r.check_fonts()?;
                            Ok::<_, String>(heat)
                        })
                        .await
                        .map_err(|e| {
                            shux_rpc::RpcError::internal(&format!("heat rasterize join: {e}"))
                        })?
                        .map_err(|e| shux_rpc::RpcError::internal(&e))?;

                        // §7.3 shares glance's 8 MiB decoded-PNG cap.
                        const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
                        if heat.len() > MAX_PNG_BYTES {
                            return Err(shux_rpc::RpcError::payload_too_large(
                                heat.len(),
                                MAX_PNG_BYTES,
                            ));
                        }
                        use base64::Engine;
                        Some(base64::engine::general_purpose::STANDARD.encode(&heat))
                    } else {
                        None
                    };

                    // LENS-R-052: audit the diff with BOTH revisions
                    // ("revision(s)" per the spec's field list).
                    // bytes_returned counts the decoded payload: changed row
                    // text + heat PNG bytes before base64.
                    let row_text_len: usize = changed_row_text
                        .as_object()
                        .map(|m| m.values().filter_map(|v| v.as_str()).map(str::len).sum())
                        .unwrap_or(0);
                    let heat_decoded_len = heat_png_base64
                        .as_ref()
                        .map(|b64| lens_scratch::b64_decoded_len(b64))
                        .unwrap_or(0);
                    audit.append(serde_json::json!({
                        "ts": lens_scratch::iso_now(),
                        "caller": shux_rpc::current_caller(),
                        "method": "pane.diff_since",
                        "pane_id": pane_id.to_string(),
                        "from_revision": since_revision,
                        "to_revision": to_revision,
                        "bytes_returned": row_text_len + heat_decoded_len,
                    }))
                    .await;

                    let (bb_rs, bb_cs, bb_re, bb_ce) = diff.bounding_box;
                    Ok(serde_json::json!({
                        "from_revision": since_revision,
                        "to_revision": to_revision,
                        "cells_changed": diff.cells_changed,
                        "cursor_moved": diff.cursor_moved,
                        "regions": regions,
                        "regions_truncated": diff.regions_truncated,
                        "bounding_box": {
                            "row_start": bb_rs,
                            "col_start": bb_cs,
                            "row_end": bb_re,
                            "col_end": bb_ce,
                        },
                        "changed_row_text": changed_row_text,
                        "heat_png_base64": heat_png_base64,
                    }))
                }
            },
        )
        .register_with_policy(
            "window.snapshot",
            Policy::fixed(Sensitivity::ContentRead),
            {
                let cfg = config.clone();
                let meta = meta_cache.clone();
                let onb = onboarding.clone();
                let segs = segments.clone();
                move |params: Option<serde_json::Value>| {
                    let gh = g8.clone();
                    let io = io8.clone();
                    let rasterizer = rasterizer_window.clone();
                    let cfg = cfg.clone();
                    let meta = meta.clone();
                    let onb = onb.clone();
                    let segs = segs.clone();
                    async move {
                        let params = params.unwrap_or_default();
                        let window_id = resolve_window_id_from_params(&gh, &params)?;
                        let (cols, rows) = parse_snapshot_dims(&params)?;
                        let snap = gh.snapshot();
                        let r = rasterizer.acquire().await?;
                        let (result, _revisions) = snapshot_window(
                            &snap,
                            &io,
                            window_id,
                            cols,
                            rows,
                            r,
                            &cfg,
                            &meta,
                            &onb,
                            &segs,
                            &[],
                        )
                        .await?;
                        Ok(result)
                    }
                }
            },
        )
        .register_with_policy(
            "session.snapshot",
            Policy::fixed(Sensitivity::ContentRead),
            {
                let cfg = config.clone();
                let meta = meta_cache.clone();
                let onb = onboarding.clone();
                let segs = segments.clone();
                move |params: Option<serde_json::Value>| {
                    let gh = g9.clone();
                    let io = io9.clone();
                    let rasterizer = rasterizer_session.clone();
                    let cfg = cfg.clone();
                    let meta = meta.clone();
                    let onb = onb.clone();
                    let segs = segs.clone();
                    async move {
                        let params = params.unwrap_or_default();
                        let session_id_str = required_str(&params, "session_id")?;
                        let session_id = resolve_session_ref(&gh, session_id_str, "session_id")?;
                        let snap = gh.snapshot();
                        let session = snap.sessions.get(&session_id).ok_or_else(|| {
                            shux_rpc::RpcError::not_found("session", session_id_str)
                        })?;
                        let window_id = session.active_window;
                        // LENS-R-006 (P1): collect every pane in the session with
                        // its structural entity `version`. The `content_revision`
                        // (§4 substrate) is read from each pane's VT below. This is
                        // the ONLY public exposure of the counter until pane.glance
                        // ships in P2 — it is what lets G3/G4 go green.
                        let session_version: u64 = session.version;
                        let pane_meta: Vec<(shux_core::model::PaneId, u64)> = session
                            .windows
                            .iter()
                            .filter_map(|wid| snap.windows.get(wid))
                            .flat_map(|win| win.layout.tree.pane_ids())
                            .filter_map(|pid| snap.panes.get(&pid).map(|p| (pid, p.version)))
                            .collect();
                        let (cols, rows) = parse_snapshot_dims(&params)?;
                        let r = rasterizer.acquire().await?;
                        // Council major 5: render from the SAME snapshot the
                        // session_version/panes[] metadata above came from —
                        // a second gh.snapshot() here could interleave with a
                        // concurrent structural mutation and tear the result.
                        //
                        // PR #87 bot P1 (codex + greptile): content_revisions
                        // are captured INSIDE snapshot_window's io-lock clone
                        // pass — the same critical section that clones the VT
                        // grids for rendering — so pixels and revisions are
                        // provably same-lock (a second lock read here let an
                        // old PNG pair with a newer revision). Plain reads:
                        // never touches DirtyState or render-consumed state
                        // (LENS-R-004).
                        let revision_pane_ids: Vec<shux_core::model::PaneId> =
                            pane_meta.iter().map(|(pid, _)| *pid).collect();
                        let (mut result, content_revs) = snapshot_window(
                            &snap,
                            &io,
                            window_id,
                            cols,
                            rows,
                            r,
                            &cfg,
                            &meta,
                            &onb,
                            &segs,
                            &revision_pane_ids,
                        )
                        .await?;
                        // A graph pane without a VT is REACHABLE via a
                        // snapshot/kill race (TOCTOU): the graph snapshot is a
                        // point-in-time copy, so a pane killed between
                        // `gh.snapshot()` and this PaneIoState read has its VT
                        // already removed. Skip is the correct behavior — OMIT
                        // the entry rather than emit content_revision: 0
                        // (LENS-R-001 starts the counter at 1, so 0 is a lie),
                        // matching snapshot_window's established filter_map
                        // handling of VT-less panes. No assert: panicking on a
                        // legitimate race is wrong (council claude-r2 major).
                        let panes_json: Vec<serde_json::Value> = pane_meta
                            .iter()
                            .filter_map(|(pid, version)| match content_revs.get(pid) {
                                Some(rev) => Some(serde_json::json!({
                                    "pane_id": pid.to_string(),
                                    "version": version,
                                    "content_revision": rev,
                                })),
                                None => {
                                    tracing::warn!(
                                        %pid,
                                        "session.snapshot: graph pane has no VT \
                                         (killed since snapshot); omitting from \
                                         panes[] (never emit revision 0)"
                                    );
                                    None
                                }
                            })
                            .collect();
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert(
                                "session_version".to_string(),
                                serde_json::json!(session_version),
                            );
                            obj.insert("panes".to_string(), serde_json::json!(panes_json));
                        }
                        Ok(result)
                    }
                }
            },
        )
        .register_with_policy(
            "pane.set_size",
            Policy::fixed(Sensitivity::OwnedMutation),
            move |params: Option<serde_json::Value>| {
                let gh = g7.clone();
                let io = io7.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;
                    let clients = io.lock().await.clients.clone();
                    // `unpin`: back to the layout's size, from the next reconcile.
                    let unpin = match params.get("unpin") {
                        None | Some(serde_json::Value::Bool(false)) => false,
                        Some(serde_json::Value::Bool(true)) => true,
                        Some(_) => {
                            return Err(shux_rpc::RpcError::invalid_params(
                                "'unpin' must be true or false",
                            ));
                        }
                    };
                    if unpin {
                        if !gh.snapshot().panes.contains_key(&pane_id) {
                            return Err(shux_rpc::RpcError::not_found(
                                "pane",
                                &pane_id.to_string(),
                            ));
                        }
                        if params.get("cols").is_some() || params.get("rows").is_some() {
                            return Err(shux_rpc::RpcError::invalid_params(
                                "'unpin' takes no 'cols' or 'rows'",
                            ));
                        }
                        let was = clients.unpin(pane_id);
                        return Ok(serde_json::json!({
                            "pane_id": pane_id.to_string(),
                            "pinned": false,
                            "was_pinned": was,
                        }));
                    }
                    // Validate in u64-space BEFORE narrowing — `as u16` silently
                    // wraps `cols=66536` to 1000 and lets it through (codex
                    // review). Sanity bounds: 4..=1000 cols, 2..=1000 rows.
                    let cols_u64 = params
                        .get("cols")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| shux_rpc::RpcError::invalid_params("missing 'cols'"))?;
                    let rows_u64 = params
                        .get("rows")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| shux_rpc::RpcError::invalid_params("missing 'rows'"))?;
                    if !(4..=1000).contains(&cols_u64) || !(2..=1000).contains(&rows_u64) {
                        return Err(shux_rpc::RpcError::invalid_params(&format!(
                            "rows/cols out of range (got rows={rows_u64} cols={cols_u64}; \
                        valid: 4..=1000 cols, 2..=1000 rows)"
                        )));
                    }
                    let cols = cols_u64 as u16;
                    let rows = rows_u64 as u16;
                    let pty_size = shux_pty::handle::PtySize { rows, cols };

                    // Construct a oneshot ack and await it (with a short timeout
                    // so a deadlocked PTY task can't hang the RPC). Synchronous
                    // semantics: when this RPC returns Ok, `vt.grid().cols/rows`
                    // already reflect the new size and a follow-up pane.snapshot
                    // will capture at the requested resolution.
                    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<()>();
                    let resizer = {
                        let state = io.lock().await;
                        state.resizers.get(&pane_id).cloned()
                    };
                    let resizer = resizer.ok_or_else(|| {
                        shux_rpc::RpcError::not_found("pane resizer", &pane_id.to_string())
                    })?;
                    // The slot is reserved first, then the pin and the send
                    // happen in one sizing turn: a layout resize is either
                    // queued ahead of this one or sees the pin.
                    let permit = resizer
                        .reserve()
                        .await
                        .map_err(|_| shux_rpc::RpcError::internal("pane resize channel closed"))?;
                    let pin = {
                        let _turn = clients.sizing_turn().await;
                        let mut state = io.lock().await;
                        // No await from here to the send: a cancel cannot
                        // leave the size recorded but unsent, or sent but
                        // unrecorded.
                        let pin = PinGuard::take(&clients, pane_id);
                        state.requested_sizes.insert(pane_id, pty_size);
                        permit.send(ResizeRequest {
                            size: pty_size,
                            ack: Some(ack_tx),
                        });
                        pin
                    };
                    resize_acked(ack_rx).await?;
                    pin.keep();
                    Ok(serde_json::json!({
                        "pane_id": pane_id.to_string(),
                        "rows": rows,
                        "cols": cols,
                        // An unpin that landed meanwhile wins; say so.
                        "pinned": clients.is_pinned(pane_id),
                    }))
                }
            },
        )
}

/// `state` is the holder's own: once it has timed out, waiting cannot free
/// the pane, only its program ending or a cancel can.
/// The pane is held by `running`, whose result or progress is `holder`. The
/// remedy depends on whether its end can be waited for: an OSC 133 command's
/// can, by `as_of`; a marker command that timed out has nothing to wait on.
fn pane_busy(running: uuid::Uuid, holder: Option<&shux_pty::CommandResult>) -> shux_rpc::RpcError {
    let state = holder.map_or("running", |h| h.state.as_str());
    let as_of = holder.and_then(|h| h.as_of);
    let (message, hint) = match (state, as_of) {
        ("running", _) => (
            format!("the pane is still running command {running}"),
            format!("wait for it to finish (pane command-status {running}), then retry"),
        ),
        (_, Some(as_of)) => (
            format!(
                "the pane is still held by command {running} ({state}): its program is still running"
            ),
            format!(
                "wait for its end (pane wait-command <PANE> --after {as_of} --output), then retry; pane command-cancel {running} interrupts it"
            ),
        ),
        _ => (
            format!(
                "the pane is still held by command {running} ({state}): its program may still be running"
            ),
            format!("cancel it (pane command-cancel {running}) to stop its program, then retry"),
        ),
    };
    shux_rpc::RpcError::with_message_and_data(
        shux_rpc::ErrorCode::ResourceExhausted,
        message,
        serde_json::json!({
            "resource": "pane command",
            "reason": "pane_held",
            "running_command_id": running.to_string(),
            "running_command_state": state,
            "as_of": as_of,
            "hint": hint,
        }),
    )
}

fn pane_input_full(timeout: Duration) -> shux_rpc::RpcError {
    shux_rpc::RpcError::with_message_and_data(
        shux_rpc::ErrorCode::ResourceExhausted,
        format!("the pane took no input for {}s", timeout.as_secs()),
        serde_json::json!({ "resource": "pane input", "timeout_secs": timeout.as_secs() }),
    )
}

/// `from_pane` is the caller's own pane (`$SHUX_PANE_ID`): typing into it
/// would type into the caller.
fn refuse_own_pane(
    params: &serde_json::Value,
    pane_id: shux_core::model::PaneId,
) -> Result<(), shux_rpc::RpcError> {
    if params.get("from_pane").and_then(|v| v.as_str()) != Some(pane_id.to_string().as_str()) {
        return Ok(());
    }
    Err(shux_rpc::RpcError::with_data(
        shux_rpc::ErrorCode::InvalidParams,
        serde_json::json!({
            "detail": "the target is the pane this command runs in: pass -p with another pane",
            "reason": "own_pane",
            "pane_id": pane_id.to_string(),
        }),
    ))
}

fn parse_boundaries(
    params: &serde_json::Value,
) -> Result<crate::run_framing::Wanted, shux_rpc::RpcError> {
    use crate::run_framing::Wanted;
    match params.get("boundaries") {
        None | Some(serde_json::Value::Null) => Ok(Wanted::Auto),
        Some(v) => match v.as_str() {
            Some("auto") => Ok(Wanted::Auto),
            Some("osc133") => Ok(Wanted::Osc133),
            Some("markers") => Ok(Wanted::Markers),
            _ => Err(shux_rpc::RpcError::invalid_params(
                "boundaries must be \"auto\", \"osc133\" or \"markers\"",
            )),
        },
    }
}

/// The typed line is keystrokes: a control byte in it would act as a key
/// (Tab completes, ESC and C-c edit or interrupt), so none is accepted. A
/// newline is accepted in the command only, and makes it several lines.
fn check_typed_line(command: &str, args: &[String]) -> Result<bool, shux_rpc::RpcError> {
    if command.trim().is_empty() {
        return Err(shux_rpc::RpcError::invalid_params("command is empty"));
    }
    let fields = std::iter::once(("command".to_string(), command)).chain(
        args.iter()
            .enumerate()
            .map(|(i, a)| (format!("args[{i}]"), a.as_str())),
    );
    let mut multiline = false;
    for (field, text) in fields {
        for (offset, ch) in text.char_indices() {
            if ch == '\n' && field == "command" {
                multiline = true;
                continue;
            }
            if ch.is_control() {
                let char = format!("U+{:04X}", ch as u32);
                return Err(shux_rpc::RpcError::with_data(
                    shux_rpc::ErrorCode::InvalidParams,
                    serde_json::json!({
                        "detail": format!("{field} holds control character {char} at byte {offset}: typed, it would act as a key"),
                        "field": field,
                        "offset": offset,
                        "char": char,
                    }),
                ));
            }
        }
    }
    Ok(multiline)
}

/// Nothing was typed: what reads the pane's input instead, and what to do.
fn pane_refusal(
    refusal: crate::run_framing::Refusal,
    front: &crate::run_framing::Front,
    timeout: Duration,
) -> shux_rpc::RpcError {
    use crate::run_framing::Refusal;
    let integrated = front.shell != shux_vt::ShellState::Unknown;
    let wait_hint = if integrated {
        "wait for it to end (pane wait-command), cancel it (send-keys C-c), or pass boundaries \"markers\" to type into whatever holds the pane"
    } else {
        "wait for it to end (pane wait-for, pane wait-exit), cancel it (send-keys C-c), or pass boundaries \"markers\" to type into whatever holds the pane"
    };
    let (what, hint) = match refusal {
        Refusal::HiddenInput => (
            "the pane reads hidden input, as a password prompt does".to_string(),
            "answer it with send-keys, or cancel it (send-keys C-c)",
        ),
        Refusal::OtherProgram => (
            "another program is in the pane's foreground".into(),
            wait_hint,
        ),
        Refusal::FullScreen => ("a full-screen program holds the pane".into(), wait_hint),
        Refusal::CommandRunning => (
            "the shell reports a command running".into(),
            "wait for it to end (pane wait-command); if the shell was replaced (exec) or a nested shell without the integration runs, pass boundaries \"markers\"",
        ),
        Refusal::InputPending => (
            "a line already sent to the pane has not started yet".into(),
            "wait for it to start and end (pane wait-command), then retry",
        ),
        Refusal::InputPresent => (
            "keys were sent to the prompt that submitted nothing, so its line editor may hold text"
                .into(),
            "clear the prompt (send-keys C-c draws a fresh one), then retry",
        ),
        Refusal::PromptNotReady => (
            "the shell is at its prompt mark but no line editor is reading yet (a prompt hook, or a line it accepted, is still running)".into(),
            "wait for it, then retry; a line it accepted runs as its own command (pane wait-command)",
        ),
        Refusal::NotAShell => (
            "the pane's program is not a shell, and it reports no prompt".into(),
            "pass boundaries \"markers\" to type into it anyway",
        ),
        Refusal::NoPrompt if integrated => (
            format!("the shell drew no prompt within {}s", timeout.as_secs()),
            "check the pane (pane capture)",
        ),
        Refusal::NoPrompt => (
            format!("the shell reported no prompt within {}s", timeout.as_secs()),
            "source `shux shell-integration bash|zsh` in its rc file, or pass boundaries \"markers\"",
        ),
    };
    shux_rpc::RpcError::with_message_and_data(
        shux_rpc::ErrorCode::ResourceExhausted,
        format!("{what}, so nothing was typed ({})", refusal.reason()),
        serde_json::json!({
            "resource": "pane shell",
            "reason": refusal.reason(),
            "shell_state": front.shell.as_str(),
            "foreground": front.program.map(|p| if p.leader { "pane_program" } else { "other_program" }),
            "foreground_pgid": front.program.map(|p| p.group),
            "hidden_input": front.program.map(|p| p.hidden_input),
            "full_screen": front.full_screen,
            "hint": hint,
        }),
    )
}

/// A command's result as `pane.run_command` and `pane.command_status` report
/// it: every field, serialized from the one frozen result.
fn command_result_json(
    result: &shux_pty::CommandResult,
) -> Result<serde_json::Value, shux_rpc::RpcError> {
    serde_json::to_value(result).map_err(|e| shux_rpc::RpcError::internal(&e.to_string()))
}

/// Waits for the pane's PTY task to apply a queued resize.
async fn resize_acked(ack: tokio::sync::oneshot::Receiver<()>) -> Result<(), shux_rpc::RpcError> {
    let patience = crate::patience::peer_patience();
    tokio::time::timeout(patience, ack)
        .await
        .map_err(|_| {
            shux_rpc::RpcError::internal(&format!(
                "the pane did not confirm the resize within {patience:?}; it is queued and may still apply"
            ))
        })?
        .map_err(|_| shux_rpc::RpcError::internal("pane resize ack channel dropped"))
}

#[cfg(test)]
mod tests {
    /// A PTY task slow to apply a resize under load is waited for: the
    /// resize is reported done, not failed while it is still being applied.
    #[tokio::test(start_paused = true)]
    async fn a_resize_applied_late_is_reported_done() {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let applied = tokio::spawn(super::resize_acked(ack_rx));
        // Let the wait start its clock before the clock moves.
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(6)).await;
        // And let it see the clock before the ack arrives: `timeout` checks
        // its inner future first, so an early ack would hide an expiry.
        tokio::task::yield_now().await;
        let _ = ack_tx.send(());
        assert!(
            applied.await.expect("resize wait").is_ok(),
            "a resize applied after 6s was reported as failed"
        );
    }

    use super::*;
    use crate::pane_io::PaneRevision;
    use crate::pane_record::tee_pane_recorders;
    use tokio_util::sync::CancellationToken;

    use crate::rpc::test_harness::{RpcHarness, dispatch_err, dispatch_ok};
    use tokio::sync::watch;

    /// codex PR #89 P1 — the glance pixel-budget guard must fire BEFORE any
    /// render/encode work (pane.snapshot's MAX_PIXELS equivalent, mapped to
    /// PAYLOAD_TOO_LARGE -32013), and a text-only glance on the same
    /// oversized pane must still succeed (no PNG payload exists to cap).
    #[tokio::test]
    async fn production_glance_rejects_over_budget_panes_before_render() {
        let harness = RpcHarness::new();
        let (_sid, _wid, pane_id) = harness.seed_session("glance-budget").await;
        let _writer_rx = harness.seed_io(pane_id, b"budget probe").await;

        // Grow the pane to pane.set_size's maximum: 1000x1000 cells is far
        // beyond the 16M-pixel raster budget at the bundled font's metrics.
        let resized = dispatch_ok(
            &harness.router,
            "pane.set_size",
            serde_json::json!({"pane_id": pane_id.to_string(), "cols": 1000, "rows": 1000}),
        )
        .await;
        assert_eq!(resized["cols"], 1000);

        let err = dispatch_err(
            &harness.router,
            "pane.glance",
            serde_json::json!({"pane_id": pane_id.to_string()}),
        )
        .await;
        assert_eq!(
            err.code,
            shux_rpc::ErrorCode::PayloadTooLarge.code(),
            "over-budget glance must map to PAYLOAD_TOO_LARGE (-32013)"
        );
        let data = err.data.expect("guard error carries data");
        assert!(data["pixels"].as_u64().unwrap() > data["max_pixels"].as_u64().unwrap());

        // Text-only glance on the SAME oversized pane succeeds — the guard
        // only protects the render path.
        let ok = dispatch_ok(
            &harness.router,
            "pane.glance",
            serde_json::json!({"pane_id": pane_id.to_string(), "include_png": false}),
        )
        .await;
        assert_eq!(ok["cols"], 1000);
        assert!(ok["png_base64"].is_null());
        assert!(ok["text"].as_str().unwrap().contains("budget probe"));

        harness.stop().await;
    }

    /// A stop whose caller hangs up before it reaches the recording still
    /// stops it; only the wait for the finished file is the caller's.
    #[tokio::test]
    async fn a_record_stop_whose_caller_hangs_up_still_stops_the_recording() {
        let harness = RpcHarness::new();
        let (_session_id, _window_id, pane_id) = harness.seed_session("record").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let started = dispatch_ok(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": dir.path().join("raw.bin").display().to_string(),
            }),
        )
        .await;
        let id = started["recording_id"].clone();

        let held = harness.io.lock().await;
        let mut call = Box::pin(harness.router.dispatch(
            "pane.record.stop",
            Some(serde_json::json!({"recording_id": id})),
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::ZERO, &mut call)
                .await
                .is_err(),
            "the stop finished while the pane IO lock was held"
        );
        drop(call);
        drop(held);

        let ended = tokio::time::timeout(
            shux_testkit::BUDGET,
            harness.router.dispatch(
                "pane.record.wait",
                Some(serde_json::json!({"recording_id": id})),
            ),
        )
        .await
        .expect("a stop whose caller hung up never stopped the recording")
        .expect("record.wait");
        assert_eq!(ended["ended_by"], "stop", "{ended}");
        harness.stop().await;
    }

    #[tokio::test]
    async fn pane_record_routes_capture_source_bytes_losslessly() {
        let harness = RpcHarness::new();
        let (_session_id, _window_id, pane_id) = harness.seed_session("record").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw-output.bin");

        let started = dispatch_ok(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": path.display().to_string(),
            }),
        )
        .await;
        assert_eq!(started["lossless"], true);
        assert_eq!(started["backpressure"], true);
        let recording_id = started["recording_id"].as_str().unwrap().to_string();

        let mut payload = Vec::new();
        for i in 0..8192u32 {
            payload.extend_from_slice(b"\x1b[2Jframe:");
            payload.extend_from_slice(i.to_string().as_bytes());
            payload.push(b'\n');
        }
        assert!(
            payload.len() > 64 * 1024,
            "payload should exceed sampled pane.output pending cap"
        );
        tee_pane_recorders(&harness.io, pane_id, None, &payload, &harness.cancel).await;

        let stopped = dispatch_ok(
            &harness.router,
            "pane.record.stop",
            serde_json::json!({
                "recording_id": recording_id,
            }),
        )
        .await;
        assert_eq!(stopped["status"], "complete");
        assert_eq!(stopped["lossless"], true);
        assert_eq!(stopped["bytes_written"], payload.len() as u64);
        let recorded = tokio::fs::read(dir.path().join("raw-output.bin"))
            .await
            .unwrap();
        assert_eq!(recorded, payload);

        harness.stop().await;
    }

    #[tokio::test]
    async fn pane_record_start_rejects_duplicate_active_recorder_for_pane() {
        let harness = RpcHarness::new();
        let (_session_id, _window_id, pane_id) = harness.seed_session("record-duplicate").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let first_path = dir.path().join("first.bin");
        let second_path = dir.path().join("second.bin");

        let started = dispatch_ok(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": first_path.display().to_string(),
            }),
        )
        .await;
        let err = dispatch_err(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": second_path.display().to_string(),
            }),
        )
        .await;
        assert_eq!(err.code, shux_rpc::ErrorCode::NameConflict.code());

        let _ = dispatch_ok(
            &harness.router,
            "pane.record.stop",
            serde_json::json!({
                "recording_id": started["recording_id"].as_str().unwrap(),
            }),
        )
        .await;
        harness.stop().await;
    }

    /// Two starts racing on one pane: one wins, and the loser leaves the
    /// winner's recording (and its own file) alone.
    #[tokio::test]
    async fn overlapping_starts_on_one_pane_admit_one_recording() {
        let harness = RpcHarness::new();
        let (_session_id, _window_id, pane_id) = harness.seed_session("record-race").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let start = |name: &str| {
            let router = harness.router.clone();
            let params = serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": dir.path().join(name).display().to_string(),
            });
            async move { router.dispatch("pane.record.start", Some(params)).await }
        };
        let (a, b) = tokio::join!(start("a.bin"), start("b.bin"));
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "both overlapping starts registered a recorder: {a:?} / {b:?}"
        );
        harness.stop().await;
    }

    /// A chunk a tee admitted (it took the recorder's sender) is written even
    /// when a stop runs between the tee taking the sender and sending on it.
    #[tokio::test]
    async fn a_stop_does_not_overtake_a_chunk_already_admitted() {
        let harness = RpcHarness::new();
        let (_session_id, _window_id, pane_id) = harness.seed_session("record-admit").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("admit.bin");
        let started = dispatch_ok(
            &harness.router,
            "pane.record.start",
            serde_json::json!({ "pane_id": pane_id.to_string(), "path": path.display().to_string() }),
        )
        .await;
        // What tee_pane_recorders does under the lock: admit the chunk.
        let admitted = harness
            .io
            .lock()
            .await
            .recordings
            .admit(pane_id)
            .pop()
            .expect("an accepting recording");
        let stop = {
            let router = harness.router.clone();
            let id = started["recording_id"].clone();
            tokio::spawn(async move {
                router
                    .dispatch(
                        "pane.record.stop",
                        Some(serde_json::json!({ "recording_id": id })),
                    )
                    .await
            })
        };
        tokio::task::yield_now().await;
        admitted
            .send_bytes(
                b"admitted".to_vec(),
                std::time::Instant::now(),
                &harness.cancel,
            )
            .await;
        let stopped = stop.await.unwrap().expect("stop");
        assert_eq!(stopped["status"], "complete");
        assert_eq!(
            tokio::fs::read(&path).await.unwrap(),
            b"admitted",
            "the stop overtook a chunk its tee had already admitted"
        );
        harness.stop().await;
    }

    /// The PTY loop closes the pane's input, then ends its recordings, and
    /// only later drops its writer: a start in that window is refused, not
    /// left recording a pane nothing will ever tee or end again.
    #[tokio::test]
    async fn a_start_after_its_pane_ended_is_refused() {
        let harness = RpcHarness::new();
        let (_s, _w, pane_id) = harness.seed_session("record-gone").await;
        let writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        drop(writer_rx);
        crate::pane_record::finish_pane_recorders(&harness.io, pane_id, None).await;
        assert!(harness.io.lock().await.writers.contains_key(&pane_id));
        let dir = tempfile::tempdir().unwrap();
        let err = dispatch_err(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": dir.path().join("gone.bin").display().to_string(),
            }),
        )
        .await;
        assert_eq!(err.code, shux_rpc::ErrorCode::NotFound.code(), "{err:?}");
        harness.stop().await;
    }

    /// A pane that ends while a start's file is still opening: the start is
    /// told the pane is gone, not that the daemon is shutting down.
    #[tokio::test]
    async fn a_pane_ending_mid_start_refuses_it_as_gone() {
        use crate::pane_record::testing::TestOpener;
        let harness = RpcHarness::new();
        let (_s, _w, pane_id) = harness.seed_session("record-mid").await;
        let writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let opener = TestOpener::new();
        opener.set_open(false);
        let recordings = crate::pane_record::Recordings::with_opener(
            CancellationToken::new(),
            opener.opener(1 << 16),
            crate::pane_record::PANE_RECORD_CHANNEL_CAPACITY,
        );
        harness.io.lock().await.recordings = recordings.clone();
        let dir = tempfile::tempdir().unwrap();
        let start = {
            let router = harness.router.clone();
            let params = serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": dir.path().join("mid.bin").display().to_string(),
            });
            tokio::spawn(async move { router.dispatch("pane.record.start", Some(params)).await })
        };
        shux_testkit::wait_until_async("the start to reserve the pane", || {
            let recordings = recordings.clone();
            async move { !recordings.live().is_empty() }
        })
        .await;
        drop(writer_rx);
        crate::pane_record::finish_pane_recorders(&harness.io, pane_id, None).await;
        opener.set_open(true);
        let err = start
            .await
            .unwrap()
            .expect_err("a start on an ended pane succeeded");
        assert_eq!(err.code, shux_rpc::ErrorCode::NotFound.code(), "{err:?}");
        harness.stop().await;
    }

    /// Ownership decides how long a recording lives; a value that is not a
    /// boolean is refused, not read as "unowned".
    #[tokio::test]
    async fn a_non_boolean_owned_by_connection_is_refused() {
        let harness = RpcHarness::new();
        let (_s, _w, pane_id) = harness.seed_session("record-owned").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let err = dispatch_err(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": dir.path().join("o.bin").display().to_string(),
                "owned_by_connection": "true",
            }),
        )
        .await;
        assert_eq!(
            err.code,
            shux_rpc::ErrorCode::InvalidParams.code(),
            "{err:?}"
        );
        harness.stop().await;
    }

    /// A refused start leaves nothing behind: not even the directory its
    /// path named.
    #[tokio::test]
    async fn a_refused_start_creates_no_directory() {
        let harness = RpcHarness::new();
        let (_s, _w, pane_id) = harness.seed_session("record-nodir").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        dispatch_ok(
            &harness.router,
            "pane.record.start",
            serde_json::json!({ "pane_id": pane_id.to_string(), "path": dir.path().join("first.bin").display().to_string() }),
        )
        .await;
        let fresh = dir.path().join("never").join("made");
        let err = dispatch_err(
            &harness.router,
            "pane.record.start",
            serde_json::json!({ "pane_id": pane_id.to_string(), "path": fresh.join("second.bin").display().to_string() }),
        )
        .await;
        assert_eq!(
            err.code,
            shux_rpc::ErrorCode::NameConflict.code(),
            "{err:?}"
        );
        assert!(
            !dir.path().join("never").exists(),
            "a refused start created the directory its path named"
        );
        harness.stop().await;
    }

    /// Paused clock: the duration deadline fires only once the test idles, so
    /// "before" is teed strictly before it and "after" strictly after it.
    #[tokio::test(start_paused = true)]
    async fn pane_record_duration_stops_on_daemon_side() {
        let harness = RpcHarness::new();
        let (_session_id, _window_id, pane_id) = harness.seed_session("record-duration").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("duration.bin");

        let started = dispatch_ok(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": path.display().to_string(),
                "duration_ms": 25,
            }),
        )
        .await;
        let recording_id = started["recording_id"].as_str().unwrap().to_string();
        tee_pane_recorders(
            &harness.io,
            pane_id,
            None,
            b"before-deadline",
            &harness.cancel,
        )
        .await;
        let id: uuid::Uuid = recording_id.parse().unwrap();
        let (mut outcome, _) = harness.io.lock().await.recordings.watch(id).unwrap();
        tokio::time::timeout(
            shux_testkit::BUDGET,
            outcome.wait_for(|o| o.ended_by.is_some()),
        )
        .await
        .expect("the duration deadline never ended the recording")
        .unwrap();
        tee_pane_recorders(
            &harness.io,
            pane_id,
            None,
            b"after-deadline",
            &harness.cancel,
        )
        .await;

        let stopped = dispatch_ok(
            &harness.router,
            "pane.record.stop",
            serde_json::json!({
                "recording_id": recording_id,
            }),
        )
        .await;
        assert_eq!(stopped["status"], "complete");
        assert_eq!(stopped["bytes_written"], "before-deadline".len() as u64);
        assert_eq!(
            tokio::fs::read(dir.path().join("duration.bin"))
                .await
                .unwrap(),
            b"before-deadline"
        );

        harness.stop().await;
    }

    #[tokio::test]
    async fn pane_record_start_refuses_existing_file_without_overwrite() {
        let harness = RpcHarness::new();
        let (_session_id, _window_id, pane_id) = harness.seed_session("record-exists").await;
        let _writer_rx = harness.seed_io(pane_id, b"ready\n").await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.bin");
        tokio::fs::write(&path, b"keep").await.unwrap();

        let err = dispatch_err(
            &harness.router,
            "pane.record.start",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "path": path.display().to_string(),
            }),
        )
        .await;
        assert_eq!(err.code, shux_rpc::ErrorCode::InvalidParams.code());
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"keep");

        harness.stop().await;
    }

    /// An attach client's paste left open in the pane is ended before any
    /// RPC write reaches the program, or it would be read as pasted text.
    #[tokio::test]
    async fn rpc_writes_end_a_paste_left_open() {
        let harness = RpcHarness::new();
        let (_, _, pane_id) = harness.seed_session("paste").await;
        let mut writer_rx = harness.seed_io(pane_id, b"\x1b[?2004h").await;
        let leave_open = || async {
            let open = crate::pane_io::OpenPaste {
                program: 0,
                client: 0,
                paste: 0,
            };
            harness.io.lock().await.open_pastes.insert(pane_id, open);
        };

        leave_open().await;
        for (text, want) in [("x", b"\x1b[201~x".as_slice()), ("y", b"y".as_slice())] {
            let sent = dispatch_ok(
                &harness.router,
                "pane.send_keys",
                serde_json::json!({"pane_id": pane_id.to_string(), "text": text}),
            )
            .await;
            assert_eq!(sent["bytes_written"], 1);
            assert_eq!(writer_rx.recv().await.unwrap(), want, "sending {text:?}");
        }

        leave_open().await;
        let running = dispatch_ok(
            &harness.router,
            "pane.run_command",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "command": "printf",
                "args": ["hi"],
                "async": true,
            }),
        )
        .await;
        let command = writer_rx.recv().await.unwrap();
        assert!(
            command.starts_with(crate::pane_io::PASTE_END) && command.ends_with(b"\n"),
            "the command went into the paste: {:?}",
            String::from_utf8_lossy(&command)
        );

        leave_open().await;
        dispatch_ok(
            &harness.router,
            "pane.command_cancel",
            serde_json::json!({"command_id": running["command_id"]}),
        )
        .await;
        assert_eq!(writer_rx.recv().await.unwrap(), b"\x1b[201~\x03");
        harness.stop().await;
    }

    /// `as_typed` puts arrows, Home and End in the form the pane's program
    /// asked for, and leaves every other byte alone.
    #[tokio::test]
    async fn send_keys_as_typed_follows_the_programs_cursor_key_mode() {
        let normal = "a\x1b[A\x1b\x1b[H\x1b[1;2D\x1b[3~\x1b[F";
        let application = "a\x1bOA\x1b\x1bOH\x1b[1;2D\x1b[3~\x1bOF";
        let harness = RpcHarness::new();
        for (n, (modes, as_typed, want)) in [
            ("", true, normal),
            ("\x1b[?1h", true, application),
            ("\x1b[?1h", false, normal),
            ("\x1b[?1h\x1b[?1l", true, normal),
            // The kitty protocol has one form for them, whatever DECCKM says.
            ("\x1b[?1h\x1b[>1u", true, normal),
        ]
        .into_iter()
        .enumerate()
        {
            let (_, _, pane_id) = harness.seed_session(&format!("arrows-{n}")).await;
            let mut writer_rx = harness.seed_io(pane_id, modes.as_bytes()).await;
            dispatch_ok(
                &harness.router,
                "pane.send_keys",
                serde_json::json!({
                    "pane_id": pane_id.to_string(),
                    "text": normal,
                    "as_typed": as_typed,
                }),
            )
            .await;
            let got = writer_rx.recv().await.unwrap();
            assert_eq!(
                got.escape_ascii().to_string(),
                want.as_bytes().escape_ascii().to_string(),
                "modes {modes:?}, as_typed {as_typed}"
            );
        }
        harness.stop().await;
    }

    /// A pane whose input is full: the command gives up within its own
    /// timeout, leaves the pane free, and a later command's line is the next
    /// thing the pane receives.
    #[tokio::test]
    async fn a_command_that_cannot_reach_a_stalled_pane_leaves_it_free() {
        let harness = RpcHarness::new();
        let (_, _, pane_id) = harness.seed_session("stalled").await;
        let mut writer_rx = harness.seed_io(pane_id, b"").await;
        let mut queued = 0;
        while harness
            .io
            .lock()
            .await
            .try_send_outside_paste(pane_id, b"x".to_vec(), crate::pane_input::Lane::Main)
            .is_some_and(|sent| sent.is_ok())
        {
            queued += 1;
        }
        assert!(queued > 0, "the pane's input never filled");

        let run = |command: &'static str, is_async: bool| {
            harness.router.dispatch(
                "pane.run_command",
                Some(serde_json::json!({
                    "pane_id": pane_id.to_string(),
                    "command": command,
                    "timeout": 1,
                    "async": is_async,
                })),
            )
        };
        let stalled = tokio::time::timeout(Duration::from_secs(20), run("true", false))
            .await
            .expect("run_command outlived its timeout waiting on a stalled pane")
            .expect_err("a command that never reached the pane reported success");
        assert_eq!(stalled.code, shux_rpc::ErrorCode::ResourceExhausted.code());

        for _ in 0..queued {
            assert_eq!(writer_rx.recv().await.unwrap(), b"x");
        }
        let next = run("echo next", true).await.expect("the pane stayed busy");
        let line = String::from_utf8(writer_rx.recv().await.unwrap()).unwrap();
        let id = next["command_id"].as_str().unwrap().replace('-', "");
        assert!(
            line.contains(&id) && line.contains("echo next"),
            "the pane received {line:?}, not the later command"
        );
        harness.stop().await;
    }

    #[tokio::test]
    async fn production_pane_io_routes_cover_writes_capture_wait_resize_and_commands() {
        let harness = RpcHarness::new();
        let (session_id, window_id, pane_id) = harness.seed_session("io").await;
        let mut writer_rx = harness
            .seed_io(pane_id, b"boot complete\nagent-ready\n")
            .await;

        let sent = dispatch_ok(
            &harness.router,
            "pane.send_keys",
            serde_json::json!({"pane_id": pane_id.to_string(), "text": "echo hi\n"}),
        )
        .await;
        assert_eq!(sent["bytes_written"], 8);
        assert_eq!(writer_rx.recv().await.unwrap(), b"echo hi\n");

        let sent_b64 = dispatch_ok(
            &harness.router,
            "pane.send_keys",
            serde_json::json!({"pane_id": pane_id.to_string(), "data": "A03/"}),
        )
        .await;
        assert_eq!(sent_b64["bytes_written"], 3);
        assert_eq!(writer_rx.recv().await.unwrap(), vec![3, 77, 255]);

        let capture = dispatch_ok(
            &harness.router,
            "pane.capture",
            serde_json::json!({"session_id": session_id.to_string(), "lines": 2}),
        )
        .await;
        assert!(capture["text"].as_str().unwrap().contains("agent-ready"));
        assert_eq!(capture["requested_lines"], 2);

        let wait_text = dispatch_ok(
            &harness.router,
            "pane.wait_for",
            serde_json::json!({"window_id": window_id.to_string(), "text": "agent-ready", "timeout_ms": 40, "poll_ms": 20}),
        )
        .await;
        assert_eq!(wait_text["matched"], true);
        assert_eq!(wait_text["absent"], false);

        let wait_absent = dispatch_ok(
            &harness.router,
            "pane.wait_for",
            serde_json::json!({"pane_id": pane_id.to_string(), "regex": "panic|error", "absent": true, "timeout_ms": 40}),
        )
        .await;
        assert_eq!(wait_absent["matched"], true);
        assert_eq!(wait_absent["absent"], true);

        let timeout = dispatch_err(
            &harness.router,
            "pane.wait_for",
            serde_json::json!({"pane_id": pane_id.to_string(), "text": "never-happens", "timeout_ms": 20, "poll_ms": 20}),
        )
        .await;
        assert_eq!(timeout.code, shux_rpc::ErrorCode::NotFound.code());
        assert!(
            timeout.data.unwrap()["last_capture_preview"]
                .as_str()
                .unwrap()
                .contains("agent-ready")
        );

        let resized = dispatch_ok(
            &harness.router,
            "pane.set_size",
            serde_json::json!({"pane_id": pane_id.to_string(), "cols": 24, "rows": 4}),
        )
        .await;
        assert_eq!(resized["cols"], 24);
        assert_eq!(resized["rows"], 4);
        {
            let state = harness.io.lock().await;
            let vt = state.vts.get(&pane_id).unwrap();
            assert_eq!(vt.grid().cols(), 24);
            assert_eq!(vt.grid().rows(), 4);
        }

        let bad_size = dispatch_err(
            &harness.router,
            "pane.set_size",
            serde_json::json!({"pane_id": pane_id.to_string(), "cols": 1001, "rows": 4}),
        )
        .await;
        assert_eq!(bad_size.code, shux_rpc::ErrorCode::InvalidParams.code());

        let running = dispatch_ok(
            &harness.router,
            "pane.run_command",
            serde_json::json!({
                "pane_id": pane_id.to_string(),
                "command": "printf",
                "args": ["hello world"],
                "async": true,
                "timeout": 5,
            }),
        )
        .await;
        assert_eq!(running["state"], "running");
        let command_id = running["command_id"].as_str().unwrap().to_string();
        let pty_command = String::from_utf8(writer_rx.recv().await.unwrap()).unwrap();
        assert!(pty_command.contains("printf"));
        assert!(pty_command.contains("hello"));
        assert!(pty_command.contains("SHUX_MAR"));

        let status = dispatch_ok(
            &harness.router,
            "pane.command_status",
            serde_json::json!({"command_id": command_id}),
        )
        .await;
        assert_eq!(status["state"], "running");

        let cancelled = dispatch_ok(
            &harness.router,
            "pane.command_cancel",
            serde_json::json!({"command_id": command_id}),
        )
        .await;
        assert_eq!(cancelled["state"], "cancelled");
        assert_eq!(writer_rx.recv().await.unwrap(), vec![0x03]);

        let status = dispatch_ok(
            &harness.router,
            "pane.command_status",
            serde_json::json!({"command_id": command_id}),
        )
        .await;
        assert_eq!(status["state"], "cancelled");

        let bad_command = dispatch_err(
            &harness.router,
            "pane.run_command",
            serde_json::json!({"pane_id": pane_id.to_string()}),
        )
        .await;
        assert_eq!(bad_command.code, shux_rpc::ErrorCode::InvalidParams.code());

        harness.stop().await;
    }

    /// Deadline-bounded wait for the pane's settle-waiter count (the watch
    /// publisher's receiver_count — receivers exist ONLY while a
    /// `pane.wait_settled` handler is subscribed, so this IS the waiter
    /// registry). §16.1 permits deadline-bounded event waits.
    async fn wait_for_settle_waiters(
        io: &Arc<Mutex<PaneIoState>>,
        pane_id: shux_core::model::PaneId,
        expected: usize,
    ) {
        let what = format!("settle waiter count to reach {expected}");
        shux_testkit::wait_until_async(&what, || async {
            let state = io.lock().await;
            state
                .revisions
                .get(&pane_id)
                .map(|tx| tx.receiver_count())
                .unwrap_or(0)
                == expected
        })
        .await;
    }

    /// P3 codex B2 lens-side proof (in-process half): a client that
    /// disconnects mid-`pane.wait_settled` must have its waiter DROPPED — the
    /// real observable is the pane's revision-watch receiver_count, which is
    /// exactly the set of live settle subscriptions (LENS-R-023). Runs the
    /// PRODUCTION router behind a REAL shux-rpc UDS server, so the
    /// connection-level cancellation path (serve_connection) is what drops
    /// the handler future. The black-box CLI-SIGKILL half lives in
    /// crates/shux/tests/settle_waiter_drop.rs.
    #[tokio::test]
    async fn production_settle_waiter_dropped_on_client_disconnect() {
        use futures::{SinkExt, StreamExt};

        let harness = RpcHarness::new();
        let (_sid, _wid, pane_id) = harness.seed_session("settle-drop").await;
        let _write_rx = harness.seed_io(pane_id, b"boot").await;
        // Seed the revision publisher the per-pane PTY task normally owns.
        // last_mutation_ns == now → the pane cannot become quiet within the
        // 60s quiet window, so the waiter lives until dropped.
        {
            let mut state = harness.io.lock().await;
            let (tx, rx0) = watch::channel(PaneRevision {
                content_revision: 1,
                last_mutation_ns: shux_vt::monotonic_now_ns(),
            });
            drop(rx0); // receiver_count now counts ONLY settle waiters
            state.revisions.insert(pane_id, tx);
        }

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("settle-drop.sock");
        let server_cancel = CancellationToken::new();
        let server = shux_rpc::Server::new(
            shux_rpc::ServerConfig {
                socket_path: socket_path.clone(),
                tcp_addr: String::new(),
                auth_token: None,
            },
            harness.router.clone(),
            server_cancel.clone(),
        );
        let bound = server.bind().await.unwrap();
        let server_task = tokio::spawn(async move {
            bound.serve().await.unwrap();
        });

        let stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let mut framed = tokio_util::codec::Framed::new(stream, shux_rpc::create_codec());
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "pane.wait_settled",
            "params": {
                "pane_id": pane_id.to_string(),
                "quiet_ms": 60_000,
                "timeout_ms": 600_000,
            },
        });
        framed
            .send(bytes::Bytes::from(serde_json::to_vec(&request).unwrap()))
            .await
            .unwrap();

        // The waiter subscribes: receiver_count 0 → 1.
        wait_for_settle_waiters(&harness.io, pane_id, 1).await;

        // Client disconnect (socket-level equivalent of SIGKILLing the CLI).
        drop(framed);

        // The waiter must be GONE — not parked until settle or the 600s cap.
        wait_for_settle_waiters(&harness.io, pane_id, 0).await;

        // Daemon healthy: a fresh connection serves a normal request.
        let stream2 = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let mut framed2 = tokio_util::codec::Framed::new(stream2, shux_rpc::create_codec());
        let list_req = serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "session.list", "params": {}
        });
        framed2
            .send(bytes::Bytes::from(serde_json::to_vec(&list_req).unwrap()))
            .await
            .unwrap();
        let response: serde_json::Value =
            serde_json::from_slice(&framed2.next().await.unwrap().unwrap()).unwrap();
        assert!(
            response["result"]["sessions"].is_array(),
            "daemon must stay responsive after the waiter drop: {response}"
        );

        server_cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_task).await;
        harness.stop().await;
    }

    /// P3 codex M1: a pane killed while a settle waiter is parked on it must
    /// resolve that waiter with NOT_FOUND (-32004) — never `settled:true` on
    /// the frozen last value of a dead pane's channel. Teardown drops the
    /// revision publisher, the waiter's `changed()` errors, and the re-check
    /// finds the pane gone.
    #[tokio::test]
    async fn production_wait_settled_pane_killed_mid_wait_returns_not_found() {
        let harness = RpcHarness::new();
        let (_sid, _wid, pane_id) = harness.seed_session("settle-kill").await;
        let _write_rx = harness.seed_io(pane_id, b"boot").await;
        {
            let mut state = harness.io.lock().await;
            let (tx, rx0) = watch::channel(PaneRevision {
                content_revision: 1,
                // Fresh mutation stamp: cannot become quiet within 60s, so
                // the waiter is guaranteed parked when the pane dies.
                last_mutation_ns: shux_vt::monotonic_now_ns(),
            });
            drop(rx0);
            state.revisions.insert(pane_id, tx);
        }

        let router = harness.router.clone();
        let waiter = tokio::spawn(async move {
            router
                .dispatch(
                    "pane.wait_settled",
                    Some(serde_json::json!({
                        "pane_id": pane_id.to_string(),
                        "quiet_ms": 60_000,
                        "timeout_ms": 600_000,
                    })),
                )
                .await
        });

        // Deterministic: the waiter has subscribed (receiver_count 0 → 1).
        wait_for_settle_waiters(&harness.io, pane_id, 1).await;

        // Kill the pane exactly the way pane/window/session kill does:
        // teardown with remove_vts drops the VT AND the revision publisher.
        {
            let mut state = harness.io.lock().await;
            let _ = state.teardown_panes(&[pane_id], true);
        }

        let result = tokio::time::timeout(shux_testkit::BUDGET, waiter)
            .await
            .expect("wait_settled must resolve after pane teardown, not park")
            .expect("waiter task must not panic");
        let err = result.expect_err("must error, not settle on a dead pane's frozen value");
        assert_eq!(
            err.code,
            shux_rpc::ErrorCode::NotFound.code(),
            "pane killed mid-wait must surface NOT_FOUND (-32004): {err:?}"
        );

        harness.stop().await;
    }

    /// P3 codex M2: mistyped `quiet_ms`/`timeout_ms` (string, float, null,
    /// negative) must surface INVALID_PARAMS (-32602) via the raw RPC path —
    /// never silently fall back to the defaults. Absent params still default.
    #[tokio::test]
    async fn production_wait_settled_rejects_mistyped_params() {
        let harness = RpcHarness::new();
        let (_sid, _wid, pane_id) = harness.seed_session("settle-types").await;
        let _write_rx = harness.seed_io(pane_id, b"boot").await;
        {
            let mut state = harness.io.lock().await;
            let (tx, rx0) = watch::channel(PaneRevision {
                content_revision: 1,
                // Ancient mutation stamp → the defaults-path call below
                // settles immediately instead of really waiting.
                last_mutation_ns: 1,
            });
            drop(rx0);
            state.revisions.insert(pane_id, tx);
        }

        for bad in [
            serde_json::json!("5ms"),
            serde_json::json!(5.5),
            serde_json::json!(null),
            serde_json::json!(-5),
        ] {
            let err = dispatch_err(
                &harness.router,
                "pane.wait_settled",
                serde_json::json!({ "pane_id": pane_id.to_string(), "quiet_ms": bad }),
            )
            .await;
            assert_eq!(
                err.code,
                shux_rpc::ErrorCode::InvalidParams.code(),
                "quiet_ms={bad} must be INVALID_PARAMS, got {err:?}"
            );
            let err = dispatch_err(
                &harness.router,
                "pane.wait_settled",
                serde_json::json!({ "pane_id": pane_id.to_string(), "timeout_ms": bad }),
            )
            .await;
            assert_eq!(
                err.code,
                shux_rpc::ErrorCode::InvalidParams.code(),
                "timeout_ms={bad} must be INVALID_PARAMS, got {err:?}"
            );
        }

        // Absent params → documented defaults (quiet 300 / timeout 10_000);
        // the ancient mutation stamp makes this an immediate settled return.
        let result = dispatch_ok(
            &harness.router,
            "pane.wait_settled",
            serde_json::json!({ "pane_id": pane_id.to_string() }),
        )
        .await;
        assert_eq!(result["settled"], serde_json::json!(true));

        harness.stop().await;
    }

    /// `pane.wait_settled` with a 10ms quiet window, on a pane last changed
    /// at `last_mutation_ns`.
    async fn settle_after(name: &str, last_mutation_ns: u64) -> serde_json::Value {
        let harness = RpcHarness::new();
        let (_sid, _wid, pane_id) = harness.seed_session(name).await;
        let _write_rx = harness.seed_io(pane_id, b"boot").await;
        let (tx, _rx) = watch::channel(PaneRevision {
            content_revision: 1,
            last_mutation_ns,
        });
        harness.io.lock().await.revisions.insert(pane_id, tx);
        let answer = dispatch_ok(
            &harness.router,
            "pane.wait_settled",
            serde_json::json!({ "pane_id": pane_id.to_string(), "quiet_ms": 10, "timeout_ms": 10 }),
        )
        .await;
        harness.stop().await;
        answer
    }

    /// A pane whose last change is always inside the quiet window times out.
    #[tokio::test(start_paused = true)]
    async fn production_wait_settled_times_out_while_the_pane_changes() {
        // Stamped far ahead of the clock: never quiet, however slow the run.
        let answer = settle_after("settle-timeout", u64::MAX).await;
        assert_eq!(answer["settled"], false, "{answer}");
        assert_eq!(answer["waited_ms"], 10, "{answer}");
    }

    /// The quiet window counts from the last change, not from the call.
    #[tokio::test(start_paused = true)]
    async fn production_wait_settled_answers_a_still_pane_at_once() {
        shux_testkit::wait_until("the pane's last change to be 10ms old", || {
            shux_vt::monotonic_now_ns() > 10_000_001
        });
        let answer = settle_after("settle-still", 1).await;
        assert_eq!(answer["settled"], true, "{answer}");
        assert_eq!(answer["waited_ms"], 0, "{answer}");
    }

    /// The window counts from a change made during the call, not only from
    /// one before it.
    #[tokio::test]
    async fn production_wait_settled_follows_a_change_made_while_it_waits() {
        let harness = RpcHarness::new();
        let (_sid, _wid, pane_id) = harness.seed_session("settle-follow").await;
        let _write_rx = harness.seed_io(pane_id, b"boot").await;
        let (tx, rx) = watch::channel(PaneRevision {
            content_revision: 1,
            last_mutation_ns: u64::MAX,
        });
        drop(rx);
        harness.io.lock().await.revisions.insert(pane_id, tx);
        let router = harness.router.clone();
        let waiter = tokio::spawn(async move {
            dispatch_ok(
                &router,
                "pane.wait_settled",
                serde_json::json!({
                    "pane_id": pane_id.to_string(), "quiet_ms": 10, "timeout_ms": 600_000
                }),
            )
            .await
        });
        wait_for_settle_waiters(&harness.io, pane_id, 1).await;
        // Only this revision can ever be quiet.
        let followed = PaneRevision {
            content_revision: 2,
            last_mutation_ns: 1,
        };
        let tx = harness.io.lock().await.revisions[&pane_id].clone();
        tx.send(followed).expect("the wait is subscribed");
        let answer = shux_testkit::Deadline::start()
            .run(waiter)
            .await
            .expect("the wait never saw the change")
            .expect("join");
        assert_eq!(answer["settled"], true, "{answer}");
        assert_eq!(answer["revision"], 2, "{answer}");
        harness.stop().await;
    }
}
