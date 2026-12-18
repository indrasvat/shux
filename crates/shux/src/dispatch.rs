//! The CLI client: one `match` arm per subcommand, each a thin JSON-RPC call.
//!
//! `dispatch` is where "CLI == API" (PRD §4.3) is actually true — every arm
//! resolves its arguments and hands off to a `cli::handle_*` function.

use crate::cli::{Cli, Command, PaneCommand, WindowCommand};
use tracing_subscriber::EnvFilter;

use crate::daemon_boot::handle_daemon_command;
use crate::{cli, client, daemon, features, gate, pane_command, style, template};

/// Client entry point — parse CLI args, ensure daemon is running, dispatch.
pub fn run_client(args: Cli) -> anyhow::Result<()> {
    // Set up logging
    let filter = if args.verbose {
        EnvFilter::new("debug")
    } else {
        EnvFilter::from_default_env()
    };
    // 085 F22: logs go to STDERR, never stdout. stdout is the DATA channel — `--format
    // json` and `lens gate --report -` promise it carries only the payload — and the old
    // default writer broke that contract exactly when someone reached for `-v` to debug,
    // emitting ANSI-coloured DEBUG lines ahead of the JSON.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(|| crate::client_log::ClientLogWriter)
        .init();

    let snapshot_client = matches!(
        &args.command,
        Some(
            Command::Session {
                command: cli::SessionCommand::Snapshot { .. },
            } | Command::Window {
                command: WindowCommand::Snapshot { .. },
            } | Command::Pane {
                command: PaneCommand::Snapshot { .. }
                    | PaneCommand::Glance { .. }
                    | PaneCommand::Diff { .. },
            },
        )
    );
    let list_on_macos = cfg!(target_os = "macos")
        && matches!(
            &args.command,
            Some(Command::Session {
                command: cli::SessionCommand::List { .. },
            })
        );
    let rt = if snapshot_client || list_on_macos {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
    } else {
        tokio::runtime::Runtime::new()?
    };
    // Rendering belongs to `report_fatal`, which is the single place an error
    // reaches the operator. Printing here as well as returning the `Err` is
    // what produced the double-print in issue #133.
    rt.block_on(async { dispatch(args).await })
}

/// Decide which session `shux` (no args) should attach to.
///
/// Strategy: query the daemon for sessions; if any exist, pick the most
/// recently created. If none, fall through to "default" (which the
/// daemon-side attach handler will create on demand).
/// Choose the session a bare `shux` / `shux attach` lands on from a
/// `session.list` result. NEVER a scratch session (lens PRD LENS-R-041 —
/// P5 round-1 minor: scratch panes are agent working surfaces; a human
/// attaching blind must not land inside one). Defense in depth: the
/// default `session.list` already omits scratch, and this filter also
/// rejects `scratch: true` flags and the reserved `__scratch-` name prefix
/// in case a future caller feeds an `--include-scratch` listing through.
pub(crate) fn choose_attach_session(sessions: &[serde_json::Value]) -> Option<String> {
    sessions
        .iter()
        .filter(|s| s.get("scratch").and_then(|v| v.as_bool()) != Some(true))
        .filter_map(|s| s.get("name")?.as_str())
        .find(|name| !name.starts_with("__scratch-"))
        .map(str::to_string)
}

pub(crate) async fn pick_attach_target(socket_path: &std::path::Path) -> String {
    if let Ok(mut stream) = client::try_connect(socket_path).await
        && let Ok(value) = cli::rpc_call(&mut stream, "session.list", serde_json::json!({})).await
        && let Some(arr) = value.get("sessions").and_then(|v| v.as_array())
        && let Some(target) = choose_attach_session(arr)
    {
        return target;
    }
    "default".to_string()
}

pub(crate) fn default_session_name() -> String {
    "default".to_string()
}

