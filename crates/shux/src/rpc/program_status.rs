//! `pane.status` and `pane.wait_status`: OSC 7501 program status over RPC.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shux_core::bus::{EventBus, SubscriptionEvent};
use shux_core::event::EventData;
use shux_core::graph::GraphHandle;
use shux_core::model::PaneId;
use shux_program_status::{RecordId, RecordView, State, StatusSummary};
use shux_rpc::RpcError;
use shux_rpc::policy::{Policy, Sensitivity};
use tokio::sync::Mutex;

use crate::pane_io::PaneIoState;
use crate::rpc::params::resolve_pane_id_from_params;

const WAIT_DEFAULT_MS: u64 = 30_000;
/// The longest any pane wait (`wait_for`, `wait_command`, `wait_status`)
/// accepts; past it each refuses the same way, never shortening the wait.
pub(crate) const WAIT_MAX_MS: u64 = 3_600_000;
/// Re-read even without an event: installing a VT that matches the graph's
/// defaults (a disabled pane) changes nothing the graph would announce, and
/// neither does an identical report, which an id wait with a floor needs.
pub(crate) const WAIT_REPOLL: Duration = Duration::from_millis(250);

pub(crate) fn register_program_status_methods(
    builder: shux_rpc::RouterBuilder,
    graph: GraphHandle,
    io_state: Arc<Mutex<PaneIoState>>,
    bus: EventBus,
) -> shux_rpc::RouterBuilder {
    let builder = crate::rpc::wait_exit::register_wait_exit_method(
        builder,
        graph.clone(),
        io_state.clone(),
        bus.clone(),
    );
    let builder = crate::rpc::wait_command::register_wait_command_method(
        builder,
        graph.clone(),
        io_state.clone(),
    );
    let (g1, io1) = (graph.clone(), io_state);
    let (g2, io2) = (graph, io1.clone());
    builder
        .register_with_policy(
            "pane.status",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<Value>| {
                let (gh, io) = (g1.clone(), io1.clone());
                async move {
                    let params = params.unwrap_or_default();
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;
                    let (mut result, record) = {
                        let state = io.lock().await;
                        let vt = state
                            .vts
                            .get(&pane_id)
                            .ok_or_else(|| RpcError::not_found("pane VT", &pane_id.to_string()))?;
                        // One lock hold: summary and records describe the same instant.
                        let publication = vt.program_status_publication();
                        let records = vt
                            .program_status_records()
                            .map(|r| r.records)
                            .unwrap_or_default();
                        let record = state.resume.get(&pane_id).and_then(|r| r.record()).cloned();
                        (
                            json!({
                                "resume": null,
                                "last_restore": state.restore_outcomes.get(&pane_id),
                                "pane_id": pane_id.to_string(),
                                "enabled": publication.enabled,
                                "seen": publication.seen,
                                "generation": publication.generation,
                                "summary": publication.summary,
                                "records": records,
                                // Read in the same hold: a later report or command is
                                // stamped above it.
                                "as_of": shux_vt::program_status_as_of(),
                                "commands": {
                                    "seen": vt.commands_seen(),
                                    "running": vt.command_running(),
                                    "shell": vt.shell_state().as_str(),
                                    "line_pending": vt.line_pending(),
                                    "input_present": vt.input_present(),
                                },
                            }),
                            record,
                        )
                    };
                    // Deciding resolves directories on disk: never under the pane lock.
                    if let Some(record) = record {
                        result["resume"] = tokio::task::spawn_blocking(move || {
                            crate::resume_restore::describe(&record)
                        })
                        .await
                        .map_err(|e| {
                            RpcError::internal(&format!("describing the resume record: {e}"))
                        })?;
                    }
                    Ok(result)
                }
            },
        )
        .register_with_policy(
            "pane.wait_status",
            Policy::fixed(Sensitivity::ContentRead),
            move |params: Option<Value>| {
                let (gh, io, bus) = (g2.clone(), io2.clone(), bus.clone());
                async move {
                    let params = params.unwrap_or_default();
                    let wait = WaitParams::parse(&params)?;
                    let pane_id = resolve_pane_id_from_params(&gh, &params)?;
                    // A full id resolves unchecked: one that names no pane is
                    // not found, not a pane that exited.
                    if !gh.snapshot().panes.contains_key(&pane_id) {
                        return Err(RpcError::not_found("pane", &pane_id.to_string()));
                    }
                    wait_status(&gh, &io, &bus, pane_id, &wait).await
                }
            },
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Match {
    /// The pane's most urgent record is in the set.
    Top,
    /// Any record is in the set.
    Any,
}

#[derive(Debug)]
struct WaitParams {
    states: Vec<State>,
    matching: Match,
    /// Only the record with exactly this id counts.
    id: Option<RecordId>,
    /// ...and only once a report newer than this stamp has named it.
    after: Option<u64>,
    timeout: Duration,
}

impl WaitParams {
    fn parse(params: &Value) -> Result<Self, RpcError> {
        let states: Vec<State> = match params.get("state") {
            None | Some(Value::Null) => {
                return Err(RpcError::invalid_params(
                    "state is required: one or more of idle, working, done, blocked, error",
                ));
            }
            Some(Value::String(s)) => vec![parse_state(s)?],
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .ok_or_else(|| RpcError::invalid_params("state entries must be strings"))
                        .and_then(parse_state)
                })
                .collect::<Result<_, _>>()?,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "state must be a string or an array",
                ));
            }
        };
        if states.is_empty() {
            return Err(RpcError::invalid_params(
                "state must name at least one state",
            ));
        }
        let id = match params.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(RecordId::parse(s).ok_or_else(|| {
                let shown: String = s.chars().take(64).collect();
                RpcError::invalid_params(&format!("id {shown:?} is not a valid record id"))
            })?),
            Some(_) => return Err(RpcError::invalid_params("id must be a string")),
        };
        let after = parse_after(params)?;
        if after.is_some() && id.is_none() {
            return Err(RpcError::invalid_params(
                "after needs id: it bounds the reports of one record",
            ));
        }
        let matching = match params.get("match") {
            None | Some(Value::Null) => Match::Top,
            Some(_) if id.is_some() => {
                return Err(RpcError::invalid_params(
                    "id and match cannot be combined: id names the one record to wait on",
                ));
            }
            Some(Value::String(m)) if m == "top" => Match::Top,
            Some(Value::String(m)) if m == "any" => Match::Any,
            Some(other) => {
                return Err(RpcError::invalid_params(&format!(
                    "match must be \"top\" or \"any\", not {other}"
                )));
            }
        };
        Ok(Self {
            states,
            matching,
            id,
            after,
            timeout: parse_wait_timeout(params)?,
        })
    }

    /// For an id wait: the newest report that put `record` in a waited
    /// state above the floor, as `(state, stamp)`. A state the record has
    /// since left still counts: a `done` followed at once by `idle` is not lost.
    fn reported_match(&self, record: &RecordView) -> Option<(State, u64)> {
        let floor = self.after.unwrap_or(0);
        self.states
            .iter()
            .map(|&s| (s, record.last_reported(s)))
            .filter(|&(_, stamp)| stamp > floor)
            .max_by_key(|&(_, stamp)| stamp)
    }

    fn matches(&self, summary: &StatusSummary) -> bool {
        match self.matching {
            Match::Top => self.states.contains(&summary.state),
            Match::Any => self.states.iter().any(|s| count(summary, *s) > 0),
        }
    }
}

