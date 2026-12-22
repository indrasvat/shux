//! The screen's state and what each key does to it. Drawing and the daemons
//! are elsewhere: nothing here waits.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::words::{Group, Row};
use crate::registry::Counts;

/// One daemon, as the screen knows it.
#[derive(Debug, Clone)]
pub struct Daemon {
    pub instance: String,
    pub label: String,
    pub socket: PathBuf,
    pub runtime_dir: PathBuf,
    /// The registry's until the daemon answers, then its own.
    pub counts: Counts,
    pub reach: Reach,
    pub rows: Vec<Row>,
    /// The last `daemon.overview` it gave, kept while it is not answering.
    pub overview: Option<Box<crate::overview::Overview>>,
    /// The overview was read on the latest try.
    pub overview_fresh: bool,
    /// Why the latest try gave nothing.
    pub overview_why: Option<String>,
    /// From its registry entry: an overview read through older calls has none.
    pub pid: u32,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// Not answered yet.
    Checking,
    Live,
    /// Stopped answering, or never did; its rows are the last it gave.
    Silent,
    /// Its entry, or what answered on its socket, cannot be trusted.
    Refused(String),
}

/// What a key asks of the world outside the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    Close,
    Go {
        instance: String,
        row: Box<Row>,
    },
    Dismiss {
        instance: String,
        key: String,
    },
    Restore {
        instance: String,
        key: String,
    },
    /// Confirmed in a dialog: act on each, in order.
    Act(Vec<super::everything::Plan>),
}

/// A row by its daemon instance and key.
type RowId = (String, String);
type Listed = Vec<(RowId, Group)>;

/// How long a footer message stays without a key.
const FLASH_MS: u64 = 5_000;

#[derive(Debug, Default)]
pub struct Screen {
    pub daemons: Vec<Daemon>,
    selected: Option<(String, String)>,
    /// Where the selection was, for when its row goes.
    selected_at: usize,
    /// The person has moved the selection; until then it follows the top row.
    chosen: bool,
    /// A daemon took the chosen row away and another took its place.
    replaced: bool,
    pub filter: String,
    pub editing_filter: bool,
    /// The preview, full width, below 100 columns.
    pub preview_open: bool,
    undo: Vec<Dismissed>,
    /// Dismissals no listing has answered yet: a refused one puts its row back.
    unconfirmed: Vec<Dismissed>,
    /// A short message in the footer, and when a frame first showed it.
    pub(super) flash: Option<(String, Option<u64>)>,
    /// The flash is a jump's: the footer shows it alone.
    going: bool,
    /// First list line shown; kept by the drawing.
    pub scroll: usize,
    pub view: super::everything::View,
    pub all: super::everything::All,
}

/// A dismissal `u` can take back.
#[derive(Debug, Clone)]
struct Dismissed {
    instance: String,
    label: String,
    row: Row,
}

/// A row on the list, with its daemon.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub daemon: &'a Daemon,
    pub row: &'a Row,
}

impl Screen {
    pub fn new(daemons: Vec<Daemon>) -> Self {
        let mut s = Self {
            daemons,
            ..Self::default()
        };
        s.sort_daemons();
        s
    }

    fn sort_daemons(&mut self) {
        self.daemons
            .sort_by(|a, b| (&a.label, &a.instance).cmp(&(&b.label, &b.instance)));
    }

