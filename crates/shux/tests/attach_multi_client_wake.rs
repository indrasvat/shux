//! One pane-output chunk redraws every attached client (issue #189).
//!
//! Three real attach clients on the real socket of a real daemon. The daemon's
//! fallback tick is pushed far past the test's budget, so a frame that arrives
//! can only have been caused by the pane's output waking that client's render
//! loop. The pane's program prints its marker in one write, when the test
//! releases it through a FIFO, so nothing typed is echoed around it.

use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine as _;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use shux_rpc::attach::{ATTACH_PROTOCOL_VERSION, AttachHello, AttachReady, AttachServerFrame};
use shux_testkit::BUDGET;
use shux_vt::{Color, VirtualTerminal};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LengthDelimitedCodec};

const COLS: u16 = 100;
const ROWS: u16 = 30;
/// An hour: no tick lands inside [`BUDGET`].
const NO_TICK_MS: &str = "3600000";

struct Harness {
    bin: PathBuf,
    runtime: tempfile::TempDir,
    work: tempfile::TempDir,
    /// Empty: a config saved meanwhile would wake every render loop.
    config: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        Self {
            bin: PathBuf::from(env!("CARGO_BIN_EXE_shux")),
            runtime: tempfile::tempdir().expect("temp runtime dir"),
            work: tempfile::tempdir().expect("temp work dir"),
            config: tempfile::tempdir().expect("temp config dir"),
        }
    }

    fn runtime_dir(&self) -> &Path {
        self.runtime.path()
    }

    /// The first call starts the daemon, which inherits this environment.
    fn rpc(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let out = Command::new(&self.bin)
            .env("XDG_RUNTIME_DIR", self.runtime_dir())
            .env_remove("SHUX_SOCKET")
            .env("SHELL", "/bin/sh")
            .env("XDG_CONFIG_HOME", self.config.path())
            .env(shux::attach::FALLBACK_TICK_ENV, NO_TICK_MS)
            .args([
                "--format",
                "json",
                "rpc",
                "call",
                method,
                "--params",
                &params.to_string(),
            ])
            .output()
            .unwrap_or_else(|e| panic!("shux rpc {method}: {e}"));
        assert!(
            out.status.success(),
            "shux rpc {method} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("rpc json")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let pid: Option<i32> = std::fs::read_to_string(self.runtime_dir().join("shux/shux.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        // By pidfile, never by an argv substring.
        if let Some(pid) = pid
            && !shux_testkit::terminate(pid)
            && !std::thread::panicking()
        {
            panic!("daemon {pid} survived SIGTERM");
        }
    }
}

/// Each word is split in the script, so only the program's output holds it.
const PROBES: &str = "printf '\\033[38;2;120;220;180mTRUE%sCOLOR\\033[0m \\033[38;5;208mINDE%sXED\\033[0m \\033[34mBA%sSIC\\033[0m\\n' '' '' ''";

/// Prints the probes and `READY`, waits for the FIFO, prints `MARK` in one
/// write, then waits on its terminal, where nothing is typed, so nothing
/// follows it and the pane never exits.
fn workload(fifo: &Path) -> String {
    let fifo = fifo.display();
    format!("{PROBES}; printf 'REA%sDY\\n' ''; read x < '{fifo}'; printf 'MA%sRK\\n' ''; read y")
}

/// Releases the pane's program. Non-blocking, so a program that died before
/// opening the FIFO fails the wait instead of hanging the test.
fn release(fifo: &Path) {
    use nix::fcntl::{OFlag, open};
    let fd = shux_testkit::wait_for("the pane's program to open the fifo", || {
        open(
            fifo,
            OFlag::O_WRONLY | OFlag::O_NONBLOCK,
            nix::sys::stat::Mode::empty(),
        )
        .ok()
    });
    nix::unistd::write(&fd, b"go\n").expect("write the fifo");
}

