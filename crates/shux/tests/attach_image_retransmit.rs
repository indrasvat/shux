//! The production attach path, end to end, through a real daemon.
//!
//! Everything else about the emit path is unit-tested against a byte buffer.
//! That is exactly the shape that let a whole feature stay green while unwired
//! from the code a user runs, so this drives the real binary, a real PTY child
//! and the real attach socket, and reads what the daemon would have put on a
//! terminal.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use shux_rpc::attach::{
    ATTACH_PROTOCOL_VERSION, AttachClientFrame, AttachHello, AttachReady, AttachServerFrame,
};
use shux_testkit::BUDGET;
use tokio::net::UnixStream;
use tokio_util::codec::Framed;

struct Harness {
    bin: PathBuf,
    runtime: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        Self {
            bin: PathBuf::from(env!("CARGO_BIN_EXE_shux")),
            runtime: tempfile::tempdir().expect("temp runtime dir"),
        }
    }

    fn runtime_dir(&self) -> &Path {
        self.runtime.path()
    }

    fn rpc(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let out = Command::new(&self.bin)
            .env("XDG_RUNTIME_DIR", self.runtime_dir())
            .env("NO_COLOR", "1")
            .env("SHELL", "/bin/sh")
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
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "shux rpc {method} returned non-JSON ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let pid: Option<u32> = std::fs::read_to_string(self.runtime_dir().join("shux/shux.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        // By pidfile, never by an argv substring: this process's own command
        // line matches any needle broad enough to find the daemon.
        if let Some(pid) = pid
            && !shux_testkit::terminate(pid as i32)
            && !std::thread::panicking()
        {
            panic!("daemon {pid} survived SIGTERM");
        }
    }
}

/// A pane workload that draws a real image and the three colour classes, then
/// holds the pane open.
fn workload() -> String {
    // 18x38 px of solid red as raw RGB: exactly 2x2 cells at the declared
    // 9x19, and small enough to need no chunking.
    let px: Vec<u8> = std::iter::repeat_n([200u8, 40, 40], 18 * 38)
        .flatten()
        .collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&px);
    format!(
        "printf '\\033_Ga=T,f=24,s=18,v=38,t=d;{b64}\\033\\\\\\\\'; \
         printf '\\033[38;2;120;220;180mTRUECOLOR\\033[0m \
\\033[38;5;208mINDEXED\\033[0m \\033[34mBASIC\\033[0m\\n'; \
         while :; do sleep 3600; done"
    )
}

async fn connect(
    h: &Harness,
    session: &str,
    graphics: bool,
) -> Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec> {
    let sock = h.runtime_dir().join("shux").join("attach.sock");
    let stream = UnixStream::connect(&sock).await.expect("connect attach");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    let hello = AttachHello {
        protocol: ATTACH_PROTOCOL_VERSION,
        session_name: Some(session.to_string()),
        cols: 100,
        rows: 30,
        client_version: "image-retransmit-test".to_string(),
        graphics,
        plain: false,
        read_only: false,
        no_color: false,
        reflows_alternate_screen: false,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&hello).unwrap()))
        .await
        .expect("send hello");
    let ready = framed.next().await.expect("ready").expect("ready bytes");
    match serde_json::from_slice::<AttachReady>(&ready).expect("parse ready") {
        AttachReady::Ok { .. } => {}
        AttachReady::Error { code, message } => panic!("attach denied: {code}: {message}"),
    }
    framed
}

/// Collect the bytes the daemon would have written to a terminal, for a client
/// that either can or cannot draw images.
async fn render_bytes(h: &Harness, session: &str, graphics: bool) -> Vec<u8> {
    let mut framed = connect(h, session, graphics).await;
    // Stop only when everything the assertions read is present. Breaking on
    // the image alone stopped between the workload's two printfs, and failed
    // on a colour probe the daemon had not written yet. The workload draws
    // the image first, so once its colours arrive any picture already has.
    let mut needles: Vec<&[u8]> = vec![b"38;2;120;220;180", b"38;5;208"];
    if graphics {
        needles.push(b"\x1b_Ga=T");
    }
    read_renders_until(&mut framed, &needles).await.0
}