    /// Takes the registry's latest view: new daemons join as `Checking`,
    /// daemons it no longer lists leave with their rows.
    pub fn registry(&mut self, found: Vec<Daemon>) {
        let listed: std::collections::HashSet<String> =
            found.iter().map(|d| d.instance.clone()).collect();
        let mut kept = Vec::with_capacity(found.len());
        for d in found {
            // One this screen stopped stays gone while the registry lags.
            if self.all.stopping.contains(&d.instance)
                && !self.daemons.iter().any(|o| o.instance == d.instance)
            {
                continue;
            }
            match self.daemons.iter().position(|o| o.instance == d.instance) {
                Some(i) => {
                    let mut old = self.daemons.swap_remove(i);
                    if old.reach == Reach::Checking {
                        old.counts = d.counts;
                    }
                    if let Reach::Refused(_) = d.reach {
                        old.reach = d.reach;
                        old.rows.clear();
                    }
                    kept.push(old);
                }
                None => kept.push(d),
            }
        }
        // What is left are the daemons that stopped; one stopped from this
        // screen already said so.
        let ours = std::mem::take(&mut self.all.stopping);
        self.all.stopping = ours
            .iter()
            .filter(|i| listed.contains(*i))
            .cloned()
            .collect();
        let all = self.view == super::everything::View::All;
        if let Some(d) = self
            .daemons
            .iter()
            .find(|d| (all || !d.rows.is_empty()) && !ours.contains(&d.instance))
        {
            let n = d.rows.len();
            let label = super::words::clean(&d.label);
            // What the screen already says about this daemon (an action on
            // it that did not happen) outranks that it left.
            if all && self.flash().is_some_and(|f| f.starts_with(&label)) {
                self.daemons = kept;
                self.sort_daemons();
                self.reselect_after_change();
                return;
            }
            self.say(if all {
                format!("{label} has stopped")
            } else {
                format!(
                    "{label} has stopped; its {n} {} went with it",
                    if n == 1 { "row" } else { "rows" }
                )
            });
        }
        self.daemons = kept;
        self.sort_daemons();
        self.reselect_after_change();
    }

    /// A daemon this screen stopped leaves the list with the result.
    pub fn stopped(&mut self, instance: &str) {
        self.daemons.retain(|d| d.instance != instance);
        self.reselect_after_change();
        self.all_reselect();
    }

    pub fn say(&mut self, msg: String) {
        self.flash = Some((msg, None));
        self.going = false;
    }

    /// A jump is under way, saying `msg`; the next message ends it.
    pub fn going(&mut self, msg: String) {
        self.say(msg);
        self.going = true;
    }

    pub fn is_going(&self) -> bool {
        self.going
    }

    pub fn flash(&self) -> Option<&str> {
        self.flash.as_ref().map(|(m, _)| m.as_str())
    }

    /// Clears a footer message that frames have shown for [`FLASH_MS`].
    pub fn expire(&mut self, now_ms: u64) {
        match &mut self.flash {
            Some((_, seen @ None)) => *seen = Some(now_ms),
            Some((_, Some(at))) if !self.going && now_ms.saturating_sub(*at) >= FLASH_MS => {
                self.flash = None
            }
            _ => {}
        }
    }

    pub fn listing(&mut self, instance: &str, rows: Vec<Row>, counts: Counts) {
        if let Some(d) = self.daemons.iter_mut().find(|d| d.instance == instance) {
            d.rows = rows;
            d.counts = counts;
            d.reach = Reach::Live;
        }
        self.unconfirmed.retain(|u| u.instance != instance);
        self.reselect_after_change();
    }

    pub fn silent(&mut self, instance: &str) {
        if let Some(d) = self.daemons.iter_mut().find(|d| d.instance == instance) {
            d.reach = Reach::Silent;
        }
    }

    pub fn refused(&mut self, instance: &str, why: String) {
        if let Some(d) = self.daemons.iter_mut().find(|d| d.instance == instance) {
            d.reach = Reach::Refused(why);
            d.rows.clear();
        }
        self.reselect_after_change();
    }

    /// Every daemon has answered, or will not.
    pub fn settled(&self) -> bool {
        self.daemons.iter().all(|d| d.reach != Reach::Checking)
    }