struct Client {
    framed: Framed<UnixStream, LengthDelimitedCodec>,
    vt: VirtualTerminal,
}

impl Client {
    async fn attach(h: &Harness, session: &str) -> Self {
        let sock = h.runtime_dir().join("shux").join("attach.sock");
        let stream = tokio::time::timeout(BUDGET, UnixStream::connect(&sock))
            .await
            .expect("connect timed out")
            .expect("connect attach");
        let mut framed = Framed::new(stream, shux_rpc::create_codec());
        let hello = AttachHello {
            protocol: ATTACH_PROTOCOL_VERSION,
            session_name: Some(session.to_string()),
            cols: COLS,
            rows: ROWS,
            client_version: "multi-client-wake-test".to_string(),
            graphics: false,
            plain: false,
            read_only: false,
            no_color: false,
            reflows_alternate_screen: false,
        };
        framed
            .send(Bytes::from(serde_json::to_vec(&hello).expect("hello json")))
            .await
            .expect("send hello");
        let ready = tokio::time::timeout(BUDGET, framed.next())
            .await
            .expect("the daemon never answered the attach hello")
            .expect("ready")
            .expect("ready bytes");
        match serde_json::from_slice::<AttachReady>(&ready).expect("parse ready") {
            AttachReady::Ok { .. } => {}
            AttachReady::Error { code, message } => panic!("attach denied: {code}: {message}"),
        }
        Self {
            framed,
            vt: VirtualTerminal::new(ROWS as usize, COLS as usize),
        }
    }

    /// Replays render frames into the client's screen until it shows `word`,
    /// the daemon hangs up, or [`BUDGET`] runs out.
    async fn draws(&mut self, word: &str) -> bool {
        let deadline = shux_testkit::Deadline::start();
        while find_cell(&self.vt, word).is_none() {
            let Some(Some(Ok(frame))) = deadline.run(self.framed.next()).await else {
                return false;
            };
            if let Ok(AttachServerFrame::Render { data, .. }) = serde_json::from_slice(&frame)
                && let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&data)
            {
                self.vt.process(&raw);
            }
        }
        true
    }

    fn assert_colour_probes(&self, which: usize) {
        for (probe, want) in [
            ("TRUECOLOR", Color::Rgb(120, 220, 180)),
            ("INDEXED", Color::Indexed(208)),
            ("BASIC", Color::Indexed(4)),
        ] {
            let (row, col) = find_cell(&self.vt, probe)
                .unwrap_or_else(|| panic!("client {which}: {probe} never drew"));
            let fg = self.vt.grid().visible_row(row)[col].style.fg;
            assert_eq!(fg, want, "client {which}: {probe} drew in the wrong colour");
        }
    }
}

