//! Which panes of this daemon need a person: the rows `attention.list`
//! returns, kept current from the bus.
//!
//! A row belongs to an episode: the stretch from the moment its pane entered
//! that condition until it left it. Age, queue order and dismissal are per
//! episode, so a repeated report neither resets a row's age nor revives a
//! dismissed one, and the next episode of the same kind shows again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::Serialize;
use shux_core::model::{PaneId, SessionId};
use shux_program_status::State;
use tokio::sync::{Mutex, Notify};

use crate::pane_io::PaneIoState;
use crate::registry::Counts;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Need,
    Fail,
    Done,
}

impl Group {
    fn as_str(self) -> &'static str {
        match self {
            Group::Need => "need",
            Group::Fail => "fail",
            Group::Done => "done",
        }
    }
}

/// Where a pane sits, for a row's location column and its jump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Place {
    pub pane_id: String,
    pub window_id: String,
    pub session_id: String,
    pub session: String,
    pub window: String,
    pub window_index: usize,
    pub pane_index: usize,
    pub panes_in_window: usize,
    /// The pane's program, as started.
    pub program: Option<String>,
}

/// What a row says: `kind` is the blocked record's kind for `need`, and
/// `command`, `agent` or `program` for `fail`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Detail {
    pub kind: Option<String>,
    pub app: Option<String>,
    /// Program-authored words, display text only.
    pub text: Option<String>,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    pub key: String,
    pub group: Group,
    #[serde(flatten)]
    pub detail: Detail,
    #[serde(flatten)]
    pub place: Place,
    /// When the episode began, Unix milliseconds.
    pub since: u64,
}

/// One pane in one condition now.
#[derive(Debug, Clone)]
pub(crate) struct Condition {
    pub pane: PaneId,
    pub incarnation: u64,
    pub group: Group,
    /// What makes it the same episode while present: a failed command's
    /// start stamp, or a constant for a state that lasts.
    pub fingerprint: u64,
    /// A writable client is looking at the pane.
    pub focused: bool,
    pub detail: Detail,
    pub place: Place,
}

#[derive(Debug, Clone, Copy)]
struct Episode {
    id: u64,
    since: u64,
    fingerprint: u64,
    incarnation: u64,
    seen: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Board {
    episodes: HashMap<(PaneId, Group), Episode>,
    dismissed: HashSet<String>,
    /// Every current episode's key, shown or not.
    current: HashSet<String>,
    rows: Vec<Row>,
    next_episode: u64,
}

impl Board {
    /// Take the conditions as they stand at `now`; true when the rows changed.
    pub(crate) fn apply(&mut self, conditions: Vec<Condition>, now: u64) -> bool {
        let mut present = HashSet::new();
        let mut rows = Vec::new();
        let mut current = HashSet::new();
        for c in conditions {
            present.insert((c.pane, c.group));
            let ep = self.episodes.entry((c.pane, c.group)).or_insert(Episode {
                id: 0,
                since: now,
                fingerprint: c.fingerprint,
                incarnation: c.incarnation,
                seen: false,
            });
            if ep.id == 0 || ep.fingerprint != c.fingerprint || ep.incarnation != c.incarnation {
                self.next_episode += 1;
                *ep = Episode {
                    id: self.next_episode,
                    since: now,
                    fingerprint: c.fingerprint,
                    incarnation: c.incarnation,
                    seen: false,
                };
            }
            // A finish seen once stays seen for the episode.
            ep.seen |= c.group == Group::Done && c.focused;
            let key = format!(
                "{}:{}:{}:{}",
                c.pane,
                c.incarnation,
                c.group.as_str(),
                ep.id
            );
            current.insert(key.clone());
            if ep.seen || self.dismissed.contains(&key) {
                continue;
            }
            rows.push(Row {
                key,
                group: c.group,
                detail: c.detail,
                place: c.place,
                since: ep.since,
            });
        }
        self.episodes.retain(|k, _| present.contains(k));
        self.dismissed.retain(|k| current.contains(k));
        self.current = current;
        rows.sort_by(|a, b| {
            let queue = match a.group {
                // The longest waiting first.
                Group::Need => a.since.cmp(&b.since),
                Group::Fail | Group::Done => b.since.cmp(&a.since),
            };
            a.group
                .cmp(&b.group)
                .then(queue)
                .then_with(|| a.place.session.cmp(&b.place.session))
                .then(a.place.window_index.cmp(&b.place.window_index))
                .then(a.place.pane_index.cmp(&b.place.pane_index))
        });
        let changed = rows != self.rows;
        self.rows = rows;
        changed
    }