/// Collect render bytes until every needle has arrived, the daemon hangs up,
/// or [`BUDGET`] runs out; the caller's assertions say which. Not a frame
/// count: the daemon coalesces, so "how many frames" is not stable. Each frame
/// is searched once, with enough of the previous one to catch a needle split
/// across them.
async fn read_renders_until(
    framed: &mut Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
    needles: &[&[u8]],
) -> (Vec<u8>, Option<u64>) {
    let overlap = needles.iter().map(|n| n.len()).max().unwrap_or(1) - 1;
    let mut missing = needles.to_vec();
    let mut seen = Vec::new();
    let mut last_frame = None;
    let deadline = shux_testkit::Deadline::start();
    while !missing.is_empty() {
        let Some(Some(Ok(frame))) = deadline.run(framed.next()).await else {
            break;
        };
        if let Ok(AttachServerFrame::Render { data, frame }) = serde_json::from_slice(&frame)
            && let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&data)
        {
            let from = seen.len().saturating_sub(overlap);
            seen.extend_from_slice(&raw);
            missing.retain(|n| !find(&seen[from..], n));
            last_frame = frame;
        }
    }
    (seen, last_frame)
}

async fn paint_after_resize(
    framed: &mut Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
    sequence: u64,
    cols: u16,
    written_frame: u64,
) -> (Vec<u8>, u64) {
    let resize = AttachClientFrame::Resize {
        cols,
        rows: 28,
        sequence: Some(sequence),
        written_frame: Some(written_frame),
    };
    framed
        .send(Bytes::from(
            serde_json::to_vec(&resize).expect("encode resize"),
        ))
        .await
        .expect("send resize");
    let deadline = shux_testkit::Deadline::start();
    loop {
        let bytes = deadline
            .run(framed.next())
            .await
            .flatten()
            .expect("resize receipt")
            .expect("receipt bytes");
        if let AttachServerFrame::Resized {
            sequence: Some(seen),
            cols: width,
            ..
        } = serde_json::from_slice(&bytes).expect("decode server frame")
            && seen == sequence
        {
            assert_eq!(width, cols);
            break;
        }
    }
    let (paint, frame) = read_renders_until(framed, &[b"\x1b[?2026l"]).await;
    assert!(paint.ends_with(b"\x1b[?2026l"), "incomplete resize frame");
    (paint, frame.expect("numbered resize paint"))
}

