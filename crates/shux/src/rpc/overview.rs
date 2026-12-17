//! `daemon.overview`: everything this daemon runs, in one read.

use std::sync::Arc;

use serde_json::Value;
use shux_rpc::{Policy, RpcError, Sensitivity};
use tokio::sync::Mutex;

use crate::overview::{
    Agent, Client, Exited, LastCommand, Link, Overview, Pane, Session, Shares, Window,
};
use crate::pane_io::PaneIoState;
use crate::proc_usage::Sampler;

/// What is read of a pane under the io lock: its process groups are looked
/// at afterwards.
struct Held {
    leader: Option<i32>,
    foreground: Option<i32>,
}

fn ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn state_word(s: shux_program_status::State) -> &'static str {
    use shux_program_status::State;
    match s {
        State::Idle => "idle",
        State::Working => "working",
        State::Blocked => "blocked",
        State::Done => "done",
        State::Error => "error",
    }
}

pub(crate) fn register_overview_methods(
    builder: shux_rpc::RouterBuilder,
    graph: shux_core::graph::GraphHandle,
    io: Arc<Mutex<PaneIoState>>,
    share: crate::share::Gateway,
) -> shux_rpc::RouterBuilder {
    let sampler = Arc::new(std::sync::Mutex::new(Sampler::default()));
    let started_at = crate::attention::now_ms();
    builder.register_with_policy(
        "daemon.overview",
        Policy::fixed(Sensitivity::ContentRead),
        move |_params: Option<Value>| {
            let (graph, io, share, sampler) =
                (graph.clone(), io.clone(), share.clone(), sampler.clone());
            async move {
                let (mut overview, held) = read(&graph, &io, &share, started_at).await;
                tokio::task::spawn_blocking(move || {
                    finish(&mut overview, &held, &sampler);
                    overview
                })
                .await
                .map_err(|e| RpcError::internal(&format!("reading processes: {e}")))
                .and_then(|o| {
                    serde_json::to_value(o).map_err(|e| RpcError::internal(&e.to_string()))
                })
            }
        },
    )
}

