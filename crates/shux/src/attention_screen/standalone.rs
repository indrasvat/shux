//! `shux attention`: the screen in a terminal of its own, or its rows as
//! JSON for scripts and agents.

use std::io::IsTerminal as _;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossterm::event::Event;

use super::feed::{self, Lost};
use super::screen::{Daemon, Reach, Screen};
use super::words::{self, Row};
use super::{Exit, Ui};
use crate::cli::OutputFormat;
use crate::style;

/// What happens once the screen has closed on a chosen row.
enum After {
    Say(String),
    Attach {
        socket: PathBuf,
        runtime_dir: PathBuf,
        session: String,
    },
}

/// `shux` reaching the daemon on `socket` whose runtime directory is `dir`,
/// from any environment: its argv after the program, and the variables.
pub(super) fn reach(
    socket: &Path,
    dir: &Path,
) -> (Vec<std::ffi::OsString>, Option<(&'static str, PathBuf)>) {
    let args = vec!["--socket".into(), socket.as_os_str().to_owned()];
    let env = crate::daemon::runtime_dir_env(dir).map(|(k, v)| (k, v.to_owned()));
    (args, env)
}

/// `s` as one shell word.
fn word(s: &std::ffi::OsStr) -> String {
    let s = s.to_string_lossy();
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@".contains(c))
    {
        return s.into_owned();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub async fn run(format: OutputFormat, only: Option<PathBuf>, all: bool) -> anyhow::Result<()> {
    let found = feed::scan(only.as_deref()).map_err(anyhow::Error::msg)?;
    if let (Some(socket), true) = (&only, found.is_empty()) {
        anyhow::bail!(crate::registry::none_serves(socket));
    }
    let tty = std::io::stdout().is_terminal() && shux_ui::attach::terminal_available();
    if !matches!(format, OutputFormat::Text) || !tty {
        let screen = if all {
            read_everything(found).await
        } else {
            read_all(found).await
        };
        match (format, all) {
            (OutputFormat::Plain, false) => style::print_attention_plain(&screen),
            (OutputFormat::Plain, true) => style::print_everything_plain(&screen),
            (_, false) => style::print_attention_json(&screen),
            (_, true) => style::print_everything_json(&screen),
        }
        return Ok(());
    }

    let cfg_path = shux_core::config::default_config_path();
    let live = shux_core::config::ConfigHandle::load_or_default(&cfg_path);
    let stop_reload = tokio_util::sync::CancellationToken::new();
    if let Some(watch) = shux_core::config::watch_config(cfg_path, live.clone()) {
        tokio::spawn(watch.run(stop_reload.clone()));
    }
    let _stop_reload = stop_reload.drop_guard();

    let here = super::everything::Here {
        session: None,
        pane: std::env::var("SHUX_PANE_ID").ok().filter(|p| !p.is_empty()),
    };
    let showing = if all {
        super::everything::View::All
    } else {
        super::everything::View::Need
    };
    let mut ui = Ui::open(found, only, live, here, showing);
    // Installed before the terminal changes, so a kill always restores it.
    let mut signals = shux_ui::terminal::ShutdownSignals::install()?;
    shux_ui::terminal::install_panic_hook();
    let mut guard = shux_ui::terminal::TerminalGuard::enter()?;
    let (tx, mut keys) = tokio::sync::mpsc::channel::<(Event, Option<u64>, std::time::Instant)>(64);
    std::thread::spawn(move || read_keys(tx));
    let mut out = tokio::io::stdout();
    let after = loop {
        let exit = tokio::select! {
            exit = ui.run(&mut keys, &mut out) => Ok(exit),
            signo = signals.recv() => Err(signo),
        };
        let exit = match exit {
            Ok(exit) => exit,
            Err(signo) => {
                guard.leave_bounded(Duration::from_millis(500));
                drop(signals);
                crate::dispatch::die_by_signal(signo);
            }
        };
        match exit {
            Exit::Closed => break None,
            Exit::Go { daemon, row } => {
                ui.going(words::going(&daemon.label, &row));
                ui.draw(&mut out).await;
                match super::unless_given_up(go(&daemon, &row), &mut keys).await {
                    Some(Ok(after)) => break Some(after),
                    Some(Err(why)) => ui.flash(why),
                    None => ui.flash("Stayed here"),
                }
            }
        }
    };
    ui.finish().await;
    drop(keys);
    guard.leave()?;
    drop(signals);
    match after {
        None => Ok(()),
        Some(After::Say(what)) => {
            style::print_attention_went(&what);
            Ok(())
        }
        Some(After::Attach {
            socket,
            runtime_dir,
            session,
        }) => {
            use std::os::unix::process::CommandExt as _;
            let (args, env) = reach(&socket, &runtime_dir);
            let mut cmd = std::process::Command::new(std::env::current_exe()?);
            if let Some((var, value)) = env {
                if var == "TMPDIR" {
                    cmd.env_remove("XDG_RUNTIME_DIR");
                }
                cmd.env(var, value);
            }
            let err = cmd.args(args).args(["session", "attach", &session]).exec();
            Err(anyhow::anyhow!("could not attach to {session}: {err}"))
        }
    }
}

fn read_keys(tx: tokio::sync::mpsc::Sender<(Event, Option<u64>, std::time::Instant)>) {
    // Stdin and stdout both, since macOS polls either as invalid when it is
    // `/dev/tty`. Asked once: a hung-up terminal can stop answering as one.
    let stdin = std::io::stdin();
    let keyboard = stdin.is_terminal().then(|| stdin.as_fd());
    loop {
        match crossterm::event::poll(crate::timeouts::ATTENTION_KEY_POLL) {
            Ok(true) => match crossterm::event::read() {
                Ok(ev) => {
                    if tx
                        .blocking_send((ev, None, std::time::Instant::now()))
                        .is_err()
                    {
                        return;
                    }
                }
                Err(_) => return,
            },
            Ok(false)
                if tx.is_closed()
                    || hung_up(std::io::stdout().as_fd())
                    || keyboard.is_some_and(hung_up) =>
            {
                return;
            }
            Ok(false) => {}
            Err(_) => return,
        }
    }
}

/// Whether `terminal` has hung up. crossterm never says, and with SIGHUP
/// ignored nothing else ends the screen.
fn hung_up(terminal: BorrowedFd<'_>) -> bool {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    // macOS reports POLLHUP only on an fd polled for an event.
    let mut fds = [PollFd::new(terminal, PollFlags::POLLIN)];
    poll(&mut fds, PollTimeout::ZERO).is_ok_and(|n| n > 0)
        && fds[0]
            .revents()
            .is_some_and(|r| r.intersects(PollFlags::POLLHUP | PollFlags::POLLERR))
}

/// Whether `daemon` serves pane `id`: pane ids are unique across daemons,
/// so this names the daemon this pane is in, whatever its socket is called.
/// Only a daemon that answers can say no; one that does not is an error.
async fn holds_pane(daemon: &Daemon, id: &str) -> Result<bool, String> {
    let silent = |why: String| format!("{} is not answering: {why}", words::clean(&daemon.label));
    let mut s = feed::connect(&daemon.socket)
        .await
        .map_err(|lost| silent(lost.why()))?;
    let params = serde_json::json!({ "pane_id": id });
    let asked = crate::cli::rpc::call_once(&mut s, "pane.status", &params);
    match tokio::time::timeout(Duration::from_secs(2), asked).await {
        Ok(Ok(_)) => Ok(true),
        Ok(Err(crate::cli::rpc::RpcClientError::Rpc { .. })) => Ok(false),
        Ok(Err(e)) => Err(silent(e.to_string())),
        Err(_) => Err(silent("no answer within 2s".into())),
    }
}

/// Inside a shux pane no client can be moved: its own daemon focuses the
/// pane, another daemon's is named. Outside shux this terminal attaches.
async fn go(daemon: &Daemon, row: &Row) -> Result<After, String> {
    let place = words::location(&daemon.label, row);
    if let Some(me) = std::env::var_os("SHUX_PANE_ID") {
        if !holds_pane(daemon, &me.to_string_lossy()).await? {
            let (args, env) = reach(&daemon.socket, &daemon.runtime_dir);
            let mut line = match env {
                Some(("TMPDIR", v)) => {
                    format!("env -u XDG_RUNTIME_DIR TMPDIR={} ", word(v.as_os_str()))
                }
                Some((var, v)) => format!("{var}={} ", word(v.as_os_str())),
                None => String::new(),
            };
            line.push_str("shux");
            for a in args {
                line.push(' ');
                line.push_str(&word(&a));
            }
            line.push_str(" session attach ");
            line.push_str(&word(row.session_id.as_ref()));
            return Ok(After::Say(format!(
                "{place} is in another daemon. Open it with Prefix a, or outside shux run:\n  {line}"
            )));
        }
        super::focus(daemon, row).await?;
        return Ok(After::Say(format!(
            "Focused {place}, in session {}.",
            words::clean(&row.session)
        )));
    }
    super::focus(daemon, row).await?;
    Ok(After::Attach {
        socket: daemon.socket.clone(),
        runtime_dir: daemon.runtime_dir.clone(),
        session: row.session_id.clone(),
    })
}

/// Every daemon's overview, read at once, each within its own deadline.
async fn read_overviews(
    daemons: &[Daemon],
) -> Vec<(String, Result<Box<crate::overview::Overview>, String>)> {
    let reads = daemons
        .iter()
        .filter(|d| !matches!(d.reach, Reach::Refused(_)))
        .map(|d| async move {
            let mut stream = None;
            let mut r = feed::overview_once(&d.socket, &mut stream, &d.instance).await;
            // A first read has no CPU yet; a second, shortly after, does.
            if r.as_ref().is_ok_and(|ov| ov.unsampled()) {
                feed::paced(feed::CPU_SOON).await;
                r = feed::overview_once(&d.socket, &mut stream, &d.instance).await;
            }
            (d.instance.clone(), r)
        });
    futures::future::join_all(reads).await
}

/// Every daemon's rows and overview, the two read at once.
pub async fn read_everything(found: Vec<Daemon>) -> Screen {
    let (mut screen, overviews) = tokio::join!(read_all(found.clone()), read_overviews(&found));
    for (instance, result) in overviews {
        screen.overview(&instance, result, 0);
    }
    screen
}

/// Every daemon's rows, read at once, each within its own deadline.
pub async fn read_all(found: Vec<Daemon>) -> Screen {
    let reads = found.iter().map(|d| async move {
        if matches!(d.reach, Reach::Refused(_)) {
            return None;
        }
        let read = async {
            let mut s = feed::connect(&d.socket).await?;
            feed::read(&mut s, &d.instance).await
        };
        Some((d.instance.clone(), read.await))
    });
    let results = futures::future::join_all(reads).await;
    let mut screen = Screen::new(found);
    for (instance, result) in results.into_iter().flatten() {
        match result {
            Ok(r) => screen.listing(&instance, r.rows, r.counts),
            Err(Lost::Refused(why)) => screen.refused(&instance, why),
            Err(Lost::Silent(_)) => screen.silent(&instance),
        }
    }
    screen
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that accepts and never answers is not answering, never
    /// "another daemon": the screen must not print an attach line for it.
    #[tokio::test]
    async fn a_daemon_that_never_answers_does_not_disown_the_pane() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let socket = dir.path().join("shux.sock");
        let _mute = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        let daemon = Daemon {
            reach: super::super::screen::Reach::Live,
            instance: "i".into(),
            label: "api".into(),
            socket,
            runtime_dir: dir.path().into(),
            counts: Default::default(),
            rows: Vec::new(),
            overview: None,
            overview_fresh: false,
            overview_why: None,
            pid: 0,
            started_at_ms: 0,
        };
        let held = holds_pane(&daemon, "p").await;
        assert!(
            held.as_ref()
                .is_err_and(|why| why.contains("api is not answering")),
            "{held:?}"
        );
    }

    /// A frozen daemon's rows and overview wait out their deadlines together.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_rows_and_the_overview_are_asked_for_at_once() {
        use std::io::Read as _;
        let dir = tempfile::tempdir().expect("a temp dir");
        let socket = dir.path().join("shux.sock");
        let mute = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        mute.set_nonblocking(true).expect("nonblocking");
        let daemon = Daemon {
            reach: super::super::screen::Reach::Live,
            instance: "i".into(),
            label: "api".into(),
            socket,
            runtime_dir: dir.path().into(),
            counts: Default::default(),
            rows: Vec::new(),
            overview: None,
            overview_fresh: false,
            overview_why: None,
            pid: 0,
            started_at_ms: 0,
        };
        let reading = tokio::spawn(read_everything(vec![daemon]));
        let both = tokio::task::spawn_blocking(move || {
            let mut open = Vec::new();
            shux_testkit::wait_for("two reads open on the daemon at once", || {
                while let Ok((s, _)) = mute.accept() {
                    s.set_nonblocking(true).ok()?;
                    open.push(s);
                }
                open.retain_mut(|s| match s.read(&mut [0u8; 4096]) {
                    Ok(n) => n > 0,
                    Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
                });
                (open.len() >= 2).then_some(())
            });
        })
        .await;
        reading.abort();
        both.expect("both reads open at once");
    }
}
