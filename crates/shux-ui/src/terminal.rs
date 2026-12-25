//! Terminal state management: raw mode, alternate screen, cleanup.
//!
//! [`TerminalGuard`] uses RAII to ensure the user's terminal is always
//! restored to its original state, even after a panic.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::libc;
use nix::sys::signal::Signal;

use crossterm::{
    Command, cursor,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        self, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    },
};

/// Tracks the state of the host terminal so we can restore it correctly
/// on exit, even after a panic.
pub struct TerminalGuard {
    raw_mode_enabled: bool,
    alternate_screen: bool,
    mouse_capture: bool,
    bracketed_paste: bool,
    focus_change: bool,
    /// Off for a plain attach, which never styled the cursor: then `leave`
    /// restores no shape or colour the user may have set themselves.
    restore_cursor_style: bool,
    /// Cleared by the first `leave`, so a later `leave` or `Drop` writes nothing.
    active: bool,
}

impl TerminalGuard {
    /// Enter the TUI state: raw mode + alternate screen.
    /// Returns a guard that will restore the terminal on drop.
    pub fn enter() -> io::Result<Self> {
        let mut guard = Self {
            raw_mode_enabled: false,
            alternate_screen: false,
            mouse_capture: false,
            bracketed_paste: false,
            focus_change: false,
            restore_cursor_style: true,
            active: true,
        };

        // Order matters: enable raw mode first so that escape sequences
        // for alternate screen are not echoed as text.
        enable_raw_mode()?;
        guard.raw_mode_enabled = true;

        // Switch to alternate screen (preserves the user's scrollback)
        execute!(io::stdout(), EnterAlternateScreen)?;
        guard.alternate_screen = true;

        // Enable only the mouse modes shux consumes: press/release,
        // button-drag, and SGR coordinates. Crossterm's
        // EnableMouseCapture also enables ?1003 any-motion tracking,
        // which shux does not use and which makes native
        // modifier-drag selection less reliable in common terminals.
        execute!(io::stdout(), EnableButtonMouseCapture)?;
        guard.mouse_capture = true;

        // A terminal marks a paste only when asked; unmarked, a paste is
        // indistinguishable from typing and its keys reach shux's bindings.
        execute!(io::stdout(), EnableBracketedPaste)?;
        guard.bracketed_paste = true;

        // Ask the outer terminal for focus-in/focus-out events (DEC mode 1004)
        // so panes whose apps opted into mode 1004 receive them.
        execute!(io::stdout(), EnableFocusChange)?;
        guard.focus_change = true;

        // An entry of our own on the kitty protocol's stack, for the daemon to
        // set to the focused pane's modes, over whatever the shell had.
        // Terminals without the protocol ignore it.
        KEYBOARD_PUSHED.store(true, Ordering::SeqCst);
        execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::empty())
        )?;

        Ok(guard)
    }

    /// Restore the terminal to its original state. This is also called
    /// automatically by Drop, but calling it explicitly allows error handling.
    pub fn leave(&mut self) -> io::Result<()> {
        self.leave_to(&mut io::stdout(), drain_stdout);
        Ok(())
    }

    fn leave_to(&mut self, out: &mut impl io::Write, drain: impl FnOnce()) {
        if !std::mem::replace(&mut self.active, false) {
            return;
        }
        // An exit can land between the parts of a frame, leaving an APC
        // string, a synchronized update or a link open; close them first.
        let _ = execute!(out, CloseInterruptedFrame);
        if self.focus_change {
            let _ = execute!(out, DisableFocusChange);
        }
        restore_keyboard(out);
        if self.bracketed_paste {
            let _ = execute!(out, DisableBracketedPaste);
        }
        if self.mouse_capture {
            let _ = execute!(out, DisableMouseCapture);
        }
        if self.alternate_screen {
            let _ = execute!(out, LeaveAlternateScreen);
        }
        if self.raw_mode_enabled {
            let _ = disable_raw_mode();
        }

        self.restore_cursor(out);
        drain();
    }

    /// A plain attach: no cursor shape or colour was ever sent, so none is
    /// reset on the way out.
    pub fn leave_cursor_style(&mut self) {
        self.restore_cursor_style = false;
    }

    /// Undo a pane's custom cursor shape or OSC 12 colour, and show it.
    fn restore_cursor(&self, out: &mut impl io::Write) {
        if self.restore_cursor_style {
            let _ = execute!(out, cursor::SetCursorStyle::DefaultUserShape);
            let _ = execute!(out, ResetCursorColor);
        }
        let _ = execute!(out, cursor::Show);
    }

    /// Restore without waiting on stdout, for an exit that must happen even
    /// when the terminal has stopped reading and another thread holds stdout
    /// blocked mid-write. Termios needs no stdout lock, so it is restored
    /// first; the escape sequences follow from a helper thread for at most
    /// `timeout`. Past it, the output the terminal never read is discarded:
    /// a process exiting with output queued on its terminal waits in the
    /// kernel for it to drain, which a terminal that stopped reading never
    /// lets happen, not even after SIGKILL.
    pub fn leave_bounded(self, timeout: Duration) {
        let done = self.restore_in_background(io::stdout(), drain_stdout);
        if done.recv_timeout(timeout).is_err() {
            discard_unread_output(timeout);
        }
    }

    fn restore_in_background<W: io::Write + Send + 'static>(
        mut self,
        mut out: W,
        drain: impl FnOnce() + Send + 'static,
    ) -> std::sync::mpsc::Receiver<W> {
        if self.raw_mode_enabled {
            let _ = disable_raw_mode();
            self.raw_mode_enabled = false;
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            self.leave_to(&mut out, drain);
            let _ = done_tx.send(out);
        });
        done_rx
    }

    /// Query the current terminal size.
    pub fn size() -> io::Result<(u16, u16)> {
        size()
    }
}