    /// The rows the list shows, in order: needs first, longest waiting at the
    /// top; then failures and finishes, newest first.
    pub fn entries(&self) -> Vec<Entry<'_>> {
        let needle = self.filter.to_lowercase();
        let mut out: Vec<Entry<'_>> = self
            .daemons
            .iter()
            .flat_map(|daemon| daemon.rows.iter().map(move |row| Entry { daemon, row }))
            .filter(|e| needle.is_empty() || matches(e, &needle))
            .collect();
        out.sort_by(|a, b| {
            let since = match a.row.group {
                Group::Need => a.row.since.cmp(&b.row.since),
                _ => b.row.since.cmp(&a.row.since),
            };
            a.row
                .group
                .cmp(&b.row.group)
                .then(since)
                .then_with(|| a.daemon.label.cmp(&b.daemon.label))
                .then(a.row.window_index.cmp(&b.row.window_index))
                .then(a.row.pane_index.cmp(&b.row.pane_index))
        });
        out
    }

    pub fn selected_index(&self, entries: &[Entry<'_>]) -> Option<usize> {
        let (instance, key) = self.selected.as_ref()?;
        entries
            .iter()
            .position(|e| &e.daemon.instance == instance && &e.row.key == key)
    }

    pub fn selected(&self) -> Option<Entry<'_>> {
        let entries = self.entries();
        let i = self.selected_index(&entries)?;
        Some(entries[i])
    }

    /// Each listed row's daemon and key, its group, and which is selected.
    fn listed(&self) -> (Listed, Option<usize>) {
        let entries = self.entries();
        let at = self.selected_index(&entries);
        let keys = entries
            .iter()
            .map(|e| ((e.daemon.instance.clone(), e.row.key.clone()), e.row.group))
            .collect();
        (keys, at)
    }

    fn select(&mut self, listed: &[(RowId, Group)], i: usize) {
        if let Some((key, _)) = listed.get(i) {
            self.selected = Some(key.clone());
            self.selected_at = i;
        }
    }

    /// Keeps a selection on the list: the same row while it is there, else
    /// the row that took its place.
    /// Returns whether a chosen row was replaced by another.
    fn reselect(&mut self) -> bool {
        let (listed, at) = self.listed();
        match at {
            _ if !self.chosen && !listed.is_empty() => self.select(&listed, 0),
            Some(i) => self.selected_at = i,
            None if listed.is_empty() => self.selected = None,
            None => {
                self.select(&listed, self.selected_at.min(listed.len() - 1));
                return true;
            }
        }
        false
    }

    /// As `reselect`, after a daemon changed the list: Enter must not go to
    /// a row the person did not choose.
    fn reselect_after_change(&mut self) {
        if self.reselect() {
            self.replaced = true;
        }
    }

    fn step(&mut self, by: isize) {
        (self.chosen, self.replaced) = (true, false);
        let (listed, at) = self.listed();
        if listed.is_empty() {
            return;
        }
        let at = at.unwrap_or(0) as isize;
        self.select(
            &listed,
            (at + by).clamp(0, listed.len() as isize - 1) as usize,
        );
    }

    /// To the first row of the next (or previous) group, wrapping.
    fn next_group(&mut self, forward: bool) {
        (self.chosen, self.replaced) = (true, false);
        let (listed, at) = self.listed();
        let Some(at) = at else {
            return self.select(&listed, 0);
        };
        let firsts: Vec<usize> = (0..listed.len())
            .filter(|&i| i == 0 || listed[i].1 != listed[i - 1].1)
            .collect();
        let here = firsts
            .iter()
            .position(|&i| listed[i].1 == listed[at].1)
            .unwrap_or(0);
        let n = firsts.len();
        let to = if forward {
            firsts[(here + 1) % n]
        } else {
            firsts[(here + n - 1) % n]
        };
        self.select(&listed, to);
    }

    /// Selects the row at `i` of the list; a second click on it goes there.
    pub fn click(&mut self, i: usize, again: bool) -> Effect {
        let (listed, at) = self.listed();
        if at == Some(i) && again {
            return self.go();
        }
        (self.chosen, self.replaced) = (true, false);
        self.select(&listed, i);
        Effect::None
    }

    fn go(&mut self) -> Effect {
        if std::mem::take(&mut self.replaced) {
            self.say("The row you had has gone; Enter again goes to this one".into());
            return Effect::None;
        }
        let Some(e) = self.selected() else {
            return Effect::None;
        };
        if e.daemon.reach == Reach::Silent {
            let label = super::words::clean(&e.daemon.label);
            self.say(format!(
                "{label} is not answering; this row is the last it gave"
            ));
            return Effect::None;
        }
        Effect::Go {
            instance: e.daemon.instance.clone(),
            row: Box::new(e.row.clone()),
        }
    }

    pub fn key(&mut self, key: KeyEvent, page: usize, narrow: bool) -> Effect {
        self.flash = None;
        self.going = false;
        if self.editing_filter {
            match key.code {
                KeyCode::Enter => self.editing_filter = false,
                KeyCode::Esc => {
                    self.editing_filter = false;
                    self.filter.clear();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter.push(c);
                }
                _ => {}
            }
            self.reselect();
            return Effect::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return Effect::Close,
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::PageUp => self.step(-(page.max(1) as isize)),
            KeyCode::PageDown => self.step(page.max(1) as isize),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX / 2),
            KeyCode::Tab => self.next_group(true),
            KeyCode::BackTab => self.next_group(false),
            KeyCode::Enter => return self.go(),
            KeyCode::Right | KeyCode::Char('p') if narrow => {
                self.preview_open = self.selected().is_some();
            }
            KeyCode::Left if self.preview_open => self.preview_open = false,
            KeyCode::Char('/') => {
                self.editing_filter = true;
                self.preview_open = false;
            }
            KeyCode::Char('d') => {
                if let Some(e) = self.selected() {
                    let gone = Dismissed {
                        instance: e.daemon.instance.clone(),
                        label: e.daemon.label.clone(),
                        row: e.row.clone(),
                    };
                    let (instance, key) = (gone.instance.clone(), gone.row.key.clone());
                    self.hide(&instance, &key);
                    self.unconfirmed.push(gone.clone());
                    self.undo.push(gone);
                    return Effect::Dismiss { instance, key };
                }
            }
            KeyCode::Char('u') => match self.undo.pop() {
                Some(u) if self.daemons.iter().any(|d| d.instance == u.instance) => {
                    return Effect::Restore {
                        instance: u.instance,
                        key: u.row.key,
                    };
                }
                Some(u) => {
                    let label = super::words::clean(&u.label);
                    self.say(format!(
                        "{label} has restarted since; its dismissals are gone"
                    ));
                }
                None => self.say("Nothing to undo".into()),
            },
            KeyCode::Char('a') => {
                self.view = super::everything::View::All;
                self.all.from_need = true;
                self.all_reselect();
            }
            KeyCode::Char('q') => return Effect::Close,
            // One level at a time: the preview, then the filter, then the screen.
            KeyCode::Esc if self.preview_open => self.preview_open = false,
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.reselect();
            }
            KeyCode::Esc => return Effect::Close,
            _ => {}
        }
        Effect::None
    }

    /// The daemon did not take the dismissal of `key`: there is nothing to
    /// undo for it, and its row comes back unless a newer listing has spoken.
    pub fn not_dismissed(&mut self, key: &str, why: String) {
        self.undo.retain(|u| u.row.key != key);
        if let Some(i) = self.unconfirmed.iter().position(|u| u.row.key == key) {
            let u = self.unconfirmed.remove(i);
            // A refused daemon has no rows, and gets none back.
            if let Some(d) = self.daemons.iter_mut().find(|d| d.instance == u.instance)
                && !matches!(d.reach, Reach::Refused(_))
                && !d.rows.iter().any(|r| r.key == key)
            {
                d.rows.push(u.row);
            }
            self.reselect();
        }
        self.say(why);
    }

    /// Takes a dismissed row off the list before its daemon says so.
    fn hide(&mut self, instance: &str, key: &str) {
        if let Some(d) = self.daemons.iter_mut().find(|d| d.instance == instance) {
            d.rows.retain(|r| r.key != key);
        }
        self.reselect();
    }

    /// Totals across daemons, of what the list shows.
    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        if !self.settled() && self.filter.is_empty() {
            for d in &self.daemons {
                c.need += d.counts.need;
                c.fail += d.counts.fail;
                c.done += d.counts.done;
            }
            return c;
        }
        for e in self.entries() {
            match e.row.group {
                Group::Need => c.need += 1,
                Group::Fail => c.fail += 1,
                Group::Done => c.done += 1,
            }
        }
        c
    }
}

