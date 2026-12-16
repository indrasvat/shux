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
}

#[derive(Debug)]
pub enum Ask {
    Dismiss { key: String },
    Restore { key: String },
    Glance { req: u64, pane: String },
}

/// The daemons the registry lists, as the screen first shows them.
pub fn scan() -> Result<Vec<Daemon>, String> {
    let dir = crate::registry::default_dir().map_err(|e| e.to_string())?;
    let registry = Registry::open(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let scanned = registry
        .scan()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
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
        .map_err(|_| format!("{method} did not answer within {}s", within.as_secs()))?
        .map_err(|e| e.to_string())
}

/// The tasks that keep the screen's daemons current.
pub struct Feed {
    tx: mpsc::UnboundedSender<Update>,
    asks: HashMap<String, mpsc::UnboundedSender<Ask>>,
    cancel: CancellationToken,
}

impl Feed {
    pub fn start(tx: mpsc::UnboundedSender<Update>) -> Self {
        let cancel = CancellationToken::new();
        tokio::spawn(registry_loop(tx.clone(), cancel.clone()));
        Self {
            tx,
            asks: HashMap::new(),
            cancel,
        }
    }

    /// Starts reading each daemon not yet read; stops reading those gone.
    pub fn follow(&mut self, daemons: &[Daemon]) {
        self.asks
            .retain(|instance, _| daemons.iter().any(|d| &d.instance == instance));
        for d in daemons {
            if matches!(d.reach, Reach::Refused(_)) || self.asks.contains_key(&d.instance) {
                continue;
            }
            let (ask_tx, ask_rx) = mpsc::unbounded_channel();
            self.asks.insert(d.instance.clone(), ask_tx);
            let gone = self.cancel.child_token();
            tokio::spawn(watch(
                d.instance.clone(),
                d.socket.clone(),
                self.tx.clone(),
                gone.clone(),
            ));
            tokio::spawn(answer(d.socket.clone(), ask_rx, self.tx.clone(), gone));
        }
    }

    pub fn ask(&self, instance: &str, ask: Ask) {
        if let Some(tx) = self.asks.get(instance) {
            let _ = tx.send(ask);
        }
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
async fn paced(d: Duration) {
    tokio::time::sleep(d).await;
}

async fn registry_loop(tx: mpsc::UnboundedSender<Update>, cancel: CancellationToken) {
    while pause(&cancel, REGISTRY_EVERY).await {
        let update = match tokio::task::spawn_blocking(scan).await {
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
async fn answer(
    socket: PathBuf,
    mut asks: mpsc::UnboundedReceiver<Ask>,
    tx: mpsc::UnboundedSender<Update>,
    cancel: CancellationToken,
) {
    let mut stream: Option<UnixStream> = None;
    loop {
        let ask = tokio::select! {
            () = cancel.cancelled() => return,
            ask = asks.recv() => match ask {
                Some(a) => a,
                None => return,
            },
        };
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
        serve(&socket, &mut stream, ask, &tx).await;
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
        Ask::Dismiss { .. } => match result {
            Ok(v) if v["dismissed"] == true => return,
            Ok(_) => Update::Flash("That one had already ended".into()),
            Err(why) => Update::Flash(format!("Not dismissed: {}", gone_or(&why))),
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
