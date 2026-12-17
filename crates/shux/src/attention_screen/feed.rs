//! Every daemon, read without the screen ever waiting on one: each gets a
//! watching connection and a requesting one, on their own tasks, and every
//! answer reaches the screen through one channel.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use shux_vt::FrameEnvelope;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::screen::{Daemon, Reach};
use super::words::Row;
use crate::registry::{Counts, Registry, Scanned};

const CONNECT: Duration = Duration::from_secs(1);
const REQUEST: Duration = Duration::from_secs(2);
/// The daemon holds a watch this long when nothing changes.
const WATCH_HOLD_MS: u64 = 5000;
const WATCH: Duration = Duration::from_secs(7);
const RETRY: Duration = Duration::from_secs(1);
pub const REGISTRY_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Update {
    Registry(Vec<Daemon>),
    RegistryFailed(String),
    Listing {
        instance: String,
        rows: Vec<Row>,
        counts: Counts,
    },
    Silent {
        instance: String,
    },
    Refused {
        instance: String,
        why: String,
    },
    Preview {
        req: u64,
        result: Result<Box<FrameEnvelope>, String>,
    },
    Flash(String),
    /// The daemon did not take a dismissal: the row comes back.
    NotDismissed {
        key: String,
        why: String,
    },
    Overview {
        instance: String,
        result: Result<Box<crate::overview::Overview>, String>,
        /// From [`begin_read`], taken as the read began.
        read: u64,
    },
    /// A daemon this screen stopped is gone.
    Stopped(String),
    /// A confirmed action ended: what happened, or why nothing (more) did.
    Acted(Result<String, String>),
}

#[derive(Debug)]
pub enum Ask {
    Dismiss { key: String },
    Restore { key: String },
    Glance { req: u64, pane: String },
}

/// The daemons the registry lists, as the screen first shows them; only the
/// one serving `only`, when given.
pub fn scan(only: Option<&Path>) -> Result<Vec<Daemon>, String> {
    let unread = |e: &dyn std::fmt::Display| format!("cannot read the daemon registry: {e}");
    let dir = crate::registry::default_dir().map_err(|e| unread(&e))?;
    let registry = Registry::open(&dir).map_err(|e| unread(&format!("{}: {e}", dir.display())))?;
    let mut scanned = registry
        .scan()
        .map_err(|e| unread(&format!("{}: {e}", dir.display())))?;
    if let Some(socket) = only {
        scanned = crate::registry::serving(scanned, socket);
    }
    Ok(scanned.into_iter().filter_map(daemon).collect())
}

fn daemon(s: Scanned) -> Option<Daemon> {
    match s {
        Scanned::Live(e) => Some(Daemon {
            instance: e.instance,
            label: e.label,
            socket: e.socket,
            runtime_dir: e.runtime_dir,
            counts: e.counts,
            reach: Reach::Checking,
            rows: Vec::new(),
            overview: None,
            overview_fresh: false,
            overview_why: None,
        }),
        Scanned::Gone(_) => None,
        Scanned::Refused { name, why } => Some(Daemon {
            instance: name.clone(),
            label: name.trim_end_matches(".json").to_string(),
            socket: PathBuf::new(),
            runtime_dir: PathBuf::new(),
            counts: Counts::default(),
            reach: Reach::Refused(why),
            rows: Vec::new(),
            overview: None,
            overview_fresh: false,
            overview_why: None,
        }),
    }
}

/// Connects to a daemon's socket, refusing one another user answers on.
pub async fn connect(socket: &Path) -> Result<UnixStream, Lost> {
    let stream = tokio::time::timeout(CONNECT, UnixStream::connect(socket))
        .await
        .map_err(|_| Lost::Silent("did not accept a connection within a second".into()))?
        .map_err(|e| Lost::Silent(e.to_string()))?;
    let peer = stream
        .peer_cred()
        .map_err(|e| Lost::Silent(e.to_string()))?;
    // SAFETY: geteuid has no preconditions.
    if peer.uid() != unsafe { libc::geteuid() } {
        return Err(Lost::Refused(format!(
            "its socket is served by uid {}",
            peer.uid()
        )));
    }
    Ok(stream)
}

pub async fn call(
    stream: &mut UnixStream,
    method: &str,
    params: Value,
    within: Duration,
) -> Result<Value, String> {
    tokio::time::timeout(within, crate::cli::rpc::call_once(stream, method, &params))
        .await
        .map_err(|_| format!("no answer within {}s", within.as_secs()))?
        .map_err(|e| e.to_string())
}

