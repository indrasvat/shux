//! shux-pty — PTY manager with async I/O and process lifecycle.
//!
//! Provides `PtyHandle` (per-pane PTY wrapper) and `PtyManager`
//! (coordinates all PTY handles with lifecycle events).

pub mod capture;
pub mod command;
pub mod handle;
#[cfg(target_os = "macos")]
mod input_ring;
pub mod manager;
pub mod process_group;
pub mod spawn;

pub use capture::strip_ansi;
pub use command::{
    Boundaries, CAPTURE_LIMIT, CommandEngine, CommandResult, Osc133Anchor, Osc133End,
    PreparedCommand, output_text, shell_escape_args, shell_quote_arg,
};
pub use handle::{
    DECLARED_CELL_PIXELS, Foreground, GroupEnd, OUTER_TERMINAL_IDENTITY_PREFIXES,
    OUTER_TERMINAL_IDENTITY_VARS, PtyConfig, PtyError, PtyHandle, PtyInputWriter, PtyOutputProbe,
    PtySize,
};
pub use manager::{PaneId, PtyEvent, PtyManager};
pub use spawn::inherit_only_stdio;
