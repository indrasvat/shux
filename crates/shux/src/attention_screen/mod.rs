//! The attention screen: every pane, in every daemon of this user, that
//! needs a person. Opened by `Prefix a` in an attach and by `shux attention`.

pub mod act;
pub mod draw;
pub mod everything;
pub mod everything_draw;
pub mod feed;
pub mod host;
pub mod screen;
pub mod standalone;
pub mod words;

use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEventKind, MouseButton, MouseEventKind};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use draw::{Hits, Preview, View};
use everything::View as Showing;
use feed::{Ask, Feed, Update};
use screen::{Daemon, Effect, Screen};
use words::Row;

pub type Keys = mpsc::Receiver<(Event, Option<u64>, std::time::Instant)>;

/// How a screen ended.
#[derive(Debug)]
pub enum Exit {
    Closed,
    /// Enter on a row: the host decides how to get there.
    Go {
        daemon: Box<Daemon>,
        row: Box<Row>,
    },
}

/// A second click this soon after the first, on the same row, goes there.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const PREVIEW_EVERY: Duration = Duration::from_secs(1);

pub struct Ui {
    screen: Screen,
    feed: Feed,
    updates: mpsc::UnboundedReceiver<Update>,
    preview: Preview,
    /// The last preview asked for; the first asked for this selection; the
    /// last shown. A refresh answered late still shows, an older one never.
    req: u64,
    since: u64,
    shown: u64,
    preview_for: Option<(String, String)>,
    hits: Hits,
    last_click: Option<(usize, Instant)>,
    config: shux_core::config::ConfigHandle,
    colour: bool,
    /// Footer messages expire by this clock, which never steps back.
    opened: Instant,
}

/// `NO_COLOR` set to anything but empty turns colour off.
pub fn colour_wanted() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

impl Ui {
    /// `found` is the registry as first read, of only the daemon serving
    /// `only` when given; reading the daemons starts now.
    pub fn open(
        found: Vec<Daemon>,
        only: Option<std::path::PathBuf>,
        config: shux_core::config::ConfigHandle,
        here: everything::Here,
        showing: Showing,
    ) -> Self {
        let (tx, updates) = mpsc::unbounded_channel();
        let mut feed = Feed::start(tx, only);
        let mut screen = Screen::new(found);
        screen.view = showing;
        screen.all.here = here;
        feed.follow(&screen.daemons);
        Self {
            screen,
            feed,
            updates,
            preview: Preview::None,
            req: 0,
            since: 0,
            shown: 0,
            preview_for: None,
            hits: Vec::new(),
            last_click: None,
            config,
            colour: colour_wanted(),
            opened: Instant::now(),
        }
    }

    pub fn flash(&mut self, msg: impl Into<String>) {
        self.screen.say(msg.into());
    }

    /// Footer for a jump under way: its message alone, until the next one.
    pub fn going(&mut self, msg: String) {
        self.screen.going(msg);
    }

    /// Draws the screen as it is now.
    pub async fn draw<W: AsyncWrite + Unpin>(&mut self, out: &mut W) {
        let (w, h) = shux_ui::terminal::size().unwrap_or((80, 24));
        let theme = shux_core::theme::Theme::resolve(&self.config.current().theme);
        let now_ms = crate::attention::now_ms();
        self.screen
            .expire(u64::try_from(self.opened.elapsed().as_millis()).unwrap_or(u64::MAX));
        let view = View {
            theme: &theme,
            preview: &self.preview,
            now_ms,
        };
        let (canvas, hits) = match self.screen.view {
            Showing::Need => {
                let (canvas, hits, scroll) = draw::draw(&self.screen, &view, w, h);
                self.screen.scroll = scroll;
                (canvas, hits)
            }
            Showing::All => {
                if let Some(d) = self.screen.all.dialog.as_mut() {
                    everything_draw::fit_to(d, w, h);
                }
                let (canvas, hits, scroll) = everything_draw::draw(&self.screen, &view, w, h);
                self.screen.all.scroll = scroll;
                (canvas, hits)
            }
        };
        self.hits = hits;
        let _ = out.write_all(&canvas.to_ansi(self.colour)).await;
        let _ = out.flush().await;
    }

