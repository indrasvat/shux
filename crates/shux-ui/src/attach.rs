//! Client-side attach loop.
//!
//! `shux attach` enters here. The daemon does all rendering — the
//! client is a thin two-way pipe:
//!   * server → terminal: take base64-decoded ANSI bytes from each
//!     `Render` frame, dump them onto stdout. Detach/session_ended
//!     frames cause us to exit cleanly.
//!   * terminal → server: send each key's bytes as they were typed, in
//!     `Input` frames; intercept Tier-1 keybindings and forward as
//!     `Action` frames; on resize emit a `Resize` frame.
//!
//! The TUI is wrapped in `TerminalGuard` so raw mode + alt screen +
//! mouse are restored on any exit (panic, error, signal, detach, session
//! end).

use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::{Buf, Bytes};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton as CtMouseButton, MouseEventKind,
};
use futures::{SinkExt, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::io::unix::AsyncFd;
use tokio::net::UnixStream;
use tokio_util::codec::Framed;

use shux_rpc::attach::{
    ATTACH_PROTOCOL_VERSION, ActionArgs, ActionKind, AttachClientFrame, AttachHello, AttachReady,
    AttachServerFrame, ClientKeys, KeyModeState, MouseButton, MouseKind, clamp_viewport,
};
use shux_rpc::create_codec;

use crate::attention::{Connected, Connector, Here, Keys, Outcome};
use crate::client::{ClientConfig, ExitReason};
use crate::input::{self, Input};
use crate::keybinding::{BindingTarget, KeybindingRegistry};
use crate::keyboard::Taken;
use crate::terminal::{self, TerminalGuard};

/// Environment set by an outer multiplexer that owns this terminal.
///
/// Overlaps `shux_pty::OUTER_TERMINAL_IDENTITY_VARS`, which scrubs the same
/// names out of a pane's environment; that answers "what should a child
/// believe", this answers "who owns our stdout". Kept apart deliberately, and
/// short: only a program that rewrites the byte stream belongs here.
const OUTER_MULTIPLEXER_VARS: &[&str] = &["TMUX", "STY", "ZELLIJ"];

/// Overrides the automatic decision below. `1`/`true`/`yes`/`on` forces images
/// on, `0`/`false`/`no`/`off` forces them off; anything else, including unset,
/// leaves the decision automatic. Compared case-insensitively and trimmed.
const GRAPHICS_OVERRIDE_VAR: &str = "SHUX_GRAPHICS";

/// How long a signalled client waits for its restore sequences to reach a
/// terminal before dying anyway, termios already restored.
const SIGNAL_RESTORE_BUDGET: Duration = Duration::from_millis(500);

/// Whether this terminal can be sent kitty graphics: yes, unless an outer
/// multiplexer announces itself. The check reads the CLIENT's environment while
/// the corruption is a property of the byte stream; the two decouple across
/// `sudo`/`ssh`/`env -i`, which is what [`GRAPHICS_OVERRIDE_VAR`] is for.
/// `docs/configuration.md` is the user-facing copy.
fn terminal_can_draw_images() -> bool {
    if let Ok(raw) = std::env::var(GRAPHICS_OVERRIDE_VAR) {
        let value = raw.trim().to_ascii_lowercase();
        match value.as_str() {
            "1" | "true" | "on" | "yes" => return true,
            "0" | "false" | "off" | "no" => return false,
            "" => {}
            // stderr, not `warn!`: without `-v` the client's subscriber is
            // ERROR-only, so a warn here reaches nobody. This runs before the
            // alternate screen, so the line lands on the normal screen.
            _ => eprintln!(
                "shux: ignoring {GRAPHICS_OVERRIDE_VAR}={raw:?}: expected on/off; deciding from the environment"
            ),
        }
    }
    !outer_multiplexer()
}

fn outer_multiplexer() -> bool {
    OUTER_MULTIPLEXER_VARS
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

/// Prefer the immediate terminal. When SSH forwards LC_TERMINAL, it supplies
/// the iTerm2 identity even without TERM_PROGRAM.
fn terminal_reflows_alternate_screen(
    program: Option<&str>,
    forwarded: Option<&str>,
    multiplexed: bool,
) -> bool {
    !multiplexed
        && match program.filter(|value| !value.is_empty()) {
            Some(value) => value == "iTerm.app",
            None => forwarded == Some("iTerm2"),
        }
}

/// Whether `NO_COLOR` asks for no colour: set and not empty, per no-color.org.
fn no_color_asked(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// What the daemon's reply fails to confirm of what the client asked for:
/// its protocol, `plain` or `read_only`. A daemon that predates a mode ignores
/// it, so its echo is the only proof; checked before the terminal is touched.
fn unmet_mode(
    config: &ClientConfig,
    protocol: u32,
    plain: bool,
    read_only: bool,
) -> Option<String> {
    if protocol != ATTACH_PROTOCOL_VERSION {
        return Some(format!(
            "the running daemon speaks attach protocol {protocol}, this shux \
             {ATTACH_PROTOCOL_VERSION}"
        ));
    }
    if config.read_only != read_only {
        return Some(
            if config.read_only {
                "the running daemon did not confirm --read-only, so this attach \
             could type into the session; refusing"
            } else {
                "the running daemon attached read-only, though writable was asked for"
            }
            .to_string(),
        );
    }
    (config.plain && !plain).then(|| {
        "the running daemon cannot strip terminal effects, so --plain would not \
         hold; it is older than this shux"
            .to_string()
    })
}

/// Public entry point: connect to the daemon's attach socket, do the
/// handshake, and run the bidirectional loop until detach or session
/// end. Restores the terminal automatically.
/// How the attach ended, and the session it was attached to by then.
pub async fn run_attach(socket_path: &Path, config: ClientConfig) -> Result<(ExitReason, String)> {
    terminal::install_panic_hook();

    // Watched before the size is first read, so no resize falls between the
    // two: the input thread's own resize events start only after the handshake.
    let mut resized = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
        .context("watch for terminal resizes")?;
    let mut conn = match handshake(
        socket_path,
        &config.session_name,
        config.plain,
        config.read_only,
    )
    .await?
    {
        Ok(conn) => conn,
        Err(why) => return Ok((ExitReason::Error(why), config.session_name)),
    };

    // From here on we MUST go through `guard.leave()` on any exit path: the
    // panic hook covers panics, `signals` covers kills.
    let mut signals = terminal::ShutdownSignals::install().context("install signal handlers")?;
    let mut guard = TerminalGuard::enter().context("enter raw mode")?;
    if config.plain {
        guard.leave_cursor_style();
    }
    let mut input = Typing::start().context("read the terminal")?;
    let result = loop {
        let mut next = None;
        let ended = tokio::select! {
            r = run_loop(&mut conn, &config, &mut resized, &mut input, &mut next) => r,
            signo = signals.recv() => Ok(ExitReason::Signal(signo)),
        };
        match next {
            // The old attach is dropped here, once the new one is accepted.
            Some(switched) => conn = switched,
            None => break ended,
        }
    };
    let session = conn.here.session_name.clone();
    let result = result.map(|reason| (reason, session.clone()));
    // A terminal that stopped reading blocks every write to it, so once a
    // signal has arrived nothing may wait on stdout, and until then a stuck
    // restore must not keep the signal from being honoured.
    if let Ok((ExitReason::Signal(_), _)) = result {
        guard.leave_bounded(SIGNAL_RESTORE_BUDGET);
        return result;
    }
    let leaving = tokio::task::spawn_blocking(move || {
        let _ = guard.leave();
    });
    tokio::select! {
        _ = leaving => result,
        signo = signals.recv() => {
            let _ = crossterm::terminal::disable_raw_mode();
            terminal::discard_unread_output(SIGNAL_RESTORE_BUDGET);
            Ok((ExitReason::Signal(signo), session))
        }
    }
}

/// Connects to an attach socket, says hello and reads the daemon's answer:
/// an attach it accepted, or why not. Touches no terminal state.
pub(crate) async fn handshake(
    socket_path: &Path,
    session_name: &str,
    plain: bool,
    read_only: bool,
) -> Result<std::result::Result<Connected, String>> {
    let (cols, rows) = TerminalGuard::size().context("terminal size")?;
    let graphics = terminal_can_draw_images();
    let multiplexed = outer_multiplexer()
        || std::env::var("TERM")
            .is_ok_and(|term| term.starts_with("tmux") || term.starts_with("screen"));
    let reflows_alternate_screen = terminal_reflows_alternate_screen(
        std::env::var("TERM_PROGRAM").ok().as_deref(),
        std::env::var("LC_TERMINAL").ok().as_deref(),
        multiplexed,
    );
    let stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connect to attach socket {}", socket_path.display()))?;
    let owner = stream
        .peer_cred()
        .context("read the attach socket's owner")?
        .uid();
    if owner != nix::unistd::geteuid().as_raw() {
        return Ok(Err(format!(
            "{} is served by another user (uid {owner})",
            socket_path.display()
        )));
    }
    let mut framed = Framed::new(stream, create_codec());
    let hello = AttachHello {
        protocol: ATTACH_PROTOCOL_VERSION,
        session_name: Some(session_name.to_string()),
        cols,
        rows,
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        graphics,
        plain,
        read_only,
        no_color: no_color_asked(std::env::var_os("NO_COLOR").as_deref()),
        reflows_alternate_screen,
    };
    framed
        .send(Bytes::from(serde_json::to_vec(&hello)?))
        .await
        .context("send hello")?;
    let first = framed
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("daemon closed connection before AttachReady"))?
        .context("read ready")?;
    let ready: AttachReady = serde_json::from_slice(&first).context("parse ready")?;
    match ready {
        AttachReady::Ok {
            session_id,
            session_name,
            protocol,
            plain: got_plain,
            read_only: got_read_only,
            resize_sync,
            key_mode,
            ..
        } => {
            let asked = ClientConfig {
                plain,
                read_only,
                ..ClientConfig::default()
            };
            if let Some(why) = unmet_mode(&asked, protocol, got_plain, got_read_only) {
                return Ok(Err(why));
            }
            tracing::info!(session = %session_name, %session_id, graphics, "attach: ready");
            Ok(Ok(Connected {
                framed,
                here: Here {
                    attach_socket: socket_path.to_path_buf(),
                    session_id,
                    session_name,
                },
                size: (cols, rows),
                resize_sync,
                key_mode,
            }))
        }
        AttachReady::Error { code, message } => {
            Ok(Err(format!("attach denied: {code}: {message}")))
        }
    }
}

/// What the user types, read for the client's whole life, across every attach
/// it moves to.
struct Typing {
    keys: Keys,
    /// The last numbered frame written to the terminal. Read as the bytes
    /// are, so a mouse event names the frame on screen when it happened, not
    /// one written while it waited in the channel.
    written: WrittenFrame,
    /// Latest host focus state, kept even while a modal (the attention screen)
    /// drains the key channel.
    focused: Arc<AtomicBool>,
}

impl Typing {
    fn start() -> io::Result<Self> {
        let written = WrittenFrame::default();
        let focused = Arc::new(AtomicBool::new(true));
        let stamp = written.clone();
        let keys = input::start(move || stamp.current(), focused.clone())?;
        Ok(Self {
            keys,
            written,
            focused,
        })
    }
}

/// Runs the attention screen over this attach while still answering its
/// daemon, whose frames are not drawn meanwhile. `Some` ends this attach:
/// how it ended while the screen was open, or `switch` now holds the attach
/// to move to.
async fn open_attention<K, St>(
    sink: &mut K,
    stream: &mut St,
    keys: &mut Keys,
    config: &ClientConfig,
    here: &Here,
    last_size: &mut ReportedSize,
    switch: &mut Option<Connected>,
) -> Result<Option<ExitReason>>
where
    K: futures::Sink<Bytes> + Unpin,
    K::Error: std::error::Error + Send + Sync + 'static,
    St: futures::Stream<Item = std::io::Result<bytes::BytesMut>> + Unpin,
{
    let Some(host) = config.attention.as_ref().filter(|_| !config.read_only) else {
        return Ok(None);
    };
    let connector = Connector {
        plain: config.plain,
    };
    // It may lead to a daemon that predates keyboard modes and leaves them be.
    let mut out = tokio::io::stdout();
    out.write_all(terminal::PLAIN_KEYS.as_bytes()).await?;
    out.flush().await?;
    let screen = host.open(here, keys, &connector);
    tokio::pin!(screen);
    let mut ended = None;
    let outcome = loop {
        tokio::select! {
            outcome = &mut screen => break outcome,
            frame = stream.next(), if ended.is_none() => {
                let frame = match frame {
                    Some(Ok(b)) => serde_json::from_slice::<AttachServerFrame>(&b).ok(),
                    Some(Err(_)) | None => {
                        ended = Some(ExitReason::ConnectionLost);
                        continue;
                    }
                };
                match frame {
                    Some(AttachServerFrame::Ping) => {
                        let pong = serde_json::to_vec(&AttachClientFrame::Pong)?;
                        sink.send(Bytes::from(pong)).await.ok();
                    }
                    Some(AttachServerFrame::DetachAck) => ended = Some(ExitReason::Detached),
                    Some(AttachServerFrame::SessionEnded { reason }) => {
                        ended = Some(if reason == "removed" {
                            ExitReason::Removed
                        } else {
                            ExitReason::SessionEnded
                        });
                    }
                    _ => {}
                }
            }
        }
    };
    if let Outcome::Switch(next) = outcome {
        *switch = Some(*next);
        return Ok(Some(ExitReason::Detached));
    }
    if ended.is_some() {
        return Ok(ended);
    }
    // Resume at a fresh full frame, since the modal can have consumed the
    // start of an update or left a diff that depends on frames it discarded.
    report_size(sink, last_size, true).await?;
    let redraw = AttachClientFrame::Action {
        kind: ActionKind::Redraw,
        args: ActionArgs::default(),
    };
    sink.send(Bytes::from(serde_json::to_vec(&redraw)?))
        .await
        .context("send redraw")?;
    Ok(None)
}

/// Whether an attach could run here: it draws on stdout and reads keys from
/// [`input::terminal`]. Raw mode goes through `/dev/tty` whatever stdio is, so
/// without this an attach with nowhere to draw grabs the terminal anyway.
pub fn terminal_available() -> bool {
    std::io::stdout().is_terminal() && input::terminal().is_some()
}

/// One attach, until it ends or the attention screen chose another: then
/// `switch` holds it and the reason returned means nothing.
async fn run_loop(
    conn: &mut Connected,
    config: &ClientConfig,
    resized: &mut tokio::signal::unix::Signal,
    input: &mut Typing,
    switch: &mut Option<Connected>,
) -> Result<ExitReason> {
    // The cell's pixels are first said just below, with the size.
    let mut last_size = ReportedSize {
        dimensions: conn.size,
        cell_pixels: None,
        sequence: conn.resize_sync.then_some(0),
        written_frame: None,
    };
    let mut accepted_resize = last_size.sequence;
    let mut written_resize = None;
    let mut show_attention = false;
    let attention_available = config.attention.is_some() && !config.read_only;
    let mut multipart = false;
    let mut render_geometry = None;
    let mut holding_update = false;
    let here = conn.here.clone();
    let (mut sink, mut stream) = (&mut conn.framed).split();
    let mut output = ScreenOutput::open();
    let mut pending: Option<ScreenWrite> = None;
    let mut rung: Option<std::time::Instant> = None;
    // True once we've sent a PrefixTapped frame for this attach.
    // One-shot — no need to spam the wire on every prefix-arm.
    let mut prefix_announced = false;
    let initial_bindings = KeybindingRegistry::from_config(&config.keys, &config.keybindings)
        .map_err(|e| anyhow::anyhow!("invalid keybinding config: {e:?}"))?;
    let mut router = KeyRouter::new(
        initial_bindings,
        prefix_timeout(config.keys.prefix_timeout_ms),
        conn.key_mode,
        config.read_only,
    );
    let reload = config
        .live_config
        .as_ref()
        .map(|c| c.change_notify())
        .unwrap_or_default();
    let mut reload_listener = Box::pin(reload.notified());
    let mut keys = (config.keys.clone(), config.keybindings.clone());
    // `keys` was read before the listener existed; a save in between is
    // caught here, and every later one wakes the listener.
    if let Some(next) = rebind(config.live_config.as_ref(), &mut keys) {
        router.replace_bindings(next, prefix_timeout(keys.0.prefix_timeout_ms));
    }
    send_prefix(&mut sink, &keys.0, &router).await;
    // A resize that landed before the signal watch saw it still converges.
    report_size(&mut sink, &mut last_size, false).await?;
    // Backstop for a size change no signal announced.
    let mut size_check = tokio::time::interval(Duration::from_secs(5));
    size_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let key_rx = &mut input.keys;
    let written_frame = &input.written;
    let input_focused = &input.focused;
    let mut last_sent_focus = true;

    loop {
        // Reconcile outer terminal focus at the top of every iteration so
        // focus changes observed before attach, during attention-screen
        // switching, or via Input::Focus all go through one path.
        let now_focused = input_focused.load(Ordering::Acquire);
        if now_focused != last_sent_focus {
            last_sent_focus = now_focused;
            send_focus(&mut sink, now_focused).await;
        }
        if show_attention && !multipart && !holding_update && pending.is_none() {
            show_attention = false;
            if let Some(end) = open_attention(
                &mut sink,
                &mut stream,
                key_rx,
                config,
                &here,
                &mut last_size,
                switch,
            )
            .await?
            {
                return Ok(end);
            }
            router.taken = Taken::default();
            continue;
        }
        let geometry = pending.as_ref().and_then(|write| write.geometry);
        let paints_frame = pending.as_ref().is_some_and(|write| write.frame.is_some());
        let ends_update = pending.as_ref().is_some_and(|write| write.end.is_some());
        let rings = pending.as_ref().is_some_and(|write| write.rings);
        let current_sequence = last_size.sequence;
        let leader_deadline = router.armed_deadline();
        tokio::select! {
            biased;
            () = &mut reload_listener => {
                reload_listener = Box::pin(reload.notified());
                let prev_unlock = router.unlock_notation().to_string();
                if let Some(next) = rebind(config.live_config.as_ref(), &mut keys) {
                    router.replace_bindings(next, prefix_timeout(keys.0.prefix_timeout_ms));
                    send_prefix(&mut sink, &keys.0, &router).await;
                    if router.is_locked()
                        && router.unlock_notation() != prev_unlock
                        && router.key_mode_supported()
                    {
                        send_key_mode(
                            &mut sink,
                            KeyModeState::Locked,
                            Some(router.unlock_notation().to_string()),
                            None,
                        )
                        .await;
                    }
                }
            }

            // Keep subsequent keys for Attention while the current frame finishes.
            // Ahead of the leader timeout timer so a key stamped before the
            // deadline still resolves as a leader key.
            ev = key_rx.recv(), if !show_attention => {
                let (event, event_frame, read_at) = match ev {
                    Some(e) => e,
                    None => return Ok(ExitReason::Error("input thread died".into())),
                };
                match event {
                    Input::Key { raw, key } => {
                        let leader_was_down = router.leader_down.is_some();
                        let out = router.handle_key(raw, key, read_at);
                        if out.armed_first_tap && !prefix_announced {
                            prefix_announced = true;
                            let frame = AttachClientFrame::PrefixTapped;
                            if let Ok(bytes) = serde_json::to_vec(&frame) {
                                sink.send(Bytes::from(bytes)).await.ok();
                            }
                        }
                        if let Some((mode, key_label, hints)) = out.key_mode {
                            send_key_mode(&mut sink, mode, key_label, hints).await;
                        }
                        match out.effect {
                            KeyEffect::Swallow => {}
                            KeyEffect::Attention => {
                                show_attention = attention_available;
                            }
                            KeyEffect::Binding(target) => {
                                send_binding_target(&mut sink, &target, event_frame).await?;
                            }
                            KeyEffect::Input(raw) => {
                                let frame = AttachClientFrame::Input {
                                    data: BASE64.encode(&raw),
                                };
                                let payload = serde_json::to_vec(&frame)?;
                                sink.send(Bytes::from(payload)).await.ok();
                            }
                        }
                        // After the key, which came in the form asked for till now.
                        if router.leader_down.is_some() != leader_was_down {
                            send_prefix(&mut sink, &keys.0, &router).await;
                        }
                    }
                    Input::Resize | Input::Focus(true) => {}
                    Input::Mouse(m) => {
                        if matches!(m.kind, MouseEventKind::Down(_))
                            && let Some((mode, key_label, hints)) = router.disarm()
                        {
                            send_key_mode(&mut sink, mode, key_label, hints).await;
                        }
                        // Translate crossterm's MouseEvent into our protocol
                        // shape and forward. The daemon decides what each
                        // event means (click → focus pane, drag on border →
                        // resize, scroll → scrollback).
                        let (kind, button) = match m.kind {
                            MouseEventKind::Down(b) => (MouseKind::Down, ct_button(b)),
                            MouseEventKind::Up(b) => (MouseKind::Up, ct_button(b)),
                            MouseEventKind::Drag(b) => (MouseKind::Drag, ct_button(b)),
                            MouseEventKind::Moved => (MouseKind::Move, MouseButton::None),
                            MouseEventKind::ScrollUp => (MouseKind::ScrollUp, MouseButton::None),
                            MouseEventKind::ScrollDown => (MouseKind::ScrollDown, MouseButton::None),
                            // ScrollLeft / ScrollRight: ignore for now.
                            _ => continue,
                        };
                        // Modifiers travel with the event: dropping them made
                        // ctrl-click and alt-click arrive at the app as plain
                        // clicks (in nvim, jump-to-tag became a cursor move).
                        let frame = AttachClientFrame::Mouse {
                            kind,
                            button,
                            col: m.column,
                            row: m.row,
                            shift: m.modifiers.contains(KeyModifiers::SHIFT),
                            alt: m.modifiers.contains(KeyModifiers::ALT),
                            ctrl: m.modifiers.contains(KeyModifiers::CONTROL),
                            frame: event_frame,
                        };
                        let bytes = serde_json::to_vec(&frame)?;
                        sink.send(Bytes::from(bytes)).await.ok();
                    }
                    Input::Paste { text, more } => {
                        if let Some((mode, key_label, hints)) = router.disarm() {
                            send_key_mode(&mut sink, mode, key_label, hints).await;
                        }
                        let frame = AttachClientFrame::Paste {
                            data: BASE64.encode(&text),
                            more,
                        };
                        sink.send(Bytes::from(serde_json::to_vec(&frame)?)).await.ok();
                    }
                    Input::Focus(false) => {
                        if let Some((mode, key_label, hints)) = router.disarm() {
                            send_key_mode(&mut sink, mode, key_label, hints).await;
                        }
                    }
                }
            }

            () = async {
                match leader_deadline {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "leader arm timeout timer"
                    )]
                    Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some((mode, key_label, hints)) = router.expire(std::time::Instant::now()) {
                    send_key_mode(&mut sink, mode, key_label, hints).await;
                }
            }

            _ = resized.recv() => {
                // An acknowledged resize still needs its full frame on the
                // terminal. A second same-cell signal must leave it pending.
                let force_same_size = written_resize == last_size.sequence;
                report_size(&mut sink, &mut last_size, force_same_size).await?;
            }
            _ = size_check.tick() => report_size(&mut sink, &mut last_size, false).await?,
            result = flush_screen(
                &mut output,
                &mut pending,
                written_frame,
                || match geometry {
                    Some((sequence, size)) => Ok(current_sequence == Some(sequence) && TerminalGuard::size()? == size),
                    None => Ok(true),
                },
            ), if pending.is_some() => {
                match result? {
                    ScreenWriteResult::Written => {
                        if ends_update {
                            holding_update = false;
                        }
                        if rings {
                            rung = Some(std::time::Instant::now());
                        }
                        if paints_frame {
                            written_resize = accepted_resize;
                            last_size.written_frame = written_frame.current();
                        }
                    }
                    result => {
                        if matches!(result, ScreenWriteResult::Held | ScreenWriteResult::Interrupted) {
                            holding_update = true;
                        }
                        if matches!(result, ScreenWriteResult::Interrupted) {
                            // A partial write may stop inside CSI, OSC or APC.
                            // Cancel it before sending the replacement frame,
                            // which cannot know of a link left open.
                            pending = Some(ScreenWrite { body: Bytes::from_static(b"\x18\x1b\\\x1b]8;;\x1b\\"), ..Default::default() });
                        }
                        multipart = false;
                        report_size(&mut sink, &mut last_size, current_sequence == accepted_resize).await?;
                    }
                }
            }

            // Server -> terminal.
            frame = stream.next(), if pending.is_none() => {
                let buf = match frame {
                    Some(Ok(b)) => b,
                    // A hang-up mid-frame is the daemon letting this client go;
                    // only data it cannot read is a protocol error.
                    Some(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                        return Ok(ExitReason::Error(format!("framing error: {e}")));
                    }
                    Some(Err(_)) => return Ok(ExitReason::ConnectionLost),
                    None => return Ok(ExitReason::ConnectionLost),
                };
                let parsed: AttachServerFrame = match serde_json::from_slice(&buf) {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!(error = %e, "client: bad server frame");
                        continue;
                    }
                };
                match parsed {
                    AttachServerFrame::Render { data, frame } => {
                        let mut bytes = match BASE64.decode(data.as_bytes()) {
                            Ok(b) => Bytes::from(b),
                            Err(_) => continue,
                        };
                        let clipboard = frame.is_none() && bytes.starts_with(b"\x1b]52;");
                        let initial = !multipart && !clipboard;
                        if last_size.sequence.is_some() && initial {
                            // The host may have resized before its signal or
                            // event reached this loop. An old-size diff cannot
                            // repair a terminal that has already moved its rows.
                            if TerminalGuard::size()? != last_size.dimensions {
                                report_size(&mut sink, &mut last_size, false).await?;
                            }
                            if accepted_resize != last_size.sequence {
                                continue;
                            }
                        }
                        let begins = initial && bytes.starts_with(SYNC_BEGIN);
                        if initial {
                            render_geometry = last_size.sequence
                                .filter(|_| begins)
                                .map(|sequence| (sequence, last_size.dimensions));
                        }
                        if clipboard && !holding_update {
                            bytes = Bytes::from([SYNC_BEGIN, &bytes, SYNC_END].concat());
                        }
                        let geometry = if clipboard { None } else { render_geometry };
                        let ends = bytes.ends_with(SYNC_END);
                        if !clipboard && !bytes.is_empty() {
                            multipart = frame.is_none() && !ends;
                        }
                        let settled = written_resize == last_size.sequence;
                        pending = Some(match geometry {
                            Some(geometry) => ScreenWrite::sized(bytes, frame, geometry, begins, holding_update, settled),
                            None => ScreenWrite { body: bytes, frame, ..Default::default() },
                        });
                    }
                    // One that waited behind a terminal that was not reading.
                    AttachServerFrame::Bell if rung.is_some_and(|at| at.elapsed() < BELL_GAP) => {}
                    AttachServerFrame::Bell => pending = Some(ScreenWrite::bell(holding_update)),
                    AttachServerFrame::Resized { cols, rows, sequence } => {
                        let (wanted_cols, wanted_rows) = last_size.dimensions;
                        if sequence == last_size.sequence && (cols, rows) == clamp_viewport(wanted_cols, wanted_rows) {
                            accepted_resize = sequence;
                        }
                    }
                    AttachServerFrame::Unlock => {
                        if let Some((mode, key_label, hints)) = router.unlock() {
                            send_key_mode(&mut sink, mode, key_label, hints).await;
                        }
                    }
                    AttachServerFrame::Notice { text: _ } => {}
                    AttachServerFrame::DetachAck => return Ok(ExitReason::Detached),
                    AttachServerFrame::SessionEnded { reason } if reason == "removed" => {
                        return Ok(ExitReason::Removed);
                    }
                    AttachServerFrame::SessionEnded { .. } => return Ok(ExitReason::SessionEnded),
                    AttachServerFrame::Ping => {
                        let _ = sink
                            .send(Bytes::from(serde_json::to_vec(&AttachClientFrame::Pong)?))
                            .await;
                    }
                }
            }
        }
    }
}