#[tokio::test]
async fn resize_resends_only_unwritten_image_updates() {
    let h = Harness::new();
    h.rpc(
        "session.create",
        serde_json::json!({ "name": "img-resize", "command": workload() }),
    );
    let mut framed = connect(&h, "img-resize", true).await;
    let (initial, _) = read_renders_until(&mut framed, &[b"\x1b_Ga=T", b"38;2;120;220;180"]).await;
    assert!(find(&initial, b"\x1b_Ga=T"), "initial frame has no image");

    let (recovered, frame) = paint_after_resize(&mut framed, 1, 96, 0).await;
    assert!(
        find(&recovered, b"\x1b_Ga=T"),
        "discarded image was not restored"
    );

    // Another resize can arrive before the placement-only redraw was written.
    for (sequence, cols) in [(2, 92), (3, 90)] {
        let (resized, _) = paint_after_resize(&mut framed, sequence, cols, frame).await;
        assert!(
            !find(&resized, b"\x1b_Ga=T"),
            "an ordinary resize resent acknowledged image pixels"
        );
        assert!(
            !find(&resized, b"\x1b_Ga=d"),
            "an ordinary resize deleted a cached image"
        );
        assert!(
            find(&resized, b"\x1b_Ga=p"),
            "resize did not update the image placement"
        );
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The control block of the first `a=T`, as text.
fn transmit_keys(bytes: &[u8]) -> String {
    let at = bytes
        .windows(6)
        .position(|w| w == b"\x1b_Ga=T")
        .expect("no transmit in the render stream");
    let rest = &bytes[at + 3..];
    let end = rest.iter().position(|&b| b == b';').expect("no payload");
    String::from_utf8_lossy(&rest[..end]).into_owned()
}

#[tokio::test]
async fn a_real_attach_carries_a_panes_picture_to_the_terminal() {
    let h = Harness::new();
    h.rpc(
        "session.create",
        serde_json::json!({ "name": "img-attach", "command": workload() }),
    );

    let bytes = render_bytes(&h, "img-attach", true).await;
    assert!(
        find(&bytes, b"\x1b_Ga=T"),
        "the daemon sent an attached client no picture at all"
    );

    let keys = transmit_keys(&bytes);
    assert!(keys.contains("C=1"), "{keys}");
    assert!(keys.contains("q=2"), "{keys}");
    assert!(keys.contains("s=18,v=38"), "{keys}");
    assert!(keys.contains("c=2,r=2"), "{keys}");

    // Colour probes: a monochrome regression must not be able to pass this.
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("38;2;120;220;180"), "truecolor probe missing");
    assert!(text.contains("38;5;208"), "indexed probe missing");
}

#[tokio::test]
async fn a_client_that_reports_no_graphics_is_sent_no_pictures() {
    // The wire field, end to end.
    let h = Harness::new();
    h.rpc(
        "session.create",
        serde_json::json!({ "name": "img-nographics", "command": workload() }),
    );

    let bytes = render_bytes(&h, "img-nographics", false).await;
    assert!(
        !find(&bytes, b"\x1b_G"),
        "sent graphics to a client whose terminal never claimed to draw them"
    );
    // Still a working attach: the compositor writes one CUP per cell, so the
    // probe words are never contiguous here -- the SGR introducers are what
    // survive, and what a monochrome regression would lose.
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("38;2;120;220;180"),
        "the pane's colour never arrived"
    );
    assert!(text.contains("38;5;208"), "indexed colour never arrived");
}

/// What the real binary writes to a terminal before the alternate screen takes
/// over. `session attach` refuses a redirected stdin/stdout, so a pipe cannot
/// reach this code at all -- the check has to own a pty.
fn attach_pty_output(h: &Harness, session: &str, graphics: &str) -> String {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::process::Stdio;

    let pty = nix::pty::openpty(None, None).expect("openpty");
    let slave: OwnedFd = pty.slave;
    let dup = |fd: &OwnedFd| Stdio::from(fd.try_clone().expect("dup slave"));
    let mut child = Command::new(&h.bin)
        .env("XDG_RUNTIME_DIR", h.runtime_dir())
        .env("NO_COLOR", "1")
        .env("TERM", "xterm-256color")
        .env("SHUX_GRAPHICS", graphics)
        .args(["session", "attach", session])
        .stdin(dup(&slave))
        .stdout(dup(&slave))
        .stderr(dup(&slave))
        .spawn()
        .expect("spawn attach");
    drop(slave);

    // The child stays alive holding the screen, so the read ends on the
    // alternate screen opening: the client decides on graphics, and says so
    // if it must, before it takes the screen over.
    let master = pty.master;
    nix::fcntl::fcntl(&master, nix::fcntl::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK))
        .expect("set O_NONBLOCK");
    let mut file = std::fs::File::from(master);
    let mut seen = String::new();
    let opened = shux_testkit::poll_until(BUDGET, || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 {
                break;
            }
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        seen.contains(ALT_SCREEN_ON)
    });
    // By recorded pid, and reaped, so the suite leaves nothing behind.
    let _ = child.kill();
    let _ = child.wait();
    assert!(opened, "attach never opened the alternate screen: {seen:?}");
    seen
}

const ALT_SCREEN_ON: &str = "\x1b[?1049h";