    /// Runs until the screen closes or a row is chosen.
    pub async fn run<W: AsyncWrite + Unpin>(&mut self, keys: &mut Keys, out: &mut W) -> Exit {
        let reload = self.config.change_notify();
        let mut reloaded = Box::pin(reload.notified());
        let mut refresh = tokio::time::interval(PREVIEW_EVERY);
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            self.feed.everything(self.screen.view == Showing::All);
            self.follow_selection();
            self.draw(out).await;
            tokio::select! {
                ev = keys.recv() => {
                    let Some((event, _, _)) = ev else { return Exit::Closed };
                    if let Some(exit) = self.event(event) {
                        return exit;
                    }
                }
                up = self.updates.recv() => {
                    if let Some(up) = up {
                        self.update(up);
                    }
                    // Whatever else has arrived is drawn in the same frame.
                    while let Ok(up) = self.updates.try_recv() {
                        self.update(up);
                    }
                }
                _ = refresh.tick() => {
                    if let Some((instance, pane)) = self.preview_target() {
                        self.req += 1;
                        self.feed.ask(&instance, Ask::Glance { req: self.req, pane });
                    }
                }
                () = &mut reloaded => reloaded = Box::pin(reload.notified()),
            }
        }
    }

    fn page(&self) -> usize {
        let (_, h) = shux_ui::terminal::size().unwrap_or((80, 24));
        usize::from(h.saturating_sub(4)) / 3
    }

    fn narrow(&self) -> bool {
        shux_ui::terminal::size().map_or(true, |(w, _)| w < draw::PREVIEW_MIN_COLS)
    }

    /// Whether the view on screen shows a preview: the everything view only
    /// beside its tree.
    fn shown(&self) -> bool {
        !self.narrow() || (self.screen.view == Showing::Need && self.screen.preview_open)
    }

    fn event(&mut self, event: Event) -> Option<Exit> {
        let effect = match event {
            Event::Key(k) if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                let size = shux_ui::terminal::size().unwrap_or((80, 24));
                if !admits(&k, size) {
                    Effect::None
                } else if self.screen.view == Showing::All {
                    let page = usize::from(size.1.saturating_sub(4));
                    self.screen.all_key(k, page)
                } else {
                    let (page, narrow) = (self.page(), self.narrow());
                    self.screen.key(k, page, narrow)
                }
            }
            // An open dialog, prompt or filter field holds every click.
            Event::Mouse(_)
                if self.screen.view == Showing::All
                    && (self.screen.all.dialog.is_some()
                        || self.screen.all.prompt.is_some()
                        || self.screen.all.editing_filter) =>
            {
                Effect::None
            }
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp if self.screen.view == Showing::All => {
                    self.screen.all_key(arrow(true), 1)
                }
                MouseEventKind::ScrollDown if self.screen.view == Showing::All => {
                    self.screen.all_key(arrow(false), 1)
                }
                MouseEventKind::ScrollUp => self.screen.key(arrow(true), 1, false),
                MouseEventKind::ScrollDown => self.screen.key(arrow(false), 1, false),
                MouseEventKind::Down(MouseButton::Left) => {
                    let hit = self.hits.iter().find(|(y, _)| *y == m.row).map(|(_, i)| *i);
                    match hit {
                        Some(i) => {
                            let again = self
                                .last_click
                                .is_some_and(|(j, at)| j == i && at.elapsed() < DOUBLE_CLICK);
                            self.last_click = Some((i, Instant::now()));
                            if self.screen.view == Showing::All {
                                self.screen.all_click(i, again)
                            } else {
                                self.screen.click(i, again)
                            }
                        }
                        None => Effect::None,
                    }
                }
                _ => Effect::None,
            },
            _ => Effect::None,
        };
        match effect {
            Effect::None => None,
            Effect::Close => Some(Exit::Closed),
            Effect::Go { instance, row } => {
                let daemon = self
                    .screen
                    .daemons
                    .iter()
                    .find(|d| d.instance == instance)?
                    .clone();
                Some(Exit::Go {
                    daemon: Box::new(daemon),
                    row,
                })
            }
            Effect::Act(plans) => {
                self.feed.act(plans);
                None
            }
            Effect::Dismiss { instance, key } => {
                self.feed.ask(&instance, Ask::Dismiss { key });
                None
            }
            Effect::Restore { instance, key } => {
                self.feed.ask(&instance, Ask::Restore { key });
                None
            }
        }
    }

    fn update(&mut self, up: Update) {
        match up {
            Update::Registry(found) => {
                self.screen.registry(found);
                self.feed.follow(&self.screen.daemons);
            }
            Update::RegistryFailed(why) => self.flash(why),
            Update::Listing {
                instance,
                rows,
                counts,
            } => self.screen.listing(&instance, rows, counts),
            Update::Silent { instance } => self.screen.silent(&instance),
            Update::Refused { instance, why } => self.screen.refused(&instance, why),
            Update::Preview { req, result } if req >= self.since && req > self.shown => {
                self.shown = req;
                self.preview = match result {
                    Ok(frame) => Preview::Ready(frame),
                    Err(why) => Preview::Failed(why),
                };
            }
            Update::Preview { .. } => {}
            Update::Flash(msg) => self.flash(msg),
            Update::NotDismissed { key, why } => self.screen.not_dismissed(&key, why),
            Update::Overview {
                instance,
                result,
                read,
            } => self.screen.overview(&instance, result, read),
            Update::Stopped(instance) => self.screen.stopped(&instance),
            Update::Acted(Ok(what) | Err(what)) => {
                self.screen.acted();
                self.flash(what);
            }
        }
    }

    /// Closes the screen's reading; dismissals and undos already made are
    /// still sent.
    pub async fn finish(self) {
        self.feed.finish().await;
    }

    /// The selected row's daemon and pane, while its preview is on screen.
    fn preview_target(&self) -> Option<(String, String)> {
        let shown = self.shown();
        wanted(&self.screen, shown).map(|((instance, _), pane)| (instance, pane))
    }

    fn follow_selection(&mut self) {
        let shown = self.shown();
        self.follow(shown);
    }

    /// A new selection, or the preview coming into view, drops the old
    /// preview at once and asks for its own.
    fn follow(&mut self, shown: bool) {
        let target = wanted(&self.screen, shown);
        let now = target.as_ref().map(|(id, _)| id.clone());
        if now == self.preview_for {
            return;
        }
        self.preview_for = now;
        self.req += 1;
        self.since = self.req;
        self.preview = Preview::None;
        if let Some(((instance, _), pane)) = target {
            self.preview = Preview::Loading;
            self.feed.ask(
                &instance,
                Ask::Glance {
                    req: self.req,
                    pane,
                },
            );
        }
    }
}

