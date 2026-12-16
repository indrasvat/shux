//! `shux attention`: the screen in a terminal of its own, or its rows as
//! JSON for scripts and agents.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossterm::event::Event;

use super::screen::{Daemon, Reach, Screen};
use super::words::{self, Row};
use super::{Exit, Ui, feed};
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
fn reach(socket: &Path, dir: &Path) -> (Vec<std::ffi::OsString>, Option<(&'static str, PathBuf)>) {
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

pub async fn run(format: OutputFormat) -> anyhow::Result<()> {
    let found =
        feed::scan().map_err(|why| anyhow::anyhow!("cannot read the daemon registry: {why}"))?;
    let tty = std::io::stdout().is_terminal() && shux_ui::attach::terminal_available();
    if !matches!(format, OutputFormat::Text) || !tty {
        let screen = read_all(found).await;
        match format {
            OutputFormat::Plain => style::print_attention_plain(&screen),
            _ => style::print_attention_json(&screen),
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

    let mut ui = Ui::open(found, live);
    let mut guard = shux_ui::terminal::TerminalGuard::enter()?;
    let (tx, mut keys) = tokio::sync::mpsc::channel::<(Event, Option<u64>)>(64);
    std::thread::spawn(move || read_keys(tx));
    let mut out = tokio::io::stdout();
    let after = loop {
        match ui.run(&mut keys, &mut out).await {
            Exit::Closed => break None,
            Exit::Go { daemon, row } => {
                ui.flash(format!(
                    "Going to {}…",
                    words::location(&daemon.label, &row)
                ));
                ui.draw(&mut out).await;
                match go(&daemon, &row).await {
                    Ok(after) => break Some(after),
                    Err(why) => ui.flash(why),
                }
            }
        }
    };
    drop(keys);
    guard.leave()?;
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

fn read_keys(tx: tokio::sync::mpsc::Sender<(Event, Option<u64>)>) {
    loop {
        match crossterm::event::poll(Duration::from_secs(1)) {
            Ok(true) => match crossterm::event::read() {
                Ok(ev) => {
                    if tx.blocking_send((ev, None)).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            },
            Ok(false) if tx.is_closed() => return,
            Ok(false) => {}
            Err(_) => return,
        }
    }
}

fn same_socket(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Inside a shux pane no client can be moved: its own daemon focuses the
/// pane, another daemon's is named. Outside shux this terminal attaches.
async fn go(daemon: &Daemon, row: &Row) -> Result<After, String> {
    let place = words::location(&daemon.label, row);
    if std::env::var_os("SHUX").is_some() {
        let own = crate::daemon::socket_path().map_err(|e| e.to_string())?;
        if !same_socket(&own, &daemon.socket) {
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
            line.push_str(&word(words::clean(&row.session).as_ref()));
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
        session: row.session.clone(),
    })
}

/// Every daemon's rows, read at once, each within its own deadline.
pub async fn read_all(found: Vec<Daemon>) -> Screen {
    let reads = found.iter().map(|d| async move {
        if matches!(d.reach, Reach::Refused(_)) {
            return None;
        }
        let read = async {
            let mut s = feed::connect(&d.socket).await?;
            let v = feed::call(
                &mut s,
                "attention.list",
                serde_json::json!({}),
                Duration::from_secs(2),
            )
            .await?;
            if v["instance"].as_str() != Some(d.instance.as_str()) {
                return Err(
                    "what answers on its socket is not the daemon its entry names".to_string(),
                );
            }
            let rows: Vec<Row> =
                serde_json::from_value(v["rows"].clone()).map_err(|e| e.to_string())?;
            let counts = serde_json::from_value(v["counts"].clone()).unwrap_or_default();
            Ok((rows, counts))
        };
        Some((d.instance.clone(), read.await))
    });
    let results = futures::future::join_all(reads).await;
    let mut screen = Screen::new(found);
    for (instance, result) in results.into_iter().flatten() {
        match result {
            Ok((rows, counts)) => screen.listing(&instance, rows, counts),
            Err(why) if why.contains("not the daemon") => screen.refused(&instance, why),
            Err(_) => screen.silent(&instance),
        }
    }
    screen
}
