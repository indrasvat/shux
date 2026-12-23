//! How the attach client opens the attention screen (`Prefix a`). The screen
//! lives in the `shux` crate; the client lends it the terminal and its keys,
//! and takes back either nothing or an attach, already accepted, to move to.

use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LengthDelimitedCodec};

pub type Keys =
    tokio::sync::mpsc::Receiver<(crossterm::event::Event, Option<u64>, std::time::Instant)>;

/// The attach the screen was opened from.
#[derive(Debug, Clone)]
pub struct Here {
    pub attach_socket: PathBuf,
    pub session_id: String,
    pub session_name: String,
}

/// An attach the daemon has accepted, not yet drawing to the terminal.
pub struct Connected {
    pub(crate) framed: Framed<UnixStream, LengthDelimitedCodec>,
    pub(crate) here: Here,
    /// The size the hello reported.
    pub(crate) size: (u16, u16),
    pub(crate) resize_sync: bool,
    pub(crate) key_mode: bool,
}

pub enum Outcome {
    Close,
    /// Leave this attach for that one.
    Switch(Box<Connected>),
}

pub trait AttentionHost: Send + Sync + std::fmt::Debug {
    /// Runs the screen until it closes. Keys arrive on `keys` while it runs;
    /// the client keeps answering its daemon meanwhile.
    fn open<'a>(
        &'a self,
        here: &'a Here,
        keys: &'a mut Keys,
        connect: &'a Connector,
    ) -> BoxFuture<'a, Outcome>;
}

/// Opens an attach the way this client opened its own.
pub struct Connector {
    pub(crate) plain: bool,
}

impl Connector {
    /// An attach to `session` on `socket`, accepted by its daemon within
    /// `JUMP_WITHIN`, or why not.
    pub async fn to(&self, socket: &Path, session: &str) -> Result<Connected, String> {
        let shake = crate::attach::handshake(socket, session, self.plain, false);
        tokio::time::timeout(JUMP_WITHIN, shake)
            .await
            .map_err(|_| {
                format!(
                    "its daemon did not accept within {}s",
                    JUMP_WITHIN.as_secs()
                )
            })?
            .map_err(|e| format!("{e:#}"))?
    }
}

const JUMP_WITHIN: std::time::Duration = std::time::Duration::from_secs(3);
