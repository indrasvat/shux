//! Daemon bootstrap and the `daemon` subcommand.
//!
//! `run_daemon` forks before tokio starts (PRD §4.5 — forking a
//! multi-threaded process is UB), then `run_rpc_server` wires the graph loop,
//! the pane I/O state, the attach listener and the router together and hands
//! back the handle daemon shutdown drains.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{Mutex, Notify, mpsc};

use crate::pane_io::{PaneIoState, PaneRevision};
use crate::pane_spawn::publish_daemon_config;
use crate::{
    attach, cli, daemon, lens_scratch, onboarding, rpc, session_meta, statusbar_runner, style,
};

#[cfg(target_os = "macos")]
pub(crate) const MALLOC_SPACE_EFFICIENT: &str = "MallocSpaceEfficient";
#[cfg(target_os = "macos")]
pub(crate) const OWN_MALLOC_SPACE_EFFICIENT: &str = "SHUX_OWN_MALLOC_SPACE_EFFICIENT";

const DAEMON_LOG: &str = "SHUX_DAEMON_LOG";

pub(crate) fn daemon_log_path() -> Option<PathBuf> {
    std::env::var_os(DAEMON_LOG)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn uses_lazy_snapshot_fonts() -> bool {
    use shux_core::config::{ConfigHandle, SnapshotFontLoading, default_config_path};

    ConfigHandle::load_or_default(&default_config_path())
        .current()
        .snapshot
        .fonts
        == SnapshotFontLoading::Lazy
}

/// Daemon entry point.
///
/// 1. Daemonize (double-fork) — BEFORE tokio runtime
/// 2. Create tokio runtime
/// 3. Set up CancellationToken tree
/// 4. Start signal handlers
/// 5. Bind UDS
/// 6. Run daemon state loop
pub fn run_daemon(socket_override: Option<PathBuf>) -> anyhow::Result<()> {
    // Resolve the socket BEFORE forking: the pidfile is keyed to it, and
    // `daemonize` is what writes the pidfile.
    let sock_path = match socket_override {
        Some(p) => p,
        None => daemon::socket_path()?,
    };
    let log_path = daemon_log_path();
    if let Some(path) = &log_path {
        // Give the launcher the error before daemonize redirects stderr.
        open_daemon_log(path)?;
    }

    // Step 1: Daemonize BEFORE tokio. The instance lock is held until this
    // function returns, which is after its socket and pidfile are removed.
    let Some(instance_lock) = daemon::daemonize(&sock_path)? else {
        return Ok(());
    };
    let instance_lock = Arc::new(instance_lock);
    // Held before an install can replace the path (see `kept_build`).
    crate::kept_build::open_image(&sock_path);
    #[cfg(target_os = "macos")]
    if std::env::var_os(OWN_MALLOC_SPACE_EFFICIENT).is_some() {
        // libmalloc has already read the daemon's policy. Panes and plugins
        // must inherit only an allocator setting supplied by the caller.
        // SAFETY: the daemon is still single-threaded before the runtime starts.
        unsafe {
            std::env::remove_var(MALLOC_SPACE_EFFICIENT);
            std::env::remove_var(OWN_MALLOC_SPACE_EFFICIENT);
        }
    }
    // Panes and plugins must not reuse this daemon's log or an outer
    // terminal's OSC 7577 token.
    // SAFETY: still single-threaded, after the fork and before any runtime.
    unsafe {
        std::env::remove_var(crate::program_resume::TOKEN_VAR);
        std::env::remove_var(DAEMON_LOG);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none()
        && std::env::var_os("GLIBC_TUNABLES").is_none()
        && uses_lazy_snapshot_fonts()
    {
        // Reuse freed pages across blocking workers as panes come and go.
        // SAFETY: the daemon has not started threads and the value is valid
        // for glibc's arena-limit setting.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) };
    }

    // Step 2: Now we are the daemon process — create tokio runtime
    let rt = tokio::runtime::Runtime::new()?;
    let served = rt.block_on(async {
        // The detached daemon's stdio is /dev/null. A private file can collect
        // diagnostics during a user-requested canary.
        use tracing_subscriber::fmt::writer::BoxMakeWriter;
        let writer = log_path
            .as_deref()
            .map(open_daemon_log)
            .transpose()?
            .map_or_else(
                || BoxMakeWriter::new(std::io::stdout),
                |file| BoxMakeWriter::new(std::sync::Mutex::new(file)),
            );
        tracing_subscriber::fmt()
            .with_env_filter("shux=info")
            .with_target(false)
            .with_ansi(false)
            .with_writer(writer)
            .init();

        let tokens = shux_core::daemon::ShutdownTokens::new();
        let config_reload_notify = Arc::new(Notify::new());
        let (cmd_tx, cmd_rx) = mpsc::channel(64);

        // Start signal handler
        daemon::spawn_signal_handler(cmd_tx.clone(), tokens.clone()).await?;

        let runtime_dir = daemon::ensure_runtime_dir()?;

        // Once another daemon holds the instance lock it serves the socket;
        // staying would leave this one's sessions reachable by nobody.
        {
            let lock = instance_lock.clone();
            let cancel = tokens.root.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(shux_rpc::uds::CHECK_INTERVAL);
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tick.tick() => {}
                    }
                    let lock = lock.clone();
                    let custody = tokio::task::spawn_blocking(move || lock.check()).await;
                    if custody.is_ok_and(|c| c == daemon::Custody::Lost) {
                        tracing::error!("another daemon took the instance lock; shutting down");
                        cancel.cancel();
                        break;
                    }
                }
            });
        }
        let rebind_gate: shux_rpc::uds::RebindGate = {
            let lock = instance_lock.clone();
            Arc::new(move || lock.check() == daemon::Custody::Held)
        };

        // Daemon-level lens audit log (LENS-R-052): ONE instance for the
        // whole daemon — the chain head is cached in memory, so a second
        // opener would fork the chain. Built before the startup reap so
        // reap(reason=registry) entries chain onto the same log.
        let lens_audit = lens_scratch::LensAuditLog::open_default();

        // Lens scratch registry startup reap (LENS-R-044, DEC-7): scratch
        // sessions never survive a restart. Signal the prior daemon's
        // groups before starting RPC. The live registry tracks groups
        // that still need confirmation.
        let (reaped, unresolved_scratch) =
            lens_scratch::ScratchRegistry::startup_reap(&runtime_dir, &lens_audit).await;
        if reaped > 0 {
            tracing::info!(
                reaped,
                "startup: reaped orphaned scratch sessions from a prior daemon"
            );
        }

        // Set up SessionGraph + graph loop.
        //
        // The path the CLIENT resolved, not a second independent guess. The
        // client honours `--socket` / `SHUX_SOCKET` and the daemon did not, so
        // pointing `SHUX_SOCKET` at an unreachable path made the client probe
        // one socket while the daemon it had just auto-started served another.
        // They never met: the client retried, gave up, and left a fully
        // working daemon behind with nothing referencing it — and every
        // subsequent invocation did it again, each new daemon overwriting the
        // pidfile so `daemon stop` could only ever reap the last one.
        let cancel = tokens.root.clone();
        crate::registry::name(&sock_path);
        let teardown = run_rpc_server(
            sock_path.clone(),
            rebind_gate,
            cancel.clone(),
            lens_audit,
            unresolved_scratch,
            true,
        )
        .await?;
        {
            let socket = sock_path.clone();
            tokio::task::spawn_blocking(move || crate::kept_build::keep(&socket));
        }
        crate::registry::join(&sock_path, &runtime_dir);

        // Run the daemon state loop (blocks until shutdown)
        shux_core::daemon::run_daemon_state_loop(cmd_rx, tokens.clone(), config_reload_notify)
            .await;

        // Root cancellation is idempotent. Do it here as a final guard,
        // then wait for pane PTY tasks and plugins to reap their process
        // groups before the runtime starts dropping tasks.
        tokens.root.cancel();
        teardown.drain().await;

        // The RPC server has already removed its own socket.
        crate::registry::leave();
        crate::kept_build::remove_build_file(&sock_path);
        daemon::remove_own_pid_file_for(&sock_path)?;
        tracing::info!("Daemon shut down cleanly");

        Ok::<(), anyhow::Error>(())
    });
    // A write stuck in the blocking pool (a stalled FIFO reader, a hung
    // filesystem) must not hold the process past its drain budgets.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    served?;

    Ok(())
}

