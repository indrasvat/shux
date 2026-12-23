//! Attach-session protocol shared by daemon and client.
//!
//! After the JSON-RPC handshake (`AttachHello` → `AttachReady`/`AttachError`),
//! the connection enters a streaming mode where both sides exchange
//! length-prefixed JSON frames using the same codec as the rest of the
//! RPC system. Messages are tagged enums.
//!
//! The protocol is intentionally JSON+base64 to keep wire debugging easy
//! — local UDS bandwidth is not a concern.
//!
//! ### Server → Client
//! - `Render { data }` — ANSI bytes to dump straight onto the client's terminal.
//! - `Bell` — beep, let the local terminal handle it.
//! - `SessionEnded` — session destroyed; client should exit cleanly.
//! - `DetachAck` — server acknowledges a client-initiated detach.
//! - `Notice { text }` — transient banner.
//!
//! ### Client → Server
//! - `Input { data }` — bytes to forward to the focused pane's PTY.
//! - `Resize { cols, rows }` — the host terminal was resized.
//! - `Action { kind, args }` — handled keybinding, dispatched server-side.
//! - `Detach` — client requested detach; server stops streaming and closes.
//! - `Prefix { prefix }` — the prefix key the client resolves bindings with.

use serde::{Deserialize, Serialize};

/// 2 added `read_only`. A daemon rejects any other version before it looks a
/// session up, spawns, registers or resizes anything, so a mode an older
/// daemon would ignore fails closed instead of attaching writable.
pub const ATTACH_PROTOCOL_VERSION: u32 = 2;

pub const MAX_VIEWPORT_DIMENSION: u16 = 1000;

/// The viewport dimensions that the daemon can compose for an attach.
pub fn clamp_viewport(cols: u16, rows: u16) -> (u16, u16) {
    (
        cols.clamp(2, MAX_VIEWPORT_DIMENSION),
        rows.clamp(2, MAX_VIEWPORT_DIMENSION),
    )
}

/// Initial handshake from client. Sent as a single framed JSON object on
/// connection open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachHello {
    pub protocol: u32,
    pub session_name: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub client_version: String,
    /// The client believes its terminal can draw kitty graphics. Pane images
    /// are re-transmitted only when this is true; `default` keeps an older
    /// client, which never decided, silent.
    #[serde(default)]
    pub graphics: bool,
    /// Text and colour only: no hyperlinks, cursor shape or colour, or images
    /// reach this client, whatever the panes print. For a terminal whose
    /// owner did not choose to run the pane's program.
    #[serde(default)]
    pub plain: bool,
    /// Watch only: no byte from this client reaches a pane, and it never
    /// sizes, focuses or lays out anything. Attaches to an existing session
    /// only.
    #[serde(default)]
    pub read_only: bool,
    /// The client's `NO_COLOR` is set: its status row is drawn without colour.
    #[serde(default)]
    pub no_color: bool,
    /// This host reflows hard lines in its alternate screen on a width change.
    #[serde(default)]
    pub reflows_alternate_screen: bool,
}

/// Daemon's reply to the hello.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttachReady {
    Ok {
        session_id: String,
        session_name: String,
        active_window_id: String,
        active_pane_id: String,
        protocol: u32,
        /// The daemon strips terminal effects for this client. A client that
        /// asked for `plain` and does not see it here must not run.
        #[serde(default)]
        plain: bool,
        /// The daemon enforces read-only for this client. A client that asked
        /// for it and does not see it here must not run.
        #[serde(default)]
        read_only: bool,
        /// The daemon sends `Resized` before the complete frame for a resize.
        #[serde(default)]
        resize_sync: bool,
        /// The daemon understands `KeyMode` frames and renders armed leader /
        /// lock indicators in the status bar. Without this, the client refuses
        /// to enter lock mode so the user is never trapped invisibly.
        #[serde(default)]
        key_mode: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Frames sent from daemon to client during a streaming attach session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AttachServerFrame {
    /// Raw ANSI bytes — base64-encoded — to write directly to the
    /// client's terminal. Used for the entire render output.
    Render {
        data: String,
        /// Set on the last part of a frame that lays panes out: the client
        /// stamps its mouse events with the latest one it has written, so the
        /// daemon maps them through the frame the user was looking at.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame: Option<u64>,
    },
    /// Beep — write `\x07` locally.
    Bell,
    /// Banner text to flash (e.g., notification overlay).
    Notice { text: String },
    /// Server confirms the client's detach request.
    DetachAck,
    /// Session no longer exists; client should exit.
    SessionEnded { reason: String },
    /// Heartbeat (no-op) — keeps the connection alive in case the user is
    /// idle and we want to detect a dead client.
    Ping,
    /// The next update redraws the entire viewport at this size.
    Resized {
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
    },
    /// Server asks the client to leave lock mode (e.g. clicking the LOCKED badge).
    Unlock,
}

/// Client's current key-handling mode, mirrored to the daemon for status bar display.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeyModeState {
    #[default]
    Normal,
    Armed,
    Locked,
}

