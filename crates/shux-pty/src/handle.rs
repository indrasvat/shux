//! PtyHandle: per-pane PTY wrapper with async read/write/resize.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::pty::{OpenptyResult, Winsize};
use tokio::io::unix::AsyncFd;
use tracing::{debug, info, warn};

/// How often a read that is holding the slave fd open checks whether the child
/// has exited — one `waitpid(WNOHANG)` plus one readiness poll per tick.
///
/// Tight while the pane is young and slack afterwards, because the two costs
/// pull in opposite directions and land on different panes. The tick bounds
/// how long after a child's exit the pane reaches EOF, and the panes that care
/// are the short-lived ones an agent runs and immediately captures — they are
/// gone inside the first seconds. A shell someone has had open all afternoon
/// cares about idle wakeups instead, and cannot tell 20ms from 200ms when it
/// finally exits.
const SLAVE_RELEASE_POLL_EAGER: std::time::Duration = std::time::Duration::from_millis(20);
const SLAVE_RELEASE_POLL_IDLE: std::time::Duration = std::time::Duration::from_millis(200);
const SLAVE_RELEASE_EAGER_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// How often input held for the child checks again whether it may go.
#[cfg(target_os = "macos")]
// timeout-allow: this crate cannot see the CLI's timeouts.rs.
const INPUT_RECHECK: std::time::Duration = std::time::Duration::from_millis(200);

const PANE_TERM_CANDIDATES: &[&str] = &["tmux-256color", "screen-256color", "xterm-256color"];
const DEFAULT_TERMINFO_DIRS: &[&str] = &[
    "/etc/terminfo",
    "/lib/terminfo",
    "/usr/share/terminfo",
    "/opt/homebrew/share/terminfo",
];

/// Errors from PTY operations.
#[derive(Debug, thiserror::Error)]
pub enum PtyError {
    #[error("failed to open PTY: {0}")]
    Open(std::io::Error),

    #[error("failed to spawn child process: {0}")]
    Spawn(std::io::Error),

    #[error("failed to read from PTY: {0}")]
    Read(std::io::Error),

    #[error("failed to write to PTY: {0}")]
    Write(std::io::Error),

    #[error("failed to resize PTY: {0}")]
    Resize(std::io::Error),

    #[error("child process error: {0}")]
    Child(std::io::Error),

    #[error("PTY handle closed")]
    Closed,
}

/// Variables by which a terminal emulator or host advertises *itself*. shux is
/// the terminal a pane talks to, so inside a pane these name the wrong one.
///
/// Exact names; vendor families live in [`OUTER_TERMINAL_IDENTITY_PREFIXES`].
/// `TERM_PROGRAM`/`TERM_PROGRAM_VERSION` are absent deliberately: shux
/// overwrites those instead (see the `.env` call that sets them).
///
/// `COLORFGBG` is absent for a different reason: removing it is WORSE than
/// leaking it. vim does not issue OSC 11 under `TERM=tmux-256color`, so with
/// `COLORFGBG` gone it has no polarity signal and falls back to
/// `background=light` -- measured, in a dark pane. It needs the
/// `TERM_PROGRAM` treatment (set from shux's own theme) rather than removal,
/// and that needs the theme plumbed into this crate.
pub const OUTER_TERMINAL_IDENTITY_VARS: &[&str] = &[
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ZELLIJ",
    // Set by terminal-browser's tty7 backend (zenbu-labs/terminal-browser) --
    // the app whose blank pane prompted this scrub.
    "TTY7_PANE",
    // `NVIM` names the OUTER nvim's socket, so `nvim` in a pane opens the file
    // in the outer editor.
    "NVIM",
    "NVIM_LISTEN_ADDRESS",
    "INSIDE_EMACS",
    // NOT locale categories despite the prefix: iTerm2 uses `LC_*` so ssh's
    // `SendEnv LC_*` forwards them, and POSIX ignores unknown `LC_*` names.
    "ITERM_SESSION_ID",
    "ITERM_PROFILE",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "TERM_SESSION_ID",
    "VTE_VERSION",
    "GNOME_TERMINAL_SCREEN",
    "GNOME_TERMINAL_SERVICE",
    "XTERM_VERSION",
    "TERMINAL_EMULATOR",
    "TERMINOLOGY",
    "CONTOUR_PROFILE",
    "TILIX_ID",
    "TERMINATOR_UUID",
    "TERMINATOR_DBUS_NAME",
    "TERMINATOR_DBUS_PATH",
    "WT_SESSION",
    "WT_PROFILE_ID",
    // Describe geometry or a window the pane is not drawing into. ncurses
    // prefers `COLUMNS`/`LINES` over the pty ioctl, so a stale pair makes every
    // `tput cols` script render at the OUTER terminal's width -- measured 203
    // in an 80-column pane. `COLORFGBG` is deliberately NOT here -- see this const's own doc.
    "WINDOWID",
    "COLUMNS",
    "LINES",
    // Drive VS Code's OSC 633 integration, which shux's VT swallows anyway. Do
    // NOT make this a `VSCODE_` prefix: that eats `VSCODE_IPC_HOOK_CLI` (breaks
    // `code file` from a pane) and the `VSCODE_GIT_ASKPASS_*` trio.
    "VSCODE_INJECTION",
    "VSCODE_SHELL_INTEGRATION",
    // The outer terminal's OSC 7577 secret: a pane that kept it could make the
    // OUTER terminal resume a command. shux sets its own per pane.
    "OSC7577_TOKEN",
];

/// Vendor prefixes whose whole family names the outer terminal -- prefixes, so
/// a variable an emulator adds later is still caught. Every entry is a full
/// vendor word ending in `_`; anything shorter claims more namespace than it
/// can justify and belongs in [`OUTER_TERMINAL_IDENTITY_VARS`] instead.
pub const OUTER_TERMINAL_IDENTITY_PREFIXES: &[&str] = &[
    "KITTY_",
    "GHOSTTY_",
    "WEZTERM_",
    "ALACRITTY_",
    "KONSOLE_",
    "ZELLIJ_",
    "WARP_",
];

/// A vendor namespace holds the user's configuration too, and scrubbing that is
/// the same silent misbehaviour: `ZELLIJ_CONFIG_DIR` stripped from a pane makes
/// a nested zellij load defaults. A rule rather than a third list, so it covers
/// vendor knobs nobody has written down yet.
///
/// `rest` is the key with its vendor prefix already stripped, and the word must
/// be a whole segment of it -- `KITTY_CONFIG_DIR` and a bare `KITTY_CONFIG` are
/// the user's, `KITTY_CONFIGURED_ID` is identity that merely starts the same
/// way. Anchoring only one of the two words is how that last one got exempted.
fn is_user_config_in_vendor_namespace(rest: &[u8]) -> bool {
    [b"CONFIG".as_slice(), b"AUTO".as_slice()]
        .iter()
        .any(|word| leads_with_segment(rest, word))
}

/// `word` is `rest`'s first `_`-delimited segment, or all of it.
fn leads_with_segment(rest: &[u8], word: &[u8]) -> bool {
    rest.strip_prefix(word)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with(b"_"))
}

/// The cell box, in pixels, declared to pane children via `ws_xpixel`/`ws_ypixel`.
///
/// A promise, not a measurement -- snapshots render 9x19, the lens gate 10x22,
/// live attach whatever the user's terminal uses. Deliberately not derived from
/// `appearance.font`, which hot-reloads: panes either side of a reload would
/// declare different geometry. Pinned to the snapshot rasterizer by
/// `declared_pty_cell_box_matches_the_default_snapshot_rasterizer` (crate `shux`).
pub const DECLARED_CELL_PIXELS: (u16, u16) = (9, 19);

