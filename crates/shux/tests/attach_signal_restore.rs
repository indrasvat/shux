//! A signal that ends `shux session attach` must hand the user back the
//! terminal modes it found. A normal detach also delivers the screen restore.
//!
//! Drives the real binary on a PTY that is the client's CONTROLLING terminal.
//! That part is load-bearing: crossterm enters raw mode through `/dev/tty`, not
//! through stdin, so a PTY that is merely the child's stdio leaves raw mode
//! applied to whatever terminal the test runner owns.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use nix::sys::signal::{Signal, kill};
use nix::sys::termios::{LocalFlags, Termios, tcgetattr};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use shux_rpc::attach::{
    ATTACH_PROTOCOL_VERSION, AttachClientFrame, AttachHello, AttachReady, AttachServerFrame,
};
use shux_testkit::{BUDGET, poll, poll_until};
use tokio::net::UnixStream;
use tokio_util::codec::Framed;

const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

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

    fn command(&self) -> Command {
        let mut command = Command::new(&self.bin);
        command
            .env("XDG_RUNTIME_DIR", self.runtime_dir())
            .env("XDG_CONFIG_HOME", self.runtime_dir().join("config"))
            .env("XDG_STATE_HOME", self.runtime_dir().join("state"))
            .env_remove("SHUX")
            .env_remove("SHUX_SOCKET");
        command
    }

    fn create_session(&self, name: &str) {
        self.create_session_running(name, &workload());
    }

    async fn stand_in_attach(&self, name: &str) -> tokio::net::UnixListener {
        self.create_session(name);
        let socket = self.runtime_dir().join("shux/attach.sock");
        assert!(
            socket.exists(),
            "the daemon answered without its attach socket"
        );
        let pending = socket.with_extension("new");
        let listener = tokio::net::UnixListener::bind(&pending).expect("bind stand-in");
        // A gap between unlink and bind lets the daemon reclaim its socket.
        std::fs::rename(pending, socket).expect("publish stand-in attach socket");
        listener
    }

    fn create_session_running(&self, name: &str, command: &str) {
        let params = serde_json::json!({ "name": name, "command": command });
        let out = self
            .command()
            .env("SHELL", "/bin/sh")
            .args(["--format", "json", "rpc", "call", "session.create"])
            .args(["--params", &params.to_string()])
            .output()
            .expect("spawn shux rpc");
        assert!(
            out.status.success(),
            "session.create failed ({}): stdout {:?} stderr {:?}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The size the daemon has for its one attached client.
    fn client_size(&self) -> Option<(u16, u16)> {
        let out = self
            .command()
            .args(["--format", "json", "rpc", "call", "client.list"])
            .output()
            .expect("spawn shux rpc");
        assert!(out.status.success(), "client.list failed: {out:?}");
        let reply: serde_json::Value = serde_json::from_slice(&out.stdout).expect("client.list");
        let client = reply.pointer("/result/clients/0")?;
        let side = |name: &str| client[name].as_u64()?.try_into().ok();
        Some((side("cols")?, side("rows")?))
    }

    fn kill_session(&self, name: &str) {
        let out = self
            .command()
            .args(["session", "kill", name])
            .output()
            .expect("spawn shux session kill");
        assert!(
            out.status.success(),
            "session kill failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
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

/// The three colour classes, then hold the pane open.
fn workload() -> String {
    "printf '\\033[38;2;120;220;180mTRUECOLOR\\033[0m \\033[38;5;208mINDEXED\\033[0m \
     \\033[34mBASIC\\033[0m\\n'; while :; do sleep 3600; done"
        .to_string()
}

/// The same three colours on every line, as fast as the shell can print.
fn flood_workload() -> String {
    "i=0; while :; do i=$((i+1)); printf '\\033[38;2;120;220;180mT\\033[38;5;208mI\\033[34mB\\033[0m flood %d\\n' \"$i\"; done"
        .to_string()
}

/// An attach client whose controlling terminal is a PTY the test owns.
struct AttachedClient {
    child: Child,
    master: File,
    /// Held so the line discipline outlives the child and can be inspected.
    _slave: OwnedFd,
    /// The PTY's modes before the child ran: what "restored" means.
    initial: Termios,
    seen: Arc<Mutex<Vec<u8>>>,
    reader: Option<Reader>,
}

/// Reads the PTY the moment the client writes to it, as a terminal does. A
/// signalled client gives its restore sequences a bounded time to drain, so a
/// test that read on a timer would race that bound.
struct Reader {
    stop: std::io::PipeWriter,
    thread: JoinHandle<()>,
}

/// One read of the non-blocking `master`. `false` once the PTY has nothing
/// more to give: empty for now, or closed.
fn read_once(mut master: &File, seen: &Mutex<Vec<u8>>) -> std::io::Result<bool> {
    let mut buf = [0u8; 8192];
    match master.read(&mut buf) {
        Ok(0) => Ok(false),
        Ok(n) => {
            lock(seen).extend_from_slice(&buf[..n]);
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(true),
        Err(e) => Err(e),
    }
}

/// Read everything `master` holds. Only for an exited client: a live one
/// could keep it from ever running dry.
fn drain(master: &File, seen: &Mutex<Vec<u8>>) {
    while let Ok(true) = read_once(master, seen) {}
}

fn lock(seen: &Mutex<Vec<u8>>) -> MutexGuard<'_, Vec<u8>> {
    seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Reader {
    fn spawn(master: &File, seen: Arc<Mutex<Vec<u8>>>) -> Self {
        let master = master.try_clone().expect("dup master");
        let (stopped, stop) = std::io::pipe().expect("stop pipe");
        let thread = std::thread::spawn(move || {
            loop {
                let mut fds = [
                    libc::pollfd {
                        fd: master.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: stopped.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: `fds` is a live array of two pollfds over
                // descriptors this closure owns.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return;
                }
                if fds[1].revents != 0 {
                    return;
                }
                let hung_up = fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0;
                match read_once(&master, &seen) {
                    Ok(true) => {}
                    Ok(false) if !hung_up => {}
                    _ => return,
                }
            }
        });
        Self { stop, thread }
    }

    fn stop(mut self) {
        let _ = self.stop.write_all(b"x");
        let _ = self.thread.join();
    }
}

impl AttachedClient {
    fn spawn(h: &Harness, session: &str) -> Self {
        Self::spawn_args(h, &["session", "attach", session])
    }

    fn spawn_args(h: &Harness, args: &[&str]) -> Self {
        let size = nix::pty::Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = nix::pty::openpty(Some(&size), None).expect("openpty");
        let dup = |fd: &OwnedFd| Stdio::from(fd.try_clone().expect("dup slave"));
        let mut cmd = h.command();
        cmd.env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env_remove("NO_COLOR")
            .args(args)
            .stdin(dup(&pty.slave))
            .stdout(dup(&pty.slave))
            .stderr(dup(&pty.slave));
        // SAFETY: only async-signal-safe calls between fork and exec. A new
        // session plus TIOCSCTTY makes the PTY the child's controlling
        // terminal, so `/dev/tty` resolves to it and not to the runner's.
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid()?;
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // SIGQUIT's default action dumps core; keep it out of the tree.
                let no_core = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &no_core) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Read before spawning: once the child runs it may be raw at any moment.
        let initial = tcgetattr(pty.slave.as_fd()).expect("tcgetattr slave");
        let child = cmd.spawn().expect("spawn attach");
        nix::fcntl::fcntl(
            &pty.master,
            nix::fcntl::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )
        .expect("set O_NONBLOCK");
        let master = File::from(pty.master);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let reader = Some(Reader::spawn(&master, seen.clone()));
        Self {
            child,
            master,
            _slave: pty.slave,
            initial,
            seen,
            reader,
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        let size = nix::pty::Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ only reads `size`, which outlives the call.
        let rc = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
        assert_eq!(rc, 0, "TIOCSWINSZ: {}", std::io::Error::last_os_error());
    }

    fn seen(&self) -> Vec<u8> {
        lock(&self.seen).clone()
    }

    /// Stop reading the PTY, as a terminal that hung would.
    fn stop_reading(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.stop();
        }
    }

    /// Read through the master: macOS revokes the slave descriptors once the
    /// session leader, the client, has exited.
    fn termios(&self) -> Termios {
        tcgetattr(self.master.as_fd()).expect("tcgetattr master")
    }

    /// Wait until the pane's colours have been drawn: the client is past the
    /// handshake, in raw mode, and inside its loop.
    fn wait_until_drawing(&mut self) {
        let drawn = poll_until(BUDGET, || {
            if drew_every_probe(&lock(&self.seen)) {
                return true;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "attach exited ({status}) before drawing: {:?}",
                    String::from_utf8_lossy(&self.seen())
                );
            }
            false
        });
        assert!(
            drawn,
            "attach never drew the pane: {:?}",
            String::from_utf8_lossy(&self.seen())
        );
    }

    /// The client's exit status once it has exited; `None` while it runs.
    fn exit_status(&mut self) -> Option<std::process::ExitStatus> {
        poll(BUDGET, || self.child.try_wait().ok().flatten())
    }

    /// Wait for exit while reading the PTY, then take whatever it still holds.
    fn wait_for_exit(&mut self) -> std::process::ExitStatus {
        let status = self.exit_status().unwrap_or_else(|| {
            let seen = self.seen();
            let tail = &seen[seen.len().saturating_sub(400)..];
            panic!(
                "attach client still running after {BUDGET:?}; last output: {:?}",
                String::from_utf8_lossy(tail)
            )
        });
        self.stop_reading();
        drain(&self.master, &self.seen);
        status
    }
}

impl Drop for AttachedClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        self.stop_reading();
        // A client exiting with output its terminal never read waits in the
        // kernel for that output to drain: closing the master discards it.
        if let Ok(null) = File::open("/dev/null") {
            self.master = null;
        }
        let _ = self.child.wait();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Every colour probe drawn: truecolor, indexed, and the basic SGR 34, which
/// the compositor re-encodes as palette slot 4.
fn drew_every_probe(seen: &[u8]) -> bool {
    [&b"38;2;120;220;180"[..], b"38;5;208", b"38;5;4m"]
        .iter()
        .all(|probe| find(seen, probe))
}

fn assert_signal_restores_terminal(sig: Signal) {
    let h = Harness::new();
    let session = format!("sig-{}", sig.as_str().to_ascii_lowercase());
    h.create_session(&session);

    let mut client = AttachedClient::spawn(&h, &session);
    let before = client.initial.clone();
    assert!(
        before
            .local_flags
            .contains(LocalFlags::ECHO | LocalFlags::ICANON),
        "a fresh PTY should start cooked: {:?}",
        before.local_flags
    );

    client.wait_until_drawing();
    let raw = client.termios();
    assert!(
        !raw.local_flags
            .intersects(LocalFlags::ECHO | LocalFlags::ICANON),
        "precondition: the client is not in raw mode, so this test proves nothing: {:?}",
        raw.local_flags
    );
    kill(Pid::from_raw(client.child.id() as i32), sig).expect("signal attach");
    let status = client.wait_for_exit();

    let after = client.termios();
    assert_eq!(
        after.local_flags, before.local_flags,
        "{sig}: local flags not restored (ECHO/ICANON/ISIG)"
    );
    assert_eq!(after.input_flags, before.input_flags, "{sig}: input flags");
    assert_eq!(
        after.output_flags, before.output_flags,
        "{sig}: output flags"
    );
    assert_eq!(
        after.control_flags, before.control_flags,
        "{sig}: control flags"
    );

    // Signal shutdown guarantees termios and exit status even if the terminal
    // cannot drain the restore bytes inside the client's shutdown budget.
    assert_eq!(
        status.signal(),
        Some(sig as i32),
        "{sig}: attach should die by the signal it was sent, got {status}"
    );
}

fn assert_screen_restored(tail: &[u8]) {
    let left_screen = b"\x1b[?1049l";
    for (what, seq) in [
        ("left the alternate screen", &left_screen[..]),
        ("popped the kitty keyboard flags", b"\x1b[<1u"),
        ("turned mouse tracking off", b"\x1b[?1000l"),
        ("turned bracketed paste off", b"\x1b[?2004l"),
    ] {
        // The end only: CI logs cut a long line, and the end is what matters.
        assert!(
            find(tail, seq),
            "never {what} after session end; {} bytes after it, ending {:?}",
            tail.len(),
            String::from_utf8_lossy(&tail[tail.len().saturating_sub(600)..])
        );
    }
    let screen_exit = tail
        .windows(left_screen.len())
        .position(|bytes| bytes == left_screen)
        .expect("left alternate screen");
    assert!(
        find(&tail[screen_exit + left_screen.len()..], b"\x1b[?25h"),
        "the cursor was not shown after leaving the alternate screen"
    );
}

#[test]
fn sigterm_restores_the_terminal() {
    assert_signal_restores_terminal(Signal::SIGTERM);
}

#[test]
fn sigint_restores_the_terminal() {
    assert_signal_restores_terminal(Signal::SIGINT);
}

#[test]
fn sighup_restores_the_terminal() {
    assert_signal_restores_terminal(Signal::SIGHUP);
}

#[test]
fn sigquit_restores_the_terminal() {
    assert_signal_restores_terminal(Signal::SIGQUIT);
}

/// The other way a client's session goes away under it: the session is killed.
#[test]
fn a_killed_session_ends_the_client_and_restores_the_terminal() {
    let h = Harness::new();
    h.create_session("sig-session-kill");
    let mut client = AttachedClient::spawn(&h, "sig-session-kill");
    let before = client.initial.clone();
    client.wait_until_drawing();
    let drawn = client.seen().len();
    h.kill_session("sig-session-kill");
    let status = client.wait_for_exit();

    assert!(
        status.success(),
        "attach exited {status} after session kill"
    );
    let after = client.termios();
    assert_eq!(
        after.local_flags, before.local_flags,
        "local flags not restored"
    );
    let seen = client.seen();
    assert_screen_restored(&seen[drawn..]);
    let text = String::from_utf8_lossy(&seen);
    assert!(
        text.contains("[session 'sig-session-kill' ended]"),
        "the client never said why it left: {text:?}"
    );
}

/// Connect a headless client and read until the pane's colours arrive.
async fn headless_attach(
    h: &Harness,
    session: &str,
) -> Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec> {
    let sock = h.runtime_dir().join("shux").join("attach.sock");
    let stream = UnixStream::connect(&sock).await.expect("connect attach");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    let hello = AttachHello {
        protocol: ATTACH_PROTOCOL_VERSION,
        session_name: Some(session.to_string()),
        cols: 100,
        rows: 30,
        client_version: "attach-teardown-test".to_string(),
        graphics: false,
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
    assert!(
        matches!(
            serde_json::from_slice::<AttachReady>(&ready).expect("parse ready"),
            AttachReady::Ok { .. }
        ),
        "attach denied"
    );
    let mut seen = Vec::new();
    let deadline = shux_testkit::Deadline::start();
    while !drew_every_probe(&seen) {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("pane never drawn")
            .expect("daemon hung up before drawing the pane")
            .expect("read frame");
        if let Ok(AttachServerFrame::Render { data, .. }) = serde_json::from_slice(&frame) {
            seen.extend(BASE64.decode(&data).expect("render base64"));
        }
    }
    framed
}

/// After the frame that ends an attach, the daemon sends nothing more and
/// hangs up, rather than rendering into a socket nobody is reading.
async fn assert_hung_up_after(
    framed: &mut Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
    is_last: fn(&AttachServerFrame) -> bool,
) {
    let deadline = shux_testkit::Deadline::start();
    loop {
        let frame = deadline.run(framed.next()).await.expect("no final frame");
        let parsed: AttachServerFrame =
            serde_json::from_slice(&frame.expect("closed before the final frame").unwrap())
                .expect("parse frame");
        if is_last(&parsed) {
            break;
        }
    }
    let after = tokio::time::timeout(BUDGET, framed.next())
        .await
        .expect("daemon kept the socket open after the final frame");
    assert!(
        after.is_none(),
        "daemon sent a frame after the final one: {:?}",
        after.map(|r| r.map(|b| String::from_utf8_lossy(&b).into_owned()))
    );
}

#[tokio::test]
async fn a_detached_client_is_sent_nothing_more_and_hung_up_on() {
    let h = Harness::new();
    // A pane that never stops printing keeps the renderer queueing frames
    // right up to the detach; none may follow the DetachAck.
    h.create_session_running("teardown-detach", &flood_workload());
    let mut framed = headless_attach(&h, "teardown-detach").await;
    framed
        .send(Bytes::from(
            serde_json::to_vec(&AttachClientFrame::Detach).unwrap(),
        ))
        .await
        .expect("send detach");
    assert_hung_up_after(&mut framed, |f| matches!(f, AttachServerFrame::DetachAck)).await;
}

#[tokio::test]
async fn a_client_whose_session_ends_is_hung_up_on() {
    let h = Harness::new();
    h.create_session("teardown-ended");
    let mut framed = headless_attach(&h, "teardown-ended").await;
    h.kill_session("teardown-ended");
    assert_hung_up_after(&mut framed, |f| {
        matches!(f, AttachServerFrame::SessionEnded { .. })
    })
    .await;
}

/// Client output the terminal has not read.
#[cfg(target_os = "macos")]
fn unread_by_terminal(client: &AttachedClient) -> usize {
    unread_output(&client._slave)
}

/// Client output the terminal has not read, counted where it waits: at the master.
// Not POLLOUT on the slave: Linux can report it writable while the writer stays blocked.
#[cfg(not(target_os = "macos"))]
fn unread_by_terminal(client: &AttachedClient) -> usize {
    let mut queued: nix::libc::c_int = 0;
    // SAFETY: FIONREAD writes one int through a pointer to a live local.
    let ok =
        unsafe { nix::libc::ioctl(client.master.as_raw_fd(), nix::libc::FIONREAD, &mut queued) };
    assert_eq!(ok, 0, "FIONREAD: {}", std::io::Error::last_os_error());
    usize::try_from(queued).unwrap_or(0)
}

/// A terminal that stops reading (a stalled ssh, a hung emulator) leaves the
/// client blocked mid-write. A signal must still end it and restore the modes:
/// that is exactly when someone reaches for `kill`. On macOS the exit itself
/// then waits for the unread output to drain, which never comes.
#[tokio::test]
async fn a_signal_ends_a_client_whose_terminal_stopped_reading() {
    let h = Harness::new();
    let listener = h.stand_in_attach("sig-stalled").await;
    let mut client = AttachedClient::spawn(&h, "sig-stalled");
    let before = client.initial.clone();
    let deadline = shux_testkit::Deadline::start();
    let (stream, _) = deadline
        .run(listener.accept())
        .await
        .expect("the client never connected")
        .expect("accept");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    deadline
        .run(framed.next())
        .await
        .expect("no hello")
        .expect("closed before the hello")
        .expect("read hello");
    let ready = AttachReady::Ok {
        session_id: "stand-in".into(),
        session_name: "sig-stalled".into(),
        active_window_id: "stand-in".into(),
        active_pane_id: "stand-in".into(),
        protocol: ATTACH_PROTOCOL_VERSION,
        plain: false,
        read_only: false,
        resize_sync: false,
        key_mode: false,
    };
    deadline
        .run(framed.send(Bytes::from(serde_json::to_vec(&ready).unwrap())))
        .await
        .expect("ready deadline")
        .expect("send ready");
    let encode = |frame: &AttachServerFrame| Bytes::from(serde_json::to_vec(frame).unwrap());
    let marker = b"\x1b[38;2;120;220;180mT\x1b[38;5;208mI\x1b[38;5;4m";
    deadline
        .run(framed.send(encode(&AttachServerFrame::Render {
            data: BASE64.encode(marker),
            frame: Some(1),
        })))
        .await
        .expect("marker deadline")
        .expect("send marker");
    client.wait_until_drawing();
    assert!(
        !client
            .termios()
            .local_flags
            .intersects(LocalFlags::ECHO | LocalFlags::ICANON)
    );

    // Stop reading, then send one render larger than the PTY can buffer.
    client.stop_reading();
    drain(&client.master, &client.seen);
    assert_eq!(unread_by_terminal(&client), 0, "the marker did not drain");
    // Far more than a pty holds, so part of it unread means the client is mid-write.
    const STALLED_BYTES: usize = 1024 * 1024;
    deadline
        .run(framed.send(encode(&AttachServerFrame::Render {
            data: BASE64.encode(vec![b'x'; STALLED_BYTES]),
            frame: Some(2),
        })))
        .await
        .expect("stalled render deadline")
        .expect("send stalled render");
    // The marker drained, so the queued bytes must be a prefix of this render.
    let stalled = || (1..STALLED_BYTES).contains(&unread_by_terminal(&client));
    assert!(
        poll_until(BUDGET, stalled),
        "the client never blocked on its terminal; this test proves nothing"
    );
    kill(Pid::from_raw(client.child.id() as i32), Signal::SIGTERM).expect("signal attach");
    let status = client.exit_status();
    let after = client.termios();

    let status = status.expect("a client blocked on its terminal ignored SIGTERM");
    assert_eq!(
        after.local_flags, before.local_flags,
        "local flags not restored while the terminal was not reading"
    );
    assert_eq!(
        status.signal(),
        Some(Signal::SIGTERM as i32),
        "got {status}"
    );
}

/// Bells rung while the terminal was not reading come to one, not a burst.
#[tokio::test]
async fn a_terminal_that_stopped_reading_rings_once_when_it_reads_again() {
    const BELLS: usize = 5;
    // More than a pty holds, so the client is mid-write when the bells come.
    const STALLED_BYTES: usize = 1024 * 1024;
    // Linux cannot tell the client that a bell alone was not read yet.
    let queued_first: &[usize] = if cfg!(target_os = "macos") {
        &[0, STALLED_BYTES]
    } else {
        &[STALLED_BYTES]
    };
    for &queued_first in queued_first {
        let h = Harness::new();
        let listener = h.stand_in_attach("bell-stalled").await;
        let mut client = AttachedClient::spawn(&h, "bell-stalled");
        let deadline = shux_testkit::Deadline::start();
        let (stream, _) = deadline
            .run(listener.accept())
            .await
            .expect("the client never connected")
            .expect("accept");
        let mut framed = Framed::new(stream, shux_rpc::create_codec());
        deadline
            .run(framed.next())
            .await
            .expect("no hello")
            .expect("closed before the hello")
            .expect("read hello");
        let ready = AttachReady::Ok {
            session_id: "stand-in".into(),
            session_name: "bell-stalled".into(),
            active_window_id: "stand-in".into(),
            active_pane_id: "stand-in".into(),
            protocol: ATTACH_PROTOCOL_VERSION,
            plain: false,
            read_only: false,
            resize_sync: false,
            key_mode: false,
        };
        let render = |bytes: &[u8]| AttachServerFrame::Render {
            data: BASE64.encode(bytes),
            frame: Some(1),
        };
        let encode = |frame: &AttachServerFrame| Bytes::from(serde_json::to_vec(frame).unwrap());
        for first in [
            Bytes::from(serde_json::to_vec(&ready).unwrap()),
            encode(&render(
                b"\x1b[38;2;120;220;180mT\x1b[38;5;208mI\x1b[38;5;4m",
            )),
        ] {
            framed.send(first).await.expect("start the client");
        }
        client.wait_until_drawing();
        client.stop_reading();
        drain(&client.master, &client.seen);
        assert_eq!(unread_by_terminal(&client), 0, "the start did not drain");
        let started = client.seen().len();

        let mut sent = Vec::new();
        if queued_first > 0 {
            sent.push(encode(&render(&vec![b'x'; queued_first])));
        }
        sent.extend((0..BELLS).map(|_| encode(&AttachServerFrame::Bell)));
        sent.push(encode(&render(b"the end")));
        for frame in sent {
            deadline
                .run(framed.send(frame))
                .await
                .expect("the client stopped taking frames")
                .expect("send a frame");
        }
        assert!(
            poll_until(BUDGET, || unread_by_terminal(&client) > 0),
            "nothing waited for the terminal; this test proves nothing"
        );

        let resumed = std::time::Instant::now();
        client.reader = Some(Reader::spawn(&client.master, client.seen.clone()));
        assert!(
            poll_until(BUDGET, || lock(&client.seen).ends_with(b"the end")),
            "the client never wrote what came after the bells"
        );
        let rang = client.seen()[started..]
            .iter()
            .filter(|&&byte| byte == 0x07)
            .count();
        // why: a ceiling derived from elapsed time; load adds time, so it only loosens
        // ast-grep-ignore: test-wall-clock
        let most = 1 + resumed.elapsed().as_secs() as usize;
        assert!(
            (1..=most).contains(&rang),
            "{rang} of {BELLS} bells rang at once, with {queued_first} bytes queued before them"
        );
    }
}

/// A colour for every cell, so one frame is far more than a pty holds.
const COLOURED_SCREEN: &str = r#"awk 'BEGIN { for (r = 0; r < 80; r++) { for (c = 0; c < 190; c++) printf "\033[38;2;%d;220;%dmx", (c * 7 + r) % 256, c; print "" }
        printf "\033[38;2;120;220;180mT\033[38;5;208mI\033[34mB\033[0m" }'; while :; do sleep 3600; done"#;

/// Every size of a drag reaches the daemon while the terminal reads nothing.
/// Once it reads again it gets the last size's picture, not a backlog.
#[test]
fn a_terminal_that_stopped_reading_during_a_drag_gets_only_the_last_size() {
    const STEPS: u16 = 12;
    const LAST: (u16, u16) = (200, 60);
    let h = Harness::new();
    h.create_session_running("drag-stalled", COLOURED_SCREEN);
    let mut client = AttachedClient::spawn(&h, "drag-stalled");
    client.wait_until_drawing();
    client.stop_reading();
    drain(&client.master, &client.seen);
    let before_drag = client.seen().len();

    for step in 1..=STEPS {
        let (cols, rows) = (
            100 + (LAST.0 - 100) * step / STEPS,
            30 + (LAST.1 - 30) * step / STEPS,
        );
        client.resize(cols, rows);
        assert!(
            poll_until(BUDGET, || h.client_size() == Some((cols, rows))),
            "the daemon never heard of {cols}x{rows}"
        );
        // The first size's frame has to be what fills the pty.
        assert!(
            poll_until(BUDGET, || unread_by_terminal(&client) > 0),
            "nothing waited for the terminal; this test proves nothing"
        );
    }

    client.reader = Some(Reader::spawn(&client.master, client.seen.clone()));
    let last_row = format!("\x1b[{};1H", LAST.1).into_bytes();
    let picture = |seen: &[u8]| {
        let drag = &seen[before_drag..];
        let row = drag.windows(last_row.len()).position(|w| w == last_row)?;
        let end = drag[row..]
            .windows(SYNC_END.len())
            .position(|w| w == SYNC_END)?;
        Some(drag[..row + end + SYNC_END.len()].to_vec())
    };
    let drag = poll(BUDGET, || picture(&lock(&client.seen)))
        .expect("the last size was never drawn to its bottom row");

    let begins = drag
        .windows(SYNC_BEGIN.len())
        .rposition(|w| w == SYNC_BEGIN)
        .expect("a frame");
    let mut screen = shux_vt::VirtualTerminal::new(LAST.1.into(), LAST.0.into());
    screen.process(&drag[begins..]);
    let text = screen.capture_text(None);
    assert_eq!(text.lines().count(), usize::from(LAST.1), "{text}");
    assert!(text.lines().all(|line| !line.trim().is_empty()), "{text}");
    // The frame the stall caught, and the last one.
    let frames = drag
        .windows(SYNC_END.len())
        .filter(|w| *w == SYNC_END)
        .count();
    assert_eq!(frames, 2, "{} bytes of old frames came first", drag.len());
}

/// A size that came and went while a frame was being written may have clipped
/// what was drawn of it, so the client asks for a whole frame, though its size
/// is the one it reported last.
#[tokio::test]
async fn a_size_that_passes_inside_a_frame_asks_for_a_whole_one() {
    let h = Harness::new();
    let listener = h.stand_in_attach("passing-size").await;
    let mut client = AttachedClient::spawn(&h, "passing-size");
    let deadline = shux_testkit::Deadline::start();
    let (stream, _) = deadline
        .run(listener.accept())
        .await
        .expect("the client never connected")
        .expect("accept");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    deadline
        .run(framed.next())
        .await
        .expect("no hello")
        .expect("closed before the hello")
        .expect("read hello");
    let ready = AttachReady::Ok {
        session_id: "stand-in".into(),
        session_name: "passing-size".into(),
        active_window_id: "stand-in".into(),
        active_pane_id: "stand-in".into(),
        protocol: ATTACH_PROTOCOL_VERSION,
        plain: false,
        read_only: false,
        resize_sync: true,
        key_mode: false,
    };
    let encode = |frame: &AttachServerFrame| Bytes::from(serde_json::to_vec(frame).unwrap());
    let render = |number, drawn: &[u8]| {
        encode(&AttachServerFrame::Render {
            data: BASE64.encode([SYNC_BEGIN, drawn, SYNC_END].concat()),
            frame: Some(number),
        })
    };
    let first = b"\x1b[38;2;120;220;180mFIRST";
    for bytes in [
        Bytes::from(serde_json::to_vec(&ready).unwrap()),
        render(1, first),
    ] {
        framed.send(bytes).await.expect("send the first frame");
    }
    assert!(
        poll_until(BUDGET, || find(&client.seen(), first)),
        "the first frame was never drawn"
    );
    client.stop_reading();
    drain(&client.master, &client.seen);

    client.resize(200, 60);
    let reported = next_resize(&mut framed, &deadline).await;
    assert_eq!((reported.0, reported.1), (200, 60));
    // Far more than a pty holds, so part of it unread means the client is mid-write.
    const STALLED_BYTES: usize = 1024 * 1024;
    let accepted = AttachServerFrame::Resized {
        cols: 200,
        rows: 60,
        sequence: reported.2,
    };
    for bytes in [encode(&accepted), render(2, &vec![b'x'; STALLED_BYTES])] {
        framed.send(bytes).await.expect("send the frame of 200x60");
    }
    assert!(
        poll_until(BUDGET, || unread_by_terminal(&client) > 0),
        "nothing waited for the terminal; this test proves nothing"
    );

    // Stopped, the client learns of both sizes from one signal.
    let pid = Pid::from_raw(client.child.id() as i32);
    kill(pid, Signal::SIGSTOP).expect("stop the client");
    assert_eq!(
        waitpid(pid, Some(WaitPidFlag::WUNTRACED)),
        Ok(WaitStatus::Stopped(pid, Signal::SIGSTOP))
    );
    client.resize(100, 30);
    client.resize(200, 60);
    kill(pid, Signal::SIGCONT).expect("continue the client");
    assert_eq!(
        next_resize(&mut framed, &deadline).await,
        (200, 60, reported.2.map(|sequence| sequence + 1))
    );
}

/// The next size the client reports: columns, rows and its number.
async fn next_resize(
    framed: &mut Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
    deadline: &shux_testkit::Deadline,
) -> (u16, u16, Option<u64>) {
    loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("the client reported no size")
            .expect("the client hung up")
            .expect("read frame");
        if let Ok(AttachClientFrame::Resize {
            cols,
            rows,
            sequence,
            ..
        }) = serde_json::from_slice(&frame)
        {
            return (cols, rows, sequence);
        }
    }
}

/// Output queued behind the PTY that the terminal has not read. macOS only:
/// Linux reports 0 for a PTY slave whatever is queued.
#[cfg(target_os = "macos")]
fn unread_output(slave: &OwnedFd) -> usize {
    let mut queued: nix::libc::c_int = 0;
    // SAFETY: TIOCOUTQ writes one int through a pointer to a live local.
    let ok = unsafe { nix::libc::ioctl(slave.as_raw_fd(), nix::libc::TIOCOUTQ, &mut queued) };
    assert_eq!(ok, 0, "TIOCOUTQ: {}", std::io::Error::last_os_error());
    usize::try_from(queued).unwrap_or(0)
}

/// A signal that lands while the client is already restoring the terminal,
/// after its session ended, with the terminal no longer reading: the restore
/// is stuck waiting on the terminal, and the signal must still end the client.
/// macOS only: there a process exiting with unread output on its controlling
/// terminal waits for it to drain; Linux exits regardless.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_signal_during_the_restore_ends_a_client_whose_terminal_stopped_reading() {
    let h = Harness::new();
    let listener = h.stand_in_attach("sig-restoring").await;

    let mut client = AttachedClient::spawn(&h, "sig-restoring");
    let before = client.initial.clone();
    let (stream, _) = tokio::time::timeout(BUDGET, listener.accept())
        .await
        .expect("the client never connected")
        .expect("accept");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    tokio::time::timeout(BUDGET, framed.next())
        .await
        .expect("no hello")
        .expect("closed before the hello")
        .expect("read hello");
    let send = |frame: &AttachServerFrame| Bytes::from(serde_json::to_vec(frame).unwrap());
    let ready = AttachReady::Ok {
        session_id: "stand-in".into(),
        session_name: "sig-restoring".into(),
        active_window_id: "stand-in".into(),
        active_pane_id: "stand-in".into(),
        protocol: ATTACH_PROTOCOL_VERSION,
        plain: false,
        read_only: false,
        resize_sync: false,
        key_mode: false,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&ready).unwrap()))
        .await
        .expect("send ready");
    // A frame the client draws once it is in its loop, past everything it
    // writes on the way in.
    let marker = format!("RESTORE-{}\x1b[0m", std::process::id());
    framed
        .send(send(&AttachServerFrame::Render {
            data: BASE64.encode(format!("\x1b[38;2;1;2;3m{marker}")),
            frame: None,
        }))
        .await
        .expect("send render");
    assert!(
        poll_until(BUDGET, || find(&client.seen(), marker.as_bytes())),
        "the client never drew the marker frame"
    );
    client.stop_reading();
    assert_eq!(
        unread_output(&client._slave),
        0,
        "precondition: the client wrote after its marker frame"
    );

    framed
        .send(send(&AttachServerFrame::SessionEnded {
            reason: "test".into(),
        }))
        .await
        .expect("send session ended");
    // The restore's sequences fit; its drain then waits on a terminal that
    // will never read them.
    assert!(
        poll_until(BUDGET, || unread_output(&client._slave) > 0),
        "the client never began restoring the terminal"
    );
    kill(Pid::from_raw(client.child.id() as i32), Signal::SIGTERM).expect("signal attach");
    let status = client
        .exit_status()
        .expect("a client stuck restoring its terminal ignored SIGTERM");
    let after = client.termios();
    assert_eq!(
        after.local_flags, before.local_flags,
        "local flags not restored"
    );
    assert_eq!(
        status.signal(),
        Some(Signal::SIGTERM as i32),
        "got {status}"
    );
}