/// The renderer positions every cell, so the raw bytes never hold a word
/// contiguously; the replayed screen does.
fn find_cell(vt: &VirtualTerminal, word: &str) -> Option<(usize, usize)> {
    let grid = vt.grid();
    (0..grid.rows()).find_map(|r| {
        let row = grid.visible_row(r);
        let text: String = (0..row.len()).map(|c| row[c].ch).collect();
        text.find(word)
            .map(|byte| (r, text[..byte].chars().count()))
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_output_chunk_redraws_every_attached_client() {
    let h = Harness::new();
    let fifo = h.work.path().join("go");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).expect("mkfifo");

    let created = h.rpc(
        "session.create",
        serde_json::json!({
            "name": "wake",
            "command": ["/bin/sh", "-c", workload(&fifo)],
        }),
    );
    let pane = created["result"]["pane_id"]
        .as_str()
        .expect("session.create returns a pane_id")
        .to_string();
    shux_testkit::wait_until("the pane to print READY", || {
        h.rpc("pane.capture", serde_json::json!({ "pane_id": pane }))["result"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("READY"))
    });

    // Each client's first frame comes from the immediate first tick and
    // already holds READY. After that, only a pulse can draw anything.
    let mut clients = Vec::new();
    for which in 0..3 {
        let mut client = Client::attach(&h, "wake").await;
        assert!(
            client.draws("READY").await,
            "client {which} never drew READY"
        );
        client.assert_colour_probes(which);
        clients.push(client);
    }

    release(&fifo);

    let drew = futures::future::join_all(clients.iter_mut().map(|c| c.draws("MARK"))).await;
    let missed: Vec<usize> = (0..drew.len()).filter(|&i| !drew[i]).collect();
    assert!(
        missed.is_empty(),
        "one output chunk redrew only some clients: clients {missed:?} of 3 never drew MARK"
    );
}

/// Issue #190: a window focused over RPC is drawn by an attached client that
/// has sent nothing since. With no fallback tick, only a wake can draw it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_client_follows_a_window_focused_over_rpc() {
    let h = Harness::new();
    let created = h.rpc(
        "session.create",
        serde_json::json!({
            "name": "follow",
            "command": ["/bin/sh", "-c", "printf 'FIR%sST\\n' ''; read x"],
        }),
    );
    let session = created["result"]["id"]
        .as_str()
        .expect("session id")
        .to_string();
    let first_window = created["result"]["window_id"]
        .as_str()
        .expect("window id")
        .to_string();
    let second = h.rpc(
        "window.create",
        serde_json::json!({
            "session_id": session,
            "name": "second",
            "command": ["/bin/sh", "-c", "printf 'SEC%sOND\\n' ''; read x"],
        }),
    );
    let second_window = second["result"]["id"]
        .as_str()
        .expect("new window id")
        .to_string();
    h.rpc("window.focus", serde_json::json!({ "id": first_window }));

    let mut client = Client::attach(&h, "follow").await;
    assert!(
        client.draws("FIRST").await,
        "the client never drew the first window"
    );
    h.rpc("window.focus", serde_json::json!({ "id": second_window }));
    assert!(
        client.draws("SECOND").await,
        "an idle client kept drawing the window it attached to"
    );
}

/// Issue #190: a pane split over RPC takes its share of the attached
/// client's screen, not the 80x24 every new pane is born with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_split_over_rpc_takes_its_rect() {
    let h = Harness::new();
    let created = h.rpc(
        "session.create",
        serde_json::json!({
            "name": "split",
            "command": ["/bin/sh", "-c", "printf 'RE%sADY\\n' ''; read x"],
        }),
    );
    let pane = created["result"]["pane_id"]
        .as_str()
        .expect("pane id")
        .to_string();
    let mut client = Client::attach(&h, "split").await;
    assert!(client.draws("READY").await);

    let split = h.rpc(
        "pane.split",
        serde_json::json!({ "pane_id": pane, "direction": "horizontal" }),
    );
    let new_pane = split["result"]["pane"]["id"]
        .as_str()
        .expect("new pane id")
        .to_string();
    let size = |id: &str| {
        let snap = h.rpc("pane.snapshot", serde_json::json!({ "pane_id": id }));
        (
            snap["result"]["cols"].as_u64(),
            snap["result"]["rows"].as_u64(),
        )
    };
    shux_testkit::wait_until("the split panes to share the client's screen", || {
        let (old, new) = (size(&pane), size(&new_pane));
        new != (Some(80), Some(24)) && new.0 == old.0 && new.0 < Some(u64::from(COLS))
    });
}

/// Two stacked panes under one attached client, sized to its screen.
async fn stacked(h: &Harness, name: &str) -> (Client, String, String) {
    let created = h.rpc(
        "session.create",
        serde_json::json!({
            "name": name,
            "command": ["/bin/sh", "-c", "printf 'RE%sADY\\n' ''; read x"],
        }),
    );
    let top = created["result"]["pane_id"]
        .as_str()
        .expect("pane id")
        .to_string();
    let mut client = Client::attach(h, name).await;
    assert!(client.draws("READY").await);
    let split = h.rpc(
        "pane.split",
        serde_json::json!({ "pane_id": top, "direction": "horizontal" }),
    );
    let bottom = split["result"]["pane"]["id"]
        .as_str()
        .expect("new pane id")
        .to_string();
    shux_testkit::wait_until("the split to take the client's screen", || {
        size(h, &bottom) != (80, 24) && size(h, &bottom).0 == size(h, &top).0
    });
    (client, top, bottom)
}