/// `after`: a stamp floor, never above every stamp this daemon has issued.
pub(crate) fn parse_after(params: &Value) -> Result<Option<u64>, RpcError> {
    let Some(v) = params.get("after").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let after = v
        .as_u64()
        .ok_or_else(|| RpcError::invalid_params("after must be a non-negative integer"))?;
    if after > shux_vt::program_status_as_of() {
        return Err(RpcError::invalid_params(&format!(
            "after {after} is above every stamp this daemon has issued: read as_of from pane.status"
        )));
    }
    Ok(Some(after))
}

/// `timeout_ms`: 30 s by default, at most [`WAIT_MAX_MS`].
pub(crate) fn parse_wait_timeout(params: &Value) -> Result<Duration, RpcError> {
    parse_wait_timeout_or(params, WAIT_DEFAULT_MS)
}

/// [`parse_wait_timeout`] with the method's own default.
pub(crate) fn parse_wait_timeout_or(params: &Value, default_ms: u64) -> Result<Duration, RpcError> {
    let timeout_ms = match params.get("timeout_ms") {
        None | Some(Value::Null) => default_ms,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("timeout_ms must be a non-negative integer"))?,
    };
    if timeout_ms > WAIT_MAX_MS {
        return Err(RpcError::with_message_and_data(
            shux_rpc::ErrorCode::InvalidParams,
            format!("timeout_ms must be at most {WAIT_MAX_MS} (1h)"),
            json!({
                "field": "timeout_ms",
                "max": WAIT_MAX_MS,
                "hint": "to wait longer, wait again when this one returns",
            }),
        ));
    }
    Ok(Duration::from_millis(timeout_ms))
}