/// A terminal resized while the client is still handshaking: the daemon must
/// hear the new size, or the client draws at a size nothing asked for until
/// the next resize. A stand-in attach socket holds the client at that point.
#[tokio::test]
async fn a_resize_during_the_handshake_reaches_the_daemon() {
    let h = Harness::new();
    let listener = h.stand_in_attach("resize-handshake").await;

    let client = AttachedClient::spawn(&h, "resize-handshake");
    let (stream, _) = tokio::time::timeout(BUDGET, listener.accept())
        .await
        .expect("the client never connected")
        .expect("accept");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    let hello = tokio::time::timeout(BUDGET, framed.next())
        .await
        .expect("no hello")
        .expect("closed before the hello")
        .expect("read hello");
    let hello: AttachHello = serde_json::from_slice(&hello).expect("parse hello");
    assert_eq!(
        (hello.cols, hello.rows),
        (100, 30),
        "the PTY's size at spawn"
    );

    let resized = nix::pty::Winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ only reads `resized`, which outlives the call.
    let rc = unsafe { libc::ioctl(client.master.as_raw_fd(), libc::TIOCSWINSZ, &resized) };
    assert_eq!(rc, 0, "TIOCSWINSZ: {}", std::io::Error::last_os_error());

    let ready = AttachReady::Ok {
        session_id: "stand-in".into(),
        session_name: "resize-handshake".into(),
        active_window_id: "stand-in".into(),
        active_pane_id: "stand-in".into(),
        protocol: ATTACH_PROTOCOL_VERSION,
        plain: false,
        read_only: false,
        resize_sync: true,
        key_mode: false,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&ready).unwrap()))
        .await
        .expect("send ready");

    let deadline = shux_testkit::Deadline::start();
    loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("the client never reported the size it was resized to")
            .expect("the client hung up")
            .expect("read frame");
        if let Ok(AttachClientFrame::Resize { cols, rows, .. }) = serde_json::from_slice(&frame) {
            assert_eq!((cols, rows), (120, 40));
            break;
        }
    }

    // Two resizes back to back once running: the last one is what sticks.
    for (cols, rows) in [(130, 45), (140, 50)] {
        client.resize(cols, rows);
    }
    let sequence = loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("the client never reported its final size")
            .expect("the client hung up")
            .expect("read frame");
        if let Ok(AttachClientFrame::Resize {
            cols,
            rows,
            sequence: Some(sequence),
            ..
        }) = serde_json::from_slice(&frame)
            && (cols, rows) == (140, 50)
        {
            break sequence;
        }
    };

    // The emulator can report pixel geometry again after the cell resize.
    // The original resize still awaits its full frame. CellPixels fences
    // the signal without letting the daemon acknowledge the resize yet.
    let pixels = nix::pty::Winsize {
        ws_row: 50,
        ws_col: 140,
        ws_xpixel: 1260,
        ws_ypixel: 950,
    };
    // SAFETY: TIOCSWINSZ only reads `pixels`, which outlives the call.
    let rc = unsafe { libc::ioctl(client.master.as_raw_fd(), libc::TIOCSWINSZ, &pixels) };
    assert_eq!(rc, 0, "TIOCSWINSZ: {}", std::io::Error::last_os_error());
    loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("the client never processed the pixel resize")
            .expect("the client hung up")
            .expect("read frame");
        match serde_json::from_slice(&frame).expect("parse client frame") {
            AttachClientFrame::CellPixels { width, height } => {
                assert_eq!((width, height), (9, 19));
                break;
            }
            AttachClientFrame::Resize { sequence: next, .. } => {
                panic!("the pixel resize replaced pending receipt {sequence} with {next:?}");
            }
            _ => {}
        }
    }

    let render = |frame, marker| AttachServerFrame::Render {
        data: BASE64.encode(format!("\x1b[?2026h{marker}\x1b[?2026l")),
        frame: Some(frame),
    };
    for frame in [
        render(1, "OLD-GEOMETRY"),
        AttachServerFrame::Resized {
            cols: 140,
            rows: 50,
            sequence: Some(sequence - 1),
        },
        render(2, "INTERMEDIATE-GEOMETRY"),
        AttachServerFrame::Resized {
            cols: 140,
            rows: 50,
            sequence: Some(sequence),
        },
        AttachServerFrame::Ping,
    ] {
        framed
            .send(Bytes::from(serde_json::to_vec(&frame).unwrap()))
            .await
            .expect("acknowledge resize without painting");
    }
    loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("no pong after resize acknowledgement")
            .expect("the client hung up")
            .expect("read frame");
        if matches!(serde_json::from_slice(&frame), Ok(AttachClientFrame::Pong)) {
            break;
        }
    }

    let pixels = nix::pty::Winsize {
        ws_xpixel: 1400,
        ..pixels
    };
    // SAFETY: TIOCSWINSZ only reads `pixels`, which outlives the call.
    let rc = unsafe { libc::ioctl(client.master.as_raw_fd(), libc::TIOCSWINSZ, &pixels) };
    assert_eq!(rc, 0, "TIOCSWINSZ: {}", std::io::Error::last_os_error());
    loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("the client never processed the pixel resize after acknowledgement")
            .expect("the client hung up")
            .expect("read frame");
        match serde_json::from_slice(&frame).expect("parse client frame") {
            AttachClientFrame::CellPixels { width, height } => {
                assert_eq!((width, height), (10, 19));
                break;
            }
            AttachClientFrame::Resize { sequence: next, .. } => {
                panic!(
                    "the pixel resize invalidated acknowledged but unpainted receipt {sequence} with {next:?}"
                );
            }
            _ => {}
        }
    }

    framed
        .send(Bytes::from(
            serde_json::to_vec(&render(3, "CURRENT-GEOMETRY")).unwrap(),
        ))
        .await
        .expect("send current geometry");
    assert!(poll_until(BUDGET, || find(
        &client.seen(),
        b"CURRENT-GEOMETRY\x1b[?2026l"
    )));
    let seen = client.seen();
    assert!(!find(&seen, b"OLD-GEOMETRY"));
    assert!(!find(&seen, b"INTERMEDIATE-GEOMETRY"));

    // CellPixels can answer an earlier SIGWINCH, leaving the last one to
    // land after the paint. Either it or this one opens a receipt; the other
    // is then a no-op until another numbered frame is painted.
    kill(Pid::from_raw(client.child.id() as i32), Signal::SIGWINCH).expect("signal attach");
    let repaint = loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("no receipt for a same-size signal after a paint")
            .expect("the client hung up")
            .expect("read frame");
        if let Ok(AttachClientFrame::Resize {
            cols,
            rows,
            sequence: next,
            written_frame,
        }) = serde_json::from_slice(&frame)
        {
            assert_eq!((cols, rows, written_frame), (140, 50, Some(3)));
            assert_eq!(next, Some(sequence + 1));
            break next;
        }
    };
    let resized = AttachServerFrame::Resized {
        cols: 140,
        rows: 50,
        sequence: repaint,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&resized).unwrap()))
        .await
        .expect("acknowledge the repaint");

    // The host can shrink after the first part of a frame reaches it.
    let first_part = AttachServerFrame::Render {
        data: BASE64.encode(b"\x1b[?2026hPARTIAL-"),
        frame: None,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&first_part).unwrap()))
        .await
        .expect("start a multipart update");
    assert!(poll_until(BUDGET, || find(&client.seen(), b"PARTIAL-")));

    let size = nix::pty::Winsize {
        ws_row: 27,
        ws_col: 114,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ only reads `size`, which outlives the call.
    let rc = unsafe { libc::ioctl(client.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
    assert_eq!(rc, 0, "TIOCSWINSZ: {}", std::io::Error::last_os_error());
    let sequence = loop {
        let frame = deadline
            .run(framed.next())
            .await
            .expect("no shrink receipt")
            .expect("the client hung up")
            .expect("read frame");
        if let Ok(AttachClientFrame::Resize {
            cols: 114,
            rows: 27,
            sequence: Some(sequence),
            written_frame,
        }) = serde_json::from_slice(&frame)
        {
            assert_eq!(
                written_frame,
                Some(3),
                "a partial update is not acknowledged"
            );
            break sequence;
        }
    };
    for frame in [
        AttachServerFrame::Render {
            data: BASE64.encode(b"TAIL\x1b[?2026l"),
            frame: Some(4),
        },
        AttachServerFrame::Resized {
            cols: 114,
            rows: 27,
            sequence: Some(sequence),
        },
        render(5, "REPAINTED-GEOMETRY"),
    ] {
        framed
            .send(Bytes::from(serde_json::to_vec(&frame).unwrap()))
            .await
            .expect("send replacement frame");
    }
    assert!(poll_until(BUDGET, || find(
        &client.seen(),
        b"REPAINTED-GEOMETRY\x1b[?2026l"
    )));
    assert!(
        find(
            &client.seen(),
            b"\x1b[?2026hPARTIAL-TAIL\x1b[?2026l\x1b[?2026hREPAINTED-GEOMETRY\x1b[?2026l"
        ),
        "the frame the resize landed in was not finished before the replacement"
    );
}

/// A daemon that drops the client mid-frame (as it does a viewer released
/// for not reading) reads as a lost connection, not a codec error.
#[tokio::test]
async fn a_connection_cut_mid_frame_is_reported_as_lost() {
    let h = Harness::new();
    let listener = h.stand_in_attach("cut-mid-frame").await;

    let mut client = AttachedClient::spawn(&h, "cut-mid-frame");
    let (stream, _) = tokio::time::timeout(BUDGET, listener.accept())
        .await
        .expect("the client never connected")
        .expect("accept");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    tokio::time::timeout(BUDGET, framed.next())
        .await
        .expect("no hello")
        .expect("closed before the hello")
        .expect("read hello");
    let ready = AttachReady::Ok {
        session_id: "stand-in".into(),
        session_name: "cut-mid-frame".into(),
        active_window_id: "stand-in".into(),
        active_pane_id: "stand-in".into(),
        protocol: ATTACH_PROTOCOL_VERSION,
        plain: false,
        read_only: false,
        resize_sync: false,
        key_mode: false,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&ready).unwrap()))
        .await
        .expect("send ready");
    // A length prefix promising more than ever arrives, then the hang-up.
    let mut stream = framed.into_inner();
    tokio::io::AsyncWriteExt::write_all(&mut stream, &[0, 0, 1, 0, b'{', b'"'])
        .await
        .expect("partial frame");
    drop(stream);

    client.wait_for_exit();
    let seen = String::from_utf8_lossy(&client.seen()).into_owned();
    assert!(
        seen.contains("connection to daemon lost") && !seen.contains("framing error"),
        "a hang-up mid-frame was reported as: {seen:?}"
    );
}