/// Build the `winsize` a PTY is opened or resized with.
///
/// Overflow declares `0/0` on BOTH axes, never a saturated value: apps recover
/// the cell size as `ws_xpixel / ws_col`, so a clamped 65535 reads as a
/// believable-but-wrong cell, where `0` already means "not declared". Reachable
/// only through `spawn`/`resize`, which are `pub` and validate nothing -- the
/// CLI and RPC cap panes at 1000x1000.
fn winsize_for(size: PtySize) -> Winsize {
    let (cell_w, cell_h) = DECLARED_CELL_PIXELS;
    let (xpixel, ypixel) = match (size.cols.checked_mul(cell_w), size.rows.checked_mul(cell_h)) {
        (Some(x), Some(y)) => (x, y),
        _ => (0, 0),
    };
    Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: xpixel,
        ws_ypixel: ypixel,
    }
}

/// Configuration for spawning a PTY child process.
#[derive(Debug, Clone)]
pub struct PtyConfig {
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub size: PtySize,
    /// Deny-by-default inheritance (task 081 D4): when true, `spawn` clears the
    /// inherited environment BEFORE applying the PTY defaults + `env`, so the child
    /// sees ONLY the deterministic plan. Default `false` = byte-identical prior
    /// behaviour (the scratch gate runner is the only caller that sets it).
    pub env_clear: bool,
}

/// PTY dimensions in columns and rows.
#[derive(Debug, Clone, Copy)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

impl PtySize {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }
}

impl Default for PtySize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

impl PtyConfig {
    pub fn default_shell(cwd: PathBuf) -> Self {
        Self {
            command: Vec::new(),
            cwd,
            env: Vec::new(),
            size: PtySize::default(),
            env_clear: false,
        }
    }

    pub fn with_command(command: Vec<String>, cwd: PathBuf) -> Self {
        Self {
            command,
            cwd,
            env: Vec::new(),
            size: PtySize::default(),
            env_clear: false,
        }
    }

    fn resolve_command(&self) -> Vec<String> {
        if self.command.is_empty() {
            default_shell_argv(std::env::var("SHELL").ok().as_deref())
        } else {
            self.command.clone()
        }
    }
}

/// The argv for a pane with no explicit command.
///
/// Spawned as both login AND interactive. `-l` alone gets bash to read
/// `~/.bash_profile` but leaves `$-` without `i`, so any interactive-only
/// branch (the standard `[[ $- == *i* ]] && source ~/.bashrc` bridge, starship
/// init, prompt frameworks) gets skipped. `-l -i` runs both login and
/// interactive initialization paths — the same flags iTerm2 uses by default.
///
/// A **blank** `$SHELL` is treated as unset. `env::var` returns `Ok("")` for a
/// set-but-empty variable, so an `unwrap_or_else` fallback never fires and the
/// pane execs the empty program name: it dies instantly with an error naming
/// neither the pane nor the cause. This is the same rule the `command` RPC
/// parameter resolves its shell by, so the two cannot disagree about which
/// shell a pane gets (issue #125 follow-up).
fn default_shell_argv(shell_env: Option<&str>) -> Vec<String> {
    let shell = shell_env
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("/bin/sh");
    vec![shell.to_string(), "-l".to_string(), "-i".to_string()]
}

/// Writes to a PTY child's input; see [`PtyHandle::input_writer`].
pub struct PtyInputWriter {
    fd: AsyncFd<OwnedFd>,
    #[cfg(target_os = "macos")]
    ring: crate::input_ring::InputRing,
}

impl PtyInputWriter {
    /// Waits until the child's input has room, then writes what fits.
    /// Cancel-safe: nothing is written unless the future completes.
    ///
    /// Long input goes out in pieces, each once the child has read the one
    /// before: see [`crate::input_ring`].
    #[cfg(target_os = "macos")]
    pub async fn write_some(&mut self, data: &[u8]) -> Result<usize, PtyError> {
        loop {
            // First, for a wait cut short: held input can come free without an
            // event, when the child goes to line mode to wait for the rest.
            let n = self.try_write(data)?;
            if n > 0 || data.is_empty() {
                return Ok(n);
            }
            // The child reading or flushing its input makes the master
            // writable anew.
            let event = tokio::time::timeout(INPUT_RECHECK, self.fd.writable()).await;
            if let Ok(guard) = event {
                guard.map_err(PtyError::Write)?.clear_ready();
            }
        }
    }

    /// [`Self::write_some`] without waiting: 0 if the child must read first.
    #[cfg(target_os = "macos")]
    pub fn try_write(&mut self, data: &[u8]) -> Result<usize, PtyError> {
        let fd = self.fd.get_ref();
        let room = self.ring.room(fd.as_fd(), data).map_err(PtyError::Write)?;
        if room == 0 {
            return Ok(0);
        }
        match write_once(fd.as_raw_fd(), &data[..room]) {
            Ok(n) => {
                self.ring.wrote(&data[..n]);
                Ok(n)
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(0),
            Err(e) => Err(PtyError::Write(e)),
        }
    }

    /// Whether the terminal answers `key` now by signalling the child and
    /// discarding the input it has not read, as it does Ctrl-C.
    #[cfg(target_os = "macos")]
    pub fn signals(&self, key: u8) -> bool {
        crate::input_ring::signals(self.fd.get_ref().as_fd(), key)
    }

    /// Writes a key the terminal [`Self::signals`] on, even while other input
    /// is held. False: not written.
    #[cfg(target_os = "macos")]
    pub fn interrupt(&mut self, key: u8) -> bool {
        use nix::sys::termios::{FlushArg, tcflush};
        if !self.signals(key) {
            return false;
        }
        let fd = self.fd.get_ref();
        let write = || matches!(write_once(fd.as_raw_fd(), &[key]), Ok(1));
        // A line of 1,022 bytes fills the terminal, which then refuses the
        // key. The key is to discard that line, so discard it first.
        let written = write() || (tcflush(fd, FlushArg::TCIFLUSH).is_ok() && write());
        if written {
            self.ring.wrote(&[key]);
        }
        written
    }

    /// Waits until the child's input has room, then writes what fits.
    /// Cancel-safe: nothing is written unless the future completes.
    #[cfg(not(target_os = "macos"))]
    pub async fn write_some(&mut self, data: &[u8]) -> Result<usize, PtyError> {
        loop {
            let mut guard = self.fd.writable().await.map_err(PtyError::Write)?;
            match guard.try_io(|inner| write_once(inner.get_ref().as_raw_fd(), data)) {
                Ok(result) => return result.map_err(PtyError::Write),
                Err(_would_block) => continue,
            }
        }
    }
}

/// See [`PtyHandle::output_probe`].
#[derive(Clone)]
pub struct PtyOutputProbe(std::sync::Arc<ProbeState>);

struct ProbeState {
    /// A close-on-exec copy of the master, to poll without the handle.
    master: OwnedFd,
    /// The pane's program: a session leader, so also its process group.
    leader: u32,
    /// Output read but not yet marked handled. Set under this lock with the
    /// read itself, so no answer falls between the two.
    unhandled: std::sync::Mutex<bool>,
}

/// Who reads the pane's terminal now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Foreground {
    /// The pane's own program (its shell) is the foreground process group.
    pub leader: bool,
    /// Input is read a line at a time with echo off: a password prompt.
    pub hidden_input: bool,
    /// Input is read a line at a time (the terminal's own line editing): no
    /// line editor such as readline or zle is reading it now.
    pub canonical: bool,
    /// The foreground process group.
    pub group: i32,
}