    pub(crate) fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub(crate) fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for r in &self.rows {
            match r.group {
                Group::Need => c.need += 1,
                Group::Fail => c.fail += 1,
                Group::Done => c.done += 1,
            }
        }
        c
    }

    /// Hide the episode `key` names; false when no current episode has it.
    pub(crate) fn dismiss(&mut self, key: &str) -> bool {
        self.current.contains(key) && self.dismissed.insert(key.to_owned())
    }

    /// Lift a dismissal; an episode that has ended has none to lift.
    pub(crate) fn restore(&mut self, key: &str) -> bool {
        self.dismissed.remove(key)
    }
}

/// An exit code that says a command failed: present, not 0, not Ctrl-C.
fn failed(code: Option<i32>) -> bool {
    matches!(code, Some(c) if c != 0 && c != 130)
}

/// Every pane's conditions now. One io hold, so a pane's records, commands
/// and incarnation describe the same instant.
pub(crate) fn conditions(
    snap: &shux_core::graph::SessionGraphSnapshot,
    io: &PaneIoState,
) -> Vec<Condition> {
    let guests = io.clients.guests();
    let watched: HashSet<SessionId> = io
        .clients
        .list()
        .into_iter()
        .filter(|c| c.votes && !guests.contains(&c.id))
        .map(|c| c.session_id)
        .collect();
    let mut out = Vec::new();
    for (sid, session) in &snap.sessions {
        if session.scratch {
            continue;
        }
        for (wi, wid) in session.windows.iter().enumerate() {
            let Some(window) = snap.windows.get(wid) else {
                continue;
            };
            let panes = window
                .layout
                .zoom
                .as_ref()
                .map_or(&window.layout.tree, |z| &z.saved_layout)
                .pane_ids();
            for (pi, pid) in panes.iter().enumerate() {
                let Some(pane) = snap.panes.get(pid) else {
                    continue;
                };
                let place = Place {
                    pane_id: pid.to_string(),
                    window_id: wid.to_string(),
                    session_id: sid.to_string(),
                    session: session.name.clone(),
                    window: window.title.clone(),
                    window_index: wi + 1,
                    pane_index: pi + 1,
                    panes_in_window: panes.len(),
                    program: pane.command.first().cloned(),
                };
                let focused = watched.contains(sid)
                    && session.active_window == *wid
                    && window.active_pane == *pid;
                let incarnation = io.incarnations.get(pid).copied().unwrap_or(0);
                pane_conditions(*pid, pane, io, incarnation, focused, place, &mut out);
            }
        }
    }
    out
}

fn pane_conditions(
    pid: PaneId,
    pane: &shux_core::model::Pane,
    io: &PaneIoState,
    incarnation: u64,
    focused: bool,
    place: Place,
    out: &mut Vec<Condition>,
) {
    let vt = io.vts.get(&pid);
    let records = vt
        .and_then(|vt| vt.program_status_records())
        .map(|r| r.records)
        .unwrap_or_default();
    let first = |state: State| records.iter().find(|r| r.state == state);
    let words = |r: &shux_program_status::RecordView| r.msg.clone().or_else(|| r.title.clone());
    let mut push = |group, fingerprint, detail| {
        out.push(Condition {
            pane: pid,
            incarnation,
            group,
            fingerprint,
            focused,
            detail,
            place: place.clone(),
        })
    };
    let exited = pane.exit_status.is_some();
    if let Some(r) = first(State::Blocked).filter(|_| !exited) {
        push(
            Group::Need,
            0,
            Detail {
                kind: r.kind.map(|k| k.as_str().to_owned()),
                app: r.app.clone(),
                text: words(r),
                ..Detail::default()
            },
        );
    }
    let program_failed = exited && (pane.exit_status != Some(0) || pane.exit_signal.is_some());
    let fail = if program_failed {
        Some((
            2 << 60,
            Detail {
                kind: Some("program".into()),
                app: first(State::Error).and_then(|r| r.app.clone()),
                command: Some(pane.command.join(" ")),
                exit_code: pane.exit_status,
                signal: pane.exit_signal,
                ..Detail::default()
            },
        ))
    } else if let Some(r) = first(State::Error).filter(|_| !exited) {
        Some((
            1 << 60,
            Detail {
                kind: Some("agent".into()),
                app: r.app.clone(),
                text: words(r),
                ..Detail::default()
            },
        ))
    } else {
        vt.filter(|_| !exited)
            .and_then(last_command)
            .filter(|(c, _)| failed(c.exit_code))
            .map(|(c, command)| {
                (
                    c.started,
                    Detail {
                        kind: Some("command".into()),
                        command,
                        exit_code: c.exit_code,
                        ..Detail::default()
                    },
                )
            })
    };
    let failing = fail.is_some();
    if let Some((fingerprint, detail)) = fail {
        push(Group::Fail, fingerprint, detail);
    }
    let needs = first(State::Blocked).is_some() && !exited;
    if let Some(r) = first(State::Done).filter(|_| !needs && !failing) {
        push(
            Group::Done,
            0,
            Detail {
                app: r.app.clone(),
                text: words(r),
                ..Detail::default()
            },
        );
    }
}

