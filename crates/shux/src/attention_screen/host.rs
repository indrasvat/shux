//! The screen inside an attach (`Prefix a`). Enter on a row in this session
//! focuses it; anywhere else, the attach moves there once it can.

use futures::future::BoxFuture;
use shux_ui::attention::{AttentionHost, Connector, Here, Keys, Outcome};

use super::{Exit, Ui, feed, words};

#[derive(Debug)]
pub struct Host {
    pub config: shux_core::config::ConfigHandle,
}

impl AttentionHost for Host {
    fn open<'a>(
        &'a self,
        here: &'a Here,
        keys: &'a mut Keys,
        connect: &'a Connector,
    ) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let mut out = tokio::io::stdout();
            let (found, unread) = match tokio::task::spawn_blocking(feed::scan).await {
                Ok(Ok(found)) => (found, None),
                Ok(Err(why)) => (Vec::new(), Some(why)),
                Err(e) => (Vec::new(), Some(e.to_string())),
            };
            let mut ui = Ui::open(found, self.config.clone());
            if let Some(why) = unread {
                ui.flash(format!("cannot read the daemon registry: {why}"));
            }
            loop {
                let (daemon, row) = match ui.run(keys, &mut out).await {
                    Exit::Closed => return Outcome::Close,
                    Exit::Go { daemon, row } => (daemon, row),
                };
                ui.flash(format!(
                    "Going to {}…",
                    words::location(&daemon.label, &row)
                ));
                ui.draw(&mut out).await;
                if let Err(why) = super::focus(&daemon, &row).await {
                    ui.flash(why);
                    continue;
                }
                let attach =
                    crate::daemon::attach_socket_path_in(&daemon.runtime_dir, &daemon.socket);
                if attach == here.attach_socket && row.session_id == here.session_id {
                    return Outcome::Close;
                }
                match connect.to(&attach, &row.session).await {
                    Ok(next) => return Outcome::Switch(Box::new(next)),
                    Err(why) => ui.flash(format!("Stayed here: {why}")),
                }
            }
        })
    }
}