fn matches(e: &Entry<'_>, needle: &str) -> bool {
    let (one, two) = super::words::lines(e.row);
    [one, two, super::words::location(&e.daemon.label, e.row)]
        .iter()
        .any(|s| s.to_lowercase().contains(needle))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    pub(crate) fn row(key: &str, group: Group, since: u64, window: &str) -> Row {
        Row {
            key: key.into(),
            group,
            kind: None,
            app: None,
            text: Some(format!("row {key}")),
            command: None,
            exit_code: None,
            signal: None,
            pane_id: format!("pane-{key}"),
            window_id: "w".into(),
            session_id: "s".into(),
            session: "s".into(),
            window: window.into(),
            window_index: 1,
            pane_index: 1,
            panes_in_window: 1,
            program: None,
            since,
        }
    }

    pub(crate) fn daemon(instance: &str, label: &str, rows: Vec<Row>) -> Daemon {
        Daemon {
            instance: instance.into(),
            label: label.into(),
            socket: PathBuf::from(format!("/tmp/{label}.sock")),
            runtime_dir: PathBuf::from("/tmp"),
            counts: Counts::default(),
            reach: Reach::Live,
            rows,
            overview: None,
            overview_fresh: false,
            overview_why: None,
            pid: 0,
            started_at_ms: 0,
        }
    }

    fn keys(s: &Screen) -> Vec<String> {
        s.entries().iter().map(|e| e.row.key.clone()).collect()
    }

    fn selected_key(s: &Screen) -> Option<String> {
        s.selected().map(|e| e.row.key.clone())
    }

    fn two_daemons() -> Screen {
        let mut s = Screen::new(vec![
            daemon(
                "i2",
                "hub",
                vec![
                    row("n-old", Group::Need, 100, "agent"),
                    row("f-new", Group::Fail, 900, "tests"),
                ],
            ),
            daemon(
                "i1",
                "api",
                vec![
                    row("n-new", Group::Need, 500, "agent"),
                    row("d", Group::Done, 50, "agent"),
                    row("f-old", Group::Fail, 300, "build"),
                ],
            ),
        ]);
        s.reselect();
        s
    }

    #[test]
    fn needs_queue_oldest_first_across_daemons_then_newest_failures_then_done() {
        let s = two_daemons();
        assert_eq!(keys(&s), ["n-old", "n-new", "f-new", "f-old", "d"]);
        assert_eq!(selected_key(&s).as_deref(), Some("n-old"));
    }

    /// Daemons answer in any order: until the person moves, the top row is
    /// the selected one; after, a row arriving above never moves theirs.
    #[test]
    fn the_top_row_is_selected_until_the_person_moves() {
        let mut hub = daemon("i2", "hub", vec![row("late", Group::Need, 500, "agent")]);
        let api_rows = vec![
            row("early", Group::Need, 100, "agent"),
            row("f", Group::Fail, 300, "tests"),
        ];
        hub.reach = Reach::Live;
        let mut api = daemon("i1", "api", Vec::new());
        api.reach = Reach::Checking;
        let mut s = Screen::new(vec![hub, api]);
        s.reselect();
        assert_eq!(selected_key(&s).as_deref(), Some("late"));
        s.listing("i1", api_rows.clone(), Counts::default());
        assert_eq!(
            selected_key(&s).as_deref(),
            Some("early"),
            "the new top row"
        );

        s.key(press(KeyCode::Char('j')), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("late"));
        let mut more = api_rows;
        more.push(row("earliest", Group::Need, 50, "build"));
        s.listing("i1", more, Counts::default());
        assert_eq!(
            selected_key(&s).as_deref(),
            Some("late"),
            "the person's choice"
        );
    }

    #[test]
    fn arrows_and_jk_move_and_stop_at_the_ends() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Up), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("n-old"));
        s.key(press(KeyCode::Char('j')), 5, false);
        s.key(press(KeyCode::Down), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("f-new"));
        s.key(press(KeyCode::Char('k')), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("n-new"));
        s.key(press(KeyCode::Char('G')), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("d"));
        s.key(press(KeyCode::Down), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("d"));
        s.key(press(KeyCode::Char('g')), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("n-old"));
        s.key(press(KeyCode::Tab), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("f-new"));
        s.key(press(KeyCode::BackTab), 5, false);
        s.key(press(KeyCode::BackTab), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("d"));
    }

    #[test]
    fn enter_goes_to_the_selected_rows_pane_in_its_own_daemon() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Down), 5, false);
        match s.key(press(KeyCode::Enter), 5, false) {
            Effect::Go { instance, row } => {
                assert_eq!(instance, "i1");
                assert_eq!(row.pane_id, "pane-n-new");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_dismissed_row_leaves_at_once_and_undo_asks_for_it_back() {
        let mut s = two_daemons();
        assert_eq!(
            s.key(press(KeyCode::Char('d')), 5, false),
            Effect::Dismiss {
                instance: "i2".into(),
                key: "n-old".into()
            }
        );
        assert_eq!(keys(&s), ["n-new", "f-new", "f-old", "d"]);
        assert_eq!(selected_key(&s).as_deref(), Some("n-new"));
        s.key(press(KeyCode::Down), 5, false);
        s.key(press(KeyCode::Char('d')), 5, false);
        assert_eq!(
            s.key(press(KeyCode::Char('u')), 5, false),
            Effect::Restore {
                instance: "i2".into(),
                key: "f-new".into()
            }
        );
        assert_eq!(
            s.key(press(KeyCode::Char('u')), 5, false),
            Effect::Restore {
                instance: "i2".into(),
                key: "n-old".into()
            }
        );
        assert_eq!(s.key(press(KeyCode::Char('u')), 5, false), Effect::None);
        assert_eq!(s.flash(), Some("Nothing to undo"));
    }

    #[test]
    fn a_daemon_that_stops_says_its_rows_went_with_it() {
        let mut s = two_daemons();
        let api = s.daemons.iter().find(|d| d.label == "hub").cloned();
        s.registry(api.into_iter().collect());
        assert_eq!(s.flash(), Some("api has stopped; its 3 rows went with it"));
    }

    #[test]
    fn a_footer_message_leaves_on_its_own_after_frames_have_shown_it() {
        let mut s = two_daemons();
        let hub = s.daemons.iter().find(|d| d.label == "hub").cloned();
        s.registry(hub.into_iter().collect());
        // The clock starts at the first frame that shows it, not before.
        s.expire(50_000);
        s.expire(50_000 + FLASH_MS - 1);
        assert!(s.flash().is_some(), "gone before its time");
        s.expire(50_000 + FLASH_MS);
        assert_eq!(s.flash(), None);

        // A newer message starts its own clock.
        s.say("first".into());
        s.expire(60_000);
        s.say("second".into());
        s.expire(60_000 + FLASH_MS);
        assert_eq!(s.flash(), Some("second"));
    }

    #[test]
    fn enter_on_a_daemon_that_is_not_answering_says_so_at_once() {
        let mut s = two_daemons();
        s.silent("i2");
        assert_eq!(s.selected().map(|e| e.row.key.as_str()), Some("n-old"));
        assert_eq!(s.key(press(KeyCode::Enter), 5, false), Effect::None);
        assert_eq!(
            s.flash(),
            Some("hub is not answering; this row is the last it gave")
        );
    }

    #[test]
    fn enter_after_the_chosen_row_went_away_does_not_go_to_its_neighbour() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Down), 5, false);
        let gone = selected_key(&s).expect("a selection");
        let hub = s.daemons.iter().find(|d| d.label == "hub").cloned();
        let mut api = s
            .daemons
            .iter()
            .find(|d| d.label == "api")
            .cloned()
            .expect("api");
        api.rows.retain(|r| r.key != gone);
        let hub_rows = hub.map(|h| h.rows).unwrap_or_default();
        s.listing(
            "i2",
            hub_rows.into_iter().filter(|r| r.key != gone).collect(),
            Counts::default(),
        );
        s.listing("i1", api.rows, Counts::default());
        assert_eq!(s.key(press(KeyCode::Enter), 5, false), Effect::None);
        assert_eq!(
            s.flash(),
            Some("The row you had has gone; Enter again goes to this one")
        );
        assert!(matches!(
            s.key(press(KeyCode::Enter), 5, false),
            Effect::Go { .. }
        ));
    }

    #[test]
    fn a_failed_dismissal_never_brings_a_row_back_to_a_refused_daemon() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Char('d')), 5, false);
        s.refused("i2", "its socket is served by uid 0".into());
        s.not_dismissed("n-old", "Not dismissed: hub refused".into());
        assert!(!keys(&s).iter().any(|key| key == "n-old"), "{:?}", keys(&s));
    }

    #[test]
    fn a_dismissal_the_daemon_refused_brings_the_row_back_with_nothing_to_undo() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Char('d')), 5, false);
        assert!(!keys(&s).iter().any(|key| key == "n-old"));
        s.not_dismissed("n-old", "Not dismissed: hub is not answering".into());
        assert!(keys(&s).iter().any(|key| key == "n-old"), "{:?}", keys(&s));
        assert_eq!(s.flash(), Some("Not dismissed: hub is not answering"));
        assert_eq!(s.key(press(KeyCode::Char('u')), 5, false), Effect::None);
        assert_eq!(s.flash(), Some("Nothing to undo"));
    }

    #[test]
    fn a_refused_dismissal_does_not_bring_back_a_row_a_newer_listing_dropped() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Char('d')), 5, false);
        s.listing(
            "i2",
            vec![row("f-new", Group::Fail, 900, "tests")],
            Counts::default(),
        );
        s.not_dismissed("n-old", "Not dismissed: hub is not answering".into());
        assert!(!keys(&s).iter().any(|key| key == "n-old"), "{:?}", keys(&s));
    }

    #[test]
    fn a_refused_dismissal_already_undone_still_brings_the_row_back() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Char('d')), 5, false);
        assert!(matches!(
            s.key(press(KeyCode::Char('u')), 5, false),
            Effect::Restore { .. }
        ));
        s.not_dismissed("n-old", "Not dismissed: hub is not answering".into());
        assert!(keys(&s).iter().any(|key| key == "n-old"), "{:?}", keys(&s));
    }

    #[test]
    fn undo_for_a_daemon_that_restarted_says_so() {
        let mut s = Screen::new(vec![daemon(
            "i1",
            "api",
            vec![row("k", Group::Done, 1, "w")],
        )]);
        s.key(press(KeyCode::Down), 5, false);
        s.key(press(KeyCode::Char('d')), 5, false);
        s.registry(vec![daemon(
            "i9",
            "api",
            vec![row("k", Group::Done, 1, "w")],
        )]);
        assert_eq!(s.key(press(KeyCode::Char('u')), 5, false), Effect::None);
        assert_eq!(
            s.flash(),
            Some("api has restarted since; its dismissals are gone")
        );
    }

    #[test]
    fn typing_a_filter_is_text_and_esc_unwinds_one_level_at_a_time() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Char('/')), 5, true);
        for c in "build q".chars() {
            assert_eq!(s.key(press(KeyCode::Char(c)), 5, true), Effect::None);
        }
        assert_eq!(s.filter, "build q");
        s.key(press(KeyCode::Backspace), 5, true);
        s.key(press(KeyCode::Backspace), 5, true);
        assert_eq!(keys(&s), ["f-old"]);
        s.key(press(KeyCode::Enter), 5, true);
        assert!(!s.editing_filter);
        s.key(press(KeyCode::Char('p')), 5, true);
        assert!(s.preview_open);
        assert_eq!(s.key(press(KeyCode::Esc), 5, true), Effect::None);
        assert!(!s.preview_open);
        assert_eq!(s.key(press(KeyCode::Esc), 5, true), Effect::None);
        assert_eq!(keys(&s).len(), 5);
        assert_eq!(s.key(press(KeyCode::Esc), 5, true), Effect::Close);
        // Esc while typing clears the filter and stays.
        s.key(press(KeyCode::Char('/')), 5, true);
        s.key(press(KeyCode::Char('x')), 5, true);
        assert_eq!(s.key(press(KeyCode::Esc), 5, true), Effect::None);
        assert!(s.filter.is_empty() && !s.editing_filter);
        assert_eq!(s.key(press(KeyCode::Char('q')), 5, true), Effect::Close);
    }

    #[test]
    fn the_selection_stays_on_its_row_and_moves_on_when_the_row_goes() {
        let mut s = two_daemons();
        s.key(press(KeyCode::Down), 5, false);
        s.key(press(KeyCode::Down), 5, false);
        assert_eq!(selected_key(&s).as_deref(), Some("f-new"));
        // A newer need arrives above it: the selection stays on f-new.
        s.listing(
            "i1",
            vec![
                row("n-new", Group::Need, 500, "agent"),
                row("n-newer", Group::Need, 600, "agent"),
                row("f-old", Group::Fail, 300, "build"),
            ],
            Counts::default(),
        );
        assert_eq!(selected_key(&s).as_deref(), Some("f-new"));
        // f-new's pane went away: the row now in its place is selected.
        s.listing(
            "i2",
            vec![row("n-old", Group::Need, 100, "agent")],
            Counts::default(),
        );
        assert_eq!(selected_key(&s).as_deref(), Some("f-old"));
        s.listing("i1", vec![], Counts::default());
        s.listing("i2", vec![], Counts::default());
        assert_eq!(selected_key(&s), None);
        assert_eq!(s.key(press(KeyCode::Enter), 5, false), Effect::None);
    }

    #[test]
    fn header_counts_are_the_registrys_until_every_daemon_answers() {
        let mut d = daemon("i1", "api", vec![]);
        d.reach = Reach::Checking;
        d.counts = Counts {
            need: 2,
            fail: 1,
            done: 0,
        };
        let mut s = Screen::new(vec![d, daemon("i2", "hub", vec![])]);
        assert!(!s.settled());
        assert_eq!(s.counts().need, 2);
        s.listing(
            "i1",
            vec![row("n", Group::Need, 1, "agent")],
            Counts::default(),
        );
        assert!(s.settled());
        assert_eq!((s.counts().need, s.counts().fail), (1, 0));
        // A daemon that stops answering keeps its last rows.
        s.silent("i1");
        assert_eq!(keys(&s), ["n"]);
        assert_eq!(s.daemons[0].reach, Reach::Silent);
    }

    #[test]
    fn the_registry_adds_new_daemons_and_drops_gone_ones_with_their_rows() {
        let mut s = two_daemons();
        let mut fresh = daemon("i3", "new", vec![]);
        fresh.reach = Reach::Checking;
        s.registry(vec![daemon("i1", "api", vec![]), fresh]);
        assert_eq!(
            s.daemons
                .iter()
                .map(|d| d.label.as_str())
                .collect::<Vec<_>>(),
            ["api", "new"]
        );
        // i1 kept the rows it had answered with.
        assert_eq!(keys(&s), ["n-new", "f-old", "d"]);
        assert!(!s.settled());
    }
}