impl PtyOutputProbe {
    /// Who reads the terminal now, or `None` once it cannot be asked.
    pub fn foreground(&self) -> Option<Foreground> {
        use nix::sys::termios::{LocalFlags, tcgetattr};
        let fd = self.0.master.as_fd();
        let group = nix::unistd::tcgetpgrp(fd).ok()?;
        let modes = tcgetattr(fd).ok()?.local_flags;
        Some(Foreground {
            group: group.as_raw(),
            leader: u32::try_from(group.as_raw()).ok() == Some(self.0.leader),
            hidden_input: modes.contains(LocalFlags::ICANON) && !modes.contains(LocalFlags::ECHO),
            canonical: modes.contains(LocalFlags::ICANON),
        })
    }

    /// Whether output the child wrote has not been handed on yet: still queued
    /// on the master, or read and not marked handled.
    pub fn output_pending(&self) -> bool {
        let unhandled = self.unhandled();
        *unhandled || has_output(self.0.master.as_fd()).unwrap_or(false)
    }

    /// Everything read so far has been handed on.
    pub fn mark_handled(&self) {
        *self.unhandled() = false;
    }

    fn unhandled(&self) -> std::sync::MutexGuard<'_, bool> {
        self.0
            .unhandled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One read, marked unhandled under the probe's lock when it returned output.
fn read_marked(
    fd: std::os::fd::RawFd,
    buf: &mut [u8],
    probe: Option<&PtyOutputProbe>,
) -> std::io::Result<usize> {
    let Some(probe) = probe else {
        return drain_read(fd, buf);
    };
    let mut unhandled = probe.unhandled();
    let n = drain_read(fd, buf)?;
    if n > 0 {
        *unhandled = true;
    }
    Ok(n)
}

/// Whether a PTY master has child output waiting. A readiness poll, not
/// FIONREAD: on macOS FIONREAD on a PTY master reports 0 with output queued.
fn has_output(fd: BorrowedFd<'_>) -> std::io::Result<bool> {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
    poll(&mut fds, PollTimeout::ZERO)?;
    Ok(fds[0]
        .revents()
        .is_some_and(|r| r.contains(PollFlags::POLLIN)))
}

/// Bounds failure of cleanup after escalation, even for a stuck group.
const REAP_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(30);

/// How [`PtyHandle::end_group`] left the leader.
#[derive(Debug)]
pub struct GroupEnd {
    /// The leader's exit, or `None` if it could not be reaped in time.
    pub status: Option<ExitStatus>,
    /// The signals sent to the group while the leader was alive.
    pub sent: Vec<i32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Leader {
    Running,
    /// Exited, not reaped: its pid still pins the group.
    Exited,
    /// Reaped, or its state unknown. Its pid may now name another group, so
    /// nothing is signalled.
    Gone,
}

/// A handle to a running PTY child process.
pub struct PtyHandle {
    pty: AsyncFd<OwnedFd>,
    /// Set by [`Self::output_probe`]; every read marks it.
    probe: Option<PtyOutputProbe>,
    /// The parent's own slave fd, held open for as long as the child lives.
    ///
    /// A tty discards whatever is still queued when its **last** slave fd
    /// closes, so a child that writes once and exits can have its final bytes
    /// destroyed before the reader has run at all — the pane then reports its
    /// exit status against an empty grid (issue #162). Holding one open means
    /// the child's exit is not the last close. The pane task drops it via
    /// [`PtyHandle::release_slave`] once the child is reaped *and* the master
    /// has nothing queued, which is what lets the read reach EOF.
    slave: Option<OwnedFd>,
    child: Option<Child>,
    pid: u32,
    /// Reaped here or by someone else: see [`Leader::Gone`].
    reaped: bool,
    /// When the child was spawned — only used to slacken the exit poll above.
    spawned_at: std::time::Instant,
    initial_cwd: PathBuf,
    size: PtySize,
}

/// A handle dropped before its child was reaped — the owning task panicked or
/// was aborted — kills the child's process group and reaps it, so nothing is
/// left running with no one to wait for it. A reaped child is never signalled:
/// its pid may already belong to someone else.
impl Drop for PtyHandle {
    fn drop(&mut self) {
        if self.leader() == Leader::Gone {
            return;
        }
        let _ = self.kill();
        if let Some(mut child) = self.child.take() {
            // Drop cannot await. Hand the child to a reaper without blocking
            // a runtime worker or imposing a deadline on waitpid itself.
            let pid = self.pid;
            if let Err(error) = std::thread::Builder::new().spawn(move || {
                let deadline = std::time::Instant::now() + REAP_HANG_GUARD;
                if !super::process_group::sweep_pinned_group_blocking(pid, deadline) {
                    warn!(pid, "PTY group still has live members during drop");
                }
                let _ = child.wait();
            }) {
                warn!(pid, %error, "could not start the PTY reaper");
            }
        }
    }
}

/// Open a PTY pair that no child inherits: a pane's terminal held by any
/// other process could be read from and typed into.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_pty(winsize: &Winsize) -> nix::Result<OpenptyResult> {
    use nix::pty::{grantpt, posix_openpt, ptsname_r, unlockpt};
    use nix::sys::stat::Mode;
    // Close-on-exec from birth: a thread forking between open and `F_SETFD`
    // would hand the pair to its child.
    let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let master = posix_openpt(flags)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let slave = nix::fcntl::open(ptsname_r(&master)?.as_str(), flags, Mode::empty())?;
    // SAFETY: `winsize` outlives the call, and TIOCSWINSZ only reads it.
    if unsafe { nix::libc::ioctl(slave.as_raw_fd(), nix::libc::TIOCSWINSZ, winsize) } == -1 {
        return Err(nix::errno::Errno::last());
    }
    Ok(OpenptyResult {
        master: master.into(),
        slave,
    })
}

/// `posix_openpt` takes no `O_CLOEXEC` here, so a fork on another thread
/// between `openpty` and `F_SETFD` can still inherit the pair.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn open_pty(winsize: &Winsize) -> nix::Result<OpenptyResult> {
    use nix::fcntl::FdFlag;
    let pair = nix::pty::openpty(Some(winsize), None)?;
    for fd in [&pair.master, &pair.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    Ok(pair)
}

fn nix_to_io(err: nix::Error) -> PtyError {
    PtyError::Open(std::io::Error::from(err))
}

fn set_nonblocking(fd: &OwnedFd) -> std::io::Result<()> {
    let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL)?);
    fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

fn dup_stdio(fd: &OwnedFd) -> std::io::Result<Stdio> {
    // `try_clone` dups close-on-exec; the child's own 0-2 come from `dup2`,
    // which clears it, so only the descriptors a child should not see close.
    Ok(Stdio::from(File::from(fd.try_clone()?)))
}

fn terminfo_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();

    if let Some(path) = std::env::var_os("TERMINFO").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(path));
    }

    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(home).join(".terminfo"));
    }

    if let Some(paths) = std::env::var_os("TERMINFO_DIRS").filter(|value| !value.is_empty()) {
        roots.extend(std::env::split_paths(&paths).filter(|path| !path.as_os_str().is_empty()));
    } else {
        roots.extend(DEFAULT_TERMINFO_DIRS.iter().map(PathBuf::from));
    }

    roots
}

fn terminfo_entry_exists(root: &Path, term: &str) -> bool {
    let Some(first) = term.as_bytes().first().copied() else {
        return false;
    };
    let first_char = char::from(first).to_string();
    let first_hex = format!("{first:x}");

    root.join(first_char).join(term).is_file() || root.join(first_hex).join(term).is_file()
}

fn resolve_pane_term_from_roots(roots: &[PathBuf]) -> &'static str {
    PANE_TERM_CANDIDATES
        .iter()
        .copied()
        .find(|term| {
            roots
                .iter()
                .any(|root| terminfo_entry_exists(root.as_path(), term))
        })
        .unwrap_or("xterm-256color")
}