/// The last command that ended in the terminal, with its text.
fn last_command(vt: &shux_vt::VirtualTerminal) -> Option<(shux_vt::CommandRecord, Option<String>)> {
    let mut floor = 0;
    let mut last = None;
    while let shux_vt::CommandLookup::Found(c) = vt.command_after(floor) {
        floor = c.started;
        last = Some(c);
    }
    last.map(|c| (c, vt.command_text(c.started).map(str::to_owned)))
}

/// The daemon's attention board, shared by its task and its RPCs.
#[derive(Clone)]
pub struct Attention {
    board: Arc<std::sync::Mutex<Board>>,
    wake: Arc<Notify>,
}

impl Attention {
    fn board(&self) -> std::sync::MutexGuard<'_, Board> {
        self.board.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn snapshot(&self) -> (Vec<Row>, Counts) {
        let b = self.board();
        (b.rows().to_vec(), b.counts())
    }

    pub(crate) fn dismiss(&self, key: &str) -> bool {
        let done = self.board().dismiss(key);
        self.wake.notify_one();
        done
    }

    pub(crate) fn restore(&self, key: &str) -> bool {
        let done = self.board().restore(key);
        self.wake.notify_one();
        done
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Bus events that can change a row: never `pane.output`, which is a stream.
const TRIGGERS: &[&str] = &[
    "pane.created",
    "pane.focused",
    "pane.exited",
    "pane.respawned",
    "pane.status_changed",
    "pane.command_ended",
    "window.",
    "session.",
    "client.connected",
    "client.disconnected",
];

/// Start the task that keeps the board current: it recomputes on every
/// event that can change a row, and on a dismiss or restore.
pub fn spawn(
    graph: shux_core::graph::GraphHandle,
    io: Arc<Mutex<PaneIoState>>,
    bus: shux_core::bus::EventBus,
    cancel: tokio_util::sync::CancellationToken,
) -> Attention {
    let attention = Attention {
        board: Arc::default(),
        wake: Arc::new(Notify::new()),
    };
    let task = attention.clone();
    let mut sub = bus.subscribe_filtered(TRIGGERS.iter().map(|s| (*s).to_owned()).collect());
    tokio::spawn(async move {
        loop {
            let conditions = {
                let state = io.lock().await;
                conditions(&graph.snapshot(), &state)
            };
            let (changed, counts) = {
                let mut board = task.board();
                (board.apply(conditions, now_ms()), board.counts())
            };
            if changed {
                bus.publish(shux_core::event::EventData::AttentionChanged {
                    need: counts.need,
                    fail: counts.fail,
                    done: counts.done,
                });
                tokio::task::spawn_blocking(move || crate::registry::set_counts(counts));
            }
            tokio::select! {
                () = cancel.cancelled() => break,
                () = task.wake.notified() => {}
                ev = sub.recv() => if ev.is_none() { break },
            }
        }
    });
    attention
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cond(pane: PaneId, group: Group, fingerprint: u64, focused: bool) -> Condition {
        Condition {
            pane,
            incarnation: 1,
            group,
            fingerprint,
            focused,
            detail: Detail::default(),
            place: Place {
                pane_id: pane.to_string(),
                window_id: String::new(),
                session_id: String::new(),
                session: "s".into(),
                window: "w".into(),
                window_index: 1,
                pane_index: 1,
                panes_in_window: 1,
                program: None,
            },
        }
    }

    fn keys(b: &Board) -> Vec<String> {
        b.rows().iter().map(|r| r.key.clone()).collect()
    }

    #[test]
    fn a_lasting_condition_keeps_its_age_and_a_dismissal_lasts_one_episode() {
        let p = PaneId::new();
        let mut b = Board::default();
        assert!(b.apply(vec![cond(p, Group::Need, 0, false)], 10));
        let first = keys(&b);
        // Reported again later: the same episode, the same age.
        b.apply(vec![cond(p, Group::Need, 0, false)], 50);
        assert_eq!((keys(&b), b.rows()[0].since), (first.clone(), 10));

        assert!(b.dismiss(&first[0]));
        b.apply(vec![cond(p, Group::Need, 0, false)], 60);
        assert!(b.rows().is_empty(), "a dismissed episode came back");
        assert_eq!(b.counts(), Counts::default());

        // It ends, then the pane blocks again: a new episode shows.
        b.apply(vec![], 70);
        b.apply(vec![cond(p, Group::Need, 0, false)], 80);
        assert_eq!(b.rows().len(), 1);
        assert_ne!(keys(&b), first);
        assert!(!b.restore(&first[0]), "an ended episode was restored");
        assert!(!b.dismiss(&first[0]), "an ended episode was dismissed");
    }

    #[test]
    fn a_new_failed_command_is_a_new_episode() {
        let p = PaneId::new();
        let mut b = Board::default();
        b.apply(vec![cond(p, Group::Fail, 7, false)], 10);
        let first = keys(&b);
        assert!(b.dismiss(&first[0]));
        b.apply(vec![cond(p, Group::Fail, 7, false)], 20);
        assert!(b.rows().is_empty());
        b.apply(vec![cond(p, Group::Fail, 9, false)], 30);
        assert_eq!(b.rows().len(), 1, "the next failure stayed hidden");
        assert_eq!(b.rows()[0].since, 30);
    }

    #[test]
    fn a_finish_seen_once_stays_seen() {
        let (p, q) = (PaneId::new(), PaneId::new());
        let mut b = Board::default();
        b.apply(
            vec![
                cond(p, Group::Done, 0, false),
                cond(q, Group::Done, 0, true),
            ],
            10,
        );
        assert_eq!(
            b.rows().len(),
            1,
            "a finish under the user's eyes was listed"
        );
        b.apply(
            vec![
                cond(p, Group::Done, 0, true),
                cond(q, Group::Done, 0, false),
            ],
            20,
        );
        assert!(b.rows().is_empty());
        b.apply(
            vec![
                cond(p, Group::Done, 0, false),
                cond(q, Group::Done, 0, false),
            ],
            30,
        );
        assert!(
            b.rows().is_empty(),
            "looking away brought a seen finish back"
        );
    }

    #[test]
    fn rows_queue_the_longest_waiting_first_and_the_newest_failure_first() {
        let (a, b_, c, d) = (PaneId::new(), PaneId::new(), PaneId::new(), PaneId::new());
        let mut b = Board::default();
        b.apply(
            vec![
                cond(a, Group::Need, 0, false),
                cond(c, Group::Fail, 1, false),
            ],
            10,
        );
        b.apply(
            vec![
                cond(a, Group::Need, 0, false),
                cond(b_, Group::Need, 0, false),
                cond(c, Group::Fail, 1, false),
                cond(d, Group::Fail, 2, false),
            ],
            20,
        );
        let order: Vec<_> = b.rows().iter().map(|r| (r.group, r.since)).collect();
        assert_eq!(
            order,
            [
                (Group::Need, 10),
                (Group::Need, 20),
                (Group::Fail, 20),
                (Group::Fail, 10)
            ]
        );
    }

    #[test]
    fn only_a_present_nonzero_code_other_than_ctrl_c_is_a_failure() {
        assert!(failed(Some(2)) && failed(Some(-1)) && failed(Some(139)));
        assert!(!failed(Some(0)) && !failed(Some(130)) && !failed(None));
    }
}