/// Issue #288: `--plain` against a daemon that does not confirm it refuses
/// before taking over the terminal, and says so with a failing exit status.
#[tokio::test]
async fn plain_unconfirmed_by_the_daemon_fails_without_touching_the_terminal() {
    let h = Harness::new();
    let listener = h.stand_in_attach("plain-refused").await;

    let mut client =
        AttachedClient::spawn_args(&h, &["session", "attach", "--plain", "plain-refused"]);
    let (stream, _) = tokio::time::timeout(BUDGET, listener.accept())
        .await
        .expect("the client never connected")
        .expect("accept");
    let mut framed = Framed::new(stream, shux_rpc::create_codec());
    let hello = tokio::time::timeout(BUDGET, framed.next())
        .await
        .expect("no hello")
        .expect("closed before the hello")
        .expect("read hello");
    let hello: AttachHello = serde_json::from_slice(&hello).expect("parse hello");
    assert!(hello.plain, "--plain was not asked for");
    // A daemon that predates `plain` answers without it.
    let ready = AttachReady::Ok {
        session_id: "stand-in".into(),
        session_name: "plain-refused".into(),
        active_window_id: "stand-in".into(),
        active_pane_id: "stand-in".into(),
        protocol: ATTACH_PROTOCOL_VERSION,
        plain: false,
        read_only: false,
        resize_sync: false,
        key_mode: false,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&ready).unwrap()))
        .await
        .expect("send ready");

    let status = client.wait_for_exit();
    let seen = client.seen();
    assert!(
        !status.success(),
        "a refused --plain attach exited {status:?}: {:?}",
        String::from_utf8_lossy(&seen)
    );
    assert!(
        !find(&seen, b"\x1b[?1049h"),
        "the terminal was taken over before the refusal"
    );
}