fn open_daemon_log(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    anyhow::ensure!(
        path.is_absolute(),
        "SHUX_DAEMON_LOG must be absolute: {}",
        path.display()
    );
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open SHUX_DAEMON_LOG {}", path.display()))?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "SHUX_DAEMON_LOG must be a regular file: {}",
        path.display()
    );
    Ok(file)
}

/// A process's argv. Exactly one variant is built per platform.
#[derive(Debug)]
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "`Exact` is read from /proc, which only Linux has")
)]
#[cfg_attr(
    all(target_os = "linux", not(test)),
    expect(dead_code, reason = "Linux builds `Joined` only in tests")
)]
enum ProcessArgv {
    /// From `/proc`: boundaries are real, and the cwd a relative `--socket`
    /// resolves against is known. Linux only.
    Exact(Vec<String>, Option<PathBuf>),
    /// From `ps`: space-joined, boundaries unrecoverable.
    Joined(String),
}

/// The argv of `pid`, or `None` if it cannot be read or `pid` is another
/// user's: argv is anyone's to choose, and root can signal anything.
/// `/proc` is authoritative here, empty included: `cmdline` reads back empty
/// mid-exec and for zombies, and `None` makes the caller poll again rather than
/// fall through to the lossy `ps` path.
#[cfg(target_os = "linux")]
fn process_argv(pid: u32) -> Option<ProcessArgv> {
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(format!("/proc/{pid}")).ok()?.uid();
    if owner != nix::unistd::geteuid().as_raw() {
        return None;
    }
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
    (!argv.is_empty()).then_some(ProcessArgv::Exact(argv, cwd))
}

/// Run a process-table probe that inherits nothing but its stdio.
#[cfg(not(target_os = "linux"))]
fn probe(cmd: &mut std::process::Command) -> std::io::Result<std::process::Output> {
    shux_pty::inherit_only_stdio(cmd);
    cmd.output()
}

/// `-ww` is not optional: BSD `ps` truncates argv without it.
#[cfg(not(target_os = "linux"))]
fn process_argv(pid: u32) -> Option<ProcessArgv> {
    let out = probe(std::process::Command::new("ps").args([
        "-ww",
        "-p",
        &pid.to_string(),
        "-o",
        "uid=,args=",
    ]))
    .ok()?;
    joined_if_ours(String::from_utf8_lossy(&out.stdout).trim())
}

/// A `uid args` line from `ps`, kept only when `uid` is ours.
#[cfg_attr(
    all(target_os = "linux", not(test)),
    expect(dead_code, reason = "Linux reads `ps` output only in tests")
)]
fn joined_if_ours(line: &str) -> Option<ProcessArgv> {
    let (uid, args) = line.split_once(' ')?;
    let args = args.trim();
    (uid.parse() == Ok(nix::unistd::geteuid().as_raw()) && !args.is_empty())
        .then(|| ProcessArgv::Joined(args.to_string()))
}

/// Whether a space-joined argv serves exactly `socket`.
///
/// Splitting on whitespace would lose a socket path containing a space, so the
/// expected rendering is matched instead. The match must end at a space or
/// end-of-string, or `/a/x.sock` would also match `/a/x.sock2`.
fn joined_serves_socket(joined: &str, socket: &Path) -> bool {
    let socket = socket.to_string_lossy();
    let needle = format!(" --socket {socket}");
    joined
        .split_once(&needle)
        .is_some_and(|(_, rest)| rest.is_empty() || rest.starts_with(' '))
}

/// Whether the absolute `--socket` a daemon was spawned with names the same
/// socket as `socket`. The flag directly follows `__daemon` and its value runs
/// to the end, so the value may hold spaces, even the flag's own text. Two
/// aliases of one directory spell it differently but share a key. A relative
/// one resolves against the daemon's cwd: `serves_relative`.
fn joined_names_socket(joined: &str, socket: &Path) -> bool {
    joined
        .split_once(" __daemon --socket ")
        .is_some_and(|(_, typed)| {
            let typed = Path::new(typed);
            typed.is_absolute() && same_socket(typed, socket)
        })
}

/// The socket a daemon process is serving, read from its own argv.
///
/// An argv without `--socket` names no socket and is nobody's daemon. Inferring
/// "the default" there was a hole: the 085 bystander `watch-for shux __daemon`
/// has no `--socket`, so it was claimed as the default daemon and signalled.
fn served_socket(argv: &[String]) -> Option<PathBuf> {
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        if arg == "--socket" {
            return it.next().map(PathBuf::from);
        }
    }
    None
}

/// Whether two absolute socket paths name the same endpoint, socket file
/// present or not.
fn same_socket(a: &Path, b: &Path) -> bool {
    daemon::socket_key(a) == daemon::socket_key(b)
}

/// True when `pid` is alive AND is a shux daemon serving `socket`.
///
/// The pidfile is untrusted: it survives SIGKILL and reboots and pids get reused, so identity
/// comes from the process's own argv. Deliberately NOT the executable name -- requiring the
/// basename `shux` disowned every renamed build and orphaned its daemon. The served socket is
/// what makes a daemon *ours* rather than merely *a shux daemon*.
pub(crate) fn is_live_shux_daemon(pid: u32, socket: &Path) -> bool {
    if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_err() {
        return false;
    }
    // Without a way to confirm identity, refuse to claim it is ours.
    process_argv(pid).is_some_and(|argv| {
        argv.serves(socket)
            || daemon::typed_socket().is_some_and(|typed| argv.serves_relative(pid, typed, socket))
    })
}

/// The working directory of `pid`, which a relative `--socket` resolves against.
#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// `ps` cannot report a cwd; `lsof` can, as the `n` field of the `cwd` fd.
#[cfg(not(target_os = "linux"))]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    let out = probe(std::process::Command::new("lsof").args([
        "-a",
        "-w",
        "-p",
        &pid.to_string(),
        "-d",
        "cwd",
        "-Fn",
    ]))
    .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(PathBuf::from)
        .filter(|cwd| cwd.is_absolute())
}

impl ProcessArgv {
    fn serves(&self, socket: &Path) -> bool {
        match self {
            ProcessArgv::Exact(argv, cwd) => argv_is_daemon_for(argv, cwd.as_deref(), socket),
            // Daemons spawn with the socket's key; earlier builds, as typed.
            ProcessArgv::Joined(joined) => {
                joined.contains(" __daemon")
                    && (joined_serves_socket(joined, &daemon::socket_key(socket))
                        || joined_names_socket(joined, socket)
                        || joined_serves_socket(joined, socket))
            }
        }
    }