/// The tasks that keep the screen's daemons current.
pub struct Feed {
    tx: mpsc::UnboundedSender<Update>,
    /// Per daemon: where its asks go, and what stops its watch.
    daemons: HashMap<String, (mpsc::UnboundedSender<Ask>, CancellationToken)>,
    answering: Vec<tokio::task::JoinHandle<()>>,
    /// Confirmed actions: closing waits for them, each bounded by its own calls.
    acting: Vec<tokio::task::JoinHandle<()>>,
    cancel: CancellationToken,
    /// The everything view is showing: overviews are read only then.
    everything: tokio::sync::watch::Sender<bool>,
}

/// How long closing the screen waits for dismissals and undos already made.
const FINISH: Duration = Duration::from_secs(3);

impl Feed {
    /// Re-reads the registry on a period: only the daemon serving `only`,
    /// when given.
    pub fn start(tx: mpsc::UnboundedSender<Update>, only: Option<PathBuf>) -> Self {
        let cancel = CancellationToken::new();
        tokio::spawn(registry_loop(tx.clone(), cancel.clone(), only));
        Self {
            tx,
            daemons: HashMap::new(),
            answering: Vec::new(),
            acting: Vec::new(),
            cancel,
            everything: tokio::sync::watch::channel(false).0,
        }
    }

    /// Starts reading each daemon not yet read; stops reading those gone.
    pub fn follow(&mut self, daemons: &[Daemon]) {
        self.daemons.retain(|instance, (_, watching)| {
            let kept = daemons.iter().any(|d| &d.instance == instance);
            if !kept {
                watching.cancel();
            }
            kept
        });
        self.answering.retain(|h| !h.is_finished());
        for d in daemons {
            if matches!(d.reach, Reach::Refused(_)) || self.daemons.contains_key(&d.instance) {
                continue;
            }
            let (ask_tx, ask_rx) = mpsc::unbounded_channel();
            let watching = self.cancel.child_token();
            self.daemons
                .insert(d.instance.clone(), (ask_tx, watching.clone()));
            tokio::spawn(watch(
                d.instance.clone(),
                d.socket.clone(),
                self.tx.clone(),
                watching.clone(),
            ));
            tokio::spawn(overviews(
                d.instance.clone(),
                d.socket.clone(),
                self.tx.clone(),
                watching,
                self.everything.subscribe(),
            ));
            self.answering.push(tokio::spawn(answer(
                d.socket.clone(),
                ask_rx,
                self.tx.clone(),
                self.cancel.clone(),
            )));
        }
    }

    /// Reads every daemon's overview while `on`, and none while not.
    pub fn everything(&self, on: bool) {
        self.everything
            .send_if_modified(|was| std::mem::replace(was, on) != on);
    }

    /// Carries out confirmed plans in order, on a task of their own; each
    /// result reaches the screen. A plan that fails stops the rest.
    pub fn act(&mut self, plans: Vec<super::everything::Plan>) {
        let tx = self.tx.clone();
        self.acting.push(tokio::spawn(async move {
            let done = super::act::run_all(&plans).await;
            // The list shows what is left in the same frame as the result.
            for p in &plans {
                if p.action == super::everything::Action::Stop {
                    if done.is_ok() {
                        let _ = tx.send(Update::Stopped(p.instance.clone()));
                    }
                } else {
                    let read = begin_read();
                    if let Ok(ov) =
                        super::act::read_overview(&p.socket, &p.instance, &p.label).await
                    {
                        let _ = tx.send(Update::Overview {
                            instance: p.instance.clone(),
                            result: Ok(Box::new(ov)),
                            read,
                        });
                    }
                }
            }
            let _ = tx.send(Update::Acted(done));
        }));
    }

    pub fn ask(&self, instance: &str, ask: Ask) {
        if let Some((tx, _)) = self.daemons.get(instance) {
            let _ = tx.send(ask);
        }
    }

