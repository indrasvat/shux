//! What the attach client is asked to do, and how it ended.

// -- Config / Exit -----------------------------------------------------------

/// Configuration for the TUI client.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Path to the daemon's Unix domain socket.
    pub socket_path: String,
    /// Session name to attach to.
    pub session_name: String,
    /// Key configuration (`[keys]` section: prefix, prefix2, timeout, preset, unlock).
    pub keys: shux_core::config::KeysConfig,
    /// User keybinding overrides from `[keybindings]`.
    pub keybindings: std::collections::HashMap<String, String>,
    /// The live config `keys` and `keybindings` were read from. When set,
    /// the attach loop rebuilds its bindings whenever it reloads.
    pub live_config: Option<shux_core::config::ConfigHandle>,
    /// Ask the daemon for text and colour only (`session attach --plain`).
    pub plain: bool,
    /// Watch only (`session attach --read-only`).
    pub read_only: bool,
    /// What `Prefix a` opens; unbound without one, and in a read-only attach.
    pub attention: Option<std::sync::Arc<dyn crate::attention::AttentionHost>>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            socket_path: String::new(),
            session_name: String::from("default"),
            keys: shux_core::config::KeysConfig::default(),
            keybindings: std::collections::HashMap::new(),
            live_config: None,
            plain: false,
            read_only: false,
            attention: None,
        }
    }
}

/// The reason the client exited its main loop.
#[derive(Debug)]
pub enum ExitReason {
    /// User pressed the detach key sequence (Prefix + d).
    Detached,
    /// The session ended (last pane exited).
    SessionEnded,
    /// Another client ended this one (`shux client detach`).
    Removed,
    /// The daemon connection was lost.
    ConnectionLost,
    /// An error occurred.
    Error(String),
    /// A shutdown signal arrived. The terminal is already restored; the
    /// caller re-raises it so the process dies the way it was told to.
    Signal(i32),
}