    /// Whether `pid`, whose argv carries the relative spelling `typed` (as a
    /// daemon an earlier build started does), serves `socket` from its own cwd.
    /// Only the space-joined argv needs this: the exact one resolves its cwd.
    fn serves_relative(&self, pid: u32, typed: &Path, socket: &Path) -> bool {
        let ProcessArgv::Joined(joined) = self else {
            return false;
        };
        typed.is_relative()
            && joined.contains(" __daemon")
            && joined_serves_socket(joined, typed)
            && process_cwd(pid).is_some_and(|cwd| same_socket(&cwd.join(typed), socket))
    }
}

/// Every process with a readable argv, for finding a daemon nothing names.
#[cfg(target_os = "linux")]
fn all_processes() -> Vec<(u32, ProcessArgv)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| Some((pid, process_argv(pid)?)))
        .collect()
}

/// One `ps` for the whole table: a `ps` per pid would cost a fork each.
#[cfg(not(target_os = "linux"))]
fn all_processes() -> Vec<(u32, ProcessArgv)> {
    let Ok(out) = probe(std::process::Command::new("ps").args(["-ww", "-Ao", "pid=,uid=,args="]))
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim().split_once(' ')?;
            Some((pid.parse().ok()?, joined_if_ours(rest.trim_start())?))
        })
        .collect()
}

/// Whether `argv`, run in `cwd`, is a shux daemon serving `socket`. Split out
/// so it can be tested against hand-built argv.
fn argv_is_daemon_for(argv: &[String], cwd: Option<&Path>, socket: &Path) -> bool {
    // Exact argv position, not a substring match (085 QA P3): a bystander whose command line
    // merely CONTAINS both words -- say `watch-for shux __daemon` -- must not be accepted.
    if argv.get(1).map(String::as_str) != Some("__daemon") {
        return false;
    }
    served_socket(argv)
        .and_then(|served| match served.is_absolute() {
            true => Some(served),
            false => cwd.map(|cwd| cwd.join(served)),
        })
        .is_some_and(|served| same_socket(&served, socket))
}

/// Whether `pid` holds the instance lock for `socket` open. Linux only: on
/// other platforms argv and owner are all there is to go on.
fn holds_instance_lock(pid: u32, socket: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |m: std::fs::Metadata| (m.dev(), m.ino());
        let Some(lock) = daemon::instance_lock_path_for(socket)
            .ok()
            .and_then(|path| std::fs::metadata(path).ok())
        else {
            return false;
        };
        let lock = id(lock);
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .filter_map(|fd| std::fs::metadata(fd.ok()?.path()).ok())
            .any(|m| id(m) == lock)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, socket);
        true
    }
}

/// The pid of our live daemon for `socket`.
///
/// The only sanctioned way to turn a pidfile into a pid you may signal: `daemon
/// stop` and the stale-daemon restart in `client` both come through here, so
/// the identity check cannot be forgotten. pid 0 and 1 are rejected: `kill(0,
/// ..)` signals the process group and pid 1 is init. The instance lock records
/// its holder's pid too, so a daemon whose pidfile was lost is still found.
pub(crate) fn our_live_daemon(socket: &Path) -> Option<u32> {
    let live = |path: &Path| {
        daemon::read_pid_at(path).filter(|&pid| pid > 1 && is_live_shux_daemon(pid, socket))
    };
    let named = daemon::pid_file_candidates(socket)
        .ok()?
        .iter()
        .find_map(|pidfile| live(pidfile));
    // A daemon whose pidfile was lost and whose pid in the lock was overwritten
    // is named by nothing, so the process table is the last place left to look.
    named
        .or_else(|| live(&daemon::instance_lock_path_for(socket).ok()?))
        .or_else(|| {
            all_processes()
                .into_iter()
                .find(|(pid, argv)| {
                    *pid > 1
                        && argv.serves(socket)
                        && holds_instance_lock(*pid, socket)
                        && is_live_shux_daemon(*pid, socket)
                })
                .map(|(pid, _)| pid)
        })
}

/// `shux daemon stop|status` — the missing half of the daemon lifecycle (085 F5).
///
/// The daemon auto-starts on first use and outlives the command, so every scripted or CI
/// invocation leaked one. There was no verb to stop it, and the documented workaround was
/// `pkill -f "shux __daemon"` — which also kills other checkouts' and other agents'
/// daemons. This reaps exactly the pid in this runtime dir's pidfile.
///
/// Deliberately never auto-starts a daemon: starting one in order to stop it would be
/// absurd, and `status` must be able to report "not running".
pub(crate) async fn handle_daemon_command(
    command: cli::DaemonCommand,
    format: cli::OutputFormat,
    socket: &Path,
    named: Option<&Path>,
) -> anyhow::Result<()> {
    let ours = our_live_daemon(socket);

    match command {
        cli::DaemonCommand::Status => {
            let workspace = match ours {
                Some(_) => ask_workspace(socket).await,
                None => serde_json::Value::Null,
            };
            match format {
                // The first two fields keep their bytes: scripts match on them.
                cli::OutputFormat::Json => match ours {
                    Some(p) => {
                        println!("{{\"running\": true, \"pid\": {p}, \"workspace\": {workspace}}}")
                    }
                    None => println!(
                        "{{\"running\": false, \"pid\": null, \"workspace\": {workspace}}}"
                    ),
                },
                _ => {
                    match ours {
                        Some(p) => println!(
                            "{} {}",
                            style::success("daemon running"),
                            style::muted(format!("pid {p}"))
                        ),
                        None => println!("{}", style::warning("daemon not running")),
                    }
                    style::print_workspace_status(&workspace);
                }
            }
            Ok(())
        }
        cli::DaemonCommand::List => {
            let registry = crate::registry::Registry::open(&crate::registry::default_dir()?)?;
            let mut scanned = registry.scan()?;
            if let Some(named) = named {
                scanned = crate::registry::serving(scanned, named);
                if scanned.is_empty() {
                    anyhow::bail!(crate::registry::none_serves(named));
                }
            }
            match format {
                cli::OutputFormat::Json => println!("{}", style::daemon_list_json(&scanned)),
                cli::OutputFormat::Plain => style::print_daemon_list_plain(&scanned),
                _ => style::print_daemon_list(registry.path(), &scanned),
            }
            Ok(())
        }
        cli::DaemonCommand::Stop { discard: true } => discard_workspace(socket, format).await,
        cli::DaemonCommand::Stop { discard: false } => {
            let Some(p) = ours else {
                // Idempotent, and exit 0: a cleanup trap may run this twice
                // (skills/shux/references/gate.md).
                if let cli::OutputFormat::Json = format {
                    println!("{{\"stopped\": false, \"reason\": \"not_running\"}}");
                } else {
                    println!("{}", style::muted("no daemon running"));
                }
                return Ok(());
            };
            let gone = stop_and_wait(p, socket).await;
            if let cli::OutputFormat::Json = format {
                println!("{{\"stopped\": {gone}, \"pid\": {p}}}");
            } else if gone {
                println!(
                    "{} {}",
                    style::success("daemon stopped"),
                    style::muted(format!("pid {p}"))
                );
            }
            if !gone {
                anyhow::bail!(not_gone(p));
            }
            Ok(())
        }
        cli::DaemonCommand::Upgrade { .. } => {
            anyhow::bail!("`daemon upgrade` is dispatched to cli::handle_daemon_upgrade")
        }
    }
}

