//! `daemon.overview`: everything this daemon runs, in one read.

use std::sync::Arc;

use serde_json::Value;
use shux_rpc::{Policy, RpcError, Sensitivity};
use tokio::sync::Mutex;

use crate::overview::{
    Agent, Client, Exited, LastCommand, Link, Overview, Pane, Session, Shares, Window, is_shell,
};
use crate::pane_io::PaneIoState;
use crate::proc_usage::Sampler;

/// What is read of a pane under the io lock: its process groups are looked
/// at afterwards.
struct Held {
    leader: Option<i32>,
    /// The terminal said which group holds it.
    asked: bool,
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
    // Scratch sessions last: `held` is in the order `finish` walks.
    let mut sessions: Vec<&shux_core::model::Session> = snap.sessions.values().collect();
    sessions.sort_by_key(|s| (s.scratch, s.created_seq));
    let (scratch, sessions): (Vec<Session>, Vec<Session>) = sessions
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
                                asked: front.is_some(),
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
                                foreground_job: None,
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
            scratch: s.scratch,
        })
        .partition(|s| s.scratch);
    let restores = state.persist.status().state == "ok";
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
        scratch,
        legacy: None,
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
        .chain(overview.scratch.iter_mut())
        .flat_map(|s| s.windows.iter_mut())
        .flat_map(|w| w.panes.iter_mut());
    // The process table, read once and only if a pane needs it.
    let table = std::cell::OnceCell::new();
    for ((pane, h), load) in panes.zip(held).zip(loads) {
        pane.cpu_pct = load.cpu_pct.map(|p| (p * 10.0).round() / 10.0);
        pane.rss_bytes = load.rss_bytes;
        if pane.exited.is_some() {
            continue;
        }
        // An `exec` replaces the shell: what the pane runs is what it runs now.
        let program = h.leader.and_then(command_line);
        if let Some(now) = &program
            && !(is_shell(now) && is_shell(&pane.program))
        {
            pane.program.clone_from(now);
        }
        // Without job control a command runs in the shell's own group.
        let own_job = match (h.asked, h.foreground, h.leader) {
            (true, None, Some(leader)) => {
                let mut members = table
                    .get_or_init(crate::proc_usage::Members::read)
                    .of(leader);
                members.retain(|&m| m != leader);
                members.sort_unstable();
                members.into_iter().find_map(command_line)
            }
            _ => None,
        };
        if let Some(group) = h.foreground {
            pane.foreground = command_line(group).or_else(|| {
                let mut members = table
                    .get_or_init(crate::proc_usage::Members::read)
                    .of(group);
                members.sort_unstable();
                members.into_iter().find_map(command_line)
            });
        } else if own_job.is_some() {
            pane.foreground = own_job;
            pane.foreground_job = Some(true);
            continue;
        }
        pane.foreground_job = match (h.asked, h.foreground, &program) {
            (true, Some(_), _) => Some(true),
            (true, None, Some(_)) => Some(false),
            _ => None,
        };
    }
}

/// `pid`'s command line, when it can be read.
fn command_line(pid: i32) -> Option<String> {
    let argv = crate::procinfo::argv(u32::try_from(pid).ok()?)?;
    Some(
        argv.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    /// A child killed and reaped however the test ends.
    struct Child(std::process::Child);

    impl Child {
        /// `argv` in process group `group` (0: its own), its stdin a pipe
        /// held open, so a shell waits on it.
        fn spawn(argv: &[&str], group: i32) -> Self {
            let child = std::process::Command::new(argv[0])
                .args(&argv[1..])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .process_group(group)
                .spawn()
                .expect("spawn a child");
            let child = Self(child);
            let expected = argv.join(" ");
            shux_testkit::wait_until("the child to exec the requested command", || {
                command_line(child.pid()).as_deref() == Some(expected.as_str())
            });
            child
        }

        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn finished(program: &str, held: Held) -> Pane {
        let pane = serde_json::json!({ "id": "p", "version": 1,
            "index": 1, "active": true, "cols": 80, "rows": 24,
            "program": program, "foreground": null, "cwd": "/",
            "running": false, "quiet_ms": 0, "last_command": null,
            "exited": null, "agent": null, "resumes": null,
            "recording": false, "cpu_pct": null, "rss_bytes": 0 });
        let window = serde_json::json!({ "id": "w", "version": 1, "index": 1,
            "name": "w", "active": true, "panes": [pane] });
        let mut ov: Overview = serde_json::from_value(serde_json::json!({
            "instance": "i", "label": "l", "version": "0", "pid": 1,
            "started_at_ms": 0, "now_ms": 0, "restores": false,
            "shares": { "tunnel": "off", "links": [] },
            "sessions": [{ "id": "s", "version": 1, "name": "s", "created_at_ms": 0,
                "clients": [], "windows": [window] }]
        }))
        .expect("an overview");
        finish(&mut ov, &[held], &std::sync::Mutex::default());
        ov.sessions.remove(0).windows.remove(0).panes.remove(0)
    }

    #[test]
    fn a_shell_that_execd_a_program_runs_it() {
        let now = Child::spawn(&["sleep", "600"], 0);
        let pane = finished(
            "bash --norc -i",
            Held {
                leader: Some(now.pid()),
                asked: true,
                foreground: None,
            },
        );
        assert!(pane.runs_command(), "{pane:?}");
        assert_eq!(pane.program, "sleep 600");
    }

    /// A pipeline whose first process has exited still holds the terminal.
    #[test]
    fn a_job_whose_leader_has_gone_still_runs() {
        let shell = Child::spawn(&["/bin/bash", "--noprofile", "--norc"], 0);
        let lead = Child::spawn(&["sleep", "601"], 0);
        let group = lead.pid();
        let _member = Child::spawn(&["sleep", "602"], group);
        drop(lead);
        let pane = finished(
            "",
            Held {
                leader: Some(shell.pid()),
                asked: true,
                foreground: Some(group),
            },
        );
        assert!(pane.runs_command(), "{pane:?}");
        assert_eq!(pane.foreground.as_deref(), Some("sleep 602"));
        assert_eq!(pane.foreground_job, Some(true));
    }

    /// Without job control (`set +m`) a command runs in the shell's own
    /// group: the shell holding the terminal is then not proof of idle.
    #[test]
    fn a_command_in_the_shells_own_group_is_running() {
        let shell = Child::spawn(&["/bin/bash", "--noprofile", "--norc"], 0);
        let _job = Child::spawn(&["sleep", "603"], shell.pid());
        let pane = finished(
            "",
            Held {
                leader: Some(shell.pid()),
                asked: true,
                foreground: None,
            },
        );
        assert_eq!(pane.foreground_job, Some(true), "{pane:?}");
        assert_eq!(pane.foreground.as_deref(), Some("sleep 603"));
    }

    /// A terminal that cannot be asked leaves the pane unknown, never idle.
    #[test]
    fn a_terminal_that_cannot_be_asked_is_unknown() {
        let shell = Child::spawn(&["/bin/bash", "--noprofile", "--norc"], 0);
        let pane = finished(
            "",
            Held {
                leader: Some(shell.pid()),
                asked: false,
                foreground: None,
            },
        );
        assert_eq!(pane.foreground_job, None);
        let pane = finished(
            "",
            Held {
                leader: Some(shell.pid()),
                asked: true,
                foreground: None,
            },
        );
        assert_eq!(pane.foreground_job, Some(false), "{pane:?}");
    }
}
