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
            let (found, unread) = match tokio::task::spawn_blocking(|| feed::scan(None)).await {
                Ok(Ok(found)) => (found, None),
                Ok(Err(why)) => (Vec::new(), Some(why)),
                Err(e) => (Vec::new(), Some(e.to_string())),
            };
            let me = super::everything::Here {
                session: Some(here.session_id.clone()),
                pane: None,
            };
            let mut ui = Ui::open(found, None, self.config.clone(), me, Default::default());
            if let Some(why) = unread {
                ui.flash(why);
            }
            let outcome = loop {
                let (daemon, row) = match ui.run(keys, &mut out).await {
                    Exit::Closed => break Outcome::Close,
                    Exit::Go { daemon, row } => (daemon, row),
                };
                ui.going(words::going(&daemon.label, &row));
                ui.draw(&mut out).await;
                match super::unless_given_up(super::focus(&daemon, &row), keys).await {
                    Some(Ok(())) => {}
                    Some(Err(why)) => {
                        ui.flash(why);
                        continue;
                    }
                    None => {
                        ui.flash("Stayed here");
                        continue;
                    }
                }
                let attach =
                    crate::daemon::attach_socket_path_in(&daemon.runtime_dir, &daemon.socket);
                if attach == here.attach_socket && row.session_id == here.session_id {
                    break Outcome::Close;
                }
                // By id: a name may have changed, and an unknown id is never
                // created.
                match super::unless_given_up(connect.to(&attach, &row.session_id), keys).await {
                    Some(Ok(next)) => break Outcome::Switch(Box::new(next)),
                    Some(Err(why)) => ui.flash(format!("Stayed here: {why}")),
                    None => ui.flash("Stayed here"),
                }
            };
            ui.finish().await;
            // Keys pressed while it was going were meant for this screen,
            // never for the pane it lands in.
            while keys.try_recv().is_ok() {}
            outcome
        })
    }
}