/// Frames sent from client to daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AttachClientFrame {
    /// Raw key bytes (already encoded by the client) for the focused pane.
    Input { data: String },
    /// Text the user pasted, for the focused pane: one paste, sent in pieces,
    /// `more` set on every piece but the last. The daemon wraps the whole
    /// paste in bracketed-paste markers when the pane's program asked for them.
    Paste {
        data: String,
        #[serde(default)]
        more: bool,
    },
    /// Host terminal was resized.
    Resize {
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
        /// Last numbered frame fully written by this attach. When absent,
        /// the daemon may need to restore the terminal's saved image data.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        written_frame: Option<u64>,
    },
    /// Client-handled keybinding.
    Action {
        kind: ActionKind,
        #[serde(default)]
        args: ActionArgs,
    },
    /// Mouse event from the host terminal. The daemon decides what each
    /// event means: click → focus the pane under the cursor, drag on a
    /// border → resize, scroll → scroll the focused pane's scrollback.
    Mouse {
        kind: MouseKind,
        button: MouseButton,
        col: u16,
        row: u16,
        /// Shift held. Reserved for shux -- the escape that keeps shux's own
        /// selection reachable inside a pane that has taken the mouse, so it is
        /// never encoded into a forwarded report.
        #[serde(default)]
        shift: bool,
        /// Alt/Meta held -- forwarded to the app as Cb bit 8.
        #[serde(default)]
        alt: bool,
        /// Ctrl held -- forwarded to the app as Cb bit 16.
        #[serde(default)]
        ctrl: bool,
        /// The last `Render { frame }` the client wrote before this event.
        /// `None` from a client that predates it: the daemon then uses the
        /// latest frame it sent.
        #[serde(default)]
        frame: Option<u64>,
    },
    /// Client wants to detach.
    Detach,
    /// First time the client armed the prefix in this attach. Drives
    /// the OOTB onboarding-hint dismissal: the original design only
    /// marked discovery on `Action` frames, but tapping the prefix and
    /// then hitting Escape (or any unbound key) consumes the prefix
    /// locally without sending an Action — so the hint would persist
    /// even though the user clearly found the prefix. Sent at most
    /// once per attach.
    PrefixTapped,
    /// The prefix this client resolves keybindings with, in `[keys].prefix`
    /// notation. Sent when streaming starts and again whenever the client's
    /// config reload changes it, so the hints the daemon draws name the key
    /// that actually works. A daemon that has none uses its own config's.
    Prefix {
        prefix: String,
        /// Whether the legacy Alt-* root preset is active on this client.
        #[serde(default)]
        alt_preset: bool,
        /// Active lock-mode unlock key notation on this client (e.g. `"f12"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unlock: Option<String>,
        /// Set by a client that sends keys as its terminal typed them. The
        /// daemon then keeps that terminal in the keyboard modes the focused
        /// pane asked for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keys: Option<ClientKeys>,
    },
    /// Client's key mode changed (normal, armed leader, or locked).
    KeyMode {
        mode: KeyModeState,
        /// Leader key that armed (for `Armed`) or unlock key (for `Locked`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        /// Compact hint string built from the client's live prefix bindings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hints: Option<String>,
    },
    /// Host terminal gained or lost focus (DEC mode 1004).
    Focus { gained: bool },
    /// The size in pixels of one of the client's cells, as its terminal
    /// reports it. Sent when streaming starts and after each resize, by a
    /// client whose terminal knows; a picture placed partway into a cell is
    /// offset in these pixels. A daemon that predates it skips the frame.
    CellPixels { width: u16, height: u16 },
    /// Heartbeat reply.
    Pong,
}