/// Whether a guard pushed its keyboard entry and nothing popped it yet: the
/// panic hook has no guard to ask, and must not pop the shell's own.
static KEYBOARD_PUSHED: AtomicBool = AtomicBool::new(false);

/// Back to the keyboard modes the shell had. Before leaving the alternate
/// screen, which has a kitty stack of its own.
fn restore_keyboard(out: &mut impl io::Write) {
    if KEYBOARD_PUSHED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, ResetKeyModes, PopKeyboardEnhancementFlags);
    }
}

fn drain_stdout() {
    // macOS discards unread output when the terminal's session leader exits.
    let _ = nix::sys::termios::tcdrain(io::stdout());
}

/// Columns and rows of the terminal drawn on; see [`window_size`].
pub fn size() -> io::Result<(u16, u16)> {
    match stdout_size() {
        Some(w) => Ok((w.columns, w.rows)),
        None => terminal::size(),
    }
}

/// The size of the terminal drawn on: stdout's when it is one with a size,
/// else crossterm's answer. crossterm asks `/dev/tty` first, which is another
/// terminal when stdout is not the controlling one.
pub fn window_size() -> io::Result<terminal::WindowSize> {
    stdout_size().map_or_else(terminal::window_size, Ok)
}

fn stdout_size() -> Option<terminal::WindowSize> {
    use std::io::IsTerminal;
    if !io::stdout().is_terminal() {
        return None;
    }
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ fills the winsize it is given and nothing else.
    let measured = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } != -1;
    // A terminal nobody has sized yet reports 0x0.
    (measured && ws.ws_row > 0 && ws.ws_col > 0).then_some(terminal::WindowSize {
        rows: ws.ws_row,
        columns: ws.ws_col,
        width: ws.ws_xpixel,
        height: ws.ws_ypixel,
    })
}

/// Point stdout and stderr at `/dev/null`, so nothing more reaches the
/// terminal, discarding what it holds unread meanwhile, for at most `budget`.
/// Repointing waits for a write still blocked on the terminal, and that write
/// moves only as its output is discarded: so the two run side by side. The
/// terminal is reached through stdout, never by opening `/dev/tty`: on macOS
/// that open can wait forever once the terminal has hung up.
pub(crate) fn discard_unread_output(budget: Duration) {
    use nix::sys::termios::{FlushArg, tcflush};
    use std::os::fd::{AsFd, AsRawFd};
    let (Ok(tty), Ok(null)) = (
        io::stdout().as_fd().try_clone_to_owned(),
        std::fs::OpenOptions::new().write(true).open("/dev/null"),
    ) else {
        return;
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for fd in [nix::libc::STDOUT_FILENO, nix::libc::STDERR_FILENO] {
            // SAFETY: dup2 swaps what the descriptor names atomically; both
            // are open, and Rust holds no handle that owns either.
            unsafe { nix::libc::dup2(null.as_raw_fd(), fd) };
        }
        let _ = done_tx.send(());
    });
    let deadline = std::time::Instant::now() + budget;
    loop {
        let _ = tcflush(&tty, FlushArg::TCOFLUSH);
        let repointed = done_rx.recv_timeout(Duration::from_millis(5)).is_ok();
        if repointed || std::time::Instant::now() >= deadline {
            let _ = tcflush(&tty, FlushArg::TCOFLUSH);
            return;
        }
    }
}