fn resolve_pane_term() -> &'static str {
    resolve_pane_term_from_roots(&terminfo_roots())
}

/// `EIO` on a PTY master read is the master's EOF: the last slave fd closed,
/// i.e. the child and everything holding its terminal are gone.
///
/// Every unix reports it that way, not just Linux. Gating it to Linux left
/// macOS taking the read-*error* path on every pane exit, which — with the
/// pre-#162 drain below — threw away the bytes the same call had already read.
/// A pane that printed and exited then reported its exit status with an empty
/// grid, so an agent's `PaneExited` → `pane.capture` loop captured nothing.
fn is_pty_eof_errno(errno: nix::errno::Errno) -> bool {
    errno == nix::errno::Errno::EIO
}

/// The wait status `waitid` described in `info`, as `waitpid` would give it.
fn siginfo_exit_status(info: &nix::libc::siginfo_t) -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    #[cfg(target_os = "linux")]
    // SAFETY: as for `siginfo_pid`: a siginfo `waitid` just filled in.
    let status = unsafe { info.si_status() };
    #[cfg(not(target_os = "linux"))]
    let status = info.si_status;
    ExitStatus::from_raw(match info.si_code {
        nix::libc::CLD_EXITED => (status & 0xff) << 8,
        nix::libc::CLD_DUMPED => status | 0x80,
        _ => status,
    })
}

/// `si_pid`, which libc exposes as a plain field on BSD/macOS and behind an
/// accessor on Linux. Zero means `waitid` found nothing waitable.
fn siginfo_pid(info: &nix::libc::siginfo_t) -> nix::libc::pid_t {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: reading the pid of a siginfo `waitid` just filled in (or of
        // the zeroed struct it left untouched) is always valid.
        unsafe { info.si_pid() }
    }
    #[cfg(not(target_os = "linux"))]
    {
        info.si_pid
    }
}

