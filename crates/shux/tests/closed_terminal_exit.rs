//! A closed terminal ends shux where nothing else would: the attention screen
//! with SIGHUP ignored, and a redirected-input client, for which a plain open
//! of `/dev/tty` waits forever on macOS. Neither needs a daemon.

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};

use nix::fcntl::{F_SETFD, F_SETFL, FdFlag, OFlag, fcntl};
use shux_testkit::{BUDGET, poll, wait_for};

const SHUX: &str = env!("CARGO_BIN_EXE_shux");

struct Leader {
    child: Child,
    master: Option<File>,
    runtime: tempfile::TempDir,
}

impl Drop for Leader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A client that did not refuse has started a daemon.
        let pidfile = self.runtime.path().join("shux/shux.pid");
        if let Ok(pid) = std::fs::read_to_string(pidfile)
            && let Ok(pid) = pid.trim().parse()
        {
            shux_testkit::terminate(pid);
        }
    }
}

impl Leader {
    /// Runs `command` leading a session on a terminal of its own, with SIGHUP
    /// ignored. Its stdin is that terminal unless `stdin` says otherwise.
    fn spawn(mut command: Command, stdin: Option<Stdio>) -> Self {
        let runtime = tempfile::tempdir().expect("temp runtime dir");
        let size = nix::pty::Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = nix::pty::openpty(&size, None).expect("openpty");
        // Inherited, the child's own copy would keep the terminal alive.
        fcntl(&pty.master, F_SETFD(FdFlag::FD_CLOEXEC)).expect("close-on-exec");
        command
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_CONFIG_HOME", runtime.path().join("config"))
            .env("XDG_STATE_HOME", runtime.path().join("state"))
            .env("TERM", "xterm-256color")
            .env_remove("SHUX")
            .env_remove("SHUX_SOCKET")
            .env_remove("SHUX_REGISTRY_DIR")
            .env_remove("SHUX_PANE_ID")
            .stdin(stdin.unwrap_or_else(|| pty.slave.try_clone().expect("slave").into()))
            .stdout(pty.slave);
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid()?;
                if libc::ioctl(1, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        }
        Self {
            child: command.spawn().expect("spawn"),
            master: Some(pty.master.into()),
            runtime,
        }
    }

    /// Reads the terminal until the attention screen has drawn its key bar.
    fn wait_until_drawn(&self) {
        let master = self.master.as_ref().expect("open terminal");
        fcntl(master, F_SETFL(OFlag::O_NONBLOCK)).expect("nonblocking");
        let mut terminal = master;
        let mut drawn = Vec::new();
        wait_for("the attention screen", || {
            let mut chunk = [0; 4096];
            while let Ok(n @ 1..) = terminal.read(&mut chunk) {
                drawn.extend_from_slice(&chunk[..n]);
            }
            drawn.windows(5).any(|w| w == b"close").then_some(())
        });
    }

    /// Closes the terminal and waits for the process to end.
    fn close_terminal(&mut self) -> ExitStatus {
        drop(self.master.take());
        poll(BUDGET, || self.child.try_wait().expect("try_wait"))
            .expect("still running after its terminal closed")
    }
}

fn attention(command: Command, stdin: Option<Stdio>) {
    let mut shux = Leader::spawn(command, stdin);
    shux.wait_until_drawn();
    shux.close_terminal();
}

fn shux_attention() -> Command {
    let mut command = Command::new(SHUX);
    command.arg("attention");
    command
}

#[test]
fn the_attention_screen_exits_when_its_terminal_closes() {
    attention(shux_attention(), None);
}

#[test]
fn the_attention_screen_with_redirected_input_exits_when_its_terminal_closes() {
    attention(shux_attention(), Some(Stdio::null()));
}

/// Its stdout is `/dev/tty`, which macOS polls as invalid: only stdin can say.
#[test]
fn the_attention_screen_drawing_on_dev_tty_exits_when_its_terminal_closes() {
    let mut sh = Command::new("/bin/sh");
    sh.args(["-c", r#"exec "$0" attention >/dev/tty"#, SHUX]);
    attention(sh, None);
}

const CHILD: &str = "SHUX_TEST_CLOSED_TERMINAL";

/// In the test binary re-run by [`refuses_a_closed_terminal`]: the session
/// leader, which becomes the client once its terminal has closed.
fn become_the_client_if_asked() {
    if let Ok(input) = std::env::var(CHILD) {
        // Opened now: once the terminal has closed the open would not return.
        let input = Stdio::from(File::open(input).expect("open the client's stdin"));
        std::io::stderr().write_all(b"\n").expect("say ready");
        // Ends, with EOF or EIO, when the parent closes the master.
        let _ = std::io::stdin().read(&mut [0]);
        let failed = Command::new(SHUX)
            .args(["session", "create", "s", "--ensure"])
            .stdin(input)
            .exec();
        panic!("exec shux: {failed}");
    }
}

/// Runs a client with `input` as its stdin on a terminal that has closed.
fn refuses_a_closed_terminal(test: &str, input: &str) {
    let mut command = Command::new(std::env::current_exe().expect("this test binary"));
    command
        .args(["--exact", "--nocapture", test])
        .env(CHILD, input)
        .stderr(Stdio::piped());
    let mut shux = Leader::spawn(command, None);
    let mut stderr = shux.child.stderr.take().expect("stderr");
    stderr.read_exact(&mut [0]).expect("the leader is ready");
    let status = shux.close_terminal();
    let mut said = String::new();
    stderr.read_to_string(&mut said).expect("read stderr");
    assert_eq!(status.code(), Some(1), "{said}");
    assert!(said.contains("needs a terminal"), "{said}");
}

/// Red only on macOS, where the open waits.
#[test]
fn a_redirected_input_client_refuses_a_terminal_that_has_closed() {
    become_the_client_if_asked();
    refuses_a_closed_terminal(
        "a_redirected_input_client_refuses_a_terminal_that_has_closed",
        "/dev/null",
    );
}

/// Its stdin is a terminal, but one macOS polls as invalid.
#[test]
fn a_client_reading_dev_tty_refuses_a_terminal_that_has_closed() {
    become_the_client_if_asked();
    refuses_a_closed_terminal(
        "a_client_reading_dev_tty_refuses_a_terminal_that_has_closed",
        "/dev/tty",
    );
}