/// Everything but the processes, from one graph snapshot and one io hold.
async fn read(
    graph: &shux_core::graph::GraphHandle,
    io: &Mutex<PaneIoState>,
    share: &crate::share::Gateway,
    started_at: u64,
) -> (Overview, Vec<Held>) {
    let snap = graph.snapshot();
    let state = io.lock().await;
    let guests = state.clients.guests();
    let clients = state.clients.list();
    let recorded = state.recordings.recorded_panes();
    let now_ns = shux_vt::monotonic_now_ns();
    let mut held = Vec::new();
    let mut sessions: Vec<&shux_core::model::Session> =
        snap.sessions.values().filter(|s| !s.scratch).collect();
    sessions.sort_by_key(|s| s.created_seq);
    let sessions = sessions
        .into_iter()
        .map(|s| Session {
            id: s.id.to_string(),
            name: s.name.clone(),
            version: s.version,
            created_at_ms: ms(s.created_at),
            clients: clients
                .iter()
                .filter(|c| c.session_id == s.id)
                .map(|c| Client {
                    id: c.id.0.to_string(),
                    cols: c.cols,
                    rows: c.rows,
                    read_only: !c.votes,
                    share: guests.contains(&c.id),
                    attached_at_ms: ms(c.attached_at),
                })
                .collect(),
            windows: s
                .windows
                .iter()
                .enumerate()
                .filter_map(|(wi, wid)| {
                    let w = snap.windows.get(wid)?;
                    let ids = w
                        .layout
                        .zoom
                        .as_ref()
                        .map_or(&w.layout.tree, |z| &z.saved_layout)
                        .pane_ids();
                    let panes = ids
                        .iter()
                        .enumerate()
                        .filter_map(|(pi, pid)| {
                            let p = snap.panes.get(pid)?;
                            let vt = state.vts.get(pid);
                            let front = state.sync_gates.get(pid).and_then(|g| g.foreground());
                            held.push(Held {
                                leader: state
                                    .pty_pids
                                    .get(pid)
                                    .and_then(|&l| i32::try_from(l).ok()),
                                foreground: front.filter(|f| !f.leader).map(|f| f.group),
                            });
                            let exited = p.exit_status.is_some() || p.exit_signal.is_some();
                            let agent =
                                vt.and_then(|vt| vt.program_status_records()).and_then(|r| {
                                    let lead = r.records.iter().min_by_key(|r| urgency(r.state))?;
                                    Some(Agent {
                                        app: r.records.iter().find_map(|r| r.app.clone()),
                                        state: state_word(lead.state).to_owned(),
                                    })
                                });
                            Some(Pane {
                                id: pid.to_string(),
                                version: p.version,
                                index: pi + 1,
                                active: w.active_pane == *pid,
                                cols: vt.map_or(0, |v| v.grid().cols() as u16),
                                rows: vt.map_or(0, |v| v.grid().rows() as u16),
                                program: p.command.join(" "),
                                foreground: None,
                                cwd: p.cwd.display().to_string(),
                                running: !exited && vt.is_some_and(|v| v.command_running()),
                                quiet_ms: vt.map_or(0, |v| {
                                    now_ns.saturating_sub(v.last_mutation_ns()) / 1_000_000
                                }),
                                last_command: vt.and_then(|v| {
                                    let c = v.last_command()?;
                                    Some(LastCommand {
                                        text: v.command_text(c.started).map(str::to_owned),
                                        exit_code: c.exit_code,
                                    })
                                }),
                                exited: exited.then_some(Exited {
                                    code: p.exit_status,
                                    signal: p.exit_signal,
                                }),
                                agent,
                                resumes: state
                                    .resume
                                    .get(pid)
                                    .and_then(|r| r.record())
                                    .and_then(|r| r.reported.first())
                                    .map(|a| a.rsplit('/').next().unwrap_or(a).to_owned()),
                                recording: recorded.contains(pid),
                                cpu_pct: None,
                                rss_bytes: 0,
                            })
                        })
                        .collect();
                    Some(Window {
                        id: wid.to_string(),
                        version: w.version,
                        index: wi + 1,
                        name: w.title.clone(),
                        active: s.active_window == *wid,
                        panes,
                    })
                })
                .collect(),
        })
        .collect();
    let restores = state.persist.status().state != "disabled";
    drop(state);
    let links = share
        .list()
        .into_iter()
        .map(|g| Link {
            session_id: g.session.to_string(),
            expires_in_ms: g.expires.remaining_ms(crate::share::grants::Now::current()),
            viewers: g.viewers.iter().filter(|v| v.connected).count(),
        })
        .collect();
    let overview = Overview {
        instance: crate::registry::instance().to_owned(),
        label: crate::registry::own_label(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
        started_at_ms: started_at,
        now_ms: crate::attention::now_ms(),
        restores,
        shares: Shares {
            tunnel: share.tunnel_state().to_owned(),
            links,
        },
        sessions,
    };
    (overview, held)
}

/// Lower is more urgent.
fn urgency(s: shux_program_status::State) -> u8 {
    use shux_program_status::State;
    match s {
        State::Blocked => 0,
        State::Error => 1,
        State::Working => 2,
        State::Done => 3,
        State::Idle => 4,
    }
}

/// Each pane's foreground job and what its processes use.
fn finish(overview: &mut Overview, held: &[Held], sampler: &std::sync::Mutex<Sampler>) {
    let groups: Vec<Vec<i32>> = held
        .iter()
        .map(|h| h.leader.into_iter().chain(h.foreground).collect())
        .collect();
    let loads = sampler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .sample(&groups);
    let panes = overview
        .sessions
        .iter_mut()
        .flat_map(|s| s.windows.iter_mut())
        .flat_map(|w| w.panes.iter_mut());
    for ((pane, h), load) in panes.zip(held).zip(loads) {
        pane.cpu_pct = load.cpu_pct.map(|p| (p * 10.0).round() / 10.0);
        pane.rss_bytes = load.rss_bytes;
        if let Some(group) = h.foreground {
            pane.foreground = crate::procinfo::argv(group as u32).map(|argv| {
                argv.iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        }
    }
}