#[tokio::test]
async fn a_misspelled_graphics_override_says_so_where_a_person_can_see_it() {
    // The hatch fails OPEN, so a near-miss spelling silently becomes the
    // corruption it exists to prevent. The diagnostic must therefore reach the
    // user, not a log: without `-v` the client's subscriber is ERROR-only, so a
    // `warn!` here goes nowhere at all.
    let h = Harness::new();
    h.rpc(
        "session.create",
        serde_json::json!({ "name": "gfx-typo", "command": workload() }),
    );

    let seen = attach_pty_output(&h, "gfx-typo", "Onn");
    assert!(
        seen.contains("ignoring SHUX_GRAPHICS"),
        "a near-miss override was accepted in silence; the terminal saw: {seen:?}"
    );

    // And a spelling that IS recognised says nothing.
    let quiet = attach_pty_output(&h, "gfx-typo", "off");
    assert!(
        !quiet.contains("ignoring SHUX_GRAPHICS"),
        "a valid override warned anyway: {quiet:?}"
    );
}

/// A 1536x1024 picture plus dense per-cell truecolor -- the shape `chafa` puts
/// on a screen. Written to a file and `cat`, because a multi-megabyte payload
/// does not fit on a command line.
fn dense_workload(dir: &Path, cols: usize, rows: usize, img: (u32, u32)) -> String {
    let (w, h) = img;
    let px: Vec<u8> = std::iter::repeat_n([200u8, 40, 40], (w * h) as usize)
        .flatten()
        .collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&px);
    let bytes = b64.as_bytes();
    let total = bytes.len().div_ceil(4096).max(1);
    let mut out: Vec<u8> = Vec::new();
    for (i, chunk) in bytes.chunks(4096).enumerate() {
        let more = u8::from(i + 1 < total);
        out.extend_from_slice(format!("\x1b_Ga=T,f=24,s={w},v={h},t=d,m={more};").as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    for r in 0..rows {
        out.extend_from_slice(format!("\x1b[{};1H", r + 1).as_bytes());
        for c in 0..cols {
            let a = ((r * 7 + c * 13) % 255) as u8;
            let b = ((r * 11 + c * 3) % 255) as u8;
            out.extend_from_slice(
                format!("\x1b[38;2;{a};{b};{};48;2;{};{a};{b}mX", 255 - a, 255 - b).as_bytes(),
            );
        }
    }
    out.extend_from_slice(
        b"\x1b[1;1H\x1b[38;2;120;220;180mTRUECOLOR\x1b[0m \x1b[38;5;208mINDEXED\x1b[0m",
    );
    let path = dir.join("dense.bin");
    std::fs::write(&path, &out).expect("write payload");
    format!("cat {}; while :; do sleep 3600; done", path.display())
}

#[tokio::test]
async fn a_large_client_still_receives_frames_when_its_pane_holds_a_picture() {
    // The 6 MiB image budget bounds IMAGE bytes; a frame also carries cells, and
    // the sum is what the codec caps at MAX_FRAME_SIZE. The VT gate measured an
    // 800x250 attach -- inside MAX_CLIENT_COLS/ROWS -- receiving one 39-byte
    // prelude and then nothing for 45s: permanently blank, no error, socket
    // still open. Frames are split now, so the cap bounds the message, not the
    // screen.
    let h = Harness::new();
    let tmp = tempfile::tempdir().expect("payload dir");
    let created = h.rpc(
        "session.create",
        serde_json::json!({
            "name": "img-big",
            "command": ["/bin/sh", "-c", dense_workload(tmp.path(), 800, 250, (1536, 1024))],
        }),
    );
    // The pane has to have CONSUMED the payload before the attach: the frame
    // that overflows is the one carrying a full screen of cells plus a picture.
    // An attach made mid-payload streams every intermediate screen instead.
    let pane = created["result"]["pane_id"]
        .as_str()
        .expect("session.create returns a pane_id")
        .to_string();
    // Several megabytes through a PTY and the VT parser of a debug build: far
    // slower than any other wait here, so it gets its own failure bound.
    let consumed = shux_testkit::poll_until(Duration::from_secs(100), || {
        h.rpc("pane.capture", serde_json::json!({ "pane_id": pane }))["result"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("TRUECOLOR"))
    });
    assert!(
        consumed,
        "the pane never drew the probe the payload ends with"
    );

    let sock = h.runtime_dir().join("shux").join("attach.sock");
    let stream = UnixStream::connect(&sock).await.expect("connect attach");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    framed
        .send(Bytes::from(
            serde_json::to_vec(&AttachHello {
                protocol: ATTACH_PROTOCOL_VERSION,
                session_name: Some("img-big".to_string()),
                cols: 800,
                rows: 250,
                client_version: "image-big-frame-test".to_string(),
                graphics: true,
                plain: false,
                read_only: false,
                no_color: false,
                reflows_alternate_screen: false,
            })
            .unwrap(),
        ))
        .await
        .expect("send hello");
    let ready = framed.next().await.expect("ready").expect("ready bytes");
    match serde_json::from_slice::<AttachReady>(&ready).expect("parse ready") {
        AttachReady::Ok { .. } => {}
        AttachReady::Error { code, message } => panic!("attach denied: {code}: {message}"),
    }

    let (seen, _) = read_renders_until(&mut framed, &[b"\x1b_Ga=T", b"38;2;120;220;180"]).await;

    assert!(
        find(&seen, b"\x1b_Ga=T"),
        "an 800x250 client was sent no picture at all in {} bytes",
        seen.len()
    );
    assert!(
        find(&seen, b"38;2;120;220;180"),
        "the truecolor probe never arrived either: the frame stream died"
    );
}

#[test]
fn widening_a_full_pane_reflows_every_visible_row() {
    let mut vt = shux_vt::VirtualTerminal::new(24, 80);
    let line = "X".repeat(800);
    let text = [line.as_str(); 250].join("\r\n");
    vt.process(text.as_bytes());
    vt.resize(250, 800);

    let grid = vt.grid();
    assert_eq!(grid.rows(), 250);
    for row in 0..grid.rows() {
        let row_cells = grid.visible_row(row);
        assert_eq!(row_cells.len(), 800);
        assert!(
            (0..row_cells.len()).all(|col| row_cells[col].ch == 'X'),
            "visible row {row} did not rewrap to 800 columns"
        );
    }
}

#[test]
fn widening_reflows_a_copy_view_deep_in_history() {
    let mut vt = shux_vt::VirtualTerminal::new(24, 80);
    vt.process(&vec![b'H'; 800 * 250 * 2]);
    vt.process(&vec![b'X'; 800 * 250]);
    let held = vt.track_presented_reflow([(vt.presented_evicted() + 80, 0); 3]);
    vt.resize(250, 800);

    let (top, _) = vt.presented_reflow_anchors(&held)[0].expect("the held row is retained");
    for row in top..top + 250 {
        let row_cells = vt.presented_row(row).expect("held viewport row");
        assert_eq!(row_cells.len(), 800, "held row {row} has its old width");
        assert!(
            (0..row_cells.len()).all(|col| row_cells[col].ch == 'H'),
            "held row {row} did not rewrap to 800 columns"
        );
    }
}

#[test]
fn widening_past_short_wrapped_lines_fills_the_live_and_held_views() {
    let mut vt = shux_vt::VirtualTerminal::new(24, 80);
    let archived = "H".repeat(90);
    let live = "X".repeat(90);
    vt.process([archived.as_str(); 300].join("\r\n").as_bytes());
    vt.process(b"\r\n");
    vt.process([live.as_str(); 100].join("\r\n").as_bytes());
    let held = vt.track_presented_reflow([(vt.presented_evicted() + 20, 0); 3]);
    vt.resize(100, 100);

    let fits = |row: &shux_vt::Row, ch| {
        row.len() == 100 && (0..100).all(|col| row[col].ch == if col < 90 { ch } else { ' ' })
    };
    let live_rows = (0..100)
        .filter(|&row| fits(vt.grid().visible_row(row), 'X'))
        .count();
    let (top, _) = vt.presented_reflow_anchors(&held)[0].expect("the held row is retained");
    let held_rows = (top..top + 100)
        .filter(|&row| vt.presented_row(row).is_some_and(|row| fits(&row, 'H')))
        .count();
    assert_eq!((live_rows, held_rows), (100, 100), "fully rewrapped rows");
}

/// One row of `line` wrapped at some width, from its `start`th character on.
struct WrappedRow {
    line: usize,
    start: usize,
    text: String,
    wrapped: bool,
}

/// Wrap `lines` once at `cols`: what every resized view has to show.
fn wrap_once(lines: &[String], cols: usize) -> Vec<WrappedRow> {
    let mut rows = Vec::new();
    for (line, text) in lines.iter().enumerate() {
        let (mut start, mut row, mut used) = (0, String::new(), 0);
        for (at, ch) in text.chars().enumerate() {
            let width = if ch == '漢' { 2 } else { 1 };
            if used + width > cols {
                let text = std::mem::take(&mut row) + &" ".repeat(cols - used);
                rows.push(WrappedRow {
                    line,
                    start,
                    text,
                    wrapped: true,
                });
                (start, used) = (at, 0);
            }
            row.push(ch);
            used += width;
        }
        let text = row + &" ".repeat(cols - used);
        rows.push(WrappedRow {
            line,
            start,
            text,
            wrapped: false,
        });
    }
    rows
}

/// Print `lines` at `start` (rows, cols), hold a copy view `scrolled` rows up
/// if asked, then resize through `steps`. Every row on screen, and every row
/// the copy view shows, must be what wrapping the text once would give, with no
/// blank rows below the text while older rows exist.
fn check_resizes(
    lines: &[String],
    start: (usize, usize),
    steps: &[(usize, usize)],
    scrolled: Option<usize>,
) -> Result<(), String> {
    use shux_ui::{CopyModeState, Drawn, PaneViewport};

    let config = shux_vt::GridConfig {
        max_scrollback: 1_000_000,
        ..Default::default()
    };
    let mut vt = shux_vt::VirtualTerminal::with_config(start.0, start.1, config);
    vt.process(lines.join("\r\n").as_bytes());
    let entry = |vt: &shux_vt::VirtualTerminal| {
        let (rows, cols) = (vt.grid().rows() as u16, vt.grid().cols() as u16);
        PaneViewport::of(shux_core::layout::Rect::new(0, 0, cols, rows), vt, 0)
    };
    let mut held = scrolled.map(|scrolled| {
        let mut copy = CopyModeState::enter(
            shux_core::model::PaneId::new(),
            entry(&vt),
            Drawn::of(&vt),
            &vt,
        )
        .expect("copy mode");
        shux_ui::copy_mode::scroll_up(&mut copy, scrolled);
        let top = &wrap_once(lines, start.1)[copy.view.top];
        (copy, (top.line, top.start))
    });
    for &(rows, cols) in steps {
        vt.resize(rows, cols);
        if let Some((copy, _)) = &mut held {
            *copy = copy.clone().resized(rows, cols).expect("few rows");
            copy.place(entry(&vt).rect);
        }
    }

    let &(rows, cols) = steps.last().expect("a resize");
    let want = wrap_once(lines, cols);
    let mut wrong = Vec::new();
    let mut check = |view: &str, n: usize, got: &shux_vt::Row, want: &WrappedRow| {
        let text: String = (0..got.len())
            .filter(|&col| !got[col].is_wide_continuation())
            .map(|col| got[col].ch)
            .collect();
        if (&text, got.wrapped) != (&want.text, want.wrapped) {
            wrong.push(format!(
                "{view} row {n}\n got {text:?} wrapped {}\nwant {:?} wrapped {}",
                got.wrapped, want.text, want.wrapped
            ));
        }
    };
    for (n, want) in want[want.len() - rows..].iter().enumerate() {
        check("live", n, vt.grid().visible_row(n), want);
    }
    if let Some((copy, held)) = held {
        let top = want
            .iter()
            .rposition(|row| (row.line, row.start) <= held)
            .expect("the held text")
            // Past the end it shows older rows; the hint covers its last one.
            .min((want.len() + 1).saturating_sub(rows));
        for (n, want) in want[top..].iter().take(rows).enumerate() {
            let got = copy
                .lines
                .presented_row(copy.view.top + n)
                .expect("a held row");
            check("held", n, &got, want);
        }
    }
    let Some(last) = wrong.last() else {
        return Ok(());
    };
    Err(format!(
        "{} rows wrong after {start:?} -> {steps:?} (rows, cols), scrolled {scrolled:?}:\n{}\n...\n{last}",
        wrong.len(),
        wrong[0]
    ))
}

/// `count` numbered lines of `cols` columns, each character fixed by its place.
fn numbered_lines(count: usize, cols: usize) -> Vec<String> {
    (0..count)
        .map(|line| {
            let body = (7..=cols).map(|at| (b'a' + ((line + at) % 26) as u8) as char);
            format!("L{line:05}").chars().chain(body).collect()
        })
        .collect()
}

/// The view a search for line 100 opens, widened twice.
fn widen_a_held_view_twice(cols: usize, steps: [(usize, usize); 2]) {
    let lines = numbered_lines(600, cols);
    let wraps = cols.div_ceil(80);
    let scrolled = (600 - 100) * wraps - 24 + 11;
    check_resizes(&lines, (24, 80), &steps, Some(scrolled)).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn a_held_view_of_250_column_lines_survives_widening_to_100_then_133() {
    widen_a_held_view_twice(250, [(60, 100), (60, 133)]);
}

#[test]
fn a_held_view_of_200_column_lines_survives_widening_to_90_then_120() {
    widen_a_held_view_twice(200, [(60, 90), (60, 120)]);
}

#[test]
fn a_short_held_view_of_250_column_lines_survives_widening_to_100_then_133() {
    widen_a_held_view_twice(250, [(40, 100), (40, 133)]);
}

#[test]
fn widening_wraps_a_very_long_line_from_its_first_column() {
    let lines = numbered_lines(20, 12_000);
    check_resizes(&lines, (24, 80), &[(50, 133)], None).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn a_held_view_that_only_grows_taller_shows_no_older_wrap() {
    let mut lines = numbered_lines(100, 250);
    lines.extend(numbered_lines(300, 20)); // the live screen needs no rewrap
    check_resizes(&lines, (10, 80), &[(10, 100), (40, 100)], Some(450))
        .unwrap_or_else(|e| panic!("{e}"));
}

/// One logical line far longer than a history page.
#[test]
fn resizing_wraps_a_huge_line_where_a_fresh_wrap_would() {
    let lines = numbered_lines(1, 400_000);
    let steps = [(50, 133), (30, 61), (70, 200), (40, 97)];
    for scrolled in [None, Some(2_500)] {
        check_resizes(&lines, (24, 80), &steps, scrolled).unwrap_or_else(|e| panic!("{e}"));
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config {
        cases: 128,
        failure_persistence: None,
        ..Default::default()
    })]

    #[test]
    fn resize_fills_live_and_held_views_at_the_new_width(
        start in (2usize..32, 4usize..97),
        steps in proptest::collection::vec((2usize..65, 4usize..129), 2..=6),
        lengths in proptest::collection::vec(0usize..400, 100..140),
        wide in proptest::bool::ANY,
        // How far up the copy view is held, in thousandths of the text.
        held in proptest::option::of(0usize..1000),
    ) {
        let mut lines: Vec<String> = lengths
            .iter()
            .enumerate()
            .map(|(line, &len)| {
                (0..len)
                    .map(|at| match (line * 5 + at) % 23 {
                        3 | 4 => ' ',
                        8 | 15 if wide => '漢',
                        n => (b'a' + n as u8) as char,
                    })
                    .chain((len > 0).then_some('|'))
                    .collect()
            })
            .collect();
        lines.push("end".into());
        let scrolled = held.map(|held| wrap_once(&lines, start.1).len() * held / 1000);
        check_resizes(&lines, start, &steps, scrolled)
            .map_err(proptest::test_runner::TestCaseError::fail)?;
    }
}