/// A terminal rings at most once in this long, whatever its panes do.
// timeout-allow: how often a flood of bells may ring, not a wait.
pub const BELL_GAP: Duration = Duration::from_secs(1);

const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";
/// The longest frame, marks included, written in one piece.
const WHOLE_FRAME: usize = 1024;

#[derive(Default)]
struct ScreenWrite {
    begin: Option<Bytes>,
    body: Bytes,
    end: Option<Bytes>,
    frame: Option<u64>,
    geometry: Option<(u64, (u16, u16))>,
    open: bool,
    /// The whole length of a frame whose body carries its own marks.
    whole: Option<usize>,
    rings: bool,
}

impl ScreenWrite {
    /// Its own end is written once the terminal took the bell, where the system
    /// can tell, so bells wait in shux and not in the terminal's queue.
    fn bell(holding_update: bool) -> Self {
        let (body, end) = if holding_update {
            (b"\x07".as_slice(), None)
        } else {
            (b"\x1b[?2026h\x07".as_slice(), Some(SYNC_END))
        };
        Self {
            body: Bytes::from_static(body),
            end: end.map(Bytes::from_static),
            rings: true,
            ..Self::default()
        }
    }

    /// A write that is only right at `geometry`. Its marks wait for the
    /// terminal, so a resize can take the body back, unless it is a small frame
    /// and the terminal has `settled`: shown one at this size already.
    fn sized(
        mut bytes: Bytes,
        frame: Option<u64>,
        geometry: (u64, (u16, u16)),
        begins: bool,
        holding_update: bool,
        settled: bool,
    ) -> Self {
        let mut write = Self {
            frame,
            geometry: Some(geometry),
            ..Self::default()
        };
        let ends = bytes.ends_with(SYNC_END);
        if begins && ends && settled && !holding_update && bytes.len() <= WHOLE_FRAME {
            write.whole = Some(bytes.len());
        } else {
            if begins {
                let begin = bytes.split_to(SYNC_BEGIN.len());
                write.begin = (!holding_update).then_some(begin);
            }
            write.end = ends.then(|| bytes.split_off(bytes.len() - SYNC_END.len()));
            write.open = write.begin.is_none();
        }
        write.body = bytes;
        write
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ScreenWriteResult {
    Written,
    Dropped,
    Held,
    Interrupted,
}

// The pending bytes advance even if input interrupts the write. Keep reading
// keys and resizes while the terminal is blocked, and leave later frames in
// the socket until this one has reached the terminal.
async fn flush_screen(
    out: &mut ScreenOutput,
    pending: &mut Option<ScreenWrite>,
    written: &WrittenFrame,
    size_matches: impl Fn() -> io::Result<bool>,
) -> io::Result<ScreenWriteResult> {
    let Some(write) = pending else {
        return Ok(ScreenWriteResult::Written);
    };
    if let Some(begin) = &mut write.begin {
        if !out
            .write_frame(begin, |remaining| {
                Ok(remaining < SYNC_BEGIN.len() || size_matches()?)
            })
            .await?
        {
            *pending = None;
            return Ok(ScreenWriteResult::Dropped);
        }
        // Only an update whose begin delimiter reached the terminal can
        // survive discarding the queued body on a resize.
        out.drain_frame(|| Ok(true)).await?;
        write.open = true;
    }
    // A frame in one piece ends its own update, so finish one that has started.
    let may_write = |left| Ok(write.whole.is_some_and(|len| left < len) || size_matches()?);
    let result = if !out.write_frame(&mut write.body, may_write).await? {
        if write.open {
            ScreenWriteResult::Interrupted
        } else {
            ScreenWriteResult::Dropped
        }
    } else {
        let finished = if let Some(end) = write.end.as_mut() {
            // A resize can land after the body starts. Keep these cells
            // hidden until the new-size frame overwrites them.
            if end.len() == SYNC_END.len() && !out.drain_frame(&size_matches).await? {
                out.discard_body()?;
                *pending = None;
                return Ok(ScreenWriteResult::Interrupted);
            }
            out.write_frame(end, |remaining| {
                Ok(remaining < SYNC_END.len() || size_matches()?)
            })
            .await?
        } else {
            true
        };
        if finished {
            if let Some(frame) = write.frame {
                written.wrote(frame);
            }
            ScreenWriteResult::Written
        } else {
            ScreenWriteResult::Held
        }
    };
    if result == ScreenWriteResult::Interrupted {
        out.discard_body()?;
    }
    *pending = None;
    Ok(result)
}

enum ScreenOutput {
    Tty(AsyncFd<File>),
    Stdout(tokio::io::Stdout),
}

impl ScreenOutput {
    fn open() -> Self {
        Self::open_tty(io::stdout()).unwrap_or_else(|_| Self::Stdout(tokio::io::stdout()))
    }

    fn open_tty(fd: impl AsFd) -> io::Result<Self> {
        let path = nix::unistd::ttyname(fd)?;
        // Reopen the terminal so nonblocking output leaves the inherited
        // descriptor and the user's shell flags alone.
        let tty = OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY)
            .open(path)?;
        // SAFETY: File keeps the reopened descriptor valid until AsyncFd drops.
        let fd = unsafe { AsyncFd::register_with_interest(tty, tokio::io::Interest::WRITABLE) }?;
        Ok(Self::Tty(fd))
    }

    async fn drain_frame(&self, size_matches: impl Fn() -> io::Result<bool>) -> io::Result<bool> {
        let mut yielded = false;
        while self.queued_output()? != 0 {
            if !size_matches()? {
                return Ok(false);
            }
            if yielded {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "the PTY gives no readiness event for an empty output queue"
                )]
                tokio::time::sleep(TTY_DRAIN_POLL).await;
            } else {
                tokio::task::yield_now().await;
                yielded = true;
            }
        }
        Ok(true)
    }

    fn queued_output(&self) -> io::Result<usize> {
        #[cfg(target_os = "macos")]
        if let Self::Tty(tty) = self {
            use std::os::fd::AsRawFd;
            let mut queued: nix::libc::c_int = 0;
            // SAFETY: TIOCOUTQ writes one int through the provided pointer.
            if unsafe {
                nix::libc::ioctl(tty.get_ref().as_raw_fd(), nix::libc::TIOCOUTQ, &mut queued)
            } == -1
            {
                return Err(io::Error::last_os_error());
            }
            return Ok(queued as usize);
        }
        Ok(0)
    }

    fn discard_body(&self) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        if let Self::Tty(tty) = self {
            use nix::sys::termios::{FlushArg, tcflush};
            tcflush(tty.get_ref(), FlushArg::TCOFLUSH)?;
        }
        Ok(())
    }

    async fn write_frame(
        &mut self,
        bytes: &mut Bytes,
        size_matches: impl Fn(usize) -> io::Result<bool>,
    ) -> io::Result<bool> {
        match self {
            Self::Tty(tty) => {
                while !bytes.is_empty() {
                    let mut ready = tty.writable().await?;
                    if !size_matches(bytes.len())? {
                        return Ok(false);
                    }
                    match ready.try_io(|fd| Ok(nix::unistd::write(fd.get_ref(), bytes)?)) {
                        Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(Ok(written)) => bytes.advance(written),
                        Ok(Err(err)) if err.kind() != io::ErrorKind::Interrupted => {
                            return Err(err);
                        }
                        _ => {}
                    }
                }
            }
            Self::Stdout(stdout) => {
                while !bytes.is_empty() {
                    if !size_matches(bytes.len())? {
                        stdout.flush().await?;
                        return Ok(false);
                    }
                    if stdout.write_buf(bytes).await? == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                }
                stdout.flush().await?;
            }
        }
        Ok(true)
    }
}