struct ResetCursorColor;

struct CloseInterruptedFrame;

impl Command for CloseInterruptedFrame {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b\\\x1b[?2026l\x1b]8;;\x1b\\\x1b[?7h")
    }
}

/// Our own entry on the kitty stack emptied, then DECCKM, DECKPAM and
/// modifyOtherKeys off, which have no stack. A terminal that does not know the
/// last one can read it as "underline", hence the SGR reset.
pub(crate) const PLAIN_KEYS: &str = "\x1b[=0;1u\x1b[?1l\x1b>\x1b[>4m\x1b[m";

struct ResetKeyModes;

impl Command for ResetKeyModes {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str(PLAIN_KEYS)
    }
}

impl Command for ResetCursorColor {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b]112\x1b\\")
    }
}

/// Mouse capture profile used by shux attach.
///
/// Crossterm's `EnableMouseCapture` intentionally turns on every
/// common xterm mouse mode, including `?1003h` any-motion. shux only
/// needs button press/release and button-held drags for pane focus and
/// border resize, so avoid any-motion to keep host-terminal selection
/// escape hatches (Shift/Option drag, depending on terminal) working
/// where the terminal supports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EnableButtonMouseCapture;

impl Command for EnableButtonMouseCapture {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str(concat!(
            "\x1b[?1000h", // normal tracking: button press/release
            "\x1b[?1002h", // button-event tracking: drag while pressed
            "\x1b[?1006h", // SGR coordinates for large terminals
        ))
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        // Match crossterm's Windows fallback; the ANSI profile above
        // only applies on terminals that understand xterm modes.
        crossterm::event::EnableMouseCapture.execute_winapi()
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Best-effort restore on drop. Errors are silently ignored because
        // we may be in a panic handler and cannot propagate errors.
        let _ = self.leave();
    }
}

/// Install a panic hook that restores the terminal before printing the
/// panic message. Without this, a panic leaves the terminal in raw mode
/// and the error message is invisible.
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_after_panic(&mut io::stdout());
        // Now print the panic info on the restored terminal
        default_hook(info);
    }));
}

/// Best-effort, with no record of what was entered: a panic can land anywhere.
fn restore_after_panic(out: &mut impl io::Write) {
    let _ = execute!(out, CloseInterruptedFrame);
    let _ = disable_raw_mode();
    restore_keyboard(out);
    let _ = execute!(out, LeaveAlternateScreen);
    let _ = execute!(out, DisableFocusChange);
    let _ = execute!(out, DisableBracketedPaste);
    let _ = execute!(out, DisableMouseCapture);
    let _ = execute!(out, cursor::SetCursorStyle::DefaultUserShape);
    let _ = execute!(out, ResetCursorColor);
    let _ = execute!(out, cursor::Show);
}

/// The signals that end a TUI client. Their default action would kill the
/// process with the terminal still raw, so they are caught instead: the
/// caller restores the terminal and then re-raises.
///
/// Install BEFORE [`TerminalGuard::enter`], and keep [`ShutdownSignals::recv`]
/// in the select for as long as the terminal is raw. Dropping it hands back the
/// actions the process had before, so nothing after an attach can swallow a
/// signal. A signal the process inherited as ignored, as under `nohup`, is left
/// ignored.
pub struct ShutdownSignals {
    streams: [Option<tokio::signal::unix::Signal>; 4],
    _previous: PreviousActions,
}

const SHUTDOWN_SIGNALS: [Signal; 4] = [
    Signal::SIGTERM,
    Signal::SIGINT,
    Signal::SIGHUP,
    Signal::SIGQUIT,
];

/// tokio claims a signal for the life of the process, so a second install,
/// after the first handed the actions back, would catch nothing.
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Put back on drop, including when an install fails partway.
struct PreviousActions([libc::sigaction; 4]);

impl Drop for PreviousActions {
    fn drop(&mut self) {
        for (sig, action) in SHUTDOWN_SIGNALS.iter().zip(&self.0) {
            // SAFETY: `action` is what the kernel reported for this signal.
            unsafe { libc::sigaction(*sig as libc::c_int, action, std::ptr::null_mut()) };
        }
    }
}