fn parse_state(s: &str) -> Result<State, RpcError> {
    serde_json::from_value(Value::String(s.to_string())).map_err(|_| {
        RpcError::invalid_params(&format!(
            "unknown state {s:?}: expected idle, working, done, blocked or error"
        ))
    })
}

fn count(summary: &StatusSummary, state: State) -> u16 {
    let c = &summary.counts;
    match state {
        State::Idle => c.idle,
        State::Working => c.working,
        State::Done => c.done,
        State::Blocked => c.blocked,
        State::Error => c.error,
    }
}

/// Outcome, or `None` to keep waiting. Off comes from the terminal itself:
/// the graph's flag is only set once the first publication lands, and a pane
/// that has not published yet is not a disabled one.
///
/// `snap` is taken before `hit` is read from the terminal, so a final
/// report and exit cannot pair a stale record with a newer exit. `hit` is
/// an id wait's record and the summary read with it, under one lock.
fn decide(
    snap: &shux_core::graph::SessionGraphSnapshot,
    terminal_enabled: Option<bool>,
    hit: Option<(RecordView, Option<StatusSummary>)>,
    pane_id: PaneId,
    wait: &WaitParams,
) -> Option<Value> {
    let Some(pane) = snap.panes.get(&pane_id) else {
        return Some(json!({"outcome": "pane_gone", "pane_id": pane_id.to_string()}));
    };
    let matched = if wait.id.is_some() {
        hit.and_then(|(record, summary)| {
            let (state, stamp) = wait.reported_match(&record)?;
            Some(json!({
                "outcome": "matched",
                "pane_id": pane_id.to_string(),
                "summary": summary,
                "record": record,
                "reported": {"state": state, "generation": stamp},
            }))
        })
    } else {
        pane.program_status.as_ref().filter(|s| wait.matches(s)).map(|summary| {
            json!({"outcome": "matched", "pane_id": pane_id.to_string(), "summary": summary})
        })
    };
    // An exited pane's last status was committed with its exit; that is final.
    if let Some(code) = pane.exit_status {
        return Some(matched.unwrap_or_else(|| {
            let mut gone =
                json!({"outcome": "pane_gone", "pane_id": pane_id.to_string(), "exit_status": code});
            if let Some(signal) = pane.exit_signal {
                gone["exit_signal"] = signal.into();
            }
            gone
        }));
    }
    if terminal_enabled == Some(false) {
        return Some(json!({"outcome": "disabled", "pane_id": pane_id.to_string()}));
    }
    matched
}