/// What a client that forwards its terminal's keys needs of that terminal.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientKeys {
    /// The user bound a key that a legacy terminal cannot tell from another.
    #[serde(default)]
    pub disambiguate: bool,
    /// The leader is down: held, it must not read as tapped again.
    #[serde(default)]
    pub repeats: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MouseKind {
    Down,
    Up,
    Drag,
    ScrollUp,
    ScrollDown,
    Move,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    None,
}

/// Handled actions the client forwards to the daemon. These map 1:1 to
/// existing RPC mutations but are routed in-band over the attach socket
/// so the daemon doesn't need to multiplex with the main RPC socket
/// during a render cycle.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Split the focused pane (smart split — wider→vertical, taller→horizontal).
    SplitSmart,
    /// Split the focused pane vertically.
    SplitVertical,
    /// Split the focused pane horizontally.
    SplitHorizontal,
    /// Move focus in a direction.
    FocusUp,
    FocusDown,
    FocusLeft,
    FocusRight,
    /// Cycle to next/prev pane in tree order.
    FocusNext,
    FocusPrev,
    /// Toggle zoom of focused pane.
    ToggleZoom,
    /// Kill focused pane.
    KillPane,
    /// Create new window.
    NewWindow,
    /// Switch window.
    NextWindow,
    PrevWindow,
    /// Switch to the Nth window in the active session, 1-indexed.
    /// Window index comes from `ActionArgs.window_index`. Out-of-range
    /// requests are silently ignored by the daemon (no panic, no
    /// notice — matches tmux's Alt+1..9 behavior). Used for the bare
    /// Alt+1..9 Tier-1 keybindings (task 018).
    SwitchToWindow,
    /// Resize focused pane.
    ResizeLeft,
    ResizeRight,
    ResizeUp,
    ResizeDown,
    /// Force a full redraw (debug aid).
    Redraw,
    /// Toggle the keybinding help overlay (prefix + ?).
    ToggleHelp,
    /// Enter copy mode on the focused pane (prefix + [).
    EnterCopyMode,
}