/// The daemon and pane whose screen the view wants, keyed so a new
/// selection drops the old preview: the needs-you row, or the selected pane
/// of the everything tree.
fn wanted(screen: &Screen, shown: bool) -> Option<((String, String), String)> {
    if !shown {
        return None;
    }
    match screen.view {
        Showing::Need => screen.selected().map(|e| {
            let (d, r) = (&e.daemon.instance, &e.row);
            ((d.clone(), r.key.clone()), r.pane_id.clone())
        }),
        Showing::All => match &screen.all.selected {
            Some(everything::NodeId::Pane(i, _, _, p)) => {
                Some(((i.clone(), format!("all {p}")), p.clone()))
            }
            _ => None,
        },
    }
}

/// Whether `key` may act at terminal `size`: while the screen is too small
/// to show its rows, only leaving does.
fn admits(key: &crossterm::event::KeyEvent, (w, h): (u16, u16)) -> bool {
    use crossterm::event::KeyCode;
    (w >= draw::MIN.0 && h >= draw::MIN.1) || matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
}

fn arrow(up: bool) -> crossterm::event::KeyEvent {
    let code = if up {
        crossterm::event::KeyCode::Up
    } else {
        crossterm::event::KeyCode::Down
    };
    crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
}

/// `work`'s result, or `None` once Esc or `q` gives up on it. Other keys
/// pressed meanwhile are dropped.
pub async fn unless_given_up<F: std::future::Future>(
    work: F,
    keys: &mut Keys,
) -> Option<F::Output> {
    let gave_up = async {
        while let Some((event, _, _)) = keys.recv().await {
            if let Event::Key(k) = event
                && k.kind == KeyEventKind::Press
                && matches!(
                    k.code,
                    crossterm::event::KeyCode::Esc | crossterm::event::KeyCode::Char('q')
                )
            {
                return;
            }
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        out = work => Some(out),
        () = gave_up => None,
    }
}

/// Focuses `row`'s pane in its daemon, after checking that daemon is the
/// one the registry named.
pub async fn focus(daemon: &Daemon, row: &Row) -> Result<(), String> {
    let label = words::clean(&daemon.label);
    let mut s = feed::connect(&daemon.socket)
        .await
        .map_err(|lost| format!("{label} is not answering: {}", lost.why()))?;
    match feed::read(&mut s, &daemon.instance).await {
        Ok(_) => {}
        Err(feed::Lost::Refused(_)) => {
            return Err(format!("{label} has restarted since; try again"));
        }
        Err(feed::Lost::Silent(why)) => return Err(format!("{label} is not answering: {why}")),
    }
    // The pane first: a pane that has gone must leave the window as it was.
    let within = Duration::from_secs(2);
    for (method, params) in [
        ("pane.focus", serde_json::json!({ "pane_id": row.pane_id })),
        ("window.focus", serde_json::json!({ "id": row.window_id })),
    ] {
        feed::call(&mut s, method, params, within)
            .await
            .map_err(|why| feed::gone_or(&why))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[tokio::test]
    async fn esc_gives_up_on_a_jump_that_does_not_end() {
        let (tx, mut keys) = mpsc::channel(4);
        let key = |c| Event::Key(KeyEvent::new(c, KeyModifiers::NONE));
        tx.send((key(KeyCode::Char('j')), None, std::time::Instant::now()))
            .await
            .expect("send");
        tx.send((key(KeyCode::Esc), None, std::time::Instant::now()))
            .await
            .expect("send");
        let went = shux_testkit::Deadline::start()
            .run(unless_given_up(std::future::pending::<()>(), &mut keys))
            .await;
        assert_eq!(went, Some(None), "Esc did not give up the jump");
        assert!(keys.try_recv().is_err(), "a key before Esc gave up");

        // A jump that ends is not given up, keys or not.
        let went = unless_given_up(async { 7 }, &mut keys).await;
        assert_eq!(went, Some(7));
    }

    #[test]
    fn a_screen_too_small_to_show_its_rows_only_lets_you_leave() {
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        for c in [KeyCode::Char('d'), KeyCode::Enter, KeyCode::Char('j')] {
            assert!(!admits(&key(c), (39, 24)), "{c:?}");
            assert!(!admits(&key(c), (80, 9)), "{c:?}");
            assert!(admits(&key(c), (40, 10)), "{c:?}");
        }
        assert!(admits(&key(KeyCode::Char('q')), (12, 4)));
        assert!(admits(&key(KeyCode::Esc), (12, 4)));
    }

    #[tokio::test]
    async fn a_preview_answered_after_the_next_refresh_still_shows() {
        let config = shux_core::config::ConfigHandle::load_or_default(std::path::Path::new(
            "/nonexistent/shux.toml",
        ));
        let mut ui = Ui::open(
            Vec::new(),
            None,
            config,
            Default::default(),
            Default::default(),
        );
        // Asked for this selection (1), then refreshed (2) before 1 answered.
        (ui.req, ui.since) = (2, 1);
        let late = Update::Preview {
            req: 1,
            result: Err("first".into()),
        };
        ui.update(late);
        assert!(matches!(&ui.preview, Preview::Failed(w) if w == "first"));
        ui.update(Update::Preview {
            req: 2,
            result: Err("second".into()),
        });
        ui.update(Update::Preview {
            req: 1,
            result: Err("stale".into()),
        });
        assert!(matches!(&ui.preview, Preview::Failed(w) if w == "second"));
    }

    #[tokio::test]
    async fn opening_the_narrow_preview_asks_for_it_at_once() {
        let config = shux_core::config::ConfigHandle::load_or_default(std::path::Path::new(
            "/nonexistent/shux.toml",
        ));
        let mut ui = Ui::open(
            Vec::new(),
            None,
            config,
            Default::default(),
            Default::default(),
        );
        let row: Row = serde_json::from_value(serde_json::json!({
            "key": "k", "group": "need", "pane_id": "p", "window_id": "w",
            "session_id": "s", "session": "s", "window": "agent", "window_index": 1,
            "pane_index": 1, "panes_in_window": 1, "since": 1,
        }))
        .expect("a row");
        ui.screen = Screen::new(vec![Daemon {
            reach: screen::Reach::Live,
            instance: "i".into(),
            label: "api".into(),
            socket: "/nonexistent/shux.sock".into(),
            runtime_dir: "/nonexistent".into(),
            counts: Default::default(),
            rows: Vec::new(),
            overview: None,
            overview_fresh: false,
            overview_why: None,
            pid: 0,
            started_at_ms: 0,
        }]);
        ui.screen.listing("i", vec![row], Default::default());
        ui.follow(false);
        assert!(matches!(ui.preview, Preview::None));
        // The same row, now on screen: not a wait for the next refresh.
        ui.follow(true);
        assert!(matches!(ui.preview, Preview::Loading));
    }

    /// The everything view previews the pane selected in its tree, not the
    /// needs-you row left selected behind it.
    #[tokio::test]
    async fn the_everything_preview_follows_its_own_selection() {
        use everything::tests::{daemon, pane, select, session};
        let config = shux_core::config::ConfigHandle::load_or_default(std::path::Path::new(
            "/nonexistent/shux.toml",
        ));
        let mut ui = Ui::open(
            Vec::new(),
            None,
            config,
            Default::default(),
            Default::default(),
        );
        let row: Row = serde_json::from_value(serde_json::json!({
            "key": "k", "group": "need", "pane_id": "need-p", "window_id": "w",
            "session_id": "s", "session": "s", "window": "agent", "window_index": 1,
            "pane_index": 1, "panes_in_window": 1, "since": 1,
        }))
        .expect("a row");
        ui.screen = Screen::new(vec![daemon(
            "i",
            vec![session("s", vec![pane("tree-p", false, 0)], 0)],
        )]);
        ui.screen.listing("i", vec![row], Default::default());
        ui.screen.view = Showing::All;
        ui.screen.all.toggled.insert("s".into());
        select(
            &mut ui.screen,
            everything::NodeId::Pane("i".into(), "s".into(), "s-w".into(), "tree-p".into()),
        );
        ui.follow(true);
        assert!(matches!(ui.preview, Preview::Loading));
        assert_eq!(
            ui.preview_for,
            Some(("i".to_owned(), "all tree-p".to_owned()))
        );
    }

    /// A double click on the tree while the `i` prompt is open goes nowhere:
    /// the prompt holds the screen until it is answered or cancelled.
    #[tokio::test]
    async fn a_click_does_not_reach_the_tree_through_the_quiet_prompt() {
        use crossterm::event::{KeyModifiers, MouseEvent};
        use everything::tests::{daemon, pane, session};
        let config = shux_core::config::ConfigHandle::load_or_default(std::path::Path::new(
            "/nonexistent/shux.toml",
        ));
        let mut ui = Ui::open(
            Vec::new(),
            None,
            config,
            Default::default(),
            Default::default(),
        );
        ui.screen = everything::tests::all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        ui.screen.all.prompt = Some(everything::Prompt { text: "2h".into() });
        ui.hits = vec![(3, 1)];
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: 3,
            modifiers: KeyModifiers::NONE,
        });
        assert!(ui.event(click.clone()).is_none());
        assert!(ui.event(click).is_none(), "the double click went through");
        assert!(ui.screen.all.prompt.is_some());
    }
}