/// `daemon.workspace` from the running daemon, bounded; `null` when it does not
/// answer in time. Never starts a daemon.
async fn ask_workspace(socket: &Path) -> serde_json::Value {
    let ask = async {
        let mut stream = crate::client::try_connect(socket).await.ok()?;
        crate::cli::rpc_call(&mut stream, "daemon.workspace", serde_json::json!({}))
            .await
            .ok()
    };
    tokio::time::timeout(crate::patience::peer_patience(), ask)
        .await
        .ok()
        .flatten()
        .unwrap_or(serde_json::Value::Null)
}

/// `daemon stop --discard`: stop the daemon, then delete its saved workspace,
/// holding the start lock throughout so no client starts (and restores) one
/// in between.
async fn discard_workspace(socket: &Path, format: cli::OutputFormat) -> anyhow::Result<()> {
    // After a reboot the runtime dir is gone; the saved workspace is not.
    daemon::ensure_runtime_dir()?;
    let start_lock_path = daemon::start_lock_path_for(socket)?;
    let deadline = std::time::Instant::now() + crate::patience::peer_patience();
    let _start_lock = loop {
        if let Some(lock) = daemon::try_lock_file(&start_lock_path)? {
            break lock;
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("another shux command is starting a daemon here; retry");
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "another process holds the start lock; there is no event to wait on"
        )]
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // Under the start lock: no client can start one after this look.
    let ours = our_live_daemon(socket);
    if let Some(p) = ours {
        let pid = nix::unistd::Pid::from_raw(p as i32);
        let started = crate::procinfo::info(p).map(|info| info.start);
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGCONT);
        if !stop_and_wait(p, socket).await && is_live_shux_daemon(p, socket) {
            // Discarding is asked for outright: one that will not stop is ended.
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
            if !crate::client::daemon_left(p, socket, started).await {
                anyhow::bail!("daemon (pid {p}) survived SIGKILL; its workspace was not discarded");
            }
        }
    }
    let root = crate::workspace_store::state_root().ok_or_else(|| {
        anyhow::anyhow!("no state directory: neither XDG_STATE_HOME nor HOME is set")
    })?;
    let key = crate::workspace_store::key_for(&daemon::socket_key(socket));
    let store = match crate::workspace_store::Store::open(&root, &key) {
        Ok(store) => store,
        Err(crate::workspace_store::OpenError::Held { holder }) => anyhow::bail!(
            "the workspace is still held by pid {}; it was not discarded",
            holder.map_or("unknown".into(), |p| p.to_string())
        ),
        Err(crate::workspace_store::OpenError::Unusable(e)) => {
            anyhow::bail!(
                "cannot open the saved workspace under {}: {e}",
                root.display()
            )
        }
    };
    // The saved workspace is the only record of shells a killed daemon left
    // running; end them before it goes.
    let saved = store.read_workspace(shux_core::persist::MAX_FILE_BYTES);
    if let Ok(Some(bytes)) = saved
        && let Ok(ws) =
            shux_core::persist::decode(&bytes, &daemon::socket_key(socket).to_string_lossy())
    {
        let shells = ws
            .sessions
            .iter()
            .flat_map(|s| &s.windows)
            .flat_map(|w| &w.panes)
            .filter_map(|p| p.process.as_ref());
        for shell in shells {
            crate::workspace::reap_orphan(shell).await;
        }
    }
    store.discard()?;
    if let cli::OutputFormat::Json = format {
        println!(
            "{}",
            serde_json::json!({"stopped": ours.is_some(), "pid": ours, "discarded": true})
        );
    } else {
        style::print_success("Discarded", "the saved workspace", None)?;
    }
    Ok(())
}

/// SIGTERM daemon `p` and wait for it to go: whether it went.
pub(crate) async fn stop_and_wait(p: u32, socket: &Path) -> bool {
    // SIGTERM → the daemon's signal handler runs a graceful shutdown.
    let started = crate::procinfo::info(p).map(|info| info.start);
    let pid = nix::unistd::Pid::from_raw(p as i32);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
    // Nothing is unlinked here: the daemon removes its own socket and pidfile
    // on the way out, and by now a client may have started its successor.
    crate::client::daemon_left(p, socket, started).await
}

pub(crate) fn not_gone(p: u32) -> String {
    format!(
        "daemon (pid {p}) did not exit within {:?} of SIGTERM; it may be busy draining its \
         panes, stopped or wedged -- retry, or kill it",
        crate::patience::peer_patience()
    )
}

/// What daemon shutdown drains once the state loop has returned.
pub(crate) struct Teardown {
    io_state: Arc<Mutex<PaneIoState>>,
    graph: shux_core::graph::GraphHandle,
    graph_stop: tokio_util::sync::CancellationToken,
    plugins: shux_plugin::PluginManager,
    share: crate::share::Gateway,
    connections: tokio_util::task::TaskTracker,
}

/// How long a leaving daemon waits for its connections to write their last
/// replies: the call that ended it, and the refusals of calls it will not run.
const CONNECTIONS_DRAIN: std::time::Duration = std::time::Duration::from_secs(2);

impl Teardown {
    /// End every share viewer, then reap every pane and every plugin, and let
    /// every connection write its last reply, side by side.
    pub(crate) async fn drain(self) {
        // First, while every pane is still alive: the workspace as left.
        crate::workspace::save_before_teardown(&self.io_state, &self.graph).await;
        self.graph_stop.cancel();
        if let Err(e) = self.share.stop().await {
            tracing::warn!(error = %e, "share gateway stop");
        }
        self.connections.close();
        let connections = async {
            if tokio::time::timeout(CONNECTIONS_DRAIN, self.connections.wait())
                .await
                .is_err()
            {
                tracing::warn!("connections still open at shutdown");
            }
        };
        tokio::join!(
            shutdown_all_pane_io(self.io_state),
            self.plugins.shutdown(),
            connections
        );
    }
}

/// The daemon's services, run in this process: what [`run_daemon`] serves
/// once forked, on `socket`, under the `XDG_*` directories of this process.
/// For harnesses that drive the share gateway directly, with no tunnel.
pub struct InProcess {
    pub gateway: crate::share::Gateway,
    cancel: tokio_util::sync::CancellationToken,
    teardown: Teardown,
}

impl InProcess {
    pub async fn start(socket: PathBuf) -> anyhow::Result<Self> {
        daemon::ensure_runtime_dir()?;
        let cancel = tokio_util::sync::CancellationToken::new();
        let teardown = run_rpc_server(
            socket,
            Arc::new(|| true),
            cancel.clone(),
            lens_scratch::LensAuditLog::open_default(),
            Vec::new(),
            false,
        )
        .await?;
        Ok(Self {
            gateway: teardown.share.clone(),
            cancel,
            teardown,
        })
    }

    /// Stops serving and reaps every pane.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        self.teardown.drain().await;
    }
}