fn current_action(sig: Signal) -> libc::sigaction {
    // SAFETY: a null new action only reads the current one, and a zeroed
    // sigaction is a valid SIG_DFL if the read fails.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig as libc::c_int, std::ptr::null(), &mut old);
        old
    }
}

impl ShutdownSignals {
    /// Once per process; a second call is an error.
    pub fn install() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        if INSTALLED.swap(true, Ordering::SeqCst) {
            return Err(io::Error::other(
                "shutdown signals can be installed once per process",
            ));
        }
        let previous = PreviousActions(SHUTDOWN_SIGNALS.map(current_action));
        let mut streams = [None, None, None, None];
        for ((slot, sig), old) in streams.iter_mut().zip(SHUTDOWN_SIGNALS).zip(&previous.0) {
            if old.sa_sigaction != libc::SIG_IGN {
                *slot = Some(signal(SignalKind::from_raw(sig as i32))?);
            }
        }
        Ok(Self {
            streams,
            _previous: previous,
        })
    }

    /// Resolves with the raw number of the first shutdown signal received.
    pub async fn recv(&mut self) -> i32 {
        async fn next(stream: &mut Option<tokio::signal::unix::Signal>) {
            match stream {
                Some(stream) => {
                    stream.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        let [a, b, c, d] = &mut self.streams;
        let index = tokio::select! {
            _ = next(a) => 0,
            _ = next(b) => 1,
            _ = next(c) => 2,
            _ = next(d) => 3,
        };
        let signo = SHUTDOWN_SIGNALS[index] as i32;
        tracing::info!(signo, "client: shutdown signal");
        signo
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held by each test of `KEYBOARD_PUSHED`: `cargo test` runs them together.
    static PUSHED: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn the_signal_restore_worker_writes_the_screen_reset() {
        let _held = PUSHED.lock().unwrap();
        KEYBOARD_PUSHED.store(true, Ordering::SeqCst);
        let guard = TerminalGuard {
            raw_mode_enabled: false,
            alternate_screen: true,
            mouse_capture: true,
            bracketed_paste: true,
            focus_change: true,
            restore_cursor_style: true,
            active: true,
        };
        let restored = guard.restore_in_background(Vec::new(), || {});
        let output = String::from_utf8(restored.recv().expect("terminal restore worker")).unwrap();
        let (before, after) = output
            .split_once("\x1b[?1049l")
            .expect("leave alternate screen");
        for sequence in [
            "\x1b]8;;\x1b\\",
            "\x1b[<1u",
            "\x1b[?1l\x1b>\x1b[>4m",
            "\x1b[?1000l",
            "\x1b[?1004l",
            "\x1b[?2004l",
        ] {
            assert!(
                before.contains(sequence),
                "missing {sequence:?}: {output:?}"
            );
        }
        assert!(
            after.contains("\x1b[?25h"),
            "cursor stayed hidden: {output:?}"
        );
    }

    #[test]
    fn test_terminal_guard_is_send() {
        // Verify TerminalGuard can be sent across threads (needed for
        // tokio tasks)
        fn assert_send<T: Send>() {}
        assert_send::<TerminalGuard>();
    }

    #[test]
    fn button_mouse_capture_does_not_enable_any_motion() {
        let mut ansi = String::new();
        EnableButtonMouseCapture.write_ansi(&mut ansi).unwrap();
        assert!(ansi.contains("\x1b[?1000h"));
        assert!(ansi.contains("\x1b[?1002h"));
        assert!(ansi.contains("\x1b[?1006h"));
        assert!(
            !ansi.contains("\x1b[?1003h"),
            "shux should not enable any-motion tracking"
        );
    }

    #[test]
    fn a_plain_attach_leaves_the_cursor_style_alone() {
        let mut guard = TerminalGuard {
            raw_mode_enabled: false,
            alternate_screen: false,
            mouse_capture: false,
            bracketed_paste: false,
            focus_change: false,
            restore_cursor_style: true,
            active: false,
        };
        let restored = |guard: &TerminalGuard| {
            let mut out = Vec::new();
            guard.restore_cursor(&mut out);
            String::from_utf8(out).unwrap()
        };
        assert!(restored(&guard).contains(" q") && restored(&guard).contains("\x1b]112"));
        guard.leave_cursor_style();
        let plain = restored(&guard);
        assert!(
            !plain.contains(" q") && !plain.contains("\x1b]112"),
            "{plain:?}"
        );
        assert!(plain.contains("\x1b[?25h"), "the cursor was left hidden");
    }

    #[test]
    fn a_panic_closes_an_interrupted_frame_before_restoring() {
        let _held = PUSHED.lock().unwrap();
        let mut out = Vec::new();
        restore_after_panic(&mut out);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("\x1b\\\x1b[?2026l\x1b]8;;\x1b\\"),
            "the restore can land inside an open frame: {out:?}"
        );
        assert!(
            out.contains("\x1b[?1004l"),
            "panic restore left focus reporting on: {out:?}"
        );
        assert!(
            !out.contains("\x1b[<"),
            "popped an entry of the shell's: {out:?}"
        );
    }

    #[test]
    fn a_panic_inside_the_guard_gives_the_keyboard_back_once() {
        let _held = PUSHED.lock().unwrap();
        KEYBOARD_PUSHED.store(true, Ordering::SeqCst);
        let mut out = Vec::new();
        restore_after_panic(&mut out);
        restore_after_panic(&mut out);
        let out = String::from_utf8(out).unwrap();
        let (before, after) = out.split_once("\x1b[?1049l").unwrap();
        assert!(
            before.contains("\x1b[?1l\x1b>\x1b[>4m\x1b[m\x1b[<1u"),
            "{out:?}"
        );
        assert!(!after.contains("\x1b[<"), "popped twice: {out:?}");
    }

    #[tokio::test]
    async fn the_shutdown_signals_install_once_and_hand_back_the_actions_they_found() {
        use nix::sys::signal::{SigHandler, signal};
        let handler = |sig| current_action(sig).sa_sigaction;
        // As under `nohup`. SAFETY: ignoring a signal runs no code of ours.
        unsafe { signal(Signal::SIGHUP, SigHandler::SigIgn) }.unwrap();
        let before = SHUTDOWN_SIGNALS.map(handler);

        let signals = ShutdownSignals::install().unwrap();
        assert_eq!(
            handler(Signal::SIGHUP),
            libc::SIG_IGN,
            "an ignored SIGHUP is caught"
        );
        for sig in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGQUIT] {
            assert_ne!(handler(sig), libc::SIG_DFL, "{sig} is not caught");
        }
        assert!(
            ShutdownSignals::install().is_err(),
            "a second install claimed to catch signals"
        );
        drop(signals);
        assert_eq!(
            SHUTDOWN_SIGNALS.map(handler),
            before,
            "dropping did not hand back the actions found at install"
        );
        assert!(
            ShutdownSignals::install().is_err(),
            "an install after the drop claimed to catch signals"
        );
        unsafe { signal(Signal::SIGHUP, SigHandler::SigDfl) }.unwrap();
    }

    /// Red only on macOS: see [`discard_unread_output`].
    #[test]
    fn discarding_output_returns_once_the_terminal_has_hung_up() {
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        const CHILD: &str = "SHUX_TEST_HUNG_UP_TERMINAL";
        if std::env::var_os(CHILD).is_some() {
            io::stderr().write_all(b"ready\n").unwrap();
            // Ends, with EOF or EIO, when the parent closes the master.
            let _ = io::stdin().read(&mut [0]);
            discard_unread_output(Duration::ZERO);
            std::process::exit(0);
        }
        let pty = nix::pty::openpty(None, None).unwrap();
        // Inherited, the child's own copy would keep the terminal alive.
        let cloexec = nix::fcntl::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC);
        nix::fcntl::fcntl(&pty.master, cloexec).unwrap();
        let mut leader = Command::new(std::env::current_exe().unwrap());
        leader
            .args(["--exact", "--nocapture"])
            .arg("terminal::tests::discarding_output_returns_once_the_terminal_has_hung_up")
            .env(CHILD, "1")
            .stdin(pty.slave.try_clone().unwrap())
            .stdout(pty.slave)
            .stderr(Stdio::piped());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            leader.pre_exec(|| {
                nix::unistd::setsid()?;
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        }
        let mut child = leader.spawn().unwrap();
        let mut ready = child.stderr.take().unwrap();
        ready.read_exact(&mut [0]).unwrap();

        drop(pty.master);
        let status = shux_testkit::poll(shux_testkit::BUDGET, || child.try_wait().unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            status.is_some_and(|status| status.success()),
            "still discarding output, or failed, after the terminal hung up: {status:?}"
        );
    }
}