fn size(h: &Harness, id: &str) -> (u64, u64) {
    let snap = h.rpc("pane.snapshot", serde_json::json!({ "pane_id": id }));
    (
        snap["result"]["cols"].as_u64().expect("cols"),
        snap["result"]["rows"].as_u64().expect("rows"),
    )
}

/// Moving a split over RPC resizes both panes' terminals with no client input.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_split_moved_over_rpc_resizes_its_panes() {
    let h = Harness::new();
    let (_client, top, bottom) = stacked(&h, "moved").await;
    let before = (size(&h, &top), size(&h, &bottom));
    h.rpc(
        "pane.resize",
        serde_json::json!({ "pane_id": top, "direction": "horizontal", "delta": 0.2 }),
    );
    shux_testkit::wait_until("the moved split to resize both terminals", || {
        let (t, b) = (size(&h, &top), size(&h, &bottom));
        t.1 != before.0.1 && b.1 != before.1.1
    });
}

/// Zooming sizes the zoomed pane to the screen and leaves the hidden one be.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zoom_resizes_only_the_zoomed_pane() {
    let h = Harness::new();
    let (_client, top, bottom) = stacked(&h, "zoomed").await;
    let hidden = size(&h, &bottom);
    h.rpc("pane.zoom", serde_json::json!({ "pane_id": top }));
    shux_testkit::wait_until("the zoomed pane to fill the screen", || {
        size(&h, &top).1 > hidden.1 + 2
    });
    assert_eq!(size(&h, &bottom), hidden, "zoom resized a hidden pane");
}

/// Renames wake the size reconciler; none of them may resize a pane. The
/// pane counts the SIGWINCHes it receives and prints the count on demand.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_storm_resizes_nothing() {
    let h = Harness::new();
    let fifo = h.work.path().join("count");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).expect("mkfifo");
    let program = format!(
        "n=0; r=0; trap 'n=$((n+1))' WINCH; printf 'RE%sADY\\n' ''; \
         while :; do if read x < '{}'; then r=$((r+1)); printf 'ROUND%s=%s\\n' \"$r\" \"$n\"; fi; done",
        fifo.display()
    );
    let created = h.rpc(
        "session.create",
        serde_json::json!({ "name": "storm", "command": ["/bin/sh", "-c", program] }),
    );
    let pane = created["result"]["pane_id"]
        .as_str()
        .expect("pane id")
        .to_string();
    let window = created["result"]["window_id"]
        .as_str()
        .expect("window id")
        .to_string();
    let mut client = Client::attach(&h, "storm").await;
    assert!(client.draws("READY").await);
    shux_testkit::wait_until("the pane to take the client's size", || {
        size(&h, &pane) != (80, 24)
    });
    let count = |round: u32| {
        release(&fifo);
        let needle = format!("ROUND{round}=");
        let mut seen = None;
        shux_testkit::wait_until("the pane to report its SIGWINCH count", || {
            let text =
                h.rpc("pane.capture", serde_json::json!({ "pane_id": pane }))["result"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
            seen = text
                .lines()
                .find_map(|l| l.trim().strip_prefix(&needle).map(str::to_string));
            seen.is_some()
        });
        seen.expect("count")
    };
    let before = count(1);
    for i in 0..30 {
        h.rpc(
            "window.rename",
            serde_json::json!({ "id": window, "name": format!("t{i}") }),
        );
    }
    assert_eq!(count(2), before, "a rename resized the pane");
}