// timeout-allow: Poll a non-empty terminal output queue for drain.
const TTY_DRAIN_POLL: Duration = Duration::from_millis(1);

struct ReportedSize {
    dimensions: (u16, u16),
    cell_pixels: Option<(u16, u16)>,
    sequence: Option<u64>,
    written_frame: Option<u64>,
}

/// Send the terminal's size if it differs from the last one sent. Read here
/// rather than taken from the event, so a late event cannot report a stale size.
/// The cell's pixel size goes with it, when the terminal reports one: a font
/// change moves it and no column.
async fn report_size<K>(sink: &mut K, reported: &mut ReportedSize, signal: bool) -> Result<()>
where
    K: futures::Sink<Bytes> + Unpin,
    K::Error: std::error::Error + Send + Sync + 'static,
{
    let size = TerminalGuard::size().context("terminal size")?;
    // Several SIGWINCHes can collapse into one after A -> B -> A. Even
    // at the same dimensions the host may have moved or clipped its cells.
    if size != reported.dimensions || (signal && reported.sequence.is_some()) {
        let (cols, rows) = size;
        reported.sequence = reported.sequence.map(|seq| seq + 1);
        let frame = serde_json::to_vec(&AttachClientFrame::Resize {
            cols,
            rows,
            sequence: reported.sequence,
            written_frame: reported.written_frame,
        })?;
        sink.send(Bytes::from(frame)).await.context("send resize")?;
        reported.dimensions = size;
    }
    let cell = cell_pixels();
    if let Some((width, height)) = cell.filter(|_| cell != reported.cell_pixels) {
        let frame = serde_json::to_vec(&AttachClientFrame::CellPixels { width, height })?;
        sink.send(Bytes::from(frame))
            .await
            .context("send cell pixels")?;
        reported.cell_pixels = cell;
    }
    Ok(())
}