/// Start the RPC server with a SessionGraph backing session methods.
///
/// Spawns:
/// 1. The SessionGraph graph loop (single-writer task)
/// 2. The RPC Server accept loop
///
/// Both run until `cancel` is triggered.
pub(crate) async fn run_rpc_server(
    socket_path: PathBuf,
    rebind_gate: shux_rpc::uds::RebindGate,
    cancel: tokio_util::sync::CancellationToken,
    lens_audit: Arc<lens_scratch::LensAuditLog>,
    unresolved_scratch: Vec<lens_scratch::RegistryRow>,
    // Save and restore the workspace (#329): the forked daemon only, never an
    // in-process harness.
    restore: bool,
) -> anyhow::Result<Teardown> {
    // EventBus: typed pub/sub for lifecycle events. Wired into SessionGraph
    // so every successful mutation publishes a typed event to subscribers.
    // events.watch / events.history RPC methods read from here.
    let event_bus = shux_core::bus::EventBus::new();

    // Read before the graph exists: `[restore]` decides what it starts from.
    let config_path = shux_core::config::default_config_path();
    let config_handle = shux_core::config::ConfigHandle::load_or_default(&config_path);
    let mut boot = crate::workspace::boot(
        &daemon::socket_key(&socket_path),
        restore,
        &config_handle.current().restore,
    )
    .await?;
    let restored = boot.restored.take();
    let restored_panes: Vec<_> = restored
        .as_ref()
        .map(|r| {
            r.snapshot
                .panes
                .values()
                .map(|p| (p.id, p.cwd.clone()))
                .collect()
        })
        .unwrap_or_default();

    // Create SessionGraph + graph loop. Pass the bus so mutations fire events.
    let (graph, state, extras) = match restored {
        Some(r) => {
            shux_core::model::advance_session_seq_past(r.max_created_seq);
            let (g, s) =
                shux_core::graph::SessionGraph::from_snapshot(r.snapshot, Some(event_bus.clone()));
            (g, s, r.extras)
        }
        None => {
            let (g, s) =
                shux_core::graph::SessionGraph::new_with_event_bus(Some(event_bus.clone()));
            (g, s, Default::default())
        }
    };
    // Before the loop runs, so the writer sees every commit.
    let persist = boot.start(&graph, state.clone(), extras);
    let (graph_tx, graph_rx) = mpsc::channel(256);
    let graph_handle = shux_core::graph::GraphHandle::new(graph_tx, state);
    // Every close, from any caller, is saved before it commits.
    let durability = persist
        .is_enabled()
        .then(|| Arc::new(persist.clone()) as Arc<dyn shux_core::graph::Durability>);
    // Its own lifetime, not root's: shutdown seals the graph (every command
    // already sent is applied) before it saves the last time.
    let graph_stop = tokio_util::sync::CancellationToken::new();
    {
        let graph_stop = graph_stop.clone();
        tokio::spawn(async move {
            shux_core::graph::run_graph_loop_durable(graph, graph_rx, graph_stop, durability).await;
        });
    }

    // Create shared pane I/O state (PTY writers, VTs, command engine,
    // data-plane publisher). The event bus is the SAME bus the
    // control-plane events.watch RPC reads — but per-pane output
    // chunks land on its data plane, separate from
    // `events.history`. See `docs/PR2c-DESIGN.md`.
    let io_state = Arc::new(Mutex::new(
        PaneIoState::new()
            .with_event_bus(event_bus.clone())
            .with_shutdown(cancel.clone())
            .with_persist(persist),
    ));
    // Before any socket binds: these panes get their shell from the restore,
    // and calls about panes wait for it (`Router::wait_until_ready`).
    let (ready_tx, ready_rx) = tokio::sync::watch::channel(restored_panes.is_empty());
    {
        let mut io = io_state.lock().await;
        io.awaiting_restore
            .extend(restored_panes.iter().map(|(p, _)| *p));
        io.restore_ready = ready_rx.clone();
        io.history_budget
            .set_limit(config_handle.current().scrollback.total_bytes);
    }
    let shutdown_io_state = io_state.clone();

    // Lens scratch registry (§8 SPEC-E, LENS-R-040..046). One per daemon
    // incarnation — the startup reap in `run_daemon` already cleared any
    // resolvable rows from a prior incarnation before this runs.
    let scratch_registry =
        lens_scratch::ScratchRegistry::new(&daemon::runtime_dir()?, lens_audit.clone());

    // Seed rows the startup reap could NOT confirm dead (P5 round-4 codex
    // — the daemon-lifecycle half of N3): seeded rows survive normal
    // persists, count toward the quota, and are watched until the kernel
    // confirms their removal. Seeding happens
    // before the RPC server accepts connections, so the very first
    // lens.run sees them in the quota.
    scratch_registry
        .seed_unresolved(
            unresolved_scratch,
            &graph_handle,
            &io_state,
            &event_bus,
            Duration::from_secs(1),
        )
        .await;

    // User config (~/.config/shux/config.toml), loaded above. Missing file is
    // valid — defaults match current hardcoded behavior. Spawn a watcher
    // task so edits to the file are picked up live.
    // Publish before the RPC server accepts connections, so the very first
    // pane spawn already sees `[shell]` (issue #132).
    publish_daemon_config(config_handle.clone());
    // Before any server accepts: a pane spawned before the walker's first
    // pass must already follow the config.
    {
        let cfg = config_handle.current();
        let mut guard = io_state.lock().await;
        guard.program_status_enabled = cfg.program_status.enabled;
        guard.clipboard_config = cfg.clipboard;
    }
    tokio::spawn(crate::program_status::run_config_walker(
        config_handle.clone(),
        io_state.clone(),
        cancel.clone(),
    ));
    // Armed before any server accepts, so an edit made once it serves is seen.
    if let Some(watch) = shux_core::config::watch_config(config_path.clone(), config_handle.clone())
    {
        tokio::spawn(watch.run(cancel.clone()));
    }

    // Status-bar segment cache + runners. One runner task per
    // `[[statusbar.segment]]` in config; restarts when config reloads.
    let segment_cache = statusbar_runner::SegmentCache::new();
    statusbar_runner::spawn_segment_runners(
        config_handle.clone(),
        segment_cache.clone(),
        cancel.clone(),
    );

    // Per-session decorations (git branch, SSH context). Non-persisted,
    // populated on session.create / .ensure, cleared on session.kill.
    // The OOTB status bar reads this on every render — must stay cheap.
    let session_meta_cache = session_meta::SessionMetaCache::new();

    // First-run onboarding state (prefix-discovered, welcome-toast-seen).
    // Single state file under XDG_STATE_HOME loaded once at daemon start.
    let onboarding = onboarding::OnboardingHandle::load();

    // Daemon start instant — drives the "up Nh Nm" segment in the right
    // zone post-hint-dismissal.
    let daemon_start = std::time::Instant::now();

    // The share gateway: built here, serving nothing until a link is made.
    let share = crate::share::Gateway::new(
        attach::AttachDeps {
            graph: graph_handle.clone(),
            io_state: io_state.clone(),
            config: config_handle.clone(),
            segments: segment_cache.clone(),
            meta_cache: session_meta_cache.clone(),
            onboarding: onboarding.clone(),
            daemon_start,
        },
        cancel.clone(),
    );

    // Spawn the attach UDS listener (separate socket, dedicated streaming
    // protocol). The JSON-RPC socket below stays request-response.
    let attach_path = daemon::attach_socket_path_for(&socket_path)?;
    let attach_graph = graph_handle.clone();
    let attach_io = io_state.clone();
    let attach_cancel = cancel.clone();
    let attach_config = config_handle.clone();
    let attach_segments = segment_cache.clone();
    let attach_meta = session_meta_cache.clone();
    let attach_onboarding = onboarding.clone();
    let attach_gate = rebind_gate.clone();
    tokio::spawn(async move {
        if let Err(e) = attach::run_attach_server(
            attach_path,
            attach_graph,
            attach_io,
            attach_config,
            attach_segments,
            attach_meta,
            attach_onboarding,
            daemon_start,
            attach_gate,
            attach_cancel,
        )
        .await
        {
            tracing::error!(error = %e, "attach server error");
        }
    });

    // Panes follow the driver of their session, whatever changed: a client,
    // a pin, a new pane, or a layout change made over RPC.
    tokio::spawn(attach::run_size_reconciler(
        graph_handle.clone(),
        io_state.clone(),
        config_handle.clone(),
        cancel.clone(),
    ));

    // Spawn timeout checker (1s interval)
    let timeout_io = io_state.clone();
    let timeout_cancel = cancel.clone();
    let timeout_graph = graph_handle.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let mut state = timeout_io.lock().await;
                    let _timed_out = state.check_command_timeouts();
                    // The only time-based release of a synchronized-output
                    // window (`CSI ?2026h`), for a pane that has not finished its
                    // frame by the deadline: never one whose output is queued or
                    // awaiting the parse. Same critical section as the PTY read
                    // path, and whatever the release reveals travels the same
                    // routes, or the pane keeps a stale title and stale
                    // checkpoints; hence the alt flag and title read on both
                    // sides of the release.
                    let PaneIoState { vts, sync_gates, .. } = &mut *state;
                    let expired: Vec<_> = vts
                        .iter_mut()
                        .filter(|(pane_id, _)| {
                            !sync_gates
                                .get(pane_id)
                                .is_some_and(shux_pty::PtyOutputProbe::output_pending)
                        })
                        .filter_map(|(pane_id, vt)| {
                            let alt_before = vt.is_alternate_screen();
                            if !vt.release_expired_sync() {
                                return None;
                            }
                            Some((
                                *pane_id,
                                PaneRevision {
                                    content_revision: vt.content_revision(),
                                    last_mutation_ns: vt.last_mutation_ns(),
                                },
                                alt_before != vt.is_alternate_screen(),
                                vt.title().map(str::to_string),
                            ))
                        })
                        .collect();
                    // Only when a frame actually moved. Pulsing every tick
                    // would wake the renderer once a second on an idle daemon
                    // for nothing.
                    if !expired.is_empty() {
                        let mut revealed_titles = Vec::new();
                        for (pane_id, rev, alt_switched, title) in expired {
                            tracing::debug!(
                                %pane_id,
                                alt_switched,
                                "released a stale synchronized-output window"
                            );
                            state.publish_revision(pane_id, rev);
                            // LENS-R-032/DEC-4: the switch was hidden by the
                            // frozen frame, so the PTY path never saw it. A
                            // checkpoint taken on the other screen buffer must
                            // not be diffable against this one.
                            if alt_switched {
                                state.invalidate_checkpoints(pane_id, rev.content_revision);
                            }
                            if let Some(title) = title.filter(|t| !t.is_empty()) {
                                revealed_titles.push((pane_id, title));
                            }
                        }
                        state.render_pulse.bump();
                        // Outside the io_state lock: holding it across the
                        // graph's mpsc send is the deadlock pattern from PR #7.
                        drop(state);
                        for (pane_id, title) in revealed_titles {
                            if let Err(e) =
                                timeout_graph.set_pane_osc_title(pane_id, title).await
                            {
                                tracing::warn!(
                                    %pane_id,
                                    error = %e,
                                    "set_pane_osc_title failed after a synchronized-output \
                                     window timed out",
                                );
                            }
                        }
                    }
                }
                _ = timeout_cancel.cancelled() => break,
            }
        }
    });

    // Plugin host (task 044a phase 0). One PluginManager shared by
    // the plugin RPC handlers and every spawned plugin's I/O task.
    // We set the router on it AFTER `.build()` below, breaking the
    // circular dependency (manager holds Arc<OnceCell<Router>>).
    let plugins = shux_plugin::PluginManager::new(event_bus.clone());

    let event_bus_for_upgrade = event_bus.clone();
    // Build router: system builtins + session + window + pane + pane I/O + lens.run + events + state + plugin methods
    let router = rpc::build_router(
        graph_handle.clone(),
        io_state,
        cancel.clone(),
        session_meta_cache.clone(),
        scratch_registry.clone(),
        config_handle.clone(),
        onboarding.clone(),
        segment_cache.clone(),
        lens_audit.clone(),
        event_bus,
        plugins.clone(),
        share.clone(),
    );

    // Startup assertion: every registered RPC method must declare a
    // sensitivity policy. Catches "added a new method, forgot to
    // classify it" at boot. See
    // `docs/designs/permissions/README.md` §9.6.
    router.assert_every_route_has_policy();
    router.assert_every_route_declares_params();
    // Over the socket and from plugins alike.
    let router = router.wait_until_ready(ready_rx);

    tokio::spawn(rpc::daemon::retire_when_idle(
        graph_handle.clone(),
        event_bus_for_upgrade,
        cancel.clone(),
    ));
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(crate::kept_build::TOUCH_EVERY);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = tick.tick() => {
                        let _ = tokio::task::spawn_blocking(crate::kept_build::touch).await;
                    }
                }
            }
        });
    }

    // Plugin → daemon RPC calls dispatch through this router clone.
    // Setting it now (post-build) is what lets plugins call any
    // method registered above. Also wire in the graph handle so the
    // permission enforcer can look up entity ownership.
    plugins.set_router(router.clone());
    plugins.set_graph(graph_handle.clone()).await;

    // LENS-R-052 denial entries: mirror plugin permission DENIALS of the
    // lens methods into the daemon-level lens audit log (the per-plugin
    // audit log records every denial regardless; this adds the lens view).
    // The caller field here is the one place the identity IS known.
    {
        let audit = lens_audit.clone();
        plugins.set_denial_hook(std::sync::Arc::new(move |_name, uuid, method| {
            const LENS_METHODS: [&str; 5] = [
                "pane.glance",
                "pane.wait_settled",
                "pane.checkpoint",
                "pane.diff_since",
                "lens.run",
            ];
            // Runs inside the plugin's frame dispatch, which is on the
            // blocking pool.
            if LENS_METHODS.contains(&method) {
                audit.append_blocking(serde_json::json!({
                    "ts": lens_scratch::iso_now(),
                    "caller": format!("plugin:{uuid}"),
                    "method": method,
                    "decision": "deny",
                }));
            }
        }));
    }

    let config = shux_rpc::ServerConfig {
        socket_path,
        tcp_addr: String::new(),
        auth_token: None,
    };

    let server =
        shux_rpc::Server::new(config, router, cancel.clone()).with_rebind_gate(rebind_gate);
    let connections = server.connections();
    let workspace_cancel = cancel.clone();

    tokio::spawn(async move {
        if let Err(e) = server.run().await {
            tracing::error!(error = %e, "RPC server error");
            // And then SHUT DOWN. A daemon whose RPC server failed to bind
            // serves nobody, but it used to keep running anyway: the failure
            // was logged inside a detached task, onto a subscriber whose
            // output is /dev/null, while the state loop carried on. The client
            // meanwhile retried its ten times, gave up, and left the thing
            // running — once per invocation, each new daemon overwriting the
            // pidfile so `daemon stop` could only ever reap the last of them.
            // Cancelling the root token unwinds the state loop, which is how
            // every other fatal daemon condition already exits.
            cancel.cancel();
        }
    });

    // Serving already, so a large workspace never holds the socket back.
    tokio::spawn(crate::workspace::restore_panes(
        restored_panes,
        shutdown_io_state.clone(),
        graph_handle.clone(),
        workspace_cancel.clone(),
        ready_tx,
    ));
    tokio::spawn(crate::workspace::run_cwd_sampler(
        shutdown_io_state.clone(),
        graph_handle.clone(),
        workspace_cancel.clone(),
    ));
    tokio::spawn(crate::pane_history::compress_pages(
        shutdown_io_state.clone(),
        config_handle.clone(),
        workspace_cancel.clone(),
    ));
    tokio::spawn(crate::pane_history::run_saver(
        shutdown_io_state.lock().await.history_saver.clone(),
        shutdown_io_state.clone(),
        graph_handle.clone(),
        config_handle.clone(),
        workspace_cancel,
    ));

    Ok(Teardown {
        io_state: shutdown_io_state,
        graph: graph_handle,
        graph_stop,
        plugins,
        share,
        connections,
    })
}