/// Issue #191: `--read-only` against a daemon that cannot promise it (a v1
/// daemon's refusal, or a v2 ready that omits `read_only` or says false)
/// fails before the terminal is touched, and sends the daemon nothing after
/// its hello: no key could have reached a pane.
#[tokio::test]
async fn read_only_unconfirmed_by_the_daemon_fails_without_touching_the_terminal() {
    let ok = |read_only: Option<bool>| {
        let mut ready = serde_json::json!({
            "kind": "ok", "session_id": "stand-in", "session_name": "ro-refused",
            "active_window_id": "stand-in", "active_pane_id": "stand-in",
            "protocol": ATTACH_PROTOCOL_VERSION,
        });
        if let Some(read_only) = read_only {
            ready["read_only"] = read_only.into();
        }
        ready
    };
    for (case, reply) in [
        (
            "a v1 daemon",
            serde_json::json!({ "kind": "error", "code": "protocol_mismatch",
                                "message": "client protocol 2 != server 1" }),
        ),
        ("read_only omitted", ok(None)),
        ("read_only false", ok(Some(false))),
    ] {
        let h = Harness::new();
        let listener = h.stand_in_attach("ro-refused").await;

        let mut client =
            AttachedClient::spawn_args(&h, &["session", "attach", "--read-only", "ro-refused"]);
        let (stream, _) = tokio::time::timeout(BUDGET, listener.accept())
            .await
            .expect("the client never connected")
            .expect("accept");
        let mut framed = Framed::new(stream, shux_rpc::create_codec());
        let hello = tokio::time::timeout(BUDGET, framed.next())
            .await
            .expect("no hello")
            .expect("closed before the hello")
            .expect("read hello");
        let hello: AttachHello = serde_json::from_slice(&hello).expect("parse hello");
        assert!(hello.read_only, "{case}: --read-only was not asked for");
        framed
            .send(Bytes::from(reply.to_string()))
            .await
            .expect("send ready");
        // Nothing more from the client: it hangs up.
        let after = tokio::time::timeout(BUDGET, framed.next())
            .await
            .expect("the client neither spoke nor hung up");
        assert!(
            after.as_ref().is_none_or(|f| f.is_err()),
            "{case}: the client sent a frame after the refusal: {after:?}"
        );

        let status = client.wait_for_exit();
        let seen = client.seen();
        assert!(
            !status.success(),
            "{case}: a refused --read-only attach exited {status:?}: {:?}",
            String::from_utf8_lossy(&seen)
        );
        assert!(
            !find(&seen, b"\x1b[?1049h") && !find(&seen, b"\x1b[?1000h"),
            "{case}: the terminal was taken over before the refusal"
        );
        assert!(
            String::from_utf8_lossy(&seen).contains("attach"),
            "{case}: no reason was given: {:?}",
            String::from_utf8_lossy(&seen)
        );
    }
}