// The test guard's empty, read-only marker identifies protected macOS programs
// and their descendants even when their environment cannot be inspected.
fn inherit_test_guard_marker(cmd: &mut std::process::Command) {
    let Some(dir) = std::env::var_os("SHUX_LEAK_GUARD_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    if !dir.is_absolute() {
        return;
    }
    let Ok(marker) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(dir.join("pane-owner"))
    else {
        return;
    };
    if !marker.metadata().is_ok_and(|m| m.is_file() && m.len() == 0) {
        return;
    }
    // SAFETY: only the empty marker's descriptor, retained by this closure,
    // is made inheritable after the ordinary stdio-only sweep.
    unsafe {
        cmd.pre_exec(move || {
            if nix::libc::fcntl(marker.as_raw_fd(), nix::libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn drain_read(fd: std::os::fd::RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: the fd is owned by self.pty and remains valid for the duration
    // of this synchronous nonblocking read.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    drain_with(buf, |dst| nix::unistd::read(fd, dst))
}

/// The drain loop, over an injectable read so the exit-time errno sequences
/// can be tested on any host (issue #162).
///
/// Bytes already in `buf` are never dropped: an error that arrives after a
/// short read is reported on the *next* call, once the caller has the data.
/// Read failures are sticky — the fd stays broken — so nothing is lost by
/// deferring one, while a discarded read is gone for good.
fn drain_with<F>(buf: &mut [u8], mut read: F) -> std::io::Result<usize>
where
    F: FnMut(&mut [u8]) -> nix::Result<usize>,
{
    let mut total = 0usize;
    loop {
        match read(&mut buf[total..]) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                total += n;
                if total == buf.len() {
                    return Ok(total);
                }
            }
            Err(nix::errno::Errno::EAGAIN) => {
                if total == 0 {
                    return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
                }
                return Ok(total);
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(e) if is_pty_eof_errno(e) => return Ok(total),
            Err(e) => {
                if total > 0 {
                    return Ok(total);
                }
                return Err(std::io::Error::from(e));
            }
        }
    }
}

fn write_once(fd: std::os::fd::RawFd, buf: &[u8]) -> std::io::Result<usize> {
    // SAFETY: the fd is owned by self.pty and remains valid for the duration
    // of this synchronous nonblocking write.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    loop {
        match nix::unistd::write(fd, buf) {
            Ok(n) => return Ok(n),
            Err(nix::errno::Errno::EAGAIN) => {
                return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(e) => return Err(std::io::Error::from(e)),
        }
    }
}

impl PtyHandle {
    /// Spawn a new PTY child process.
    ///
    /// Reads the process environment to scrub outer-terminal identity (see
    /// [`OUTER_TERMINAL_IDENTITY_VARS`]), so it must not run concurrently with
    /// `std::env::set_var`.
    pub fn spawn(config: &PtyConfig) -> Result<Self, PtyError> {
        let winsize = winsize_for(config.size);
        let pty_pair = open_pty(&winsize).map_err(nix_to_io)?;
        set_nonblocking(&pty_pair.master).map_err(PtyError::Open)?;

        let cmd_parts = config.resolve_command();
        let program = &cmd_parts[0];
        let args = &cmd_parts[1..];

        let stdin = dup_stdio(&pty_pair.slave).map_err(PtyError::Open)?;
        let stdout = dup_stdio(&pty_pair.slave).map_err(PtyError::Open)?;
        let stderr = dup_stdio(&pty_pair.slave).map_err(PtyError::Open)?;

        let pane_term = resolve_pane_term();
        let mut cmd = Command::new(program);
        // Deny-by-default env (task 081 D4): clear inherited vars FIRST so the child
        // sees only the PTY defaults below + the caller's explicit `env` plan. A
        // deterministic `PATH` MUST be in `env` for relative-program resolution.
        if config.env_clear {
            cmd.env_clear();
        }
        // Ordering is load-bearing: BEFORE the `.env()` calls below, so a name
        // that is both scrubbed and set by shux keeps shux's value, and before
        // `config.env`, so a caller can put one back.
        for key in OUTER_TERMINAL_IDENTITY_VARS {
            cmd.env_remove(key);
        }
        // screen's bare `WINDOW` is only screen's when `STY` is also set, and
        // set to something: screen always writes a session id, so an empty
        // `STY` proves nothing and the user's own `WINDOW` must survive it.
        if std::env::var_os("STY").is_some_and(|sty| !sty.is_empty()) {
            cmd.env_remove("WINDOW");
        }
        // Bytes, not `to_str`: a key that is not valid UTF-8 would skip silently.
        for (key, _) in std::env::vars_os() {
            let bytes = key.as_encoded_bytes();
            let Some(rest) = OUTER_TERMINAL_IDENTITY_PREFIXES
                .iter()
                .find_map(|prefix| bytes.strip_prefix(prefix.as_bytes()))
            else {
                continue;
            };
            if !is_user_config_in_vendor_namespace(rest) {
                cmd.env_remove(&key);
            }
        }

        cmd.args(args)
            .current_dir(&config.cwd)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            // shux is a terminal multiplexer, not a leaf emulator. Use the
            // same compatibility family as tmux/screen instead of xterm:
            // several CLIs probe xterm-like terminals with request/response
            // sequences and wait for a timeout when no emulator answers.
            // Prefer tmux over screen because its terminfo preserves richer
            // TUI capabilities such as italics, but fall back when the host
            // does not have that terminfo entry installed.
            .env("TERM", pane_term)
            // Pane children run inside an interactive PTY. If shux itself is
            // launched by an agent or wrapper with NO_COLOR=1, do not let that
            // degraded parent environment disable color inside every pane.
            // Explicit PtyConfig.env entries are applied below and can opt
            // back into NO_COLOR for a specific command.
            .env_remove("NO_COLOR")
            // Tell shells / prompts they're running inside shux, mirroring
            // tmux's TMUX env var. Users can guard config with
            // `[[ -n $SHUX ]] && ...` if they want shux-specific behavior.
            .env("SHUX", "1")
            // Hint truecolor support so colorful prompts (starship,
            // powerline) pick 24-bit codes by default.
            .env("COLORTERM", "truecolor")
            // Some BSD/macOS tools consult CLICOLOR even when TERM is good.
            .env("CLICOLOR", "1")
            // Claim TERM_PROGRAM so the parent emulator's value (e.g.
            // "WarpTerminal", "iTerm.app", "Apple_Terminal") does NOT
            // leak into the spawned shell. User rc files commonly branch
            // on TERM_PROGRAM (skipping starship under Warp, applying
            // iTerm-specific settings, etc.); inheriting the parent's
            // value silently turns those branches the wrong way inside a
            // shux pane. Setting our own marker is the same pattern tmux
            // uses (it sets TERM_PROGRAM=tmux).
            .env("TERM_PROGRAM", "shux")
            .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));

        for (key, value) in &config.env {
            cmd.env(key, value);
        }

        let slave_fd = pty_pair.slave.as_raw_fd();
        // SAFETY: pre_exec runs in the child after fork and before exec. The
        // closure only calls async-signal-safe syscalls to create a session and
        // assign the slave PTY as the controlling terminal.
        unsafe {
            cmd.pre_exec(move || {
                nix::unistd::setsid().map_err(std::io::Error::from)?;
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                let tiocsctty = nix::libc::TIOCSCTTY as nix::libc::c_ulong;
                #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                let tiocsctty = nix::libc::TIOCSCTTY;
                let rc = nix::libc::ioctl(slave_fd, tiocsctty, 0);
                if rc == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        crate::spawn::inherit_only_stdio(&mut cmd);
        inherit_test_guard_marker(&mut cmd);
        let child = cmd.spawn().map_err(PtyError::Spawn)?;
        let pid = child.id();
        // SAFETY: the master `OwnedFd` moves into the AsyncFd, which owns it
        // until it drops, so the fd stays valid, open and unchanged meanwhile.
        let pty = unsafe { AsyncFd::register(pty_pair.master) }
            .map_err(|e| PtyError::Open(std::io::Error::from(e)))?;

        info!(pid, cmd = ?cmd_parts, cwd = %config.cwd.display(), "PTY child spawned");

        Ok(Self {
            pty,
            probe: None,
            // Kept, not dropped: see the field's docs (issue #162).
            slave: Some(pty_pair.slave),
            child: Some(child),
            pid,
            reaped: false,
            spawned_at: std::time::Instant::now(),
            initial_cwd: config.cwd.clone(),
            size: config.size,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn initial_cwd(&self) -> &PathBuf {
        &self.initial_cwd
    }

    pub fn size(&self) -> PtySize {
        self.size
    }

    /// Read bytes from the PTY (child's stdout/stderr).
    ///
    /// `Ok(0)` is EOF, as it always was. Reaching it now includes dropping the
    /// slave fd this handle holds on the child's behalf (issue #162) — done
    /// here, inside the read, so every caller keeps the plain read-until-EOF
    /// contract and none has to know about the fd at all.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, PtyError> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.slave.is_some() {
                // While we hold a slave open the master cannot report EOF, so
                // the wait for readability is raced against a poll for the
                // child's exit. Biased: queued output is always drained first,
                // and the release only happens with the queue empty, because
                // on BSD/macOS that close discards whatever is still in it.
                let poll = self.slave_release_poll();
                let probe = self.probe.as_ref();
                #[expect(
                    clippy::disallowed_methods,
                    reason = "an exited child sends no event while we hold the slave; poll for it"
                )]
                let exit_tick = tokio::select! {
                    biased;

                    guard = self.pty.readable_mut() => {
                        let mut guard = guard.map_err(PtyError::Read)?;
                        match guard.try_io(|inner| read_marked(inner.get_ref().as_raw_fd(), buf, probe)) {
                            Ok(result) => return result.map_err(PtyError::Read),
                            Err(_would_block) => false,
                        }
                    }
                    _ = tokio::time::sleep(poll) => true,
                };
                if exit_tick
                    && self.leader() != Leader::Running
                    && !has_output(self.pty.get_ref().as_fd()).unwrap_or(false)
                {
                    self.release_slave();
                }
                continue;
            }

            let probe = self.probe.as_ref();
            let mut guard = self.pty.readable_mut().await.map_err(PtyError::Read)?;
            match guard.try_io(|inner| read_marked(inner.get_ref().as_raw_fd(), buf, probe)) {
                Ok(result) => return result.map_err(PtyError::Read),
                Err(_would_block) => continue,
            }
        }
    }

    /// Write bytes to the PTY (child's stdin). On macOS long input can arrive
    /// damaged this way; [`Self::input_writer`] prevents that.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), PtyError> {
        let mut written = 0usize;
        while written < data.len() {
            let mut guard = self.pty.writable_mut().await.map_err(PtyError::Write)?;
            match guard.try_io(|inner| write_once(inner.get_ref().as_raw_fd(), &data[written..])) {
                Ok(Ok(0)) => {
                    return Err(PtyError::Write(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "PTY write returned zero",
                    )));
                }
                Ok(Ok(n)) => written += n,
                Ok(Err(e)) => return Err(PtyError::Write(e)),
                Err(_would_block) => continue,
            }
        }
        Ok(())
    }

    /// A second handle on the master for the child's input, so a task can wait
    /// for room to write while a read is in flight.
    pub fn input_writer(&self) -> Result<PtyInputWriter, PtyError> {
        let fd = self.pty.get_ref().try_clone().map_err(PtyError::Write)?;
        // SAFETY: the dup'd `OwnedFd` moves into the AsyncFd, which owns it
        // until it drops, so the fd stays valid, open and unchanged meanwhile.
        let fd = unsafe { AsyncFd::register(fd) }
            .map_err(|e| PtyError::Write(std::io::Error::from(e)))?;
        Ok(PtyInputWriter {
            fd,
            #[cfg(target_os = "macos")]
            ring: Default::default(),
        })
    }

    pub async fn write_str(&mut self, text: &str) -> Result<(), PtyError> {
        self.write(text.as_bytes()).await
    }

    pub async fn flush(&mut self) -> Result<(), PtyError> {
        Ok(())
    }

    /// Resize the PTY (sends TIOCSWINSZ/SIGWINCH to child).
    pub fn resize(&mut self, new_size: PtySize) -> Result<(), PtyError> {
        let winsize = winsize_for(new_size);
        let rc = unsafe {
            nix::libc::ioctl(
                self.pty.get_ref().as_raw_fd(),
                nix::libc::TIOCSWINSZ,
                &winsize,
            )
        };
        if rc == -1 {
            return Err(PtyError::Resize(std::io::Error::last_os_error()));
        }
        self.size = new_size;
        debug!(
            pid = self.pid,
            cols = new_size.cols,
            rows = new_size.rows,
            "PTY resized"
        );
        Ok(())
    }

    /// Wait for the child process to exit.
    /// Queued output is dropped meanwhile: an exiting leader can wait on
    /// it, and every caller has stopped reading.
    pub async fn wait(&mut self) -> Result<ExitStatus, PtyError> {
        loop {
            self.discard_output();
            if let Some(status) = self.try_wait()? {
                info!(pid = self.pid, ?status, "PTY child exited");
                return Ok(status);
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "std::process::Child has no async wait; poll its exit"
            )]
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, PtyError> {
        let status = self.child_mut().try_wait().map_err(PtyError::Child)?;
        self.reaped |= status.is_some();
        Ok(status)
    }

    /// End the child's whole process group: send it `first`, give the group
    /// `grace` to exit, SIGKILL whatever is left, then reap the leader.
    ///
    /// Only this handle may signal the group: the daemon reaps a pane's child
    /// nowhere else, so while the leader is unreaped here its pid is ours.
    ///
    /// The leader is held unreaped until the SIGKILL has been sent, so the
    /// group id cannot have been handed to anyone else when it is.
    #[expect(
        clippy::disallowed_methods,
        reason = "the grace is a fixed deadline the group gets to exit by; std::process::Child has no async wait"
    )]
    pub async fn end_group(
        &mut self,
        first: nix::sys::signal::Signal,
        grace: std::time::Duration,
    ) -> GroupEnd {
        let deadline = tokio::time::Instant::now() + grace;
        let mut sent = Vec::new();
        match self.leader() {
            Leader::Gone => {}
            leader => {
                if leader == Leader::Running {
                    sent.push(first as i32);
                }
                let _ = self.signal_process_group(first);
            }
        }
        let leader = loop {
            let leader = self.leader();
            if leader == Leader::Gone || tokio::time::Instant::now() >= deadline {
                break leader;
            }
            if leader == Leader::Exited {
                let pid = self.pid;
                let live = tokio::task::spawn_blocking(move || {
                    super::process_group::has_live_members(pid)
                });
                if matches!(tokio::time::timeout_at(deadline, live).await, Ok(Ok(false))) {
                    break leader;
                }
            }
            self.discard_output();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        if leader == Leader::Running {
            sent.push(nix::libc::SIGKILL);
        }
        let reap_by = deadline + REAP_HANG_GUARD;
        let _ = self.kill();
        // A member mid-fork can hand its child past one SIGKILL. Keep the
        // leader unreaped to pin the group while checking for live members.
        if self.leader() != Leader::Gone
            && !super::process_group::sweep_pinned_group(self.pid, reap_by).await
        {
            warn!(
                pid = self.pid,
                "PTY group still has live members after teardown"
            );
        }
        let status = match tokio::time::timeout_at(reap_by, self.wait()).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(e)) => {
                warn!(pid = self.pid, error = %e, "PTY child wait after teardown failed");
                None
            }
            Err(_) => None,
        };
        GroupEnd { status, sent }
    }

    /// Wait, without reaping it, until the leader has exited or `timeout`
    /// passes; its exit status, if it has. Queued output is dropped meanwhile.
    #[expect(
        clippy::disallowed_methods,
        reason = "std::process::Child has no async wait; poll its exit"
    )]
    pub async fn wait_exited(&mut self, timeout: std::time::Duration) -> Option<ExitStatus> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            self.discard_output();
            match self.exit_unreaped() {
                Some(None) => {}
                exited => return exited.flatten(),
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Read and drop whatever the child has queued on the terminal, bounded
    /// so a program still writing cannot hold the caller.
    fn discard_output(&self) {
        let mut buf = [0u8; 4096];
        for _ in 0..64 {
            match nix::unistd::read(self.pty.get_ref(), &mut buf) {
                Ok(n) if n > 0 => {}
                _ => return,
            }
        }
    }

    /// A probe, usable without this handle, for output the child wrote that
    /// its reader has not handed on. Reads through this handle mark it; the
    /// reader clears the mark with [`PtyOutputProbe::mark_handled`].
    pub fn output_probe(&mut self) -> Result<PtyOutputProbe, PtyError> {
        let master = self
            .pty
            .get_ref()
            .as_fd()
            .try_clone_to_owned()
            .map_err(PtyError::Read)?;
        let probe = PtyOutputProbe(std::sync::Arc::new(ProbeState {
            master,
            leader: self.pid,
            unhandled: std::sync::Mutex::new(false),
        }));
        self.probe = Some(probe.clone());
        Ok(probe)
    }

    /// The leader's state, answered **without reaping it**.
    ///
    /// Reaping frees the pid, which is also this pane's process *group* id, as
    /// the child is a session leader. A pane whose child exits while a
    /// descendant keeps the tty open is still a live group that teardown has
    /// to be able to signal, and a freed pgid is one an unrelated process can
    /// be handed. `WNOWAIT` leaves the zombie in place, so the group stays
    /// allocated until [`Self::wait`] reaps it.
    fn leader(&mut self) -> Leader {
        match self.exit_unreaped() {
            Some(Some(_)) => Leader::Exited,
            Some(None) => Leader::Running,
            None => Leader::Gone,
        }
    }

    /// The leader's exit status, read without reaping it: `Some(None)` while
    /// it runs, `None` once it is [`Leader::Gone`].
    fn exit_unreaped(&mut self) -> Option<Option<ExitStatus>> {
        if self.reaped {
            return None;
        }
        // libc directly, because nix's `waitid` wrapper is not compiled for
        // Apple targets. Zeroed first: a `WNOHANG` call that finds nothing
        // waitable returns 0 and leaves `si_pid` untouched.
        let mut info: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a live, correctly-typed `siginfo_t` for the whole
        // call, and it is the only thing `waitid` writes through the pointer.
        let rc = unsafe {
            nix::libc::waitid(
                nix::libc::P_PID,
                self.pid as nix::libc::id_t,
                &mut info,
                nix::libc::WEXITED | nix::libc::WNOHANG | nix::libc::WNOWAIT,
            )
        };
        if rc == -1 {
            // ECHILD or unknown: never signal an unknown pid.
            let e = std::io::Error::last_os_error();
            debug!(pid = self.pid, error = %e, "PTY child waitid failed");
            self.reaped = true;
            return None;
        }
        // macOS reports a stopped child to `WEXITED` too; it has not exited.
        let exited = matches!(
            info.si_code,
            nix::libc::CLD_EXITED | nix::libc::CLD_KILLED | nix::libc::CLD_DUMPED
        );
        if siginfo_pid(&info) == 0 || !exited {
            return Some(None);
        }
        Some(Some(siginfo_exit_status(&info)))
    }

    /// The current exit-poll interval — see the constants.
    fn slave_release_poll(&self) -> std::time::Duration {
        if self.spawned_at.elapsed() < SLAVE_RELEASE_EAGER_FOR {
            SLAVE_RELEASE_POLL_EAGER
        } else {
            SLAVE_RELEASE_POLL_IDLE
        }
    }

    /// Drop the parent's slave fd, so a master read can reach EOF.
    ///
    /// Only safe once the child is reaped and the master has no output
    /// waiting: on BSD/macOS this close is what discards anything still queued.
    /// Idempotent.
    fn release_slave(&mut self) {
        self.slave.take();
    }

    /// Ask the whole PTY process group to terminate.
    ///
    /// Spawned pane children are made session leaders, so the child PID is
    /// also the process group ID. Signalling the group matters
    /// for interactive shells: the foreground TUI may be a child of the shell,
    /// and killing only the shell can leave that foreground process alive.
    pub fn terminate(&mut self) -> Result<(), PtyError> {
        if self.leader() == Leader::Gone {
            return Ok(());
        }
        #[cfg(unix)]
        {
            if self
                .signal_process_group(nix::sys::signal::Signal::SIGHUP)
                .is_ok()
            {
                return Ok(());
            }
        }
        self.child_mut().kill().map_err(PtyError::Child)
    }

    pub fn kill(&mut self) -> Result<(), PtyError> {
        if self.leader() == Leader::Gone {
            return Ok(());
        }
        #[cfg(unix)]
        {
            if self
                .signal_process_group(nix::sys::signal::Signal::SIGKILL)
                .is_ok()
            {
                return Ok(());
            }
        }
        self.child_mut().kill().map_err(PtyError::Child)
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child is owned until drop")
    }

    #[cfg(unix)]
    fn signal_process_group(&self, signal: nix::sys::signal::Signal) -> Result<(), PtyError> {
        use nix::sys::signal::killpg;
        use nix::unistd::Pid;

        killpg(Pid::from_raw(self.pid as i32), signal)
            .map_err(|e| PtyError::Child(std::io::Error::from(e)))
    }

    /// Get the current working directory of the child process.
    pub fn current_cwd(&self) -> PathBuf {
        self.try_current_cwd()
            .unwrap_or_else(|| self.initial_cwd.clone())
    }

    fn try_current_cwd(&self) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            let path = format!("/proc/{}/cwd", self.pid);
            std::fs::read_link(path).ok()
        }

        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_pixels_as_cells_times_the_cell_box() {
        let ws = winsize_for(PtySize::new(100, 30));
        assert_eq!((ws.ws_col, ws.ws_row), (100, 30));
        assert_eq!(
            (ws.ws_xpixel, ws.ws_ypixel),
            (100 * DECLARED_CELL_PIXELS.0, 30 * DECLARED_CELL_PIXELS.1)
        );
    }

    /// Overflow declares the honest `0` sentinel on both axes, never a
    /// saturated number an app would divide into a believable cell size.
    #[test]
    fn overflow_declares_nothing_on_both_axes() {
        let ws = winsize_for(PtySize::new(7282, 30));
        assert_eq!((ws.ws_col, ws.ws_row), (7282, 30), "cells stay truthful");
        assert_eq!((ws.ws_xpixel, ws.ws_ypixel), (0, 0));

        // Vertical-only overflow must not leave the horizontal axis declared.
        let ws = winsize_for(PtySize::new(100, 3450));
        assert_eq!((ws.ws_xpixel, ws.ws_ypixel), (0, 0));

        // One cell under the limit still declares.
        let ws = winsize_for(PtySize::new(7281, 3449));
        assert_eq!((ws.ws_xpixel, ws.ws_ypixel), (65529, 65531));
    }

    #[test]
    fn a_zero_sized_pty_is_not_an_error() {
        let ws = winsize_for(PtySize::new(0, 0));
        assert_eq!((ws.ws_xpixel, ws.ws_ypixel), (0, 0));
    }

    fn create_terminfo_entry(root: &Path, term: &str) {
        let first = term.as_bytes()[0];
        let dir = root.join(format!("{first:x}"));
        std::fs::create_dir_all(&dir).unwrap();
        File::create(dir.join(term)).unwrap();
    }

    #[test]
    fn default_shell_argv_treats_a_blank_shell_as_unset() {
        assert_eq!(
            default_shell_argv(Some("/usr/bin/zsh")),
            vec!["/usr/bin/zsh", "-l", "-i"]
        );
        // The three ways `$SHELL` fails to name a shell all land on /bin/sh.
        for blank in [None, Some(""), Some("   "), Some("\t")] {
            assert_eq!(
                default_shell_argv(blank),
                vec!["/bin/sh", "-l", "-i"],
                "{blank:?} should fall back"
            );
        }
    }

    #[test]
    fn an_explicit_command_is_never_replaced_by_the_shell() {
        let cfg = PtyConfig::with_command(
            vec!["nvim".to_string(), "a.rs".to_string()],
            PathBuf::from("/tmp"),
        );
        assert_eq!(cfg.resolve_command(), vec!["nvim", "a.rs"]);
    }

    #[test]
    fn resolve_pane_term_prefers_tmux_when_available() {
        let root =
            std::env::temp_dir().join(format!("shux-pty-term-prefers-tmux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        create_terminfo_entry(&root, "xterm-256color");
        create_terminfo_entry(&root, "screen-256color");
        create_terminfo_entry(&root, "tmux-256color");

        assert_eq!(
            resolve_pane_term_from_roots(std::slice::from_ref(&root)),
            "tmux-256color"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resolve_pane_term_falls_back_to_screen_before_xterm() {
        let root = std::env::temp_dir().join(format!(
            "shux-pty-term-fallback-screen-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        create_terminfo_entry(&root, "xterm-256color");
        create_terminfo_entry(&root, "screen-256color");

        assert_eq!(
            resolve_pane_term_from_roots(std::slice::from_ref(&root)),
            "screen-256color"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resolve_pane_term_uses_xterm_as_last_installed_candidate() {
        let root = std::env::temp_dir().join(format!(
            "shux-pty-term-fallback-xterm-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        create_terminfo_entry(&root, "xterm-256color");

        assert_eq!(
            resolve_pane_term_from_roots(std::slice::from_ref(&root)),
            "xterm-256color"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    // ── the drain loop at child exit (issue #162) ─────────────────────
    //
    // The sequences a pane's last read actually sees. These run the same code
    // on every host, which is the point: the macOS-only arm is what lost a
    // finished pane's output, and no Linux runner could reach it.

    /// `read` returning a scripted sequence, one call at a time.
    fn scripted(
        steps: Vec<nix::Result<&'static [u8]>>,
    ) -> impl FnMut(&mut [u8]) -> nix::Result<usize> {
        let mut steps = steps.into_iter();
        move |dst: &mut [u8]| match steps.next() {
            Some(Ok(bytes)) => {
                let n = bytes.len().min(dst.len());
                dst[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }
            Some(Err(e)) => Err(e),
            None => Err(nix::errno::Errno::EAGAIN),
        }
    }

    #[test]
    fn eio_is_pty_eof_on_every_unix() {
        // Not just Linux: a macOS pane exit lands here too.
        assert!(is_pty_eof_errno(nix::errno::Errno::EIO));
        assert!(!is_pty_eof_errno(nix::errno::Errno::EAGAIN));
    }

    /// Kept under its original name so `check-test-inventory` sees no test
    /// disappear. It asserted a platform gate that no longer exists; what
    /// survives of it is the half that was always true, and the general
    /// contract now lives in `eio_is_pty_eof_on_every_unix`.
    #[test]
    fn linux_eio_is_treated_as_pty_eof() {
        assert!(is_pty_eof_errno(nix::errno::Errno::EIO));
    }

    #[test]
    fn the_last_bytes_before_eof_survive() {
        let mut buf = [0u8; 64];
        let n = drain_with(
            &mut buf,
            scripted(vec![Ok(b"TRUECOLOR\n"), Err(nix::errno::Errno::EIO)]),
        )
        .expect("EOF after a short read is not an error");
        assert_eq!(&buf[..n], b"TRUECOLOR\n");
    }

    #[test]
    fn a_read_error_never_eats_the_bytes_already_read() {
        // Any failing errno, not just the EOF one: the caller gets the data
        // now and the error on the next call.
        for errno in [nix::errno::Errno::ENXIO, nix::errno::Errno::EBADF] {
            let mut buf = [0u8; 64];
            let n = drain_with(&mut buf, scripted(vec![Ok(b"TRUECOLOR\n"), Err(errno)]))
                .unwrap_or_else(|e| panic!("{errno:?} after a short read dropped the bytes: {e}"));
            assert_eq!(&buf[..n], b"TRUECOLOR\n");
        }
    }

    #[test]
    fn an_error_with_nothing_buffered_is_still_an_error() {
        let mut buf = [0u8; 64];
        let err = drain_with(&mut buf, scripted(vec![Err(nix::errno::Errno::ENXIO)]))
            .expect_err("a bare read failure must surface");
        assert_eq!(err.raw_os_error(), Some(nix::errno::Errno::ENXIO as i32));

        // …and EOF with nothing buffered is a clean zero, not an error.
        assert_eq!(
            drain_with(&mut buf, scripted(vec![Err(nix::errno::Errno::EIO)])).unwrap(),
            0
        );
    }

    #[test]
    fn a_full_buffer_stops_the_drain() {
        let mut buf = [0u8; 4];
        assert_eq!(
            drain_with(&mut buf, scripted(vec![Ok(b"ab"), Ok(b"cd"), Ok(b"ef")])).unwrap(),
            4
        );
        assert_eq!(&buf, b"abcd");
    }

    #[test]
    fn nothing_readable_yet_is_would_block() {
        let mut buf = [0u8; 64];
        let err = drain_with(&mut buf, scripted(vec![Err(nix::errno::Errno::EAGAIN)]))
            .expect_err("an empty nonblocking read must not look like EOF");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod unread_input_tests {
    //! Input a program has not read yet, on the ring macOS holds it in.

    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    use shux_testkit::BUDGET;

    use super::*;

    const LINE: LocalFlags = LocalFlags::ICANON.union(LocalFlags::ISIG);
    const RAW: LocalFlags = LocalFlags::empty();

    /// A program that has read nothing yet: the tests read its terminal for it.
    async fn unread_program() -> (PtyHandle, PtyInputWriter, File) {
        let script = "trap '' INT QUIT TSTP; echo ready; exec sleep 1000";
        let command = ["sh", "-c", script].map(String::from).to_vec();
        let config = PtyConfig::with_command(command, PathBuf::from("/tmp"));
        let mut handle = PtyHandle::spawn(&config).unwrap();
        // Printed once a signal cannot end the program.
        assert!(handle.read(&mut [0; 64]).await.unwrap() > 0);
        let input = handle.input_writer().unwrap();
        let slave = handle.slave.as_ref().unwrap();
        set_nonblocking(slave).unwrap();
        let terminal = File::from(slave.try_clone().unwrap());
        (handle, input, terminal)
    }

    fn set_mode(terminal: &File, mode: LocalFlags) {
        let mut modes = tcgetattr(terminal).unwrap();
        modes
            .local_flags
            .remove(LINE | LocalFlags::NOFLSH | LocalFlags::ECHO);
        modes.local_flags.insert(mode);
        tcsetattr(terminal, SetArg::TCSANOW, &modes).unwrap();
    }

    /// How much of `data` goes while the program reads nothing.
    async fn write(input: &mut PtyInputWriter, data: &[u8]) -> usize {
        let mut sent = 0;
        while sent < data.len() {
            let more = input.write_some(&data[sent..]);
            match tokio::time::timeout(std::time::Duration::ZERO, more).await {
                Ok(n) => sent += n.unwrap(),
                Err(_held) => break,
            }
        }
        sent
    }

    /// What the program gets by reading until nothing is left.
    fn read(mut terminal: &File) -> Vec<u8> {
        let mut got = Vec::new();
        let end = std::io::Read::read_to_end(&mut terminal, &mut got).unwrap_err();
        assert_eq!(end.kind(), std::io::ErrorKind::WouldBlock);
        got
    }

    fn numbered_lines(n: usize) -> Vec<u8> {
        (0..n)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect()
    }

    /// Issue #413: input past the ring's end is damaged when a shell goes back to
    /// line mode to run a command.
    #[tokio::test]
    async fn unread_input_survives_a_switch_to_line_mode() {
        let (_program, mut input, terminal) = unread_program().await;
        let lines = numbered_lines(200);
        set_mode(&terminal, RAW);
        // What is left of a partly read input starts further into the ring.
        assert_eq!(write(&mut input, &lines[..100]).await, 100);
        let mut got = vec![0; 50];
        std::io::Read::read_exact(&mut &terminal, &mut got).unwrap();
        let sent = 100 + write(&mut input, &lines[100..]).await;
        set_mode(&terminal, LINE);
        got.extend(read(&terminal));
        // The unfinished last line.
        set_mode(&terminal, RAW);
        got.extend(read(&terminal));
        assert_eq!(
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(&lines[..sent])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn held_input_goes_once_the_program_reads_or_waits_for_its_line() {
        let (_program, mut input, terminal) = unread_program().await;
        let line = [b'x'; 1500];
        set_mode(&terminal, RAW);
        assert_eq!(write(&mut input, &line).await, 1000);
        let start = tokio::time::Instant::now();
        let (sent, got) = tokio::join!(input.write_some(&line[..1000]), async { read(&terminal) });
        assert_eq!((sent.unwrap(), got.len()), (1000, 1000));
        assert!(start.elapsed().is_zero(), "the read itself lets input go");

        // Line mode does not show the program an unfinished line, so no read can
        // make room for the line's end.
        let (sent, ()) = tokio::join!(
            tokio::time::timeout(BUDGET, input.write_some(b"end\n")),
            async { set_mode(&terminal, LINE) }
        );
        assert_eq!(sent.expect("the line's end is still held").unwrap(), 4);
        assert_eq!(read(&terminal), [&line[..1000], b"end\n"].concat());
    }

    /// Keys typed in a full-screen program never end a line.
    #[tokio::test]
    async fn keys_typed_ahead_in_raw_mode_are_not_held_for_want_of_a_newline() {
        let (_program, mut input, terminal) = unread_program().await;
        set_mode(&terminal, RAW);
        for _ in 0..3 {
            assert_eq!(write(&mut input, &[b'k'; 500]).await, 500);
            assert_eq!(read(&terminal).len(), 500);
        }
        assert_eq!(write(&mut input, b"j").await, 1);
        assert_eq!(write(&mut input, b"j").await, 1, "the key before is unread");
    }

    /// Line mode cuts a line at 1,024 bytes and swallows the rest, and Ctrl-D
    /// hands an unfinished line over.
    #[tokio::test]
    async fn an_unfinished_line_is_never_held() {
        let (_program, mut input, terminal) = unread_program().await;
        set_mode(&terminal, LINE);
        assert_eq!(write(&mut input, &[b'x'; 1000]).await, 1000);
        assert_eq!(write(&mut input, b"\x04").await, 1);
        assert_eq!(read(&terminal), [b'x'; 1000]);

        let long = [&[b'y'; 3000][..], b"\n"].concat();
        assert_eq!(write(&mut input, &long).await, long.len());
        set_mode(&terminal, RAW);
        assert_eq!(read(&terminal), long[..1024]);
    }

    /// True raw mode has no signal keys. A program such as less keeps them while
    /// reading a byte at a time.
    #[tokio::test]
    async fn a_key_the_terminal_signals_on_passes_what_is_held() {
        let (_program, mut input, terminal) = unread_program().await;
        let lines = numbered_lines(200);
        for mode in [RAW, LINE | LocalFlags::NOFLSH] {
            set_mode(&terminal, mode);
            assert!(!input.signals(0x03), "{mode:?} keeps unread input");
        }
        for mode in [LINE, LocalFlags::ISIG] {
            set_mode(&terminal, mode);
            assert!(!input.signals(b'q'), "an ordinary key");
            for key in [0x03, 0x1c, 0x1a] {
                assert!(write(&mut input, &lines).await < lines.len());
                assert!(input.interrupt(key), "{key:#x} in {mode:?}");
                assert_eq!(read(&terminal), b"", "{key:#x} in {mode:?}");
            }
        }

        // The one line that leaves the terminal no room for a key.
        set_mode(&terminal, LINE);
        let line = [&[b'x'; 1022][..], b"\n"].concat();
        assert_eq!(write(&mut input, &line).await, line.len());
        assert!(input.interrupt(0x03));
        assert_eq!(read(&terminal), b"");
    }
}