pub(crate) async fn shutdown_all_pane_io(io_state: Arc<Mutex<PaneIoState>>) {
    let (done, teardown_waiters, recordings) = {
        let mut state = io_state.lock().await;
        state.recordings.close_admission();
        let recordings = state.recordings.clone();
        let pane_ids: Vec<_> = state
            .shutdowns
            .keys()
            .chain(state.writers.keys())
            .chain(state.resizers.keys())
            .chain(state.pty_done.keys())
            // An exited pane keeps its VT and status publisher; stop those too.
            .chain(state.vts.keys())
            .chain(state.status.keys())
            .copied()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        // After teardown: it queues the status publishers' joins.
        let (pulse, done) = state.teardown_panes_collecting(&pane_ids, true);
        state
            .teardown_waiters
            .retain(|waiter| !waiter.is_finished());
        let teardown_waiters = std::mem::take(&mut state.teardown_waiters);
        drop(state);
        pulse.bump();
        (done, teardown_waiters, recordings)
    };

    let wait_all = async move {
        for rx in done {
            let _ = rx.await;
        }
        for waiter in teardown_waiters {
            let _ = waiter.await;
        }
    };
    if tokio::time::timeout(crate::patience::peer_patience(), wait_all)
        .await
        .is_err()
    {
        tracing::warn!("timed out waiting for pane PTY tasks during daemon shutdown");
    }
    // Its own budget: a slow PTY drain must not cost a recording its tail.
    recordings.stop_all(crate::pane_record::EndedBy::DaemonShutdown);
    let unfinished = recordings.drain(Duration::from_secs(3)).await;
    if !unfinished.is_empty() {
        tracing::error!(
            ?unfinished,
            "recordings still writing when daemon shutdown gave up on them"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From `ps` alone (macOS), a daemon started through one alias of a
    /// directory too long for a socket address is still found through another.
    #[test]
    fn a_daemon_started_through_one_alias_is_found_through_another() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("r".repeat(120));
        std::fs::create_dir(&real).unwrap();
        // An alias whose name holds the flag's own text must still match whole.
        for name in ["a", "a --socket x"] {
            let (a, b) = (
                root.path().join(name),
                root.path().join(format!("{name}-b")),
            );
            std::os::unix::fs::symlink(&real, &a).unwrap();
            std::os::unix::fs::symlink(&real, &b).unwrap();
            let started = super::daemon::socket_endpoint(&a.join("s.sock"));
            let argv =
                ProcessArgv::Joined(format!("/bin/shux __daemon --socket {}", started.display()));
            assert!(
                argv.serves(&super::daemon::socket_endpoint(&b.join("s.sock"))),
                "alias {name:?}"
            );
        }
    }
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    /// 085 adversarial: `daemon stop` must not SIGTERM whatever number the pidfile holds.
    /// A pidfile survives SIGKILL and reboots, and the OS reuses pids — so its contents can
    /// name a completely unrelated live process. Reproduced before the fix: `daemon stop`
    /// killed an innocent `sleep`. The identity check is what makes the verb safe.
    #[test]
    fn a_live_non_daemon_pid_is_not_mistaken_for_the_daemon() {
        let sock = Path::new("/nonexistent/shux.sock");
        // This test process is alive and is emphatically not a shux daemon.
        assert!(
            !super::is_live_shux_daemon(std::process::id(), sock),
            "a live process that is not `shux __daemon` must never be treated as the daemon"
        );
        // pid 1 is init; signalling it would be catastrophic and it is never our daemon.
        assert!(!super::is_live_shux_daemon(1, sock));

        // 085 QA P3: a bystander whose command line merely CONTAINS both words must be
        // rejected. A substring check accepted this and killed it.
        //
        // argv0 is spoofed with `CommandExt::arg0`, NOT `sh -c 'exec -a ...'`.
        // That shell form is a bashism: `/bin/sh` is dash on Debian and Ubuntu,
        // whose `exec` has no `-a`, so the shell errored out and the "bystander"
        // was already dead by the time the assertion ran. The check then passed
        // because there was no process, not because its argv was rejected --
        // green on every tree, proving nothing. `arg0` is a direct execve and
        // needs no shell at all.
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("/bin/sleep")
            .arg0("watch-for shux __daemon")
            .arg("60")
            .spawn()
            .expect("spawn crafted-argv bystander");
        // Adopted BEFORE the poll below, which asserts and so can panic. An
        // earlier revision killed the child only after the assertions and
        // leaked it on every failure -- nextest reported `FAIL + LEAK`.
        struct Reap(std::process::Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Reap(child);
        let child = &mut child.0;

        // Wait for the exec, not for a duration: before it lands argv is still
        // this test's own, and the negative below would again pass for the
        // wrong reason.
        shux_testkit::wait_until("the bystander to exec", || {
            match super::process_argv(child.id()) {
                Some(super::ProcessArgv::Exact(v, _)) => {
                    v.first().is_some_and(|a| a.contains("watch-for"))
                }
                Some(super::ProcessArgv::Joined(j)) => j.contains("watch-for"),
                None => false,
            }
        });
        let verdict = super::is_live_shux_daemon(child.id(), sock);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            !verdict,
            "a process whose argv merely contains `shux` and `__daemon` is not the daemon"
        );
    }

    /// A daemon is claimed only for the socket it actually serves.
    ///
    /// Without this, any shux daemon at the pidfile's pid qualified -- so on a
    /// recycled pid, `daemon stop` could signal another checkout's daemon.
    #[test]
    fn a_daemon_serving_another_socket_is_not_ours() {
        let argv: Vec<String> = [
            "/opt/shux/bin/shux",
            "__daemon",
            "--socket",
            "/run/other/x.sock",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(
            !super::argv_is_daemon_for(&argv, None, Path::new("/run/mine/x.sock")),
            "a daemon serving another socket must never be ours"
        );
        assert!(
            super::argv_is_daemon_for(&argv, None, Path::new("/run/other/x.sock")),
            "the same argv IS the daemon for the socket it serves -- without this the \
             test would pass on a predicate that rejects everything"
        );
    }

    /// A relative `--socket` names the socket in the daemon's own cwd.
    #[test]
    fn a_relative_socket_resolves_against_the_daemons_cwd() {
        let argv: Vec<String> = ["/opt/shux", "__daemon", "--socket", "rel.sock"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mine = Path::new("/nonexistent-shux-a/rel.sock");
        assert!(super::argv_is_daemon_for(
            &argv,
            Some(Path::new("/nonexistent-shux-a")),
            mine
        ));
        assert!(!super::argv_is_daemon_for(
            &argv,
            Some(Path::new("/nonexistent-shux-b")),
            mine
        ));
        assert!(!super::argv_is_daemon_for(&argv, None, mine));
    }

    /// Identity does not depend on what the executable is called.
    ///
    /// The bug this replaced required the basename to be `shux`, which disowned
    /// every daemon from a renamed build and leaked it.
    #[test]
    fn the_executable_name_does_not_decide_identity() {
        for exe in ["/tmp/shux-AAA", "/opt/shux-0.46.21", "/x/y/shux"] {
            let argv: Vec<String> = [exe, "__daemon", "--socket", "/run/mine/x.sock"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            assert!(
                super::argv_is_daemon_for(&argv, None, Path::new("/run/mine/x.sock")),
                "{exe} serving our socket is our daemon whatever it is called"
            );
        }
    }

    /// `__daemon` must sit at argv[1], not merely appear somewhere.
    #[test]
    fn daemon_must_be_the_first_argument() {
        let argv: Vec<String> = [
            "watch-for",
            "shux",
            "__daemon",
            "--socket",
            "/run/mine/x.sock",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(!super::argv_is_daemon_for(
            &argv,
            None,
            Path::new("/run/mine/x.sock")
        ));
    }

    /// A space-joined argv (the macOS `ps` path) must still resolve the socket.
    ///
    /// Splitting on whitespace loses a socket path containing a space, and the
    /// daemon then fails to recognise ITSELF: `daemon stop` deletes its pidfile
    /// and leaves it running -- this bug, on the platform that cannot use
    /// `/proc`.
    #[test]
    fn a_joined_argv_resolves_a_socket_containing_spaces() {
        let spacey = "/tmp/my sockets/shux.sock";
        let joined = format!("/opt/shux __daemon --socket {spacey}");
        assert!(super::joined_serves_socket(&joined, Path::new(spacey)));
        assert!(!super::joined_serves_socket(
            &joined,
            Path::new("/tmp/my sockets/other.sock")
        ));

        // A prefix must not match: `/a/x.sock` is not `/a/x.sock2`.
        let joined = "/opt/shux __daemon --socket /a/x.sock2".to_string();
        assert!(!super::joined_serves_socket(
            &joined,
            Path::new("/a/x.sock")
        ));
        assert!(super::joined_serves_socket(
            &joined,
            Path::new("/a/x.sock2")
        ));

        // A trailing argument after the socket.
        assert!(super::joined_serves_socket(
            "/opt/shux __daemon --socket /a/x.sock --verbose",
            Path::new("/a/x.sock")
        ));
    }

    /// A space-joined argv carrying the socket's key serves every spelling of it.
    #[test]
    fn a_joined_argv_serves_every_spelling_of_its_key() {
        let spelling = Path::new("/nonexistent-shux-test/sub/../x.sock");
        let key = super::daemon::socket_key(spelling);
        assert_ne!(key, spelling);
        let joined =
            super::ProcessArgv::Joined(format!("/opt/shux __daemon --socket {}", key.display()));
        assert!(joined.serves(spelling));
        assert!(joined.serves(&key));
        assert!(!joined.serves(Path::new("/nonexistent-shux-test/y.sock")));
    }

    /// A space-joined argv with a relative `--socket` serves the socket under
    /// its process's cwd, and no other directory's.
    #[test]
    fn a_joined_relative_argv_serves_the_socket_in_its_cwd() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).expect("mkdir a");
        std::fs::create_dir(&b).expect("mkdir b");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&a)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let typed = Path::new("rel.sock");
        let joined = super::ProcessArgv::Joined("/opt/shux __daemon --socket rel.sock".into());
        let here = joined.serves_relative(pid, typed, &super::daemon::socket_key(&a.join(typed)));
        let there = joined.serves_relative(pid, typed, &super::daemon::socket_key(&b.join(typed)));
        let other = joined.serves_relative(
            pid,
            Path::new("other.sock"),
            &super::daemon::socket_key(&a.join("other.sock")),
        );
        let _ = child.kill();
        let _ = child.wait();
        assert!(here, "missed the daemon serving its own cwd's socket");
        assert!(!there, "claimed another directory's socket");
        assert!(!other, "claimed a spelling its argv does not carry");
    }

    /// A `ps` line is only ours when its owner is.
    #[test]
    fn a_ps_line_is_kept_only_for_our_uid() {
        let me = nix::unistd::geteuid().as_raw();
        let line = format!("{me}   /opt/shux __daemon --socket /a/x.sock");
        assert!(super::joined_if_ours(&line).is_some_and(|a| a.serves(Path::new("/a/x.sock"))));
        let theirs = format!("{} /opt/shux __daemon --socket /a/x.sock", me + 1);
        assert!(super::joined_if_ours(&theirs).is_none());
        assert!(super::joined_if_ours(&format!("{me}")).is_none());
    }

    /// An argv with no `--socket` is nobody's daemon, on either platform.
    ///
    /// Inferring "the default socket" there re-opened the 085 P3 defect on the
    /// macOS path: `watch-for shux __daemon` contains ` __daemon` and has no
    /// `--socket`, so it was claimed as the default daemon and would have been
    /// signalled. Verified failing before the fix.
    #[test]
    fn an_argv_without_socket_is_nobodys_daemon() {
        let default = super::daemon::socket_path().unwrap();
        assert!(!super::joined_serves_socket(
            "watch-for shux __daemon 5",
            &default
        ));
        assert!(!super::joined_serves_socket("/opt/shux __daemon", &default));
        let argv: Vec<String> = ["/opt/shux", "__daemon"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(super::served_socket(&argv), None);
    }

    // Paused clock: the 50ms below elapses only once every task is parked, so
    // "not finished" means shutdown is blocked on the waiter, not slow.
    #[tokio::test(start_paused = true)]
    async fn shutdown_awaits_explicit_teardown_waiters() {
        let pane_id = shux_core::model::PaneId::new();
        let pane_shutdown = CancellationToken::new();
        let (done_tx, done_rx) = oneshot::channel();
        let io_state = Arc::new(Mutex::new(PaneIoState::new()));

        {
            let mut state = io_state.lock().await;
            state.shutdowns.insert(pane_id, pane_shutdown.clone());
            state.pty_done.insert(pane_id, done_rx);
            let pulse = state.teardown_panes(&[pane_id], true);
            pulse.bump();

            assert!(pane_shutdown.is_cancelled());
            assert!(state.pty_done.is_empty());
            assert_eq!(state.teardown_waiters.len(), 1);
        }

        let mut shutdown = tokio::spawn(shutdown_all_pane_io(io_state.clone()));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
                .await
                .is_err(),
            "daemon shutdown must wait for explicit teardown PTY completion"
        );

        done_tx.send(()).unwrap();
        shutdown.await.unwrap();
        assert!(io_state.lock().await.teardown_waiters.is_empty());
    }
}