/// One cell's size in pixels, when the terminal reports its own (TIOCGWINSZ).
fn cell_pixels() -> Option<(u16, u16)> {
    let w = crate::terminal::window_size().ok()?;
    (w.width > 0 && w.height > 0 && w.columns > 0 && w.rows > 0)
        .then(|| (w.width / w.columns, w.height / w.rows))
}

/// The bindings for the live config's keys when they differ from `keys`,
/// which then take them. Keys that do not build a registry keep the
/// bindings that work.
fn rebind(
    live: Option<&shux_core::config::ConfigHandle>,
    keys: &mut (
        shux_core::config::KeysConfig,
        std::collections::HashMap<String, String>,
    ),
) -> Option<KeybindingRegistry> {
    let live = live?.current();
    if (&live.keys, &live.keybindings) == (&keys.0, &keys.1) {
        return None;
    }
    match KeybindingRegistry::from_config(&live.keys, &live.keybindings) {
        Ok(next) => {
            *keys = (live.keys.clone(), live.keybindings.clone());
            Some(next)
        }
        Err(e) => {
            tracing::warn!(error = ?e, "client: reloaded keybindings rejected");
            None
        }
    }
}

fn prefix_timeout(timeout_ms: u64) -> Option<Duration> {
    (timeout_ms > 0).then(|| Duration::from_millis(timeout_ms))
}

/// Tell the daemon which keys this client resolves, and what they need of the
/// terminal. Best effort, like input: a dead connection shows up as the stream
/// ending.
async fn send_prefix<SinkT>(
    sink: &mut SinkT,
    keys: &shux_core::config::KeysConfig,
    router: &KeyRouter,
) where
    SinkT: futures::Sink<Bytes> + Unpin,
{
    let frame = AttachClientFrame::Prefix {
        prefix: keys.prefix.clone(),
        alt_preset: keys.preset == shux_core::config::KeyPreset::Alt,
        unlock: Some(router.unlock_notation().to_string()),
        keys: Some(ClientKeys {
            disambiguate: router.bindings.needs_disambiguation(),
            repeats: router.leader_down.is_some(),
        }),
    };
    if let Ok(bytes) = serde_json::to_vec(&frame) {
        sink.send(Bytes::from(bytes)).await.ok();
    }
}

async fn send_key_mode<SinkT>(
    sink: &mut SinkT,
    mode: KeyModeState,
    key: Option<String>,
    hints: Option<String>,
) where
    SinkT: futures::Sink<Bytes> + Unpin,
{
    let frame = AttachClientFrame::KeyMode { mode, key, hints };
    if let Ok(bytes) = serde_json::to_vec(&frame) {
        sink.send(Bytes::from(bytes)).await.ok();
    }
}

async fn send_focus<SinkT>(sink: &mut SinkT, gained: bool)
where
    SinkT: futures::Sink<Bytes> + Unpin,
{
    let frame = AttachClientFrame::Focus { gained };
    if let Ok(bytes) = serde_json::to_vec(&frame) {
        sink.send(Bytes::from(bytes)).await.ok();
    }
}

type KeyModeUpdate = (KeyModeState, Option<String>, Option<String>);

#[derive(Debug, PartialEq, Eq)]
enum KeyEffect {
    Swallow,
    Attention,
    Binding(BindingTarget),
    Input(Vec<u8>),
}

#[derive(Debug, PartialEq, Eq)]
struct KeyOutcome {
    armed_first_tap: bool,
    key_mode: Option<KeyModeUpdate>,
    effect: KeyEffect,
}

impl KeyOutcome {
    fn new(effect: KeyEffect, key_mode: Option<KeyModeUpdate>) -> Self {
        Self {
            armed_first_tap: false,
            key_mode,
            effect,
        }
    }
}

/// Pure client-side key state machine: normal, armed leader (with timeout),
/// and lock mode. Separated from the socket loop so timeout races, repeat
/// handling, unbound-key swallowing, and capability gating are directly tested.
struct KeyRouter {
    bindings: KeybindingRegistry,
    timeout: Option<Duration>,
    key_mode_supported: bool,
    read_only: bool,
    armed_deadline: Option<Option<std::time::Instant>>,
    locked: bool,
    /// Keys shux took the press of: their repeats and release are its too.
    taken: Taken,
    /// The leader from its press until its release or another key's press.
    leader_down: Option<KeyCode>,
}

impl KeyRouter {
    fn new(
        bindings: KeybindingRegistry,
        timeout: Option<Duration>,
        key_mode_supported: bool,
        read_only: bool,
    ) -> Self {
        Self {
            bindings,
            timeout,
            key_mode_supported,
            read_only,
            armed_deadline: None,
            locked: false,
            taken: Taken::default(),
            leader_down: None,
        }
    }

    fn replace_bindings(&mut self, bindings: KeybindingRegistry, timeout: Option<Duration>) {
        self.bindings = bindings;
        self.timeout = timeout;
    }

    fn armed_deadline(&self) -> Option<std::time::Instant> {
        self.armed_deadline.flatten()
    }

    fn is_locked(&self) -> bool {
        self.locked
    }

    fn key_mode_supported(&self) -> bool {
        self.key_mode_supported
    }

    fn unlock_notation(&self) -> &str {
        self.bindings.unlock_notation()
    }

    fn disarm(&mut self) -> Option<KeyModeUpdate> {
        if self.armed_deadline.take().is_some() && self.key_mode_supported {
            Some((KeyModeState::Normal, None, None))
        } else {
            None
        }
    }

    fn unlock(&mut self) -> Option<KeyModeUpdate> {
        if std::mem::take(&mut self.locked) && self.key_mode_supported {
            Some((KeyModeState::Normal, None, None))
        } else {
            None
        }
    }

    fn expire(&mut self, now: std::time::Instant) -> Option<KeyModeUpdate> {
        if let Some(Some(deadline)) = self.armed_deadline
            && now >= deadline
        {
            return self.disarm();
        }
        None
    }

    fn track_leader(&mut self, key: KeyEvent) {
        let code = Taken::code(key);
        match key.kind {
            KeyEventKind::Press => {
                let leads = !self.locked && self.bindings.is_prefix_key(key);
                self.leader_down = leads.then_some(code);
            }
            KeyEventKind::Release if self.leader_down == Some(code) => self.leader_down = None,
            _ => {}
        }
    }

    /// `raw` is what was typed at `at` and `key` what it is, `None` for a
    /// sequence no key is known to send.
    fn handle_key(
        &mut self,
        raw: Vec<u8>,
        key: Option<KeyEvent>,
        at: std::time::Instant,
    ) -> KeyOutcome {
        let Some(key) = key else {
            return KeyOutcome::new(KeyEffect::Input(raw), None);
        };
        self.track_leader(key);
        // Compare the arrival timestamp of the key against the deadline so a key
        // pressed before timeout but dequeued later still resolves as a leader key.
        let key_mode = self.expire(at);
        let acts_again = !self.locked
            && self.armed_deadline.is_none()
            && !self.bindings.is_prefix_key(key)
            && matches!(
                self.bindings.resolve_root(key),
                Some(BindingTarget::Action(..))
            );
        if self.taken.swallows(key, acts_again) {
            return KeyOutcome::new(KeyEffect::Swallow, key_mode);
        }
        // A key let go is never the leader or a shortcut.
        if key.kind == KeyEventKind::Release {
            return KeyOutcome::new(KeyEffect::Input(raw), key_mode);
        }
        let outcome = self.press(raw, key, at, key_mode);
        if !matches!(outcome.effect, KeyEffect::Input(_)) {
            self.taken.take(key);
        }
        outcome
    }

    fn press(
        &mut self,
        raw: Vec<u8>,
        key: KeyEvent,
        at: std::time::Instant,
        mut key_mode: Option<KeyModeUpdate>,
    ) -> KeyOutcome {
        if self.locked {
            if key.kind == KeyEventKind::Press && self.bindings.is_unlock_key(key) {
                let key_mode = self.unlock();
                return KeyOutcome::new(KeyEffect::Swallow, key_mode);
            }
            return KeyOutcome::new(KeyEffect::Input(raw), None);
        }

        // Still held from a press the pane got: a double-tapped leader.
        if key.kind == KeyEventKind::Repeat && self.bindings.is_prefix_key(key) {
            return KeyOutcome::new(KeyEffect::Input(raw), key_mode);
        }

        if self.armed_deadline.is_some() {
            key_mode = self.disarm();
            if self.bindings.is_prefix_key(key) {
                return KeyOutcome::new(KeyEffect::Input(raw), key_mode);
            }
            if let Some(target) = self.bindings.resolve_prefix(key).cloned() {
                return self.dispatch_target(target, key_mode);
            }
            // Swallow Esc and every unbound or tombstoned key after the leader.
            return KeyOutcome::new(KeyEffect::Swallow, key_mode);
        }

        if key.kind == KeyEventKind::Press
            && let Some(matched) = self.bindings.matching_prefix_notation(key)
        {
            let matched = matched.to_string();
            let hints = self.bindings.leader_hints();
            let deadline = self.timeout.map(|d| at + d);
            self.armed_deadline = Some(deadline);
            if self.key_mode_supported {
                key_mode = Some((KeyModeState::Armed, Some(matched), Some(hints)));
            }
            return KeyOutcome {
                armed_first_tap: true,
                key_mode,
                effect: KeyEffect::Swallow,
            };
        }

        if let Some(target) = self.bindings.resolve_root(key).cloned() {
            return self.dispatch_target(target, key_mode);
        }

        KeyOutcome::new(KeyEffect::Input(raw), key_mode)
    }