    /// Stops reading, waits (within `FINISH`) for the asks already made, and
    /// lets every confirmed action finish.
    pub async fn finish(mut self) {
        self.cancel.cancel();
        self.daemons.clear();
        let answering = std::mem::take(&mut self.answering);
        let _ = tokio::time::timeout(FINISH, futures::future::join_all(answering)).await;
        futures::future::join_all(std::mem::take(&mut self.acting)).await;
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn pause(cancel: &CancellationToken, d: Duration) -> bool {
    tokio::select! {
        () = cancel.cancelled() => false,
        () = paced(d) => true,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the registry is re-read, and a daemon retried, on a fixed period"
)]
pub(super) async fn paced(d: Duration) {
    tokio::time::sleep(d).await;
}

async fn registry_loop(
    tx: mpsc::UnboundedSender<Update>,
    cancel: CancellationToken,
    only: Option<PathBuf>,
) {
    while pause(&cancel, REGISTRY_EVERY).await {
        let only = only.clone();
        let update = match tokio::task::spawn_blocking(move || scan(only.as_deref())).await {
            Ok(Ok(found)) => Update::Registry(found),
            Ok(Err(why)) => Update::RegistryFailed(why),
            Err(e) => Update::RegistryFailed(e.to_string()),
        };
        if tx.send(update).is_err() {
            return;
        }
    }
}

/// Why a daemon's rows could not be read. `Refused` is for good; `Silent`
/// may pass.
#[derive(Debug)]
pub enum Lost {
    Silent(String),
    Refused(String),
}

impl Lost {
    pub fn why(self) -> String {
        match self {
            Self::Silent(why) | Self::Refused(why) => why,
        }
    }
}

/// One reading of a daemon's rows.
pub struct Reading {
    pub rows: Vec<Row>,
    pub counts: Counts,
    /// The event sequence to watch from.
    pub seq: u64,
}

/// Reads the rows, refusing a daemon that is not the one `instance` names.
pub async fn read(stream: &mut UnixStream, instance: &str) -> Result<Reading, Lost> {
    let reply = call(stream, "attention.list", json!({}), REQUEST)
        .await
        .map_err(Lost::Silent)?;
    if reply["instance"].as_str() != Some(instance) {
        return Err(Lost::Refused(
            "what answers on its socket is not the daemon its entry names".into(),
        ));
    }
    let rows: Vec<Row> =
        serde_json::from_value(reply["rows"].clone()).map_err(|e| Lost::Silent(e.to_string()))?;
    Ok(Reading {
        rows,
        counts: serde_json::from_value(reply["counts"].clone()).unwrap_or_default(),
        seq: reply["seq"].as_u64().unwrap_or(0),
    })
}

/// The rows of one daemon, re-read whenever it says they changed.
async fn watch(
    instance: String,
    socket: PathBuf,
    tx: mpsc::UnboundedSender<Update>,
    cancel: CancellationToken,
) {
    loop {
        let lost = tokio::select! {
            () = cancel.cancelled() => return,
            lost = follow_one(&instance, &socket, &tx) => lost,
        };
        let update = match lost {
            Lost::Silent(_) => Update::Silent {
                instance: instance.clone(),
            },
            Lost::Refused(why) => Update::Refused {
                instance: instance.clone(),
                why,
            },
        };
        let refused = matches!(update, Update::Refused { .. });
        if tx.send(update).is_err() || refused || !pause(&cancel, RETRY).await {
            return;
        }
    }
}

async fn follow_one(instance: &str, socket: &Path, tx: &mpsc::UnboundedSender<Update>) -> Lost {
    let mut stream = match connect(socket).await {
        Ok(s) => s,
        Err(lost) => return lost,
    };
    let mut seq = match list(&mut stream, instance, tx).await {
        Ok(seq) => seq,
        Err(lost) => return lost,
    };
    loop {
        let params = json!({
            "filter": ["attention.changed"],
            "from_seq": seq,
            "timeout_ms": WATCH_HOLD_MS,
            "max_events": 64,
        });
        let reply = match call(&mut stream, "events.watch", params, WATCH).await {
            Ok(reply) => reply,
            Err(why) => return Lost::Silent(why),
        };
        if reply["instance"].as_str() != Some(instance) {
            return Lost::Refused("another daemon now answers on its socket".into());
        }
        let changed = reply["gap"] == true
            || reply["lagged"] == true
            || reply["events"].as_array().is_some_and(|e| !e.is_empty());
        seq = reply["next_seq"].as_u64().unwrap_or(seq);
        if changed {
            match list(&mut stream, instance, tx).await {
                Ok(next) => seq = seq.max(next),
                Err(lost) => return lost,
            }
        }
    }
}

/// Numbers overview reads in the order they begin.
pub fn begin_read() -> u64 {
    static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub const OVERVIEW_EVERY: Duration = Duration::from_secs(1);
/// After a read with no CPU yet: long enough to measure, short to wait.
pub const CPU_SOON: Duration = Duration::from_millis(250);

/// One daemon's overview, read every [`OVERVIEW_EVERY`] while the
/// everything view shows.
async fn overviews(
    instance: String,
    socket: PathBuf,
    tx: mpsc::UnboundedSender<Update>,
    cancel: CancellationToken,
    mut showing: tokio::sync::watch::Receiver<bool>,
) {
    let mut stream: Option<UnixStream> = None;
    let mut sampled = false;
    loop {
        while !*showing.borrow_and_update() {
            tokio::select! {
                () = cancel.cancelled() => return,
                changed = showing.changed() => if changed.is_err() { return },
            }
        }
        let read = begin_read();
        let result = tokio::select! {
            () = cancel.cancelled() => return,
            r = overview_once(&socket, &mut stream, &instance) => r,
        };
        // CPU needs a previous read: take the second one soon.
        let unsampled = !sampled && result.as_ref().is_ok_and(|ov| ov.unsampled());
        sampled |= result.is_ok();
        if tx
            .send(Update::Overview {
                instance: instance.clone(),
                result,
                read,
            })
            .is_err()
        {
            return;
        }
        let next = if unsampled { CPU_SOON } else { OVERVIEW_EVERY };
        if !pause(&cancel, next).await {
            return;
        }
    }
}

pub async fn overview_once(
    socket: &Path,
    stream: &mut Option<UnixStream>,
    instance: &str,
) -> Result<Box<crate::overview::Overview>, String> {
    if stream.is_none() {
        *stream = Some(connect(socket).await.map_err(Lost::why)?);
    }
    let s = stream.as_mut().ok_or("no connection")?;
    let reply = match call(s, "daemon.overview", json!({}), REQUEST).await {
        Ok(v) => v,
        Err(why) => {
            *stream = None;
            return Err(
                if why.contains("Method not found") || why.contains("method_not_found") {
                    TOO_OLD.into()
                } else {
                    why
                },
            );
        }
    };
    let ov: crate::overview::Overview = serde_json::from_value(reply).map_err(|e| e.to_string())?;
    if ov.instance != instance {
        *stream = None;
        return Err("another daemon now answers on its socket".into());
    }
    Ok(Box::new(ov))
}

/// What a daemon from before `daemon.overview` says.
pub const TOO_OLD: &str = "too old: run shux daemon upgrade --when-idle";

/// Reads the rows and sends them to the screen; the `seq` to watch from.
async fn list(
    stream: &mut UnixStream,
    instance: &str,
    tx: &mpsc::UnboundedSender<Update>,
) -> Result<u64, Lost> {
    let reading = read(stream, instance).await?;
    let _ = tx.send(Update::Listing {
        instance: instance.to_string(),
        rows: reading.rows,
        counts: reading.counts,
    });
    Ok(reading.seq)
}

/// Dismissals, restores and previews for one daemon, one at a time, on a
/// connection of their own.
/// Ends once its asks stop: what was queued is still sent. Once `closing`,
/// previews (in flight or queued) are dropped so edits go first.
async fn answer(
    socket: PathBuf,
    mut asks: mpsc::UnboundedReceiver<Ask>,
    tx: mpsc::UnboundedSender<Update>,
    closing: CancellationToken,
) {
    let mut stream: Option<UnixStream> = None;
    while let Some(ask) = asks.recv().await {
        // Closing: nobody is left to see a preview.
        if matches!(ask, Ask::Glance { .. }) && closing.is_cancelled() {
            continue;
        }
        // Only the newest preview matters: older ones queued behind it go.
        let ask = match ask {
            Ask::Glance { .. } => {
                let mut newest = ask;
                while let Ok(next) = asks.try_recv() {
                    match next {
                        Ask::Glance { .. } => newest = next,
                        other => {
                            serve(&socket, &mut stream, other, &tx).await;
                        }
                    }
                }
                newest
            }
            other => other,
        };
        if matches!(ask, Ask::Glance { .. }) {
            let dropped = tokio::select! {
                () = serve(&socket, &mut stream, ask, &tx) => false,
                () = closing.cancelled() => true,
            };
            if dropped {
                stream = None;
            }
        } else {
            serve(&socket, &mut stream, ask, &tx).await;
        }
    }
}

async fn serve(
    socket: &Path,
    stream: &mut Option<UnixStream>,
    ask: Ask,
    tx: &mpsc::UnboundedSender<Update>,
) {
    let (method, params) = match &ask {
        Ask::Dismiss { key } => ("attention.dismiss", json!({ "key": key })),
        Ask::Restore { key } => ("attention.restore", json!({ "key": key })),
        Ask::Glance { pane, .. } => (
            "pane.glance",
            json!({
                "pane_id": pane,
                "include_cells": true,
                "include_png": false,
                "include_cursor": false,
            }),
        ),
    };
    let result = match stream.as_mut() {
        Some(s) => call(s, method, params.clone(), REQUEST).await,
        None => Err(String::new()),
    };
    // One reconnect: the connection may have been dropped since its last use.
    let result = match result {
        Ok(v) => Ok(v),
        Err(_) => match connect(socket).await {
            Ok(mut s) => {
                let r = call(&mut s, method, params, REQUEST).await;
                *stream = r.is_ok().then_some(s);
                r
            }
            Err(lost) => Err(lost.why()),
        },
    };
    let update = match ask {
        Ask::Glance { req, .. } => Update::Preview {
            req,
            result: result
                .and_then(|v| {
                    serde_json::from_value::<FrameEnvelope>(v["cells"].clone())
                        .map(Box::new)
                        .map_err(|_| "That pane has gone away".to_string())
                })
                .map_err(|why| gone_or(&why)),
        },
        Ask::Dismiss { key } => match result {
            Ok(v) if v["dismissed"] == true => return,
            Ok(_) => Update::Flash("That one had already ended".into()),
            Err(why) => Update::NotDismissed {
                key: key.clone(),
                why: format!("Not dismissed: {}", gone_or(&why)),
            },
        },
        Ask::Restore { .. } => match result {
            Ok(v) if v["restored"] == true => return,
            Ok(_) => Update::Flash("That one has ended since".into()),
            Err(why) => Update::Flash(format!("Not restored: {}", gone_or(&why))),
        },
    };
    let _ = tx.send(update);
}

/// A plain-words reason for a failed request.
pub fn gone_or(why: &str) -> String {
    if why.contains("not found") || why.contains("not_found") {
        "That pane has gone away".into()
    } else {
        why.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    /// A daemon that answers dismissals and never answers a preview.
    async fn daemon_that_hangs_on_previews(mut s: UnixStream, seen: mpsc::UnboundedSender<String>) {
        loop {
            let mut len = [0u8; 4];
            if s.read_exact(&mut len).await.is_err() {
                return;
            }
            let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
            if s.read_exact(&mut body).await.is_err() {
                return;
            }
            let req: Value = serde_json::from_slice(&body).expect("request is JSON");
            let method = req["method"].as_str().unwrap_or_default().to_string();
            let _ = seen.send(method.clone());
            if method == "attention.dismiss" {
                let reply = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0", "id": req["id"], "result": {"dismissed": true}
                }))
                .expect("reply serialises");
                let sent = async {
                    s.write_all(&(reply.len() as u32).to_be_bytes()).await?;
                    s.write_all(&reply).await
                };
                if sent.await.is_err() {
                    return;
                }
            }
        }
    }

    #[tokio::test]
    async fn closing_drops_a_preview_in_flight_so_a_dismissal_goes_next() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("d.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                tokio::spawn(daemon_that_hangs_on_previews(s, seen_tx.clone()));
            }
        });
        let (asks_tx, asks) = mpsc::unbounded_channel();
        let (tx, _updates) = mpsc::unbounded_channel();
        let closing = CancellationToken::new();
        let answering = tokio::spawn(answer(socket, asks, tx, closing.clone()));

        // The connection is open: a preview that stalls on it is retried.
        asks_tx
            .send(Ask::Dismiss { key: "k0".into() })
            .expect("send");
        assert_eq!(seen.recv().await.as_deref(), Some("attention.dismiss"));
        asks_tx
            .send(Ask::Glance {
                req: 1,
                pane: "p".into(),
            })
            .expect("send");
        assert_eq!(seen.recv().await.as_deref(), Some("pane.glance"));
        asks_tx
            .send(Ask::Dismiss { key: "k".into() })
            .expect("send");
        closing.cancel();
        drop(asks_tx);
        // Not a retried preview first: that would spend the time closing has.
        assert_eq!(seen.recv().await.as_deref(), Some("attention.dismiss"));
        answering.await.expect("answer ends");
    }

    /// A call that gets no answer says so in plain words, never with the
    /// method's name.
    #[tokio::test]
    async fn no_answer_is_said_without_the_method_name() {
        let (mut ours, _silent) = UnixStream::pair().expect("a pair");
        let why = call(&mut ours, "daemon.overview", json!({}), Duration::ZERO)
            .await
            .expect_err("nothing answers");
        assert_eq!(why, "no answer within 0s");
    }
}