/// Run the attach TUI client. Translates the daemon's `attach.sock` into
/// real keystrokes / ANSI bytes on the user's terminal. Restores the
/// terminal on every exit path via `TerminalGuard`'s Drop.
pub(crate) async fn run_attach(
    jsonrpc_socket: &std::path::Path,
    session_name: String,
    plain: bool,
    read_only: bool,
) -> anyhow::Result<()> {
    let attach_path = daemon::attach_socket_path_for(jsonrpc_socket)?;
    let cfg_path = shux_core::config::default_config_path();
    let live_config = shux_core::config::ConfigHandle::load_or_default(&cfg_path);
    let cfg_snapshot = live_config.current();
    // Held before the watcher starts: it logs as soon as it runs, on any
    // worker, and that line must not land on the terminal the UI takes over.
    // Dropped after a detach or end line, before a failure's error line.
    let hold_logs = crate::client_log::hold();
    let stop_reload = tokio_util::sync::CancellationToken::new();
    // Armed before the UI draws, so an edit made once it shows is seen.
    if let Some(watch) = shux_core::config::watch_config(cfg_path, live_config.clone()) {
        tokio::spawn(watch.run(stop_reload.clone()));
    }
    let _stop_reload = stop_reload.drop_guard();
    let cfg = shux_ui::ClientConfig {
        socket_path: attach_path.to_string_lossy().to_string(),
        session_name: session_name.clone(),
        prefix: cfg_snapshot.keys.prefix.clone(),
        prefix_key: crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(' '),
            crossterm::event::KeyModifiers::CONTROL,
        ),
        keybindings: cfg_snapshot.keybindings.clone(),
        live_config: Some(live_config.clone()),
        plain,
        read_only,
        attention: Some(std::sync::Arc::new(crate::attention_screen::host::Host {
            config: live_config,
        })),
    };
    match shux_ui::attach::run_attach(&attach_path, cfg).await {
        Ok((reason, session_name)) => {
            match reason {
                shux_ui::ExitReason::Detached => {
                    println!("[detached from session '{session_name}']");
                }
                shux_ui::ExitReason::SessionEnded => {
                    println!("[session '{session_name}' ended]");
                }
                shux_ui::ExitReason::Removed => {
                    println!("[removed from session '{session_name}' by `shux client detach`]");
                }
                shux_ui::ExitReason::ConnectionLost => {
                    anyhow::bail!("connection to daemon lost");
                }
                shux_ui::ExitReason::Error(msg) => {
                    anyhow::bail!("attach error: {msg}");
                }
                shux_ui::ExitReason::Signal(signo) => {
                    hold_logs.release_within(std::time::Duration::from_millis(200));
                    die_by_signal(signo)
                }
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Die by `signo` under its default action, as the process would have if the
/// signal had not been caught so the terminal could be restored first. A parent
/// shell then sees the real cause: `bash` aborts a script whose child died of
/// SIGINT, but not one whose child exited 130. The client has already restored
/// the default action.
pub(crate) fn die_by_signal(signo: i32) -> ! {
    use nix::sys::signal::{Signal, raise};
    if let Ok(sig) = Signal::try_from(signo) {
        let _ = raise(sig);
    }
    std::process::exit(128 + signo)
}

/// Dispatch CLI subcommands.
pub(crate) async fn dispatch(args: Cli) -> anyhow::Result<()> {
    if let Some(typed) = &args.socket {
        crate::daemon::remember_typed_socket(typed);
    }
    let socket_path = args.socket_path();
    let named_socket = args.socket.clone().filter(|_| args.socket_typed);

    // Decided before anything reads stdin or changes state. A command that
    // never reaches a daemon is this build's, whatever runs.
    let local = matches!(
        args.command,
        Some(
            Command::Version
                | Command::Attention { .. }
                | Command::Daemon { .. }
                | Command::Config { .. }
                | Command::Resume { .. }
                | Command::Init { .. }
                | Command::ShellIntegration { .. }
                | Command::Plugin {
                    command: cli::PluginCommand::Scaffold { .. }
                        | cli::PluginCommand::Create { .. }
                        | cli::PluginCommand::Init { .. },
                }
        )
    );
    if !local {
        crate::kept_build::hand_off(&socket_path);
    }

    match args.command {
        // No subcommand: attach to last session (TTY only). On a
        // non-TTY stdin OR stdout (piped, CI, redirected), don't
        // block — print structured help so scripts get a deterministic
        // response. Attach drives crossterm raw-mode keyboard input,
        // so `shux </dev/null` (stdout-tty + stdin-piped) would
        // hang on the input thread. Guard on BOTH. (Codex council
        // May 2026 + codex bot review of PR #24.)
        None => {
            use std::io::IsTerminal;
            if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                let help = serde_json::json!({
                    "shux": env!("CARGO_PKG_VERSION"),
                    "help": "Run `shux --help` to see commands. \
                             `shux` with no args attaches to the last session — \
                             but only when BOTH stdin and stdout are a TTY. Try \
                             `shux session list` or `shux rpc call session.list`.",
                    "common_commands": [
                        "shux session create <NAME>",
                        "shux session list",
                        "shux session attach <NAME>",
                        "shux session kill <NAME>",
                        "shux window create -s <SESSION>",
                        "shux pane send-keys -s <SESSION> --text '...'",
                        "shux pane snapshot",
                        "shux plugin install <PATH>",
                        "shux state apply <template.toml>",
                        "shux rpc call <method> --params @file"
                    ]
                });
                println!(
                    "{}",
                    style::json_safe(&serde_json::to_string_pretty(&help)?)
                );
                return Ok(());
            }
            // Recursion guard. Every pane shux spawns gets `SHUX=1`
            // injected (mirrors tmux's `TMUX` env var, see
            // crates/shux-pty defaults). Without a guard here, bare
            // `shux` inside a pane attaches the current TTY to its own
            // daemon — instant render-loop hall-of-mirrors. Mirrors
            // tmux's terse refusal: one line, suggest the env unset.
            if std::env::var_os("SHUX").is_some() {
                eprintln!("sessions should be nested with care, unset $SHUX to force");
                std::process::exit(1);
            }
            let _ = client::ensure_daemon_running_at(&socket_path).await?;
            let session_name = pick_attach_target(&socket_path).await;
            run_attach(&socket_path, session_name, false, false).await
        }

        // `shux session <verb>` — canonical session lifecycle.
        // Mirrors `session.*` RPC namespace (`session.create` ↔
        // `shux session create`, etc.). Codex council May 2026
        // established this as the agent-first invariant: RPC dots
        // become CLI spaces, no top-level shortcut verbs.
        Some(Command::Session { command: sc }) => match sc {
            cli::SessionCommand::Create {
                name,
                session,
                ensure,
                detached,
                cwd,
                title,
                cmd,
                argv,
                wait,
            } => {
                // `--wait` never attaches.
                let detached = detached || wait.wait;
                // Before creating: a refusal that left the session behind would
                // report failure for something that half happened.
                if !detached && !shux_ui::attach::terminal_available() {
                    anyhow::bail!(
                        "`session create` attaches, so it needs a terminal to draw on \
                         and read keys from. Run it from a terminal, or pass \
                         `--detached` (`-d`) to create the session without attaching."
                    );
                }
                let waiting = wait.wait;
                let mut stream = cli::or_wait_failed(
                    client::ensure_daemon_running_at(&socket_path)
                        .await
                        .map_err(Into::into),
                    waiting,
                    "session create",
                    args.format,
                )?;
                let resolved = name.or(session);
                let session_name = resolved.clone().unwrap_or_else(default_session_name);
                let created = cli::handle_new(
                    &mut stream,
                    cli::SessionCreateOptions {
                        session_name: resolved,
                        cwd,
                        title,
                        cmd,
                        argv,
                        ensure,
                        wait,
                    },
                    args.format,
                )
                .await;
                cli::or_wait_failed(created, waiting, "session create", args.format)?;
                drop(stream);
                if !detached {
                    run_attach(&socket_path, session_name, false, false).await
                } else {
                    Ok(())
                }
            }
            cli::SessionCommand::List { include_scratch } => {
                let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
                cli::handle_ls(&mut stream, include_scratch, args.format).await
            }
            cli::SessionCommand::Kill {
                name_pos,
                session,
                expected_version,
            } => {
                let resolved = name_pos.or(session).ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing session name: pass it as a positional or via -s/--session"
                    )
                })?;
                let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
                cli::handle_kill(&mut stream, &resolved, expected_version, args.format).await
            }
            cli::SessionCommand::Rename {
                session,
                name,
                expected_version,
            } => {
                let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
                cli::handle_rename(&mut stream, &session, &name, expected_version, args.format)
                    .await
            }
            cli::SessionCommand::Attach {
                name_pos,
                session,
                plain,
                read_only,
            } => {
                // Refuse before touching the terminal. `run_attach` drives
                // crossterm raw mode, and crossterm opens `/dev/tty` DIRECTLY —
                // it resolves through the process's controlling terminal and
                // ignores stdin/stdout. So piping a child's stdio does not stop
                // it: with a controlling terminal present it grabbed the tty and
                // sat in the interactive loop forever, and without one it died
                // on `enter raw mode: No such device or address` after already
                // emitting escape sequences and a 35-frame backtrace.
                //
                // The bare-`shux` path at the `None` arm above has had this
                // guard since a council + bot review of PR #24, for exactly this
                // hang. The subcommand was missed. Same test, same reason.
                use std::io::IsTerminal;
                if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                    anyhow::bail!(
                        "`session attach` needs a terminal: it takes over the screen \
                         and reads keys, so it cannot run with stdin or stdout \
                         redirected. Run it from a terminal, or use \
                         `shux pane capture`/`shux pane snapshot` to read a session \
                         non-interactively."
                    );
                }
                // A watcher starts no daemon and replaces none: it attaches
                // to what is running, or says nothing is.
                if read_only {
                    if client::try_connect(&socket_path).await.is_err() {
                        anyhow::bail!(
                            "no shux daemon is running at {}: `session attach --read-only` \
                             watches a session that exists, so it starts none",
                            socket_path.display()
                        );
                    }
                } else {
                    let _ = client::ensure_daemon_running_at(&socket_path).await?;
                }
                let session_name = name_pos
                    .or(session)
                    .unwrap_or_else(|| "default".to_string());
                run_attach(&socket_path, session_name, plain, read_only).await
            }
            cli::SessionCommand::Snapshot {
                session,
                output,
                cols,
                rows,
            } => {
                let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
                // session.snapshot dispatch: (Some(session), None) → handle_snapshot
                // routes to session.snapshot RPC.
                cli::handle_snapshot(
                    &mut stream,
                    Some(&session),
                    None,
                    output,
                    cols,
                    rows,
                    args.format,
                )
                .await
            }
            cli::SessionCommand::Save { session, output } => {
                let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
                cli::handle_session_save(&mut stream, &session, output).await
            }
            cli::SessionCommand::Restore {
                template,
                dry_run,
                watch,
            } => {
                // Identical wording and identical funnel to `state apply` —
                // see the comment there (issue #137).
                let ops = template::load_and_lower(&template)
                    .map_err(|e| anyhow::Error::from(e).context("template error"))?;
                pane_command::validate_ops(&ops)
                    .map_err(|e| anyhow::anyhow!("template error: {}", rpc_error_detail(&e)))?;
                if dry_run {
                    // Same payload, same shape as `state apply --dry-run`:
                    // both lower through `template::load_and_lower` and both
                    // preview what goes on the wire to `state.apply`, so a
                    // consumer should not have to know which verb produced it
                    // (issue #137).
                    println!(
                        "{}",
                        style::json_safe(&serde_json::to_string_pretty(
                            &serde_json::json!({"ops": ops})
                        )?)
                    );
                    Ok(())
                } else {
                    let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
                    cli::handle_apply(&mut stream, ops, watch, &socket_path, args.format).await
                }
            }
        },

        Some(Command::Window { command }) => {
            let mut stream = match client::ensure_daemon_running_at(&socket_path).await {
                Ok(stream) => stream,
                Err(e) => match &command {
                    WindowCommand::Create { wait, .. } if wait.wait => {
                        cli::wait_unreachable("window create", e.into(), args.format)
                    }
                    _ => return Err(e.into()),
                },
            };
            match command {
                WindowCommand::List { session } => {
                    cli::handle_window_list(&mut stream, &session, args.format).await
                }
                WindowCommand::Create {
                    session,
                    name,
                    cwd,
                    cmd,
                    ensure,
                    argv,
                    wait,
                } => {
                    let waiting = wait.wait;
                    let created = cli::handle_window_new(
                        &mut stream,
                        &session,
                        name,
                        cwd,
                        cmd,
                        argv,
                        ensure,
                        wait,
                        args.format,
                    )
                    .await;
                    cli::or_wait_failed(created, waiting, "window create", args.format)
                }
                WindowCommand::Layout {
                    session,
                    window,
                    cols,
                    rows,
                } => {
                    cli::handle_window_layout(
                        &mut stream,
                        &session,
                        &window,
                        cols,
                        rows,
                        args.format,
                    )
                    .await
                }
                WindowCommand::Kill {
                    session,
                    window,
                    expected_version,
                } => {
                    cli::handle_window_kill(
                        &mut stream,
                        &session,
                        &window,
                        expected_version,
                        args.format,
                    )
                    .await
                }
                WindowCommand::Rename {
                    session,
                    window,
                    name,
                    expected_version,
                } => {
                    cli::handle_window_rename(
                        &mut stream,
                        &session,
                        &window,
                        &name,
                        expected_version,
                        args.format,
                    )
                    .await
                }
                WindowCommand::Focus {
                    session,
                    window,
                    expected_version,
                } => {
                    cli::handle_window_focus(
                        &mut stream,
                        &session,
                        &window,
                        expected_version,
                        args.format,
                    )
                    .await
                }
                WindowCommand::Reorder {
                    session,
                    window,
                    index,
                    expected_version,
                } => {
                    cli::handle_window_reorder(
                        &mut stream,
                        &session,
                        &window,
                        index,
                        expected_version,
                        args.format,
                    )
                    .await
                }
                WindowCommand::Snapshot {
                    session,
                    window,
                    output,
                    cols,
                    rows,
                } => {
                    cli::handle_snapshot(
                        &mut stream,
                        session.as_deref(),
                        window.as_deref(),
                        output,
                        cols,
                        rows,
                        args.format,
                    )
                    .await
                }
            }
        }

        Some(Command::Pane { command }) => {
            if let Some((target, verb)) = command.pane_target() {
                cli::check_pane_target(target, verb, args.format);
            }
            let mut stream = match client::ensure_daemon_running_at(&socket_path).await {
                Ok(stream) => stream,
                // The waits keep exit 1 for a timeout, so they report this themselves.
                Err(e) => match &command {
                    PaneCommand::WaitStatus { .. } => {
                        cli::wait_unreachable("wait-status", e.into(), args.format)
                    }
                    PaneCommand::WaitExit { .. } => {
                        cli::wait_unreachable("wait-exit", e.into(), args.format)
                    }
                    PaneCommand::WaitCommand { .. } => {
                        cli::wait_unreachable("wait-command", e.into(), args.format)
                    }
                    PaneCommand::WaitSettled { .. } => {
                        cli::wait_unreachable("wait-settled", e.into(), args.format)
                    }
                    PaneCommand::Run { .. } => {
                        cli::wait_unreachable("pane run", e.into(), args.format)
                    }
                    PaneCommand::WaitFor { .. } => {
                        cli::wait_unreachable("wait-for", e.into(), args.format)
                    }
                    PaneCommand::CommandStatus { .. } => {
                        cli::wait_unreachable("command-status", e.into(), args.format)
                    }
                    PaneCommand::CommandCancel { .. } => {
                        cli::wait_unreachable("command-cancel", e.into(), args.format)
                    }
                    PaneCommand::Split { wait, .. } if wait.wait => {
                        cli::wait_unreachable("pane split", e.into(), args.format)
                    }
                    _ => return Err(e.into()),
                },
            };
            match command {
                PaneCommand::List { session, window } => {
                    cli::handle_pane_list(&mut stream, &session, window.as_deref(), args.format)
                        .await
                }
                PaneCommand::Split {
                    session,
                    window,
                    pane,
                    direction,
                    ratio,
                    cmd,
                    argv,
                    wait,
                } => {
                    let waiting = wait.wait;
                    let split = cli::handle_pane_split(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        direction.as_deref(),
                        ratio,
                        cmd,
                        argv,
                        wait,
                        args.format,
                    )
                    .await;
                    cli::or_wait_failed(split, waiting, "pane split", args.format)
                }
                PaneCommand::Focus {
                    session,
                    window,
                    pane,
                } => {
                    cli::handle_pane_focus(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        &pane,
                        args.format,
                    )
                    .await
                }
                PaneCommand::FocusDir {
                    session,
                    window,
                    direction,
                } => {
                    cli::handle_pane_focus_dir(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        &direction,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Resize {
                    session,
                    window,
                    pane,
                    direction,
                    delta,
                    expected_version,
                } => {
                    cli::handle_pane_resize(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        &direction,
                        delta,
                        expected_version,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Zoom {
                    session,
                    window,
                    pane,
                    expected_version,
                } => {
                    cli::handle_pane_zoom(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        expected_version,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Swap {
                    session,
                    window,
                    pane,
                    target,
                    expected_version,
                } => {
                    cli::handle_pane_swap(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        &pane,
                        &target,
                        expected_version,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Kill {
                    session,
                    window,
                    pane,
                    expected_version,
                } => {
                    cli::handle_pane_kill(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        &pane,
                        expected_version,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Title {
                    session,
                    window,
                    pane,
                    title,
                    clear,
                    auto,
                    no_auto,
                } => {
                    cli::handle_pane_title(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        title.as_deref(),
                        clear,
                        auto,
                        no_auto,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Watch {
                    session,
                    pane,
                    timeout_ms,
                    limit,
                } => {
                    cli::handle_pane_watch(
                        &mut stream,
                        &session,
                        &pane,
                        timeout_ms,
                        limit,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Record {
                    session,
                    pane,
                    to,
                    force,
                    duration_ms,
                } => {
                    cli::handle_pane_record(
                        &mut stream,
                        &socket_path,
                        &session,
                        &pane,
                        &to,
                        force,
                        duration_ms,
                        args.format,
                    )
                    .await
                }
                PaneCommand::SendKeys {
                    session,
                    window,
                    pane,
                    text,
                    data,
                } => {
                    cli::handle_pane_send_keys(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        text.as_deref(),
                        data.as_deref(),
                        args.format,
                    )
                    .await
                }
                PaneCommand::Run {
                    session,
                    window,
                    pane,
                    command,
                    timeout,
                    is_async,
                    boundaries,
                } => {
                    cli::handle_pane_run(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        &command,
                        timeout,
                        is_async,
                        boundaries,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Capture {
                    session,
                    window,
                    pane,
                    lines,
                } => {
                    cli::handle_pane_capture(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        lines,
                        args.format,
                    )
                    .await
                }
                PaneCommand::WaitFor {
                    session,
                    window,
                    pane,
                    text,
                    regex,
                    absent,
                    lines,
                    timeout,
                    timeout_ms,
                    poll_ms,
                } => {
                    let timeout_ms = timeout_ms.unwrap_or(timeout);
                    cli::handle_wait_for(
                        &mut stream,
                        session.as_deref(),
                        window.as_deref(),
                        pane.as_deref(),
                        text.as_deref(),
                        regex.as_deref(),
                        absent,
                        lines,
                        timeout_ms,
                        poll_ms,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Snapshot {
                    session,
                    window,
                    pane,
                    output,
                } => {
                    cli::handle_pane_snapshot(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        output,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Glance {
                    target,
                    png,
                    text_only,
                    no_cursor,
                    checkpoint,
                    cells,
                    cells_out,
                    masks,
                } => {
                    let pane = cli::target_pane(&mut stream, &target, "glance", args.format).await;
                    cli::handle_pane_glance(
                        &mut stream,
                        &pane,
                        png,
                        text_only,
                        no_cursor,
                        checkpoint,
                        cells || cells_out.is_some(),
                        cells_out,
                        masks,
                        args.format,
                    )
                    .await
                }
                PaneCommand::WaitSettled {
                    target,
                    quiet,
                    timeout,
                    hold_ms,
                    stable_frames,
                } => {
                    let pane =
                        cli::target_pane(&mut stream, &target, "wait-settled", args.format).await;
                    cli::handle_pane_wait_settled(
                        &mut stream,
                        &pane,
                        quiet,
                        timeout,
                        hold_ms,
                        stable_frames,
                        args.format,
                    )
                    .await
                }
                PaneCommand::Status { target } => {
                    let pane = cli::target_pane(&mut stream, &target, "status", args.format).await;
                    cli::handle_pane_status(&mut stream, &pane, args.format).await
                }
                PaneCommand::WaitStatus {
                    target,
                    states,
                    matching,
                    id,
                    after,
                    timeout,
                } => {
                    let pane =
                        cli::target_pane(&mut stream, &target, "wait-status", args.format).await;
                    let wait = cli::StatusWait {
                        states: &states,
                        matching: matching.as_deref(),
                        id: id.as_deref(),
                        after,
                        timeout_ms: timeout,
                    };
                    cli::handle_pane_wait_status(&mut stream, &pane, &wait, args.format).await
                }
                PaneCommand::CommandStatus { command_id } => {
                    cli::handle_pane_command_call(
                        &mut stream,
                        "pane.command_status",
                        "command-status",
                        &command_id,
                        args.format,
                    )
                    .await
                }
                PaneCommand::CommandCancel { command_id } => {
                    cli::handle_pane_command_call(
                        &mut stream,
                        "pane.command_cancel",
                        "command-cancel",
                        &command_id,
                        args.format,
                    )
                    .await
                }
                PaneCommand::WaitCommand {
                    target,
                    after,
                    timeout,
                    output,
                } => {
                    let pane =
                        cli::target_pane(&mut stream, &target, "wait-command", args.format).await;
                    cli::handle_pane_wait_command(
                        &mut stream,
                        &pane,
                        after,
                        timeout,
                        output,
                        args.format,
                    )
                    .await
                }
                PaneCommand::WaitExit { target, timeout } => {
                    let pane =
                        cli::target_pane(&mut stream, &target, "wait-exit", args.format).await;
                    cli::handle_pane_wait_exit(&mut stream, &pane, timeout, args.format).await
                }
                PaneCommand::Checkpoint { target } => {
                    let pane =
                        cli::target_pane(&mut stream, &target, "checkpoint", args.format).await;
                    cli::handle_pane_checkpoint(&mut stream, &pane, args.format).await
                }
                PaneCommand::Diff {
                    target,
                    since,
                    heat,
                    no_row_text,
                } => {
                    let pane = cli::target_pane(&mut stream, &target, "diff", args.format).await;
                    cli::handle_pane_diff(&mut stream, &pane, since, heat, no_row_text, args.format)
                        .await
                }
                PaneCommand::SetSize {
                    session,
                    window,
                    pane,
                    cols,
                    rows,
                    unpin: _,
                } => {
                    cli::handle_pane_set_size(
                        &mut stream,
                        &session,
                        window.as_deref(),
                        pane.as_deref(),
                        cols.zip(rows),
                        args.format,
                    )
                    .await
                }
            }
        }

        Some(Command::Lens {
            command:
                cli::LensCommand::Run {
                    size,
                    ttl,
                    max_runtime,
                    env,
                    cwd,
                    wait,
                    argv,
                },
        }) => {
            let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
            cli::handle_lens_run(
                &mut stream,
                &argv,
                size,
                ttl,
                max_runtime,
                &env,
                cwd.as_deref(),
                wait,
                args.format,
            )
            .await
        }

        Some(Command::Lens {
            command:
                cli::LensCommand::Gate {
                    scenario,
                    golden_dir,
                    report,
                    on_missing,
                    update,
                    reason,
                    tol,
                    out,
                    retries,
                    cast,
                    trace,
                    sub,
                    argv,
                },
        }) => {
            // Before the gate writes a scenario, trace or report.
            if let Err(e) = client::refuse_if_incompatible(&socket_path).await {
                if matches!(e, client::ClientError::DaemonInUse(_)) {
                    return Err(e.into());
                }
                std::process::exit(gate::driver::infra_failure(&e.into()));
            }
            let ran = match sub {
                Some(cli::GateSubcommand::Review {
                    scenario,
                    golden_dir,
                    out,
                }) => gate::review::run_review(&socket_path, scenario, golden_dir, out).await,
                Some(cli::GateSubcommand::Init { name, dir }) => {
                    gate::init::run_init(&socket_path, name, dir).await
                }
                None => {
                    let Some(scenario_path) = scenario else {
                        style::print_error(
                            "lens gate: a SCENARIO is required (or use `review`/`init`)",
                        );
                        std::process::exit(
                            gate::vocab::GateStatus::ScenarioError.exit_code().into(),
                        );
                    };
                    let opts = gate::driver::GateRunOptions {
                        scenario_path,
                        golden_dir,
                        report,
                        on_missing,
                        update,
                        reason,
                        tol,
                        out,
                        retries,
                        cast,
                        trace,
                        argv,
                        format: args.format,
                    };
                    gate::driver::run_gate(&socket_path, opts).await
                }
            };
            let code = match ran {
                Ok(code) => code,
                Err(e) if gate::driver::reader_left(&e) || cli::is_build_refusal(&e) => {
                    return Err(e);
                }
                Err(e) => gate::driver::infra_failure(&e),
            };
            std::process::exit(code);
        }

        Some(Command::Rpc {
            command: cli::RpcCommand::Call { method, params },
        }) => {
            // Resolve `--params` source: inline JSON, `@<file>`, or `-` (stdin).
            // Codex council May 2026: eliminate shell-escaping bait for JSON.
            let resolved = if params == "-" {
                let mut buf = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                buf
            } else if let Some(path) = params.strip_prefix('@') {
                std::fs::read_to_string(path)?
            } else {
                params
            };
            let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
            cli::handle_api(&mut stream, &method, &resolved, args.format).await
        }

        Some(Command::Daemon {
            command: cli::DaemonCommand::Upgrade { when_idle, force },
        }) => cli::handle_daemon_upgrade(&socket_path, when_idle, force, args.format).await,

        Some(Command::Daemon { command }) => {
            handle_daemon_command(command, args.format, &socket_path, named_socket.as_deref()).await
        }

        Some(Command::Version) => cli::handle_version(&socket_path, args.format).await,

        Some(Command::Attention { all }) => {
            crate::attention_screen::standalone::run(args.format, named_socket, all).await
        }

        Some(Command::Resume { command }) => match command {
            cli::ResumeCommand::Install { agent } => {
                cli::resume::handle_install(&agent, args.format).map_err(cli::resume::as_error)
            }
            cli::ResumeCommand::Uninstall { agent } => {
                cli::resume::handle_uninstall(&agent, args.format).map_err(cli::resume::as_error)
            }
        },

        Some(Command::Config { command: cfg_cmd }) => match cfg_cmd {
            cli::ConfigCommand::Init { force } => cli::handle_config_init(force),
            cli::ConfigCommand::ResetHints => cli::handle_config_reset_hints(),
            cli::ConfigCommand::Path => cli::handle_config_path(),
            cli::ConfigCommand::Show => cli::handle_config_show(),
            cli::ConfigCommand::Validate { path, config } => {
                // Either positional or `--config` (mutually exclusive at the
                // clap layer); fold to a single Option for the handler.
                let code = cli::handle_config_validate(path.or(config))?;
                std::process::exit(code);
            }
        },

        Some(Command::Plugin { command: pl_cmd }) => {
            features::plugin::dispatch(pl_cmd, &socket_path, args.format).await
        }

        Some(Command::Client { command: cl_cmd }) => {
            let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
            match cl_cmd {
                cli::ClientCommand::List => cli::handle_client_list(&mut stream, args.format).await,
                cli::ClientCommand::Detach { id } => {
                    cli::handle_client_detach(&mut stream, &id, args.format).await
                }
            }
        }

        Some(Command::Share { command, create }) => {
            let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
            match command {
                None => cli::handle_share_create(&mut stream, create, args.format).await,
                Some(cli::ShareCommand::Create(c)) => {
                    cli::handle_share_create(&mut stream, c, args.format).await
                }
                Some(cli::ShareCommand::List) => {
                    cli::handle_share_list(&mut stream, args.format).await
                }
                Some(cli::ShareCommand::Revoke { id }) => {
                    cli::handle_share_revoke(&mut stream, &id, args.format).await
                }
                Some(cli::ShareCommand::Kick { viewer }) => {
                    cli::handle_share_kick(&mut stream, &viewer, args.format).await
                }
                Some(cli::ShareCommand::Stop) => {
                    cli::handle_share_stop(&mut stream, args.format).await
                }
            }
        }

        Some(Command::Events { command: ev_cmd }) => {
            let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
            match ev_cmd {
                cli::EventsCommand::Watch {
                    filter,
                    from_seq,
                    timeout_ms,
                    limit,
                } => {
                    cli::handle_events_watch(&mut stream, filter, from_seq, timeout_ms, limit).await
                }
                cli::EventsCommand::History { filter, count } => {
                    cli::handle_events_history(&mut stream, filter, count).await
                }
            }
        }

        Some(Command::State {
            command:
                cli::StateCommand::Apply {
                    template,
                    dry_run,
                    watch,
                },
        }) => {
            // Lower the TOML template to apply ops first (no daemon needed
            // for parse / validate). If --dry-run, print the lowered ops as
            // pretty JSON and exit.
            // Both template verbs report a bad template the same way, through
            // the same funnel: `report_fatal` renders the anyhow chain once
            // and `style::print_error` sanitizes it, which matters because the
            // TOML diagnostic quotes the offending source line verbatim and
            // this runs before the daemon exists, so ingress sanitizing cannot
            // reach it (issue #104). Previously `state apply` prefixed
            // `template error:` here while `session restore` propagated the
            // bare error, so the same broken template read differently
            // depending on which verb you typed (issue #137).
            let ops = template::load_and_lower(&template)
                .map_err(|e| anyhow::Error::from(e).context("template error"))?;

            // Before printing OR sending: `--dry-run` exists to answer "will
            // this apply succeed?", and the argv rule used to live only in the
            // daemon, so dry-run said yes to templates the real run rejects.
            pane_command::validate_ops(&ops)
                .map_err(|e| anyhow::anyhow!("template error: {}", rpc_error_detail(&e)))?;

            if dry_run {
                // `--dry-run` prints the ops BEFORE the graph sanitizes
                // them — it is the one place a hostile title is meant to
                // be shown verbatim, so it must be shown inertly.
                println!(
                    "{}",
                    style::json_safe(&serde_json::to_string_pretty(
                        &serde_json::json!({"ops": ops})
                    )?)
                );
                return Ok(());
            }

            let mut stream = client::ensure_daemon_running_at(&socket_path).await?;
            cli::handle_apply(&mut stream, ops, watch, &socket_path, args.format).await
        }

        Some(Command::Init { dir }) => {
            let root = dir.unwrap_or_else(|| std::path::PathBuf::from("."));
            cli::handle_init(&root, args.format)
        }

        Some(Command::ShellIntegration { shell }) => {
            let script = cli::shell_integration_script(&shell)
                .ok_or_else(|| anyhow::anyhow!("no shell integration for {shell}"))?;
            crate::style::print_shell_integration(script);
            Ok(())
        }

        Some(
            Command::__daemon
            | Command::__share_supervise { .. }
            | Command::__report_resume { .. }
            | Command::__resume_exec { .. },
        ) => {
            unreachable!("handled above")
        }
    }
}

/// The human-readable half of an `RpcError`, for CLI-side reporting.
///
/// `RpcError`'s `Display` is the JSON-RPC code name (`invalid_params`); the
/// sentence a person needs is in `data.detail`.
fn rpc_error_detail(e: &shux_rpc::RpcError) -> String {
    serde_json::to_value(e)
        .ok()
        .and_then(|v| {
            v.get("data")
                .and_then(|d| d.get("detail"))
                .and_then(|d| d.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bare `shux` / `shux attach` target choice never lands on a scratch
    /// session (P5 round-1 minor — attach guard), whether flagged
    /// `scratch: true` or recognizable by the reserved name prefix.
    #[test]
    fn choose_attach_session_never_picks_scratch() {
        // Scratch-only listing → None (fall through to "default").
        let scratch_only = vec![
            serde_json::json!({"name": "__scratch-abc", "scratch": true}),
            serde_json::json!({"name": "__scratch-def"}),
        ];
        assert_eq!(choose_attach_session(&scratch_only), None);

        // Mixed listing → first NON-scratch name, regardless of order.
        let mixed = vec![
            serde_json::json!({"name": "__scratch-abc", "scratch": true}),
            serde_json::json!({"name": "work"}),
            serde_json::json!({"name": "other"}),
        ];
        assert_eq!(choose_attach_session(&mixed), Some("work".to_string()));

        // Flag wins even when the name looks ordinary.
        let flagged = vec![
            serde_json::json!({"name": "sneaky", "scratch": true}),
            serde_json::json!({"name": "real"}),
        ];
        assert_eq!(choose_attach_session(&flagged), Some("real".to_string()));

        assert_eq!(choose_attach_session(&[]), None);
    }
}