    fn dispatch_target(
        &mut self,
        target: BindingTarget,
        mut key_mode: Option<KeyModeUpdate>,
    ) -> KeyOutcome {
        match target {
            BindingTarget::Attention => KeyOutcome::new(KeyEffect::Attention, key_mode),
            BindingTarget::ToggleLock => {
                if self.read_only {
                    // Send Locked so the daemon displays its standard read-only refusal.
                    if self.key_mode_supported {
                        key_mode = Some((KeyModeState::Locked, None, None));
                    }
                    return KeyOutcome::new(KeyEffect::Swallow, key_mode);
                }
                if self.key_mode_supported {
                    self.locked = true;
                    key_mode = Some((
                        KeyModeState::Locked,
                        Some(self.bindings.unlock_notation().to_string()),
                        None,
                    ));
                }
                KeyOutcome::new(KeyEffect::Swallow, key_mode)
            }
            other => KeyOutcome::new(KeyEffect::Binding(other), key_mode),
        }
    }
}

/// `frame` is the last one written when the key was read: copy mode opens over
/// what that frame showed.
async fn send_binding_target<SinkT>(
    sink: &mut SinkT,
    target: &BindingTarget,
    frame: Option<u64>,
) -> Result<()>
where
    SinkT: futures::Sink<Bytes> + Unpin,
    SinkT::Error: std::fmt::Display,
{
    let frame = match target {
        BindingTarget::Action(kind, args) => AttachClientFrame::Action {
            kind: *kind,
            args: ActionArgs {
                frame: frame.filter(|_| *kind == ActionKind::EnterCopyMode),
                ..args.clone()
            },
        },
        BindingTarget::Detach => AttachClientFrame::Detach,
        // Handled locally by the client; nothing goes to the daemon.
        BindingTarget::Attention | BindingTarget::ToggleLock | BindingTarget::None => {
            return Ok(());
        }
    };
    let bytes = serde_json::to_vec(&frame)?;
    sink.send(Bytes::from(bytes))
        .await
        .map_err(|e| anyhow::anyhow!("send binding frame: {e}"))?;
    Ok(())
}

fn ct_button(b: CtMouseButton) -> MouseButton {
    match b {
        CtMouseButton::Left => MouseButton::Left,
        CtMouseButton::Right => MouseButton::Right,
        CtMouseButton::Middle => MouseButton::Middle,
    }
}

/// Map a key pressed *after the prefix* into an action, if any.
///
/// Only fires for unmodified keys. Prefix + Ctrl+C must NOT trigger
/// `c → NewWindow` — the user is trying to send a literal SIGINT to
/// whatever was running before they hit prefix.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the prefix table, read only by tests now that the live keymap replaced it"
    )
)]
fn key_to_prefix_action(key: KeyEvent) -> Option<ActionKind> {
    if key.modifiers != KeyModifiers::NONE && key.modifiers != KeyModifiers::SHIFT {
        return None;
    }
    Some(match key.code {
        KeyCode::Char('|') | KeyCode::Char('v') => ActionKind::SplitVertical,
        KeyCode::Char('-') | KeyCode::Char('s') => ActionKind::SplitHorizontal,
        KeyCode::Char(' ') => ActionKind::SplitSmart,
        KeyCode::Char('h') => ActionKind::FocusLeft,
        KeyCode::Char('j') => ActionKind::FocusDown,
        KeyCode::Char('k') => ActionKind::FocusUp,
        KeyCode::Char('l') => ActionKind::FocusRight,
        KeyCode::Char('o') => ActionKind::FocusNext,
        KeyCode::Char('z') => ActionKind::ToggleZoom,
        KeyCode::Char('x') => ActionKind::KillPane,
        KeyCode::Char('c') => ActionKind::NewWindow,
        KeyCode::Char('n') => ActionKind::NextWindow,
        KeyCode::Char('p') => ActionKind::PrevWindow,
        KeyCode::Char('r') => ActionKind::Redraw,
        KeyCode::Left => ActionKind::ResizeLeft,
        KeyCode::Right => ActionKind::ResizeRight,
        KeyCode::Up => ActionKind::ResizeUp,
        KeyCode::Down => ActionKind::ResizeDown,
        KeyCode::Char('?') => ActionKind::ToggleHelp,
        KeyCode::Char('[') => ActionKind::EnterCopyMode,
        _ => return None,
    })
}

/// Map a *bare* (non-prefixed) key into an action and (optionally)
/// its arguments.
///
/// We support Alt-prefixed shortcuts as well as the dedicated prefix
/// system. This makes the multiplexer feel modern (no need to "leader
/// then key" every action) while still respecting the legacy tmux
/// muscle memory of users who like Ctrl+Space first.
///
/// Bare bindings (Codex P2 followup from PR #8):
/// - Alt+h/j/k/l: directional focus (mirrors the prefix-key bindings)
/// - Alt+n / Alt+p: cycle to next/prev window
/// - Alt+1..9: switch directly to the Nth window (1-indexed)
///
/// Closes the gap that demoted task 018 to Partial.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the bare-key table, read only by tests now that the live keymap replaced it"
    )
)]
fn key_to_bare_action(key: KeyEvent) -> Option<(ActionKind, ActionArgs)> {
    if !key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    // Alt+1..9 — switch to window N. Handled before the catch-all so a
    // user-defined `KeyModifiers::ALT + KeyCode::Char('1')` doesn't fall
    // through to "no match".
    if let KeyCode::Char(c) = key.code
        && let Some(d) = c.to_digit(10)
        && (1..=9).contains(&d)
    {
        return Some((
            ActionKind::SwitchToWindow,
            ActionArgs {
                window_index: Some(d as u16),
                ..Default::default()
            },
        ));
    }
    let kind = match key.code {
        KeyCode::Enter => ActionKind::SplitSmart,
        KeyCode::Char('|') | KeyCode::Char('\\') => ActionKind::SplitVertical,
        KeyCode::Char('-') => ActionKind::SplitHorizontal,
        KeyCode::Left | KeyCode::Char('h') => ActionKind::FocusLeft,
        KeyCode::Right | KeyCode::Char('l') => ActionKind::FocusRight,
        KeyCode::Up | KeyCode::Char('k') => ActionKind::FocusUp,
        KeyCode::Down | KeyCode::Char('j') => ActionKind::FocusDown,
        KeyCode::Char('z') => ActionKind::ToggleZoom,
        KeyCode::Char('x') => ActionKind::KillPane,
        KeyCode::Tab => ActionKind::FocusNext,
        KeyCode::Char('n') => ActionKind::NextWindow,
        KeyCode::Char('p') => ActionKind::PrevWindow,
        _ => return None,
    };
    Some((kind, ActionArgs::default()))
}