/// Optional per-action arguments. Not all actions use all fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionArgs {
    #[serde(default)]
    pub name: Option<String>,
    /// 1-indexed window position for `ActionKind::SwitchToWindow`.
    /// Out-of-range values are ignored server-side; the client
    /// doesn't try to be clever about clamping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_index: Option<u16>,
    /// For `ActionKind::EnterCopyMode`: the last `Render { frame }` the
    /// client wrote, so copy mode opens over the slice the user saw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The daemon outlives the client across upgrades, so an older client's
    /// mouse frame -- without `shift`/`alt`/`ctrl` -- must still deserialize.
    /// `false` is the safe default: the client loses the escape that hands a
    /// click back to shux, rather than shux swallowing clicks the app wants.
    #[test]
    fn a_mouse_frame_without_modifiers_still_deserializes() {
        let old_wire = r#"{"type":"mouse","kind":"down","button":"left","col":3,"row":4}"#;
        let frame: AttachClientFrame =
            serde_json::from_str(old_wire).expect("an older client's frame must still parse");
        match frame {
            AttachClientFrame::Mouse {
                col,
                row,
                shift,
                alt,
                ctrl,
                frame,
                ..
            } => {
                assert_eq!((col, row), (3, 4));
                assert_eq!(frame, None, "an older client names no frame");
                assert!(!shift, "shift must default off, not swallow the click");
                assert!(!alt);
                assert!(!ctrl);
            }
            other => panic!("expected a mouse frame, got {other:?}"),
        }
    }

    /// The other direction: unknown keys must be ignored, not rejected, or a
    /// newer client's frames would fail to parse wholesale. No
    /// `deny_unknown_fields` anywhere in this crate; this test keeps it that way.
    #[test]
    fn a_mouse_frame_with_unknown_fields_is_still_accepted() {
        let future_wire = r#"{"type":"mouse","kind":"drag","button":"right","col":9,"row":2,
            "shift":true,"alt":true,"ctrl":true,"super":true,"click_count":2}"#;
        let frame: AttachClientFrame =
            serde_json::from_str(future_wire).expect("unknown fields must be ignored");
        match frame {
            AttachClientFrame::Mouse {
                shift, alt, ctrl, ..
            } => assert_eq!((shift, alt, ctrl), (true, true, true)),
            other => panic!("expected a mouse frame, got {other:?}"),
        }
    }

    #[test]
    fn test_hello_roundtrip() {
        let hello = AttachHello {
            protocol: ATTACH_PROTOCOL_VERSION,
            session_name: Some("dev".into()),
            cols: 120,
            rows: 30,
            client_version: "0.1.0".into(),
            graphics: true,
            plain: false,
            read_only: true,
            no_color: false,
            reflows_alternate_screen: true,
        };
        let s = serde_json::to_string(&hello).unwrap();
        let back: AttachHello = serde_json::from_str(&s).unwrap();
        assert_eq!(back.cols, 120);
        assert_eq!(back.rows, 30);
        assert!(back.graphics);
        assert!(back.read_only);
        assert!(back.reflows_alternate_screen);
        assert_eq!(back.session_name.as_deref(), Some("dev"));

        let mut legacy = serde_json::to_value(&hello).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("reflows_alternate_screen");
        assert!(
            !serde_json::from_value::<AttachHello>(legacy)
                .unwrap()
                .reflows_alternate_screen
        );
    }

    /// A client from before a field was added is still understood.
    #[test]
    fn a_prefix_frame_without_the_newer_fields_is_read() {
        let old = r#"{"type":"prefix","prefix":"ctrl-a"}"#;
        let frame = serde_json::from_str::<AttachClientFrame>(old).unwrap();
        assert!(matches!(
            frame,
            AttachClientFrame::Prefix {
                alt_preset: false,
                unlock: None,
                keys: None,
                ..
            }
        ));
    }

    #[test]
    fn test_ready_ok_and_error() {
        let ok = AttachReady::Ok {
            session_id: "1".into(),
            session_name: "dev".into(),
            active_window_id: "w".into(),
            active_pane_id: "p".into(),
            protocol: ATTACH_PROTOCOL_VERSION,
            plain: false,
            read_only: false,
            resize_sync: false,
            key_mode: false,
        };
        let s = serde_json::to_string(&ok).unwrap();
        assert!(s.contains("\"kind\":\"ok\""));
        let _: AttachReady = serde_json::from_str(&s).unwrap();

        let err = AttachReady::Error {
            code: "not_found".into(),
            message: "no session".into(),
        };
        let s = serde_json::to_string(&err).unwrap();
        assert!(s.contains("\"kind\":\"error\""));
    }

    #[test]
    fn test_server_frame_render_roundtrip() {
        let f = AttachServerFrame::Render {
            data: "AAAA".into(),
            frame: None,
        };
        let s = serde_json::to_string(&f).unwrap();
        assert!(s.contains("\"type\":\"render\""));
        assert!(
            !s.contains("frame"),
            "an unnumbered render omits the field: {s}"
        );
        let back: AttachServerFrame = serde_json::from_str(&s).unwrap();
        match back {
            AttachServerFrame::Render { data, frame } => {
                assert_eq!(data, "AAAA");
                assert_eq!(frame, None);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_client_frame_action_roundtrip() {
        let f = AttachClientFrame::Action {
            kind: ActionKind::ToggleZoom,
            args: ActionArgs::default(),
        };
        let s = serde_json::to_string(&f).unwrap();
        let back: AttachClientFrame = serde_json::from_str(&s).unwrap();
        match back {
            AttachClientFrame::Action { kind, .. } => assert_eq!(kind, ActionKind::ToggleZoom),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_action_kind_serde_uses_snake_case() {
        let s = serde_json::to_string(&ActionKind::SplitSmart).unwrap();
        assert_eq!(s, "\"split_smart\"");
        let s = serde_json::to_string(&ActionKind::FocusLeft).unwrap();
        assert_eq!(s, "\"focus_left\"");
    }
}