async fn wait_status(
    graph: &GraphHandle,
    io: &Mutex<PaneIoState>,
    bus: &EventBus,
    pane_id: PaneId,
    wait: &WaitParams,
) -> Result<Value, RpcError> {
    // Subscribe before the first read, so no change can fall between them.
    let mut events = bus.subscribe_filtered(vec![
        "pane.status_changed".to_string(),
        "pane.exited".to_string(),
    ]);
    let deadline = tokio::time::Instant::now() + wait.timeout;
    loop {
        let snap = graph.snapshot();
        let (terminal_enabled, hit) = {
            let state = io.lock().await;
            let vt = state.vts.get(&pane_id);
            let hit = wait.id.as_ref().and_then(|id| {
                let vt = vt?;
                let record = vt
                    .program_status_records()?
                    .records
                    .into_iter()
                    .find(|r| r.id.as_ref() == Some(id))?;
                Some((record, vt.program_status_publication().summary))
            });
            (vt.map(|vt| vt.program_status_enabled()), hit)
        };
        if let Some(outcome) = decide(&snap, terminal_enabled, hit, pane_id, wait) {
            return Ok(outcome);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(json!({"outcome": "timeout", "pane_id": pane_id.to_string()}));
        }
        // Wait for something about this pane, a gap, or the re-read instant,
        // then re-read. The instant is fixed per pass: other panes' events
        // must not push it out.
        let wake = (tokio::time::Instant::now() + WAIT_REPOLL).min(deadline);
        loop {
            match tokio::time::timeout_at(wake, events.recv()).await {
                Err(_) => break,
                Ok(None) => return Err(RpcError::internal("event bus closed")),
                Ok(Some(SubscriptionEvent::Lagged(_))) => break,
                Ok(Some(SubscriptionEvent::Event(e))) => match e.data {
                    EventData::PaneStatusChanged { pane_id: p, .. }
                    | EventData::PaneExited { pane_id: p, .. }
                        if p == pane_id =>
                    {
                        break;
                    }
                    // A stream of other panes' events must not outlast `wake`.
                    _ if tokio::time::Instant::now() >= wake => break,
                    _ => {}
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(v: Value) -> Result<WaitParams, RpcError> {
        WaitParams::parse(&v)
    }

    #[test]
    fn wait_params_need_a_known_state() {
        assert!(params(json!({})).is_err());
        assert!(params(json!({"state": []})).is_err());
        assert!(params(json!({"state": "sleeping"})).is_err());
        assert!(params(json!({"state": ["done", 3]})).is_err());
        assert!(params(json!({"state": "done", "match": "most"})).is_err());
        assert!(
            params(json!({"state": "done", "match": 5})).is_err(),
            "non-string match read as top"
        );
        assert!(params(json!({"state": "done", "match": ["any"]})).is_err());
        assert!(params(json!({"state": "done", "timeout_ms": -1})).is_err());
        assert!(params(json!({"state": "done", "timeout_ms": WAIT_MAX_MS + 1})).is_err());
        let p = params(json!({"state": ["blocked", "error"], "match": "any", "timeout_ms": 5}))
            .unwrap();
        assert_eq!(p.states, [State::Blocked, State::Error]);
        assert_eq!(p.matching, Match::Any);
        assert_eq!(p.timeout, Duration::from_millis(5));
    }

    #[test]
    fn an_id_wait_names_one_record_and_bounds_it() {
        assert!(
            params(json!({"state": "done", "id": ""})).is_err(),
            "empty id"
        );
        assert!(
            params(json!({"state": "done", "id": 3})).is_err(),
            "non-string id"
        );
        assert!(
            params(json!({"state": "done", "after": 5})).is_err(),
            "after without id"
        );
        assert!(
            params(json!({"state": "done", "id": "job", "match": "top"})).is_err(),
            "an explicit match beside id"
        );
        assert!(params(json!({"state": "done", "id": "job", "after": -1})).is_err());
        let p = params(json!({"state": ["done", "error"], "id": "job", "after": 0})).unwrap();
        // `reported_in` is in `State::ALL` order: idle, working, done, blocked, error.
        let record = |state, reported_in| RecordView {
            id: RecordId::parse("job"),
            state,
            kind: None,
            progress: None,
            app: None,
            title: None,
            msg: None,
            reported_generation: 0,
            reported_in,
            entered: 0,
        };
        let floor5 = WaitParams {
            after: Some(5),
            ..p
        };
        assert_eq!(
            floor5.reported_match(&record(State::Done, [0, 0, 5, 0, 0])),
            None,
            "a report at the floor"
        );
        assert_eq!(
            floor5.reported_match(&record(State::Working, [0, 7, 6, 0, 0])),
            Some((State::Done, 6)),
            "a done the record has since left was lost"
        );
        assert_eq!(
            floor5.reported_match(&record(State::Error, [0, 0, 6, 0, 8])),
            Some((State::Error, 8)),
            "the newest waited report wins"
        );
        assert_eq!(
            floor5.reported_match(&record(State::Working, [0, 9, 0, 0, 0])),
            None
        );
        assert!(
            params(json!({"state": "done", "id": "job", "after": u64::MAX})).is_err(),
            "a floor no stamp can pass"
        );
    }

    #[test]
    fn top_matches_the_most_urgent_record_and_any_matches_counts() {
        let mut summary = StatusSummary {
            state: State::Blocked,
            kind: None,
            progress: None,
            app: None,
            id: None,
            counts: Default::default(),
        };
        summary.counts.blocked = 1;
        summary.counts.working = 2;
        let top = params(json!({"state": "working"})).unwrap();
        let any = params(json!({"state": "working", "match": "any"})).unwrap();
        assert!(!top.matches(&summary));
        assert!(any.matches(&summary));
        assert!(
            params(json!({"state": "blocked"}))
                .unwrap()
                .matches(&summary)
        );
    }
}