/// The last numbered frame the client wrote to its terminal, shared between
/// the render branch and the input thread. Frames are numbered from 1.
#[derive(Clone, Default)]
struct WrittenFrame(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl WrittenFrame {
    fn wrote(&self, frame: u64) {
        self.0.store(frame, std::sync::atomic::Ordering::Release);
    }

    fn current(&self) -> Option<u64> {
        Some(self.0.load(std::sync::atomic::Ordering::Acquire)).filter(|&f| f != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;

    fn pty_reader(master: OwnedFd) -> AsyncFd<OwnedFd> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).expect("nonblocking test reader");
        // SAFETY: AsyncFd owns the master until the test ends.
        unsafe { AsyncFd::register_with_interest(master, tokio::io::Interest::READABLE) }
            .expect("register test reader")
    }

    async fn read_pty(master: &AsyncFd<OwnedFd>, buffer: &mut [u8]) -> usize {
        loop {
            let mut ready = master.readable().await.expect("test PTY readable");
            if let Ok(result) = ready.try_io(|fd| Ok(nix::unistd::read(fd.get_ref(), buffer)?)) {
                let count = result.expect("read test PTY");
                assert_ne!(count, 0);
                return count;
            }
        }
    }

    /// Fills the terminal until only a read of `master` can make room in it,
    /// and returns how much it took.
    fn fill(tty: &std::fs::File, master: &AsyncFd<OwnedFd>) -> usize {
        use std::os::fd::AsRawFd;
        // Linux moves output on to the reader's queue in the background, which
        // makes room again until that queue is full, at N_TTY_BUF_SIZE - 1.
        let reader_is_full = || {
            let mut queued: nix::libc::c_int = 0;
            // SAFETY: FIONREAD writes one int through the provided pointer.
            let read =
                unsafe { nix::libc::ioctl(master.as_raw_fd(), nix::libc::FIONREAD, &mut queued) };
            assert_eq!(read, 0, "{}", io::Error::last_os_error());
            queued == 4095
        };
        let mut filled = 0;
        shux_testkit::wait_until("the terminal to be full", || {
            let last = cfg!(not(target_os = "linux")) || reader_is_full();
            while let Ok(count) = nix::unistd::write(tty, &[b'.'; 256]) {
                filled += count;
            }
            last
        });
        filled
    }

    #[tokio::test]
    async fn a_resize_replaces_a_paint_without_ending_sync() {
        let pair = nix::pty::openpty(None, None).expect("test PTY");
        let mut output = ScreenOutput::open_tty(&pair.slave).expect("nonblocking terminal output");
        let master = pty_reader(pair.master);
        let written = WrittenFrame::default();
        let mut old = Bytes::from_static(b"\x1b[?2026hold");
        assert!(
            output
                .write_frame(&mut old, |_| Ok(true))
                .await
                .expect("start update")
        );
        let mut old = [0; 1024];
        let count = read_pty(&master, &mut old).await;
        assert_eq!(&old[..count], b"\x1b[?2026hold");
        let mut pending = Some(ScreenWrite {
            end: Some(Bytes::from_static(SYNC_END)),
            frame: Some(1),
            open: true,
            ..Default::default()
        });
        let result = flush_screen(&mut output, &mut pending, &written, || Ok(false))
            .await
            .expect("write resized frame body");
        assert_eq!(result, ScreenWriteResult::Held, "presented the stale frame");
        assert_eq!(written.current(), None);

        pending = Some(ScreenWrite {
            body: Bytes::from_static(b"new"),
            end: Some(Bytes::from_static(SYNC_END)),
            frame: Some(2),
            open: true,
            ..Default::default()
        });
        let collect = async {
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            while !bytes.ends_with(SYNC_END) {
                let count = read_pty(&master, &mut buffer).await;
                bytes.extend_from_slice(&buffer[..count]);
            }
            bytes
        };
        let (result, bytes) = tokio::join!(
            flush_screen(&mut output, &mut pending, &written, || Ok(true)),
            collect
        );
        assert_eq!(
            result.expect("finish the replacement frame"),
            ScreenWriteResult::Written
        );
        assert_eq!(written.current(), Some(2));
        assert_eq!(bytes, b"new\x1b[?2026l");
    }

    #[tokio::test]
    async fn a_queued_frame_cannot_start_at_the_previous_size() {
        let pair = nix::pty::openpty(None, None).expect("test PTY");
        let mut output = ScreenOutput::open_tty(&pair.slave).expect("nonblocking terminal output");
        let mut queued = Bytes::from_static(b"\x1b[?2026h\x1b[2;9Hstale\x1b[?2026l");
        let size_matches = |_| Ok(false);
        let written = output
            .write_frame(&mut queued, size_matches)
            .await
            .expect("check queued frame against the new size");
        assert!(!written, "the stale diff started writing after resize");
        assert!(queued.ends_with(b"stale\x1b[?2026l"));
    }

    #[tokio::test]
    async fn a_resize_stops_the_unwritten_tail_of_a_partial_paint() {
        use std::cell::Cell;

        let pair = nix::pty::openpty(None, None).expect("test PTY");
        let mut output = ScreenOutput::open_tty(&pair.slave).expect("nonblocking terminal output");
        let master = pty_reader(pair.master);
        let mut queued = Bytes::from(vec![b'X'; 128 * 1024]);
        let resized = Cell::new(false);
        let written = {
            let mut write = std::pin::pin!(output.write_frame(&mut queued, |_| Ok(!resized.get())));
            let mut buffer = [0; 4096];
            loop {
                tokio::select! {
                    result = &mut write => break result.expect("write test frame"),
                    _ = read_pty(&master, &mut buffer) => resized.set(true),
                }
            }
        };
        assert!(resized.get(), "the first packet never arrived");
        assert!(!written, "the stale paint continued after resize");
        assert!((1..128 * 1024).contains(&queued.len()));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_bell_is_not_done_until_the_terminal_took_it() {
        let pair = nix::pty::openpty(None, None).expect("test PTY");
        let mut output = ScreenOutput::open_tty(&pair.slave).expect("nonblocking terminal output");
        let master = pty_reader(pair.master);
        let written = WrittenFrame::default();
        let mut pending = Some(ScreenWrite::bell(false));
        let mut reads = Vec::new();
        let mut buffer = [0; 1024];
        let mut flush = std::pin::pin!(flush_screen(&mut output, &mut pending, &written, || Ok(
            true
        )));
        let result = loop {
            tokio::select! {
                biased;
                result = &mut flush => break result.expect("flush the bell"),
                count = read_pty(&master, &mut buffer) => reads.push(buffer[..count].to_vec()),
            }
        };
        assert_eq!(result, ScreenWriteResult::Written);
        assert_eq!(
            reads,
            [b"\x1b[?2026h\x07"],
            "the bell was done before the terminal read it"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_resize_during_the_terminal_drain_keeps_the_update_open() {
        use std::cell::Cell;

        let pair = nix::pty::openpty(None, None).expect("test PTY");
        let mut output = ScreenOutput::open_tty(&pair.slave).expect("nonblocking terminal output");
        let master = pty_reader(pair.master);
        let written = WrittenFrame::default();
        // A large frame, and a small one that is the first at its size.
        for (body, settled) in [(TOO_BIG, true), (FITS, false)] {
            let resized = Cell::new(false);
            let mut seen = Vec::new();
            let mut pending = Some(framed(body, settled));
            let result = {
                let mut flush =
                    std::pin::pin!(flush_screen(&mut output, &mut pending, &written, || Ok(
                        !resized.get()
                    )));
                let mut buffer = [0; 1024];
                loop {
                    tokio::select! {
                        result = &mut flush => break result.expect("flush test update"),
                        count = read_pty(&master, &mut buffer) => {
                            seen.extend_from_slice(&buffer[..count]);
                            if seen.ends_with(body) {
                                resized.set(true);
                            }
                        }
                    }
                }
            };
            assert!(
                resized.get(),
                "the closing delimiter was queued with the old body"
            );
            assert!(matches!(
                result,
                ScreenWriteResult::Interrupted | ScreenWriteResult::Held
            ));
            assert_eq!(seen, [SYNC_BEGIN, body].concat());
            assert_eq!(written.current(), None);
        }

        // A small frame ends its own update, so nothing stays open. Nothing
        // reads it yet, so a flush that waits for the terminal never returns.
        let mut pending = Some(framed(FITS, true));
        let result = flush_screen(&mut output, &mut pending, &written, || Ok(true))
            .await
            .expect("flush small update");
        assert_eq!(result, ScreenWriteResult::Written);
        let mut seen = Vec::new();
        let mut buffer = [0; 4096];
        while seen.len() < WHOLE_FRAME {
            let count = read_pty(&master, &mut buffer).await;
            seen.extend_from_slice(&buffer[..count]);
        }
        assert_eq!(seen, [SYNC_BEGIN, FITS, SYNC_END].concat());
        assert_eq!(written.current(), Some(1));
    }

    fn framed(body: &[u8], settled: bool) -> ScreenWrite {
        let bytes = Bytes::from([SYNC_BEGIN, body, SYNC_END].concat());
        ScreenWrite::sized(bytes, Some(1), (0, (80, 24)), true, false, settled)
    }

    /// The most body a whole frame can carry, and one byte more.
    #[cfg(target_os = "macos")]
    const FITS: &[u8] = &[b'F'; WHOLE_FRAME - SYNC_BEGIN.len() - SYNC_END.len()];
    #[cfg(target_os = "macos")]
    const TOO_BIG: &[u8] = &[b'B'; FITS.len() + 1];

    /// A key or a resize drops the flush between any two bytes. The next one
    /// finishes a frame the terminal has begun, even at a new size.
    #[tokio::test]
    async fn a_small_frame_stopped_anywhere_is_finished_once() {
        let whole = [SYNC_BEGIN, b"\x1b[2;9Hkey", SYNC_END].concat();
        for sent in 1..whole.len() {
            let pair = nix::pty::openpty(None, None).expect("test PTY");
            let mut output = ScreenOutput::open_tty(&pair.slave).expect("terminal output");
            let master = pty_reader(pair.master);
            let written = WrittenFrame::default();
            let mut write = framed(b"\x1b[2;9Hkey", true);
            assert_eq!(write.body, whole);
            write.body.advance(sent);
            let mut pending = Some(write);
            let result = flush_screen(&mut output, &mut pending, &written, || Ok(false))
                .await
                .expect("finish the frame");
            assert_eq!(result, ScreenWriteResult::Written, "stopped after {sent}");
            assert_eq!(written.current(), Some(1));
            assert!(pending.is_none());
            let mut seen = [0; 1024];
            let count = read_pty(&master, &mut seen).await;
            assert_eq!(&seen[..count], &whole[sent..], "stopped after {sent}");
        }
    }

    #[tokio::test]
    async fn a_small_frame_cancelled_at_a_full_terminal_is_sent_whole_or_not_at_all() {
        for resized in [false, true] {
            let pair = nix::pty::openpty(None, None).expect("test PTY");
            let mut output = ScreenOutput::open_tty(&pair.slave).expect("terminal output");
            let master = pty_reader(pair.master);
            let ScreenOutput::Tty(tty) = &output else {
                panic!("a terminal")
            };
            let filler = fill(tty.get_ref(), &master);
            let written = WrittenFrame::default();
            let mut pending = Some(framed(b"key", true));
            {
                let mut flush =
                    std::pin::pin!(flush_screen(&mut output, &mut pending, &written, || Ok(
                        true
                    )));
                tokio::select! {
                    biased;
                    _ = &mut flush => panic!("a full terminal took the frame"),
                    () = tokio::task::yield_now() => {}
                }
            }
            let mut seen = Vec::new();
            let mut buffer = [0; 4096];
            while seen.len() < filler {
                let count = read_pty(&master, &mut buffer).await;
                seen.extend_from_slice(&buffer[..count]);
            }
            let flush = async {
                let result =
                    flush_screen(&mut output, &mut pending, &written, || Ok(!resized)).await;
                let mut last = Bytes::from_static(b"~");
                output.write_frame(&mut last, |_| Ok(true)).await?;
                result
            };
            let read = async {
                while !seen.ends_with(b"~") {
                    let count = read_pty(&master, &mut buffer).await;
                    seen.extend_from_slice(&buffer[..count]);
                }
            };
            let (result, ()) = tokio::join!(flush, read);
            let (outcome, frame): (_, &[u8]) = if resized {
                (ScreenWriteResult::Dropped, b"~")
            } else {
                (ScreenWriteResult::Written, b"\x1b[?2026hkey\x1b[?2026l~")
            };
            assert_eq!(result.expect("flush again"), outcome);
            assert_eq!(written.current(), (!resized).then_some(1));
            assert_eq!(&seen[filler..], frame);
        }
    }

    #[test]
    fn an_empty_no_color_asks_for_colour() {
        use std::ffi::OsStr;
        assert!(no_color_asked(Some(OsStr::new("1"))));
        assert!(!no_color_asked(Some(OsStr::new(""))), "empty NO_COLOR");
        assert!(!no_color_asked(None));
    }

    #[test]
    fn only_an_iterm2_attach_omits_the_right_border() {
        assert!(terminal_reflows_alternate_screen(
            Some("iTerm.app"),
            None,
            false
        ));
        assert!(terminal_reflows_alternate_screen(
            None,
            Some("iTerm2"),
            false
        ));
        assert!(!terminal_reflows_alternate_screen(
            Some("iTerm.app"),
            Some("iTerm2"),
            true
        ));
        assert!(!terminal_reflows_alternate_screen(None, None, false));
        for program in ["ghostty", "rex", "tmux", "shux"] {
            assert!(!terminal_reflows_alternate_screen(
                Some(program),
                Some("iTerm2"),
                false
            ));
        }
    }
    #[test]
    fn plain_unconfirmed_by_the_daemon_refuses_to_attach() {
        let v = ATTACH_PROTOCOL_VERSION;
        let asked = |plain| ClientConfig {
            plain,
            ..ClientConfig::default()
        };
        assert!(unmet_mode(&asked(true), v, false, false).is_some());
        assert!(unmet_mode(&asked(true), v, true, false).is_none());
        assert!(unmet_mode(&asked(false), v, false, false).is_none());
    }

    #[test]
    fn read_only_or_protocol_unconfirmed_refuses_to_attach() {
        let v = ATTACH_PROTOCOL_VERSION;
        let asked = |plain, read_only| ClientConfig {
            plain,
            read_only,
            ..ClientConfig::default()
        };
        assert!(unmet_mode(&asked(false, true), v, false, true).is_none());
        let absent =
            unmet_mode(&asked(false, true), v, false, false).expect("read-only unconfirmed");
        assert!(absent.contains("--read-only"), "{absent}");
        assert!(
            unmet_mode(&asked(false, false), v, false, true).is_some(),
            "read-only unasked"
        );
        // An old daemon's reply has neither mode and an older protocol.
        let old: AttachReady = serde_json::from_str(
            r#"{"kind":"ok","session_id":"s","session_name":"n","active_window_id":"w","active_pane_id":"p","protocol":1}"#,
        )
        .unwrap();
        let AttachReady::Ok {
            protocol,
            plain,
            read_only,
            ..
        } = old
        else {
            panic!("ok reply");
        };
        let why = unmet_mode(&asked(false, true), protocol, plain, read_only).expect("old daemon");
        assert!(why.contains("protocol 1"), "{why}");
        assert!(unmet_mode(&asked(true, false), v, plain, read_only).is_some());
    }

    #[test]
    fn test_prefix_actions() {
        for (code, expected) in [
            (KeyCode::Char('|'), ActionKind::SplitVertical),
            (KeyCode::Char('v'), ActionKind::SplitVertical),
            (KeyCode::Char('-'), ActionKind::SplitHorizontal),
            (KeyCode::Char('s'), ActionKind::SplitHorizontal),
            (KeyCode::Char(' '), ActionKind::SplitSmart),
            (KeyCode::Char('z'), ActionKind::ToggleZoom),
            (KeyCode::Char('h'), ActionKind::FocusLeft),
            (KeyCode::Char('j'), ActionKind::FocusDown),
            (KeyCode::Char('k'), ActionKind::FocusUp),
            (KeyCode::Char('l'), ActionKind::FocusRight),
            (KeyCode::Char('o'), ActionKind::FocusNext),
            (KeyCode::Char('c'), ActionKind::NewWindow),
            (KeyCode::Char('n'), ActionKind::NextWindow),
            (KeyCode::Char('p'), ActionKind::PrevWindow),
            (KeyCode::Char('r'), ActionKind::Redraw),
            (KeyCode::Char('x'), ActionKind::KillPane),
            (KeyCode::Left, ActionKind::ResizeLeft),
            (KeyCode::Right, ActionKind::ResizeRight),
            (KeyCode::Up, ActionKind::ResizeUp),
            (KeyCode::Down, ActionKind::ResizeDown),
            (KeyCode::Char('['), ActionKind::EnterCopyMode),
        ] {
            let action = key_to_prefix_action(KeyEvent::new(code, KeyModifiers::NONE));
            assert_eq!(action, Some(expected), "{code:?}");
        }
    }

    #[test]
    fn test_bare_alt_actions() {
        let action = key_to_bare_action(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(
            action,
            Some((ActionKind::SplitSmart, ActionArgs::default()))
        );
        let action = key_to_bare_action(KeyEvent::new(KeyCode::Tab, KeyModifiers::ALT));
        assert_eq!(action, Some((ActionKind::FocusNext, ActionArgs::default())));
    }

    #[test]
    fn test_bare_without_alt_returns_none() {
        let action = key_to_bare_action(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        assert_eq!(action, None);
    }

    // ── Codex P2 followup from PR #8 — bare Alt+h/j/k/l + Alt+n/p + Alt+1..9 ──
    //
    // Closes the gap that demoted task 018 to Partial. tmux + zellij
    // both ship these by default; without them shux feels broken to
    // anyone with muscle memory who expects Alt+1 to switch to window 1.

    #[test]
    fn test_bare_alt_hjkl_directional_focus() {
        for (code, expected) in [
            (KeyCode::Char('h'), ActionKind::FocusLeft),
            (KeyCode::Left, ActionKind::FocusLeft),
            (KeyCode::Char('j'), ActionKind::FocusDown),
            (KeyCode::Down, ActionKind::FocusDown),
            (KeyCode::Char('k'), ActionKind::FocusUp),
            (KeyCode::Up, ActionKind::FocusUp),
            (KeyCode::Char('l'), ActionKind::FocusRight),
            (KeyCode::Right, ActionKind::FocusRight),
        ] {
            let action = key_to_bare_action(KeyEvent::new(code, KeyModifiers::ALT));
            assert_eq!(action, Some((expected, ActionArgs::default())), "{code:?}",);
        }
    }

    #[test]
    fn test_bare_alt_split_zoom_kill_and_unbound_paths() {
        for (code, expected) in [
            (KeyCode::Char('|'), ActionKind::SplitVertical),
            (KeyCode::Char('\\'), ActionKind::SplitVertical),
            (KeyCode::Char('-'), ActionKind::SplitHorizontal),
            (KeyCode::Char('z'), ActionKind::ToggleZoom),
            (KeyCode::Char('x'), ActionKind::KillPane),
        ] {
            let action = key_to_bare_action(KeyEvent::new(code, KeyModifiers::ALT));
            assert_eq!(action, Some((expected, ActionArgs::default())), "{code:?}");
        }

        let action = key_to_bare_action(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        assert_eq!(action, None);
    }

    #[test]
    fn test_bare_alt_n_p_cycle_windows() {
        let action = key_to_bare_action(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT));
        assert_eq!(
            action,
            Some((ActionKind::NextWindow, ActionArgs::default()))
        );
        let action = key_to_bare_action(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT));
        assert_eq!(
            action,
            Some((ActionKind::PrevWindow, ActionArgs::default()))
        );
    }

    #[test]
    fn test_bare_alt_digits_switch_to_window_n() {
        for d in 1..=9u8 {
            let ch = char::from_digit(d as u32, 10).unwrap();
            let action = key_to_bare_action(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT));
            let (kind, args) = action.expect("Alt+digit must map");
            assert_eq!(kind, ActionKind::SwitchToWindow, "Alt+{ch}");
            assert_eq!(args.window_index, Some(d as u16), "Alt+{ch} → window_index",);
        }
    }

    #[test]
    fn test_bare_alt_zero_unbound() {
        // 0 is intentionally not a switch shortcut (would conflict with
        // tmux's Alt+0 meaning the 10th window, which we don't have).
        let action = key_to_bare_action(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::ALT));
        assert_eq!(action, None);
    }

    #[test]
    fn test_unknown_prefix_key_returns_none() {
        // Pick a character that is genuinely unbound today. `?` used to
        // be unbound but is now ToggleHelp (task 033 / PR 4).
        let action = key_to_prefix_action(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE));
        assert_eq!(action, None);
    }

    #[test]
    fn test_question_mark_maps_to_toggle_help() {
        let action = key_to_prefix_action(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert_eq!(action, Some(ActionKind::ToggleHelp));
        // Same with explicit Shift modifier (some terminals send it).
        let action = key_to_prefix_action(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT));
        assert_eq!(action, Some(ActionKind::ToggleHelp));
    }

    #[test]
    fn test_modified_prefix_keys_do_not_trigger_actions() {
        let action = key_to_prefix_action(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(action, None);
    }

    #[test]
    fn mouse_button_mapping_matches_protocol_values() {
        assert_eq!(ct_button(CtMouseButton::Left), MouseButton::Left);
        assert_eq!(ct_button(CtMouseButton::Right), MouseButton::Right);
        assert_eq!(ct_button(CtMouseButton::Middle), MouseButton::Middle);
    }

    #[tokio::test]
    async fn send_binding_target_serializes_action_and_detach_frames() {
        let (mut tx, mut rx) = futures::channel::mpsc::channel::<Bytes>(4);
        send_binding_target(
            &mut tx,
            &BindingTarget::Action(
                ActionKind::SwitchToWindow,
                ActionArgs {
                    window_index: Some(3),
                    ..Default::default()
                },
            ),
            Some(9),
        )
        .await
        .expect("send action");
        let copy = BindingTarget::Action(ActionKind::EnterCopyMode, ActionArgs::default());
        send_binding_target(&mut tx, &copy, Some(9))
            .await
            .expect("send copy mode");
        send_binding_target(&mut tx, &BindingTarget::Detach, Some(9))
            .await
            .expect("send detach");
        drop(tx);

        let action = rx.next().await.expect("action frame");
        let parsed: AttachClientFrame = serde_json::from_slice(&action).expect("action json");
        match parsed {
            AttachClientFrame::Action { kind, args } => {
                assert_eq!(kind, ActionKind::SwitchToWindow);
                assert_eq!(args.window_index, Some(3));
                assert_eq!(args.frame, None, "only copy mode is stamped");
            }
            other => panic!("expected action frame, got {other:?}"),
        }
        let copy = rx.next().await.expect("copy mode frame");
        match serde_json::from_slice(&copy).expect("copy mode json") {
            AttachClientFrame::Action { kind, args } => {
                assert_eq!(kind, ActionKind::EnterCopyMode);
                assert_eq!(
                    args.frame,
                    Some(9),
                    "copy mode not stamped with the shown frame"
                );
            }
            other => panic!("expected action frame, got {other:?}"),
        }

        let detach = rx.next().await.expect("detach frame");
        let parsed: AttachClientFrame = serde_json::from_slice(&detach).expect("detach json");
        assert!(matches!(parsed, AttachClientFrame::Detach));
    }

    /// These mutate the process environment, so they hold a lock: `cargo test`
    /// shares one process across test threads, and only `cargo nextest` gives
    /// each test its own.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const ENV_VARS: &[&str] = &["TMUX", "STY", "ZELLIJ", "SHUX_GRAPHICS"];

    /// Restores on `Drop`, so a failing assertion cannot unwind past the
    /// restore and leave every later test in this process reading a polluted
    /// environment -- one real failure buried under a cascade of fake ones.
    struct IsolatedEnv {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _held: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for IsolatedEnv {
        fn drop(&mut self) {
            for (k, v) in self.saved.drain(..) {
                match v {
                    Some(v) => unsafe { std::env::set_var(k, v) },
                    None => unsafe { std::env::remove_var(k) },
                }
            }
        }
    }

    fn isolated_env() -> IsolatedEnv {
        let held = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved: Vec<_> = ENV_VARS.iter().map(|k| (*k, std::env::var_os(k))).collect();
        for k in ENV_VARS {
            unsafe { std::env::remove_var(k) };
        }
        IsolatedEnv { saved, _held: held }
    }

    #[test]
    fn a_bare_terminal_may_be_drawn_on() {
        let _env = isolated_env();
        assert!(super::terminal_can_draw_images());
    }

    #[test]
    fn an_outer_multiplexer_is_never_drawn_on() {
        // tmux 3.4 adopts APC content as a pane title, so anything shux emits
        // lands there instead of on the screen -- measured, once per frame.
        for var in ["TMUX", "STY", "ZELLIJ"] {
            let _env = isolated_env();
            unsafe { std::env::set_var(var, "/tmp/whatever,123,0") };
            assert!(
                !super::terminal_can_draw_images(),
                "{var} was set, and shux would still have emitted"
            );
        }
    }

    #[test]
    fn an_empty_value_does_not_count_as_a_multiplexer() {
        let _env = isolated_env();
        unsafe { std::env::set_var("TMUX", "") };
        assert!(super::terminal_can_draw_images());
    }

    #[test]
    fn an_unrecognised_override_leaves_the_decision_automatic() {
        let _env = isolated_env();
        unsafe { std::env::set_var("SHUX_GRAPHICS", "maybe") };
        assert!(super::terminal_can_draw_images());
        unsafe { std::env::set_var("TMUX", "/tmp/x,1,0") };
        assert!(
            !super::terminal_can_draw_images(),
            "a junk value did not fall through to the automatic check"
        );
    }

    /// The hatch fails OPEN, so an ordinary spelling that misses turns a
    /// documented limitation with a working remedy back into silent
    /// corruption. `is_ci` shipped this exact defect once already.
    #[test]
    fn the_override_is_case_insensitive_and_trimmed() {
        for on in ["on", "ON", "On", "TRUE", "True", " yes ", "1"] {
            let _env = isolated_env();
            unsafe { std::env::set_var("TMUX", "/tmp/x,1,0") };
            unsafe { std::env::set_var("SHUX_GRAPHICS", on) };
            assert!(
                super::terminal_can_draw_images(),
                "{on:?} did not force images on"
            );
        }
        for off in ["off", "OFF", "Off", " off ", "FALSE", "False", "No", "0"] {
            let _env = isolated_env();
            unsafe { std::env::set_var("SHUX_GRAPHICS", off) };
            assert!(
                !super::terminal_can_draw_images(),
                "{off:?} did not force images off"
            );
        }
    }

    const LEADER: &str = "\0";
    /// The same keys as a terminal types them for a pane that asked for the
    /// kitty protocol's event types.
    const LEADER_HELD: &str = "\x1b[32;5:2u";
    const LEADER_UP: &str = "\x1b[32;5:3u";

    fn tap(router: &mut KeyRouter, typed: &str, at: std::time::Instant) -> KeyOutcome {
        let key = crate::keyboard::decode(typed.as_bytes());
        router.handle_key(typed.into(), key, at)
    }

    fn typed(raw: &str) -> KeyEffect {
        KeyEffect::Input(raw.into())
    }

    fn synthetic_origin() -> std::time::Instant {
        // why: an origin handed to KeyRouter, which reads no clock; later instants are synthetic offsets
        // ast-grep-ignore: test-wall-clock-unit
        std::time::Instant::now()
    }

    fn ms(n: u64) -> Duration {
        // timeout-allow: synthetic test offset; KeyRouter reads no clock
        Duration::from_millis(n)
    }

    #[test]
    fn router_prefix_esc_and_unbound_keys_swallow_zero_bytes() {
        let keys = shux_core::config::KeysConfig::default();
        let overrides = std::collections::HashMap::from([("prefix x".into(), "none".into())]);
        let reg = KeybindingRegistry::from_config(&keys, &overrides).unwrap();
        let mut r = KeyRouter::new(reg, Some(ms(2000)), true, false);
        let t0 = synthetic_origin();

        // Arm with Ctrl+Space
        let out = tap(&mut r, LEADER, t0);
        assert!(out.armed_first_tap);
        assert_eq!(out.effect, KeyEffect::Swallow);
        assert!(matches!(
            out.key_mode,
            Some((KeyModeState::Armed, Some(_), Some(_)))
        ));

        // Esc cancels without sending 0x1b to the pane.
        let out = tap(&mut r, "\x1b", t0);
        assert_eq!(out.effect, KeyEffect::Swallow);
        assert_eq!(out.key_mode, Some((KeyModeState::Normal, None, None)));

        // Unbound / tombstoned ("prefix x" = "none") also swallows instead of typing 'x'.
        tap(&mut r, LEADER, t0);
        let out = tap(&mut r, "x", t0);
        assert_eq!(out.effect, KeyEffect::Swallow);
        assert_eq!(out.key_mode, Some((KeyModeState::Normal, None, None)));
    }

    #[test]
    fn router_timestamp_before_deadline_still_resolves_as_leader_key() {
        let reg = KeybindingRegistry::new("ctrl-space").unwrap();
        let mut r = KeyRouter::new(reg, Some(ms(500)), true, false);
        let t0 = synthetic_origin();

        tap(&mut r, LEADER, t0);
        // Key stamped at t0 + 499ms resolves as leader even if handled later.
        let out = tap(&mut r, "z", t0 + ms(499));
        assert_eq!(
            out.effect,
            KeyEffect::Binding(BindingTarget::Action(
                ActionKind::ToggleZoom,
                ActionArgs::default()
            ))
        );

        // Key stamped at/after t0 + 500ms expires first and forwards normally.
        tap(&mut r, LEADER, t0);
        let out = tap(&mut r, "z", t0 + ms(500));
        assert_eq!(out.effect, KeyEffect::Input(b"z".to_vec()));
        assert_eq!(out.key_mode, Some((KeyModeState::Normal, None, None)));
    }

    /// The numbers have gaps, as on a VT220, whose keyboard had them.
    #[test]
    fn a_binding_on_a_high_function_key_fires() {
        for (n, number) in (13..=24).zip([25, 26, 28, 29, 31, 32, 33, 34, 42, 43, 44, 45]) {
            let keys = shux_core::config::KeysConfig::default();
            let overrides = std::collections::HashMap::from([(format!("f{n}"), "detach".into())]);
            let reg = KeybindingRegistry::from_config(&keys, &overrides).unwrap();
            let mut r = KeyRouter::new(reg, None, true, false);
            let out = tap(&mut r, &format!("\x1b[{number}~"), synthetic_origin());
            assert!(
                matches!(out.effect, KeyEffect::Binding(_)),
                "f{n}: {:?}",
                out.effect
            );
        }
    }

    #[test]
    fn router_repeat_leader_ignored_and_double_tap_sends_literal() {
        let keys = shux_core::config::KeysConfig {
            prefix: "ctrl-space".into(),
            prefix2: Some("ctrl-b".into()),
            ..Default::default()
        };
        let reg = KeybindingRegistry::from_config(&keys, &Default::default()).unwrap();
        let mut r = KeyRouter::new(reg, Some(ms(2000)), true, false);
        let t0 = synthetic_origin();

        tap(&mut r, LEADER, t0);
        let out = tap(&mut r, LEADER_HELD, t0);
        assert_eq!(out.effect, KeyEffect::Swallow);
        assert!(r.armed_deadline().is_some(), "repeat must not disarm");

        // Holding leader past the timeout still swallows Repeat (never leaks NUL).
        let after_timeout = t0 + ms(3000);
        let out = tap(&mut r, LEADER_HELD, after_timeout);
        assert_eq!(out.effect, KeyEffect::Swallow);
        assert_eq!(out.key_mode, Some((KeyModeState::Normal, None, None)));
        let out = tap(&mut r, LEADER_HELD, after_timeout + ms(50));
        assert_eq!(out.effect, KeyEffect::Swallow);
        assert_eq!(out.key_mode, None);

        // Fresh press arms again; second fresh press sends literal NUL.
        tap(&mut r, LEADER, after_timeout + ms(100));
        let out = tap(&mut r, LEADER, after_timeout + ms(120));
        assert_eq!(out.effect, KeyEffect::Input(vec![0]));

        // prefix2 double-tap sends literal Ctrl+B (0x02).
        let armed = tap(&mut r, "\x02", t0);
        assert_eq!(
            armed.key_mode.as_ref().and_then(|(_, k, _)| k.as_deref()),
            Some("ctrl-b")
        );
        let out = tap(&mut r, "\x02", t0);
        assert_eq!(out.effect, KeyEffect::Input(vec![2]));
    }

    /// Neovim asks for releases, so they reach the router; tapping the leader
    /// twice and typing `x` once closed the pane.
    #[test]
    fn router_never_acts_on_a_key_let_go() {
        let keys = shux_core::config::KeysConfig {
            preset: shux_core::config::KeyPreset::Alt,
            ..Default::default()
        };
        let reg = KeybindingRegistry::from_config(&keys, &Default::default()).unwrap();
        let mut r = KeyRouter::new(reg, Some(ms(2000)), true, false);
        let t0 = synthetic_origin();
        let swallowed = |out: KeyOutcome| {
            assert_eq!((out.effect, out.key_mode), (KeyEffect::Swallow, None));
        };

        tap(&mut r, LEADER, t0);
        swallowed(tap(&mut r, LEADER_UP, t0));
        assert!(r.armed_deadline().is_some(), "the release disarmed it");
        // The second tap is the pane's, held and let go included.
        assert_eq!(tap(&mut r, LEADER, t0).effect, typed(LEADER));
        for raw in [LEADER_HELD, LEADER_UP] {
            let out = tap(&mut r, raw, t0);
            assert_eq!((out.effect, out.key_mode), (typed(raw), None));
        }
        assert_eq!(tap(&mut r, "x", t0).effect, typed("x"));

        // A key after the leader stays shux's until it is let go, bound or not.
        for key in ["q", "z"] {
            tap(&mut r, LEADER, t0);
            assert_ne!(tap(&mut r, key, t0).effect, typed(key));
            let code = u32::from(key.as_bytes()[0]);
            for event in [2, 3] {
                swallowed(tap(&mut r, &format!("\x1b[{code};1:{event}u"), t0));
            }
        }

        // A held shortcut acts again; its release does nothing.
        for raw in ["\x1b[110;3u", "\x1b[110;3:2u"] {
            let out = tap(&mut r, raw, t0);
            assert!(matches!(out.effect, KeyEffect::Binding(_)), "{raw:?}");
        }
        let up = "\x1b[110;3:3u";
        swallowed(tap(&mut r, up, t0));
        // Let go here, though pressed where shux did not see it.
        assert_eq!(tap(&mut r, up, t0).effect, typed(up));
    }

    #[test]
    fn router_locked_passes_everything_but_the_unlock_key() {
        let overrides = std::collections::HashMap::from([("alt-g".into(), "lock".into())]);
        let reg = KeybindingRegistry::with_overrides("ctrl-space", &overrides).unwrap();
        let mut r = KeyRouter::new(reg, Some(ms(2000)), true, false);
        let t0 = synthetic_origin();
        let lock = "\x1b[103;3u";
        tap(&mut r, lock, t0);
        for raw in ["\x1b[103;3:2u", "\x1b[103;3:3u"] {
            assert_eq!(tap(&mut r, raw, t0).effect, KeyEffect::Swallow, "{raw:?}");
        }
        for raw in [LEADER, LEADER_HELD, LEADER_UP, "\x1b[24;1:3~", "\x1b[13;2u"] {
            assert_eq!(tap(&mut r, raw, t0).effect, typed(raw));
            assert!(r.is_locked(), "{raw:?}");
        }
        // The key that locks unlocks too, once however long it is held.
        tap(&mut r, lock, t0);
        tap(&mut r, "\x1b[103;3:2u", t0);
        assert!(!r.is_locked());
    }

    #[test]
    fn router_knows_the_leader_is_down_until_it_is_let_go() {
        let reg = KeybindingRegistry::new("ctrl-space").unwrap();
        let mut r = KeyRouter::new(reg, Some(ms(2000)), true, false);
        let t0 = synthetic_origin();
        for (raw, down) in [
            ("k", false),
            (LEADER, true),
            // Of the key before it.
            ("\x1b[107;1:3u", true),
            (LEADER_HELD, true),
            // Ctrl went up first.
            ("\x1b[32;1:3u", false),
            (LEADER, true),
            // Not every terminal tells of a release.
            ("z", false),
        ] {
            tap(&mut r, raw, t0);
            assert_eq!(r.leader_down.is_some(), down, "{raw:?}");
        }
    }

    #[test]
    fn router_leaves_a_sequence_it_does_not_know_to_the_pane() {
        let reg = KeybindingRegistry::new("ctrl-space").unwrap();
        let mut r = KeyRouter::new(reg, Some(ms(2000)), true, false);
        let t0 = synthetic_origin();
        tap(&mut r, LEADER, t0);
        // Shift by itself, on the way to `|`.
        let shift = "\x1b[57441;2u";
        assert_eq!(tap(&mut r, shift, t0).effect, typed(shift));
        assert!(r.armed_deadline().is_some());
    }

    #[test]
    fn router_lock_mode_passes_leader_and_requires_daemon_capability() {
        let keys = shux_core::config::KeysConfig {
            preset: shux_core::config::KeyPreset::Alt,
            ..Default::default()
        };
        let reg = KeybindingRegistry::from_config(&keys, &Default::default()).unwrap();
        let t0 = synthetic_origin();

        // Daemon without key_mode capability cannot lock (never trap invisibly).
        let mut old = KeyRouter::new(reg.clone(), Some(ms(2000)), false, false);
        tap(&mut old, LEADER, t0);
        let out = tap(&mut old, "g", t0);
        assert!(!old.is_locked());
        assert_eq!(out.key_mode, None);

        // Capable daemon locks on Prefix g, passes Ctrl+Space & Alt+x through, unlocks on F12.
        let mut r = KeyRouter::new(reg, Some(ms(2000)), true, false);
        tap(&mut r, LEADER, t0);
        let out = tap(&mut r, "g", t0);
        assert!(r.is_locked());
        assert_eq!(
            out.key_mode,
            Some((KeyModeState::Locked, Some("f12".into()), None))
        );

        let out = tap(&mut r, LEADER, t0);
        assert_eq!(out.effect, KeyEffect::Input(vec![0]));
        let out = tap(&mut r, "\x1bx", t0);
        assert_eq!(out.effect, KeyEffect::Input(b"\x1bx".to_vec()));

        let out = tap(&mut r, "\x1b[24~", t0);
        assert!(!r.is_locked());
        assert_eq!(out.effect, KeyEffect::Swallow);
        assert_eq!(out.key_mode, Some((KeyModeState::Normal, None, None)));
    }
}
