//! The everything view: every daemon's sessions, windows and panes as one
//! folding tree, and the detach, stop and kill actions on them. Nothing here
//! waits; the actions themselves run in `act`.

use std::collections::{BTreeSet, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::screen::{Daemon, Effect, Reach, Screen};
use super::words::{self, Group, Row};
use crate::overview::{Pane, Session, Window};

/// Which list the screen shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Need,
    All,
}

/// A tree row, by ids: `(instance, session, window, pane)` as deep as it goes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeId {
    Daemon(String),
    Session(String, String),
    Window(String, String, String),
    Pane(String, String, String, String),
}

impl NodeId {
    pub fn instance(&self) -> &str {
        match self {
            Self::Daemon(i) | Self::Session(i, _) | Self::Window(i, ..) | Self::Pane(i, ..) => i,
        }
    }

    fn parent(&self) -> Option<NodeId> {
        match self {
            Self::Daemon(_) => None,
            Self::Session(i, _) => Some(Self::Daemon(i.clone())),
            Self::Window(i, s, _) => Some(Self::Session(i.clone(), s.clone())),
            Self::Pane(i, s, w, _) => Some(Self::Window(i.clone(), s.clone(), w.clone())),
        }
    }
}

/// A tree row with what it shows.
#[derive(Debug, Clone, Copy)]
pub enum Node<'a> {
    Daemon(&'a Daemon),
    Session(&'a Daemon, &'a Session),
    Window(&'a Daemon, &'a Session, &'a Window),
    Pane(&'a Daemon, &'a Session, &'a Window, &'a Pane),
}

impl<'a> Node<'a> {
    pub fn id(&self) -> NodeId {
        match *self {
            Node::Daemon(d) => NodeId::Daemon(d.instance.clone()),
            Node::Session(d, s) => NodeId::Session(d.instance.clone(), s.id.clone()),
            Node::Window(d, s, w) => NodeId::Window(d.instance.clone(), s.id.clone(), w.id.clone()),
            Node::Pane(d, s, w, p) => {
                NodeId::Pane(d.instance.clone(), s.id.clone(), w.id.clone(), p.id.clone())
            }
        }
    }

    pub fn daemon(&self) -> &'a Daemon {
        match *self {
            Node::Daemon(d) | Node::Session(d, _) | Node::Window(d, ..) | Node::Pane(d, ..) => d,
        }
    }

    pub fn session(&self) -> Option<&'a Session> {
        match *self {
            Node::Daemon(_) => None,
            Node::Session(_, s) | Node::Window(_, s, _) | Node::Pane(_, s, ..) => Some(s),
        }
    }

    pub fn depth(&self) -> u16 {
        match self {
            Node::Daemon(_) => 0,
            Node::Session(..) => 1,
            Node::Window(..) => 2,
            Node::Pane(..) => 3,
        }
    }
}

/// Where the screen was opened from.
#[derive(Debug, Clone, Default)]
pub struct Here {
    /// The attach's session, for `Prefix a`.
    pub session: Option<String>,
    /// The pane `shux attention` runs in (`SHUX_PANE_ID`).
    pub pane: Option<String>,
}

impl Here {
    pub fn is(&self, s: &Session) -> bool {
        self.session.as_deref() == Some(s.id.as_str())
            || self
                .pane
                .as_deref()
                .is_some_and(|p| s.panes().any(|x| x.id == p))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Detach,
    Stop,
    Kill,
    /// `U`: `daemon upgrade --when-idle`; nothing ends.
    Upgrade,
}

impl Action {
    pub fn verb(self) -> &'static str {
        match self {
            Action::Detach => "Detach",
            Action::Stop => "Stop",
            Action::Kill => "Kill",
            Action::Upgrade => "Upgrade",
        }
    }
}

/// What one action reaches, in one daemon: ids with the version each had
/// when confirmed, which the daemon checks again as it acts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// `S`: the daemon itself.
    Daemon,
    Sessions(Vec<(String, u64)>),
    Window(String, u64),
    Pane(String, u64),
}

impl Scope {
    fn has_session(&self, id: &str) -> bool {
        matches!(self, Scope::Daemon)
            || matches!(self, Scope::Sessions(s) if s.iter().any(|(i, _)| i == id))
    }
}

/// One action on one daemon, with exactly what it ends as confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub action: Action,
    pub instance: String,
    pub label: String,
    pub socket: std::path::PathBuf,
    pub runtime_dir: std::path::PathBuf,
    pub scope: Scope,
    pub ends: Ends,
}

/// The panes that die, each with what it ran, and the clients let go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ends {
    pub panes: std::collections::BTreeMap<String, String>,
    pub clients: BTreeSet<String>,
}

/// One line of a dialog's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub depth: u16,
    pub text: String,
    /// An agent pane, a running command, a session someone is attached to.
    pub warn: bool,
}

/// A confirmation over the screen.
#[derive(Debug, Clone)]
pub struct Dialog {
    pub action: Action,
    pub title: String,
    /// The session the screen was opened from is in it.
    pub here: bool,
    pub items: Vec<Item>,
    /// Protected sessions a bulk kill leaves alone.
    pub kept: Vec<String>,
    pub consequence: String,
    /// The text to type before Enter confirms; `y` otherwise.
    pub needs: Option<String>,
    pub typed: String,
    pub scroll: usize,
    /// List rows the dialog has room for; set by [`Dialog::fit`].
    pub room: usize,
    /// Columns a list line at depth 0 has; 0 leaves lines whole.
    pub width: u16,
    /// List rows from the top drawn so far.
    pub seen: usize,
    pub plans: Vec<Plan>,
}

impl Dialog {
    /// The list as rows `width` wide: a longer line goes on below, indented,
    /// broken between words (inside one only when it alone is too wide),
    /// every character but the spaces at a break kept.
    pub fn rows_at(&self, width: u16) -> Vec<Item> {
        let mut rows = Vec::new();
        for item in &self.items {
            let (mut rest, mut depth) = (item.text.as_str(), item.depth);
            loop {
                let (head, tail) = if width == 0 {
                    (rest, "")
                } else {
                    split_row(rest, width.saturating_sub(depth * 2))
                };
                rows.push(Item {
                    depth,
                    text: head.to_owned(),
                    warn: item.warn,
                });
                if tail.is_empty() {
                    break;
                }
                (rest, depth) = (tail, item.depth + 1);
            }
        }
        rows
    }

    fn rows(&self) -> usize {
        self.rows_at(self.width).len()
    }

    /// List rows drawn at `scroll`: while rows remain below, the last row
    /// holds the "more below" marker instead.
    pub fn visible(&self) -> usize {
        if self.scroll + self.room >= self.rows() {
            self.room
        } else {
            self.room.saturating_sub(1)
        }
    }

    /// Takes the room the drawing has, and counts what it shows as read.
    pub fn fit(&mut self, room: usize) {
        self.room = room;
        self.scroll = self.scroll.min(self.rows().saturating_sub(room));
        if self.scroll <= self.seen {
            self.seen = self.seen.max(self.scroll + self.visible());
        }
    }

    /// Every row of the list has been on screen.
    pub fn seen_all(&self) -> bool {
        self.seen >= self.rows()
    }
}

/// The quiet-duration prompt behind `i`.
#[derive(Debug, Clone, Default)]
pub struct Prompt {
    pub text: String,
}

/// The everything view's own state.
#[derive(Debug, Default)]
pub struct All {
    /// Daemons and windows folded by hand.
    pub folded: HashSet<String>,
    /// Sessions unfolded by hand, or folded where they start open.
    pub toggled: HashSet<String>,
    pub selected: Option<NodeId>,
    selected_at: usize,
    /// The selection was moved by hand.
    moved: bool,
    /// Opened with `a` from the needs-you view: Esc goes back there.
    pub from_need: bool,
    /// Daemons a confirmed stop is ending: their leaving is no news.
    pub stopping: HashSet<String>,
    /// Confirmed actions not yet ended: q and Esc wait for them.
    pub acting: usize,
    /// Per daemon, the newest overview read shown (see [`Screen::overview`]).
    pub reads: std::collections::HashMap<String, u64>,
    pub marks: BTreeSet<(String, String)>,
    pub dialog: Option<Dialog>,
    pub prompt: Option<Prompt>,
    pub filter: String,
    pub editing_filter: bool,
    pub scroll: usize,
    pub here: Here,
}

/// Default for `i`.
const QUIET_DEFAULT: &str = "2h";

impl All {
    fn session_open(&self, s: &Session) -> bool {
        // The session you are in starts open; others start folded.
        self.here.is(s) != self.toggled.contains(&s.id)
    }
}

impl Screen {
    /// A daemon's overview, or why its latest read gave none: the last one
    /// read stays, marked stale.
    /// `read` orders the reads by when they began: an older one than shown
    /// is dropped, so it cannot bring back what an act ended.
    pub fn overview(
        &mut self,
        instance: &str,
        result: Result<Box<crate::overview::Overview>, String>,
        read: u64,
    ) {
        let last = self.all.reads.entry(instance.to_owned()).or_default();
        if read < *last {
            return;
        }
        *last = read;
        if let Some(d) = self.daemons.iter_mut().find(|d| d.instance == instance) {
            match result {
                Ok(mut ov) => {
                    if ov.legacy.is_some() {
                        ov.label.clone_from(&d.label);
                        ov.pid = d.pid;
                        ov.started_at_ms = d.started_at_ms;
                    }
                    d.overview = Some(ov);
                    d.overview_fresh = true;
                    d.overview_why = None;
                }
                Err(why) => {
                    d.overview_fresh = false;
                    d.overview_why = Some(why);
                }
            }
        }
        self.all_reselect();
    }

    /// The tree as the list shows it: folds kept, unless a filter is on, when
    /// every match shows with the rows above it.
    pub fn nodes(&self) -> Vec<Node<'_>> {
        let a = &self.all;
        let needle = a.filter.to_lowercase();
        let mut out = Vec::new();
        for d in &self.daemons {
            let Some(ov) = d.overview.as_deref() else {
                if needle.is_empty() || d.label.to_lowercase().contains(&needle) {
                    out.push(Node::Daemon(d));
                }
                continue;
            };
            let at = out.len();
            out.push(Node::Daemon(d));
            if !needle.is_empty() {
                let label_hit = d.label.to_lowercase().contains(&needle);
                for s in &ov.sessions {
                    let s_hit = label_hit || s.name.to_lowercase().contains(&needle);
                    let s_at = out.len();
                    out.push(Node::Session(d, s));
                    for w in &s.windows {
                        let w_hit = s_hit || w.name.to_lowercase().contains(&needle);
                        let w_at = out.len();
                        out.push(Node::Window(d, s, w));
                        for p in &w.panes {
                            if w_hit || pane_text(p).to_lowercase().contains(&needle) {
                                out.push(Node::Pane(d, s, w, p));
                            }
                        }
                        if out.len() == w_at + 1 && !w_hit {
                            out.pop();
                        }
                    }
                    if out.len() == s_at + 1 && !s_hit {
                        out.pop();
                    }
                }
                if out.len() == at + 1 && !label_hit {
                    out.pop();
                }
                continue;
            }
            if a.folded.contains(&d.instance) {
                continue;
            }
            for s in &ov.sessions {
                out.push(Node::Session(d, s));
                if !a.session_open(s) {
                    continue;
                }
                for w in &s.windows {
                    out.push(Node::Window(d, s, w));
                    if a.folded.contains(&w.id) {
                        continue;
                    }
                    out.extend(w.panes.iter().map(|p| Node::Pane(d, s, w, p)));
                }
            }
        }
        out
    }

    /// Whether what `id` names is still in the last overview read.
    fn exists(&self, id: &NodeId) -> bool {
        let Some(ov) = self
            .daemons
            .iter()
            .find(|d| d.instance == id.instance())
            .and_then(|d| d.overview.as_deref())
        else {
            return false;
        };
        let windows = || ov.sessions.iter().flat_map(|s| &s.windows);
        match id {
            NodeId::Daemon(_) => true,
            NodeId::Session(_, s) => ov.sessions.iter().any(|x| x.id == *s),
            NodeId::Window(_, _, w) => windows().any(|x| x.id == *w),
            NodeId::Pane(.., p) => windows().flat_map(|w| &w.panes).any(|x| x.id == *p),
        }
    }

    pub fn all_selected_index(&self, nodes: &[Node<'_>]) -> Option<usize> {
        let sel = self.all.selected.as_ref()?;
        nodes.iter().position(|n| &n.id() == sel)
    }

    pub fn all_selected(&self) -> Option<Node<'_>> {
        let nodes = self.nodes();
        let i = self.all_selected_index(&nodes)?;
        Some(nodes[i])
    }

    /// Keeps the selection on the tree: the same row while it shows, else
    /// the row now where it was.
    pub fn all_reselect(&mut self) {
        let nodes = self.nodes();
        let ids: Vec<NodeId> = nodes.iter().map(Node::id).collect();
        // Until a move, the selection is the session the screen was opened from.
        let here = (!self.all.moved)
            .then(|| {
                nodes
                    .iter()
                    .position(|n| matches!(n, Node::Session(_, s) if self.all.here.is(s)))
            })
            .flatten();
        drop(nodes);
        if let Some(i) = here {
            self.all.selected = Some(ids[i].clone());
            self.all.selected_at = i;
            return;
        }
        match self
            .all
            .selected
            .as_ref()
            .and_then(|s| ids.iter().position(|i| i == s))
        {
            Some(i) => self.all.selected_at = i,
            None if ids.is_empty() => self.all.selected = None,
            None => {
                // A row folded away hands the selection to what holds it; a
                // row that ended, to the row now in its place.
                let hidden = self.all.selected.as_ref().is_some_and(|s| self.exists(s));
                let holder = std::iter::successors(
                    self.all.selected.as_ref().and_then(NodeId::parent),
                    NodeId::parent,
                )
                .filter(|_| hidden)
                .find_map(|p| ids.iter().position(|i| *i == p).map(|i| (i, p)));
                if let Some((i, id)) = holder {
                    self.all.selected = Some(id);
                    self.all.selected_at = i;
                    return;
                }
                // Ended: its next sibling, else its previous one, else what held it.
                let parent = self.all.selected.as_ref().and_then(NodeId::parent);
                let at = self.all.selected_at.min(ids.len() - 1);
                let sibling = |i: usize| ids[i].parent() == parent;
                let i = if sibling(at) {
                    at
                } else if at > 0 && sibling(at - 1) {
                    at - 1
                } else {
                    std::iter::successors(parent, NodeId::parent)
                        .find_map(|p| ids.iter().position(|i| *i == p))
                        .unwrap_or(at)
                };
                self.all.selected = Some(ids[i].clone());
                self.all.selected_at = i;
            }
        }
    }

    fn all_step(&mut self, by: isize) {
        self.all.moved = true;
        let ids: Vec<NodeId> = self.nodes().iter().map(Node::id).collect();
        if ids.is_empty() {
            return;
        }
        let at = self.all_selected_index(&self.nodes()).unwrap_or(0) as isize;
        let i = (at + by).clamp(0, ids.len() as isize - 1) as usize;
        self.all.selected = Some(ids[i].clone());
        self.all.selected_at = i;
    }

    pub fn all_click(&mut self, i: usize, again: bool) -> Effect {
        self.all.moved = true;
        let ids: Vec<NodeId> = self.nodes().iter().map(Node::id).collect();
        let Some(id) = ids.get(i) else {
            return Effect::None;
        };
        if again && self.all.selected.as_ref() == Some(id) {
            return self.all_enter();
        }
        self.all.selected = Some(id.clone());
        self.all.selected_at = i;
        Effect::None
    }

    /// Folds (`false`) or unfolds the selected row; folding a leaf goes to
    /// the row above it in the tree.
    fn fold(&mut self, open: bool) {
        self.all.moved = true;
        let Some(node) = self.all_selected() else {
            return;
        };
        let id = node.id();
        let parent = id.parent();
        let is_open = match node {
            Node::Daemon(d) => d.overview.is_some() && !self.all.folded.contains(&d.instance),
            Node::Session(_, s) => self.all.session_open(s),
            Node::Window(_, _, w) => !self.all.folded.contains(&w.id),
            Node::Pane(..) => false,
        };
        match (&id, open) {
            (NodeId::Pane(..), true) => {}
            (NodeId::Pane(..), false) => self.all.selected = parent,
            (_, false) if !is_open => self.all.selected = parent.or(Some(id)),
            (_, _) if is_open == open => {
                if open {
                    self.all_step(1);
                }
            }
            (NodeId::Session(_, sid), _) => toggle(&mut self.all.toggled, sid),
            (NodeId::Daemon(i), _) => toggle(&mut self.all.folded, i),
            (NodeId::Window(_, _, wid), _) => toggle(&mut self.all.folded, wid),
        }
        self.all_reselect();
    }

    fn all_enter(&mut self) -> Effect {
        let Some(node) = self.all_selected() else {
            return Effect::None;
        };
        let (d, s, w, p) = match node {
            Node::Daemon(_) => {
                let open = !self.all.folded.contains(node.daemon().instance.as_str());
                self.fold(!open);
                return Effect::None;
            }
            Node::Session(d, s) => {
                let Some(w) = s.windows.iter().find(|w| w.active).or(s.windows.first()) else {
                    return Effect::None;
                };
                (d, s, w, active_pane(w))
            }
            Node::Window(d, s, w) => (d, s, w, active_pane(w)),
            Node::Pane(d, s, w, p) => (d, s, w, Some(p)),
        };
        let Some(p) = p else { return Effect::None };
        if let Some(why) = cannot_act(d) {
            self.say(format!("{why}; nothing was done"));
            return Effect::None;
        }
        Effect::Go {
            instance: d.instance.clone(),
            row: Box::new(row_for(s, w, p)),
        }
    }

    /// A key in the everything view.
    pub fn all_key(&mut self, key: KeyEvent, page: usize) -> Effect {
        self.flash = None;
        if self.all.dialog.is_some() {
            return self.dialog_key(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(prompt) = &mut self.all.prompt {
            match key.code {
                KeyCode::Esc => self.all.prompt = None,
                KeyCode::Backspace => {
                    prompt.text.pop();
                }
                KeyCode::Char('u') if ctrl => prompt.text.clear(),
                // A duration that does not parse stays to be fixed.
                KeyCode::Enter => {
                    if parse_duration(&prompt.text).is_some() {
                        let text = std::mem::take(&mut prompt.text);
                        self.all.prompt = None;
                        self.mark_quiet(&text);
                    } else {
                        let text = words::clean(&prompt.text);
                        self.say(format!(
                            "Not a duration: \"{text}\"; a whole number and s, m, h or d"
                        ));
                    }
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() && prompt.text.len() < 12 => {
                    prompt.text.push(c);
                }
                _ => {}
            }
            return Effect::None;
        }
        if self.all.editing_filter {
            match key.code {
                KeyCode::Enter => self.all.editing_filter = false,
                KeyCode::Esc => {
                    self.all.editing_filter = false;
                    self.all.filter.clear();
                }
                KeyCode::Backspace => {
                    self.all.filter.pop();
                }
                KeyCode::Char('u') if ctrl => self.all.filter.clear(),
                KeyCode::Char(c) if !ctrl => {
                    self.all.filter.push(c);
                }
                _ => {}
            }
            // Typing puts the cursor on the first row that is itself a match,
            // else on the first session.
            if !self.all.filter.is_empty() {
                let needle = self.all.filter.to_lowercase();
                let nodes = self.nodes();
                let first = nodes
                    .iter()
                    .find(|n| own_text(n).to_lowercase().contains(&needle))
                    .or_else(|| nodes.iter().find(|n| matches!(n, Node::Session(..))))
                    .or(nodes.first())
                    .map(Node::id);
                drop(nodes);
                if first.is_some() {
                    self.all.selected = first;
                    self.all.moved = true;
                }
            }
            self.all_reselect();
            return Effect::None;
        }
        match key.code {
            KeyCode::Char('c') if ctrl => return Effect::Close,
            KeyCode::Char('a') => {
                // Marks never follow you out of the view they were made in.
                self.all.marks.clear();
                self.all.from_need = false;
                self.view = View::Need;
            }
            KeyCode::Up | KeyCode::Char('k') => self.all_step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.all_step(1),
            KeyCode::PageUp => self.all_step(-(page.max(1) as isize)),
            KeyCode::PageDown => self.all_step(page.max(1) as isize),
            KeyCode::Home | KeyCode::Char('g') => self.all_step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.all_step(isize::MAX / 2),
            KeyCode::Left | KeyCode::Char('h') => self.fold(false),
            KeyCode::Right | KeyCode::Char('l') => self.fold(true),
            KeyCode::Enter => return self.all_enter(),
            KeyCode::Char(' ') if key.kind != crossterm::event::KeyEventKind::Repeat => {
                self.toggle_mark()
            }
            KeyCode::Char('i') => {
                self.all.prompt = Some(Prompt {
                    text: QUIET_DEFAULT.into(),
                })
            }
            KeyCode::Char('/') => self.all.editing_filter = true,
            KeyCode::Char('D') => self.open_dialog(Action::Detach),
            KeyCode::Char('S') => self.open_dialog(Action::Stop),
            KeyCode::Char('K') => self.open_dialog(Action::Kill),
            KeyCode::Char('U') => self.open_dialog(Action::Upgrade),
            KeyCode::Char('q') => return self.all_close(),
            KeyCode::Esc if !self.all.marks.is_empty() => {
                self.all.marks.clear();
                self.say("Marks cleared".into());
            }
            KeyCode::Esc if !self.all.filter.is_empty() => {
                self.all.filter.clear();
                self.all_reselect();
            }
            KeyCode::Esc if self.all.from_need => {
                self.all.from_need = false;
                self.view = View::Need;
            }
            KeyCode::Esc => return self.all_close(),
            _ => {}
        }
        Effect::None
    }

    /// Closes, unless a confirmed action has not said how it ended yet.
    fn all_close(&mut self) -> Effect {
        if self.all.acting > 0 {
            self.say("Still carrying out what you confirmed; q closes once it ends".into());
            return Effect::None;
        }
        Effect::Close
    }

    fn toggle_mark(&mut self) {
        let Some(node) = self.all_selected() else {
            return;
        };
        // A daemon's mark has no session: S or U then act on every one marked.
        let key = match (node, node.session()) {
            (Node::Daemon(d), _) => (d.instance.clone(), String::new()),
            (_, Some(s)) => (node.daemon().instance.clone(), s.id.clone()),
            (_, None) => {
                self.say("Space marks a session or a daemon; move onto one".into());
                return;
            }
        };
        if !self.all.marks.remove(&key) {
            self.all.marks.insert(key);
        }
    }

    /// Marks every session quiet at least `text` that runs nothing: each
    /// pane at its prompt, no agent, nobody attached, no link, no recording.
    fn mark_quiet(&mut self, text: &str) {
        let Some(at_least) = parse_duration(text) else {
            self.say(format!(
                "Not a duration: \"{}\" (try 30m, 2h, 1d)",
                words::clean(text)
            ));
            return;
        };
        // A filter on screen limits it to the sessions it shows.
        let shown: Option<HashSet<(String, String)>> = (!self.all.filter.is_empty()).then(|| {
            self.nodes()
                .iter()
                .filter_map(|n| match n {
                    Node::Session(d, s) => Some((d.instance.clone(), s.id.clone())),
                    _ => None,
                })
                .collect()
        });
        let mut found = Vec::new();
        for d in self.daemons.iter().filter(|d| cannot_act(d).is_none()) {
            let Some(ov) = d.overview.as_deref() else {
                continue;
            };
            for s in &ov.sessions {
                let key = (d.instance.clone(), s.id.clone());
                let shared = ov.shares.links.iter().any(|l| l.session_id == s.id);
                let still = s.quiet_ms() >= at_least
                    && s.clients.is_empty()
                    && !shared
                    && !self.all.here.is(s)
                    && s.panes().all(quiet_eligible)
                    && shown.as_ref().is_none_or(|v| v.contains(&key));
                if still {
                    found.push(key);
                }
            }
        }
        let mut n = 0;
        for key in found {
            n += usize::from(self.all.marks.insert(key));
        }
        let text = words::clean(text);
        let among = if shown.is_some() {
            " the filter shows"
        } else {
            ""
        };
        self.say(match n {
            0 => format!("No session{among} running nothing has been quiet {text} or more"),
            1 => format!("Marked 1 session{among} quiet {text}+ with nothing running · K kills"),
            n => format!("Marked {n} sessions{among} quiet {text}+ with nothing running · K kills"),
        });
    }

    fn open_dialog(&mut self, action: Action) {
        match self.build_dialog(action) {
            Ok(d) => self.all.dialog = Some(d),
            Err(why) => self.say(why),
        }
    }

    fn dialog_key(&mut self, key: KeyEvent) -> Effect {
        let Some(d) = &mut self.all.dialog else {
            return Effect::None;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let last = d.rows().saturating_sub(d.room);
        // With no line of the list drawn, nothing scrolls: reading stays honest.
        let step = d.visible();
        let to = match key.code {
            KeyCode::Up => Some(d.scroll.saturating_sub(1)),
            KeyCode::Down => Some(d.scroll + 1),
            KeyCode::PageUp => Some(d.scroll.saturating_sub(step)),
            KeyCode::PageDown => Some(d.scroll + step),
            _ => None,
        };
        if let Some(to) = to {
            if step > 0 {
                d.scroll = to.min(last);
                let room = d.room;
                d.fit(room);
            }
            return Effect::None;
        }
        match key.code {
            KeyCode::Esc => self.all.dialog = None,
            KeyCode::Char('c') if ctrl => self.all.dialog = None,
            KeyCode::Backspace if d.needs.is_some() => {
                d.typed.pop();
            }
            // No is the default: a bare Enter cancels.
            KeyCode::Enter if d.typed.is_empty() => self.all.dialog = None,
            // The field shows only once the list was read; nothing goes in unseen.
            KeyCode::Char(_) if d.needs.is_some() && !ctrl && !d.seen_all() => {
                return self.confirm();
            }
            KeyCode::Enter if d.needs.is_some() => {
                if d.needs.as_deref() == Some(d.typed.as_str()) {
                    return self.confirm();
                }
                self.say("That is not it: fix it with ⌫, or Esc".into());
            }
            KeyCode::Char(c) if d.needs.is_some() && !ctrl => {
                let room = d.needs.as_deref().map_or(0, |n| n.chars().count()) + 16;
                if d.typed.chars().count() < room {
                    d.typed.push(c);
                }
            }
            KeyCode::Char('y' | 'Y') => return self.confirm(),
            KeyCode::Char('n' | 'N' | 'q') => self.all.dialog = None,
            _ => {}
        }
        Effect::None
    }

    fn confirm(&mut self) -> Effect {
        let Some(d) = &self.all.dialog else {
            return Effect::None;
        };
        if d.visible() == 0 && !d.seen_all() {
            self.say("Make the terminal taller: what ends does not fit to be read".into());
            return Effect::None;
        }
        if !d.seen_all() {
            let left = d.rows().saturating_sub(d.seen);
            self.say(format!("Read the whole list first: {left} more below (↓)"));
            return Effect::None;
        }
        let Some(d) = self.all.dialog.take() else {
            return Effect::None;
        };
        self.all.marks.clear();
        self.say(format!("{}…", d.title));
        self.all.stopping.extend(
            d.plans
                .iter()
                .filter(|p| p.action == Action::Stop)
                .map(|p| p.instance.clone()),
        );
        self.all.acting += 1;
        Effect::Act(d.plans)
    }

    /// One confirmed action has ended.
    pub fn acted(&mut self) {
        self.all.acting = self.all.acting.saturating_sub(1);
    }

    /// The dialog for `action` on the marked sessions, else the selected row.
    pub fn build_dialog(&self, action: Action) -> Result<Dialog, String> {
        if !self.all.marks.is_empty() {
            return self.bulk_dialog(action);
        }
        let node = self.all_selected().ok_or("Nothing is selected")?;
        let d = node.daemon();
        if let Some(why) = cannot_act(d) {
            return Err(format!("{why}; nothing was done"));
        }
        let ov = d
            .overview
            .as_deref()
            .ok_or("Nothing is known about it yet")?;
        let label = words::clean(&d.label);
        if action == Action::Upgrade {
            if !matches!(node, Node::Daemon(_)) {
                return Err(format!(
                    "U upgrades a whole daemon; move to {label}'s row to upgrade it"
                ));
            }
            return upgrade_dialog(d, ov, &self.all.here).map(|(items, consequence)| Dialog {
                action,
                title: format!(
                    "Upgrade daemon {label}: {} → v{}",
                    super::feed::build_word(&ov.version),
                    env!("CARGO_PKG_VERSION")
                ),
                here: false,
                items,
                kept: Vec::new(),
                consequence,
                needs: None,
                typed: String::new(),
                scroll: 0,
                room: 0,
                width: 0,
                seen: 0,
                plans: vec![plan(action, d, Scope::Daemon, Ends::default())],
            });
        }
        // A build that cannot do it is said before anything is confirmed.
        if let Some(caps) = &ov.legacy {
            let method = match (action, node) {
                (Action::Detach, _) => Some("client.detach"),
                (Action::Kill, Node::Pane(..)) => Some("pane.kill"),
                (Action::Kill, Node::Window(..)) => Some("window.kill"),
                (Action::Kill, _) => Some("session.kill"),
                _ => None,
            };
            if let Some(m) = method.filter(|m| !caps.contains_key(*m)) {
                return Err(format!(
                    "{label} ({}) has no {m}: stop it (S) or upgrade it (U) instead",
                    super::feed::build_word(&ov.version)
                ));
            }
        }
        let whole = |s: &Session| (s.id.clone(), s.version);
        let (scope, sessions): (Scope, Vec<&Session>) = match (action, node) {
            (Action::Stop, Node::Daemon(_)) => (
                Scope::Daemon,
                ov.sessions.iter().chain(&ov.scratch).collect(),
            ),
            (Action::Stop | Action::Upgrade, _) => {
                return Err(format!(
                    "S stops a whole daemon; move to {label}'s row to stop it"
                ));
            }
            (_, Node::Daemon(_)) => (
                Scope::Sessions(ov.sessions.iter().map(whole).collect()),
                ov.sessions.iter().collect(),
            ),
            (Action::Detach, n) => {
                let s = n.session().ok_or("Nothing is selected")?;
                (Scope::Sessions(vec![whole(s)]), vec![s])
            }
            (Action::Kill, Node::Session(_, s)) => (Scope::Sessions(vec![whole(s)]), vec![s]),
            // A window's last pane, or a session's last window, takes its
            // parent with it: the daemon refuses to leave it empty.
            (Action::Kill, Node::Window(_, s, w)) if s.windows.len() == 1 => {
                let _ = w;
                (Scope::Sessions(vec![whole(s)]), vec![s])
            }
            (Action::Kill, Node::Window(_, s, w)) => {
                (Scope::Window(w.id.clone(), w.version), vec![s])
            }
            (Action::Kill, Node::Pane(_, s, w, _))
                if w.panes.len() == 1 && s.windows.len() == 1 =>
            {
                (Scope::Sessions(vec![whole(s)]), vec![s])
            }
            (Action::Kill, Node::Pane(_, s, w, _)) if w.panes.len() == 1 => {
                (Scope::Window(w.id.clone(), w.version), vec![s])
            }
            (Action::Kill, Node::Pane(_, s, _, p)) => {
                (Scope::Pane(p.id.clone(), p.version), vec![s])
            }
        };
        if sessions.is_empty() && action != Action::Stop {
            return Err(format!("{label} has no sessions"));
        }
        let ends = ends(action, &scope, &super::act::reached(action, ov));
        if action == Action::Detach && ends.clients.is_empty() {
            return Err(match &scope {
                Scope::Sessions(s) if s.len() == 1 && !matches!(node, Node::Daemon(_)) => {
                    "Nobody is attached to that session".into()
                }
                _ => format!("Nobody is attached to any session on {label}"),
            });
        }
        let here = sessions.iter().any(|s| self.all.here.is(s));
        let mut items = items(action, &scope, &sessions, &self.all.here);
        if items.is_empty() {
            items.push(Item {
                depth: 0,
                text: "no sessions: only the daemon itself".into(),
                warn: false,
            });
        }
        let on_daemon = matches!(node, Node::Daemon(_));
        let protected = sessions.iter().any(|s| {
            protects(s, &self.all.here) && s.panes().any(|p| ends.panes.contains_key(&p.id))
        });
        let needs = match action {
            Action::Detach => None,
            _ if on_daemon => Some(self.daemon_word(d)),
            _ if protected => sessions.first().map(|s| s.name.clone()),
            _ => None,
        }
        // What must be typed is what the screen shows, in full.
        .map(|w| words::clean(&w));
        let title = title(action, &scope, &label, &sessions, &ends, on_daemon);
        // The name itself is drawn whole below the sentence.
        let typed = match (needs.as_deref(), sessions.first()) {
            (None, _) => "",
            (Some(_), _) if on_daemon => " It is a whole daemon, so type its name:",
            (Some(_), Some(s)) if self.all.here.is(s) => {
                " It is the session you are in, so type its name:"
            }
            (Some(_), Some(s)) if s.panes().any(Pane::has_agent) => {
                " An agent runs in it, so type its name:"
            }
            (Some(_), _) => " Someone is attached to it, so type its name:",
        };
        let lens = match ov.scratch.len() {
            0 => String::new(),
            _ if action != Action::Stop => String::new(),
            k => format!(
                " {k} lens run{} end too, for good: they are never saved.",
                if k == 1 { "" } else { "s" }
            ),
        };
        let grew = match (node, &scope) {
            _ if action != Action::Kill => "",
            (Node::Window(..), Scope::Sessions(_)) => {
                "It is the session's only window, so the whole session ends. "
            }
            (Node::Pane(..), Scope::Sessions(_)) => {
                "It is the session's only pane, so the whole session ends. "
            }
            (Node::Pane(..), Scope::Window(..)) => {
                "It is the window's only pane, so the window closes too. "
            }
            _ => "",
        };
        Ok(Dialog {
            action,
            title,
            here,
            items,
            kept: Vec::new(),
            consequence: format!(
                "{grew}{}{lens}{typed}",
                consequence(action, &scope, &label, ov, &ends, on_daemon)
            ),
            needs,
            typed: String::new(),
            scroll: 0,
            room: 0,
            width: 0,
            seen: 0,
            plans: vec![plan(action, d, scope, ends)],
        })
    }

    /// What to type to act on a whole daemon: its label, with its pid when
    /// another daemon shares the label.
    fn daemon_word(&self, d: &Daemon) -> String {
        let shared = self.daemons.iter().filter(|o| o.label == d.label).count() > 1;
        match d.overview.as_deref() {
            Some(ov) if shared => format!("{} {}", d.label, ov.pid),
            _ => d.label.clone(),
        }
    }

    /// Stop or upgrade every marked daemon: each listed with what it holds.
    /// A stop of several needs `stop N` typed.
    fn daemons_dialog(&self, action: Action) -> Result<Dialog, String> {
        let mut plans = Vec::new();
        let mut items = Vec::new();
        let mut programs = 0;
        let mut here = false;
        for d in &self.daemons {
            if !self
                .all
                .marks
                .contains(&(d.instance.clone(), String::new()))
            {
                continue;
            }
            let label = words::clean(&d.label);
            if let Some(why) = cannot_act(d) {
                return Err(format!("{why}; nothing was done, Space unmarks it"));
            }
            let ov = d
                .overview
                .as_deref()
                .ok_or_else(|| format!("Nothing is known about {label} yet"))?;
            let (sub, ends) = if action == Action::Upgrade {
                let (sub, _) = upgrade_dialog(d, ov, &self.all.here)
                    .map_err(|why| format!("{why}; Space unmarks it"))?;
                (sub, Ends::default())
            } else {
                let all = super::act::reached(Action::Stop, ov);
                let sessions: Vec<&Session> = all.iter().collect();
                here |= sessions.iter().any(|s| self.all.here.is(s));
                let mut sub = self::items(Action::Stop, &Scope::Daemon, &sessions, &self.all.here);
                if sub.is_empty() {
                    sub.push(Item {
                        depth: 0,
                        text: "no sessions".into(),
                        warn: false,
                    });
                }
                (sub, ends(Action::Stop, &Scope::Daemon, &all))
            };
            programs += ends.panes.len();
            items.push(Item {
                depth: 0,
                text: format!("daemon {label}  · {}", super::feed::build_word(&ov.version)),
                warn: false,
            });
            items.extend(sub.into_iter().map(|i| Item {
                depth: i.depth + 1,
                ..i
            }));
            plans.push(plan(action, d, Scope::Daemon, ends));
        }
        let k = plans.len();
        let s = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
        let mine = env!("CARGO_PKG_VERSION");
        let (title, consequence, needs) = match action {
            Action::Upgrade => (
                format!("Upgrade {} to v{mine}", s(k, "daemon")),
                format!(
                    "Nothing ends now. Each is replaced by v{mine} once its last session ends; one with no session is replaced now."
                ),
                None,
            ),
            _ => (
                format!("Stop {}: {} end", s(k, "daemon"), s(programs, "program")),
                "A stop is not a kill: every program ends now, and a daemon that saves its sessions brings them back the next time a shux command reaches it. To confirm, type:".into(),
                Some(format!("stop {k}")),
            ),
        };
        // The screen's own daemon goes last, so the others are done first.
        let own = |p: &Plan| {
            self.daemons.iter().any(|d| {
                d.instance == p.instance
                    && d.overview
                        .iter()
                        .flat_map(|o| o.sessions.iter())
                        .any(|s| self.all.here.is(s))
            })
        };
        plans.sort_by_key(own);
        Ok(Dialog {
            action,
            title,
            here,
            items,
            kept: Vec::new(),
            consequence,
            needs,
            typed: String::new(),
            scroll: 0,
            room: 0,
            width: 0,
            seen: 0,
            plans,
        })
    }

    fn bulk_dialog(&self, action: Action) -> Result<Dialog, String> {
        let daemons_marked = self.all.marks.iter().any(|(_, s)| s.is_empty());
        match action {
            Action::Stop | Action::Upgrade if daemons_marked => {
                return self.daemons_dialog(action);
            }
            Action::Stop | Action::Upgrade => {
                return Err(format!(
                    "{} acts on daemons: mark daemon rows, or Esc clears the marks",
                    if action == Action::Stop { "S" } else { "U" }
                ));
            }
            _ if daemons_marked => {
                return Err(
                    "Marked daemons take S (stop) or U (upgrade); Esc clears the marks".into(),
                );
            }
            _ => {}
        }
        let mut plans = Vec::new();
        let mut items = Vec::new();
        let mut kept = Vec::new();
        let mut here = false;
        let (mut n_sessions, mut n_panes, mut n_clients) = (0, 0, 0);
        for d in &self.daemons {
            let marked: Vec<&String> = self
                .all
                .marks
                .iter()
                .filter(|(i, _)| i == &d.instance)
                .map(|(_, s)| s)
                .collect();
            if marked.is_empty() {
                continue;
            }
            if let Some(why) = cannot_act(d) {
                return Err(format!("{why}; nothing was done, Esc clears the marks"));
            }
            let Some(ov) = d.overview.as_deref() else {
                continue;
            };
            let mut sessions: Vec<&Session> = ov
                .sessions
                .iter()
                .filter(|s| marked.contains(&&s.id))
                .collect();
            if action == Action::Kill {
                sessions.retain(|s| {
                    let keep = protects(s, &self.all.here);
                    if keep {
                        kept.push(format!(
                            "{} › {}",
                            words::clean(&d.label),
                            words::clean(&s.name)
                        ));
                    }
                    !keep
                });
            }
            if sessions.is_empty() {
                continue;
            }
            here |= sessions.iter().any(|s| self.all.here.is(s));
            let scope =
                Scope::Sessions(sessions.iter().map(|s| (s.id.clone(), s.version)).collect());
            let ends = ends(action, &scope, &ov.sessions);
            if action == Action::Detach && ends.clients.is_empty() {
                continue;
            }
            n_sessions += sessions.len();
            n_panes += ends.panes.len();
            n_clients += ends.clients.len();
            items.push(Item {
                depth: 0,
                text: format!("daemon {}", words::clean(&d.label)),
                warn: false,
            });
            items.extend(
                self::items(action, &scope, &sessions, &self.all.here)
                    .into_iter()
                    .map(|i| Item {
                        depth: i.depth + 1,
                        ..i
                    }),
            );
            plans.push(plan(action, d, scope, ends));
        }
        if plans.is_empty() {
            return Err(match (action, kept.is_empty()) {
                (Action::Kill, false) => format!(
                    "Protected (an agent, someone attached, or yours): kill {} one at a time",
                    if kept.len() == 1 { "it" } else { "them" }
                ),
                (Action::Detach, _) => "Nobody is attached to the marked sessions".into(),
                _ => "No marked session is still running".into(),
            });
        }
        let s =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let (title, needs) = match action {
            Action::Detach => (
                format!(
                    "Detach {} from {}",
                    s(n_clients, "client", "clients"),
                    s(n_sessions, "marked session", "marked sessions")
                ),
                None,
            ),
            _ => (
                format!(
                    "Kill {} ({})",
                    s(n_sessions, "marked session", "marked sessions"),
                    s(n_panes, "pane", "panes")
                ),
                Some(format!("kill {n_sessions}")),
            ),
        };
        Ok(Dialog {
            action,
            title,
            here,
            items,
            kept,
            consequence: match action {
                Action::Detach => "Every program keeps running. Attach again any time.".into(),
                _ => "Gone for good: killed sessions are not saved and never come back. To confirm, type:".into(),
            },
            needs,
            typed: String::new(),
            scroll: 0,
            room: 0,
            width: 0,
            seen: 0,
            // The screen's own daemon goes last, so the others are done first.
            plans: {
                let mut plans = plans;
                let mine = |p: &Plan| {
                    self.daemons.iter().any(|d| {
                        d.instance == p.instance
                            && d.overview
                                .iter()
                                .flat_map(|o| o.sessions.iter())
                                .any(|s| self.all.here.is(s))
                    })
                };
                plans.sort_by_key(mine);
                plans
            },
        })
    }
}

fn toggle(set: &mut HashSet<String>, key: &str) {
    if !set.remove(key) {
        set.insert(key.to_owned());
    }
}

/// What a row is called on its own, as the filter matches it.
fn own_text(n: &Node<'_>) -> String {
    match n {
        Node::Daemon(d) => d.label.clone(),
        Node::Session(_, s) => s.name.clone(),
        Node::Window(_, _, w) => w.name.clone(),
        Node::Pane(.., p) => pane_text(p),
    }
}

fn active_pane(w: &Window) -> Option<&Pane> {
    w.panes.iter().find(|p| p.active).or(w.panes.first())
}

/// Why nothing may be done on `d` now, if so.
pub fn cannot_act(d: &Daemon) -> Option<String> {
    let label = words::clean(&d.label);
    match (&d.reach, d.overview_fresh, d.overview_why.as_deref()) {
        (Reach::Live, true, _) => None,
        (Reach::Refused(why), ..) => {
            Some(format!("{label} cannot be trusted ({})", words::clean(why)))
        }
        // A build from before `attention.list` answers its overview only.
        (_, true, _) if d.overview.as_ref().is_some_and(|o| o.legacy.is_some()) => None,
        (Reach::Checking, false, None) | (Reach::Live, false, None) => {
            Some(format!("{label} has not been read yet"))
        }
        _ => Some(format!("{label} is not answering")),
    }
}

/// What an upgrade of `d` lists, and what it says happens; why not, when it
/// cannot be done from here.
fn upgrade_dialog(
    d: &Daemon,
    ov: &crate::overview::Overview,
    here: &Here,
) -> Result<(Vec<Item>, String), String> {
    use crate::client::semver;
    let label = words::clean(&d.label);
    let mine = env!("CARGO_PKG_VERSION");
    match (semver(&ov.version), semver(mine)) {
        (Some(a), Some(b)) if a > b => {
            return Err(format!(
                "{label} is a {}, newer than this shux (v{mine}): upgrade it from that build",
                super::feed::build_word(&ov.version)
            ));
        }
        (a, b) if ov.legacy.is_none() && (a.is_none() || a == b) => {
            return Err(format!("{label} is already this build (v{mine})"));
        }
        _ => {}
    }
    let sessions: Vec<&Session> = ov.sessions.iter().collect();
    let mut items = items(Action::Stop, &Scope::Daemon, &sessions, here);
    let consequence = if items.is_empty() {
        items.push(Item {
            depth: 0,
            text: "no sessions".into(),
            warn: false,
        });
        format!(
            "Nothing ends. {label} holds no session, so it is replaced now: the next shux command that reaches it starts v{mine}."
        )
    } else {
        format!(
            "Nothing ends now: every session listed keeps running. {label} is replaced by v{mine} once its last session ends; the next shux command after that starts it. To end them sooner, stop it (S)."
        )
    };
    Ok((items, consequence))
}

/// An agent pane, or someone attached, or the session the screen is in.
fn protects(s: &Session, here: &Here) -> bool {
    here.is(s) || !s.clients.is_empty() || s.panes().any(Pane::has_agent)
}

/// What `action` on `scope` ends, read from `sessions`.
pub fn ends(action: Action, scope: &Scope, sessions: &[Session]) -> Ends {
    let mut e = Ends::default();
    if action == Action::Upgrade {
        return e;
    }
    for s in sessions {
        let whole = scope.has_session(&s.id);
        if action == Action::Detach {
            if whole {
                e.clients.extend(s.clients.iter().map(|c| c.id.clone()));
            }
            continue;
        }
        let mut touched = false;
        for w in &s.windows {
            for p in &w.panes {
                let dies = whole
                    || matches!(scope, Scope::Window(id, _) if *id == w.id)
                    || matches!(scope, Scope::Pane(id, _) if *id == p.id);
                if dies {
                    e.panes.insert(p.id.clone(), p.fingerprint());
                    touched = true;
                }
            }
        }
        // Who watches what ends: someone attaching after the confirm is a
        // change, and the act is refused.
        if touched {
            e.clients.extend(s.clients.iter().map(|c| c.id.clone()));
        }
    }
    e
}

fn plan(action: Action, d: &Daemon, scope: Scope, ends: Ends) -> Plan {
    Plan {
        action,
        instance: d.instance.clone(),
        label: d.label.clone(),
        socket: d.socket.clone(),
        runtime_dir: d.runtime_dir.clone(),
        scope,
        ends,
    }
}

/// A pane `i` may mark: a live shell known to hold its own terminal, running
/// nothing and recording nothing.
fn quiet_eligible(p: &Pane) -> bool {
    p.exited.is_none() && p.foreground_job == Some(false) && !p.busy() && !p.recording
}

/// The words a pane is known by: its foreground job, else its program.
pub fn pane_text(p: &Pane) -> String {
    let job = p
        .foreground
        .as_deref()
        .filter(|f| !f.is_empty())
        .unwrap_or(&p.program);
    let mut s = words::clean(job);
    if s.is_empty() {
        s = "shell".into();
    }
    s
}

/// The longest start of `s` fitting `room` columns and the rest, without
/// the spaces between them. It ends between fields (two spaces, as before
/// `· running now`) when it can, else between words, else mid-word; it
/// takes at least one character, so a row always moves on.
fn split_row(s: &str, room: u16) -> (&str, &str) {
    let mut used = 0u16;
    let (mut field, mut word) = (None, None);
    for (i, c) in s.char_indices() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) as u16;
        if c == ' ' && !s[..i].trim_end().is_empty() {
            word = Some(i);
            if s[..i].ends_with(' ') {
                field = Some(i - 1);
            }
        }
        if i > 0 && used + cw > room {
            let at = field.or(word).unwrap_or(i);
            return (s[..at].trim_end(), s[at..].trim_start());
        }
        used += cw;
    }
    (s, "")
}

/// One word for a pane's state, for scripts. `legacy`: read through another
/// build, which cannot say whether a shell is at its prompt.
pub fn pane_state_word(p: &Pane, legacy: bool) -> &'static str {
    if p.exited.is_some() {
        return "exited";
    }
    match p.agent.as_ref().map(|a| a.state.as_str()) {
        Some("blocked") => return "needs_you",
        Some("error") => return "error",
        Some("working") => return "working",
        Some("done") => return "done",
        _ => {}
    }
    match (p.runs_command(), legacy) {
        (true, _) => "running",
        (false, true) => "unknown",
        (false, false) => "idle",
    }
}

fn pane_item(p: &Pane, depth: u16) -> Item {
    let (tags, warn) = pane_tags(p);
    Item {
        depth,
        text: format!("pane {}  {}{tags}", p.index, pane_text(p)),
        warn,
    }
}

/// What makes a pane worth a second look, and whether it is.
fn pane_tags(p: &Pane) -> (String, bool) {
    let mut text = String::new();
    let mut warn = false;
    if p.has_agent() {
        let app = p
            .agent
            .as_ref()
            .and_then(|a| a.app.as_deref())
            .or(p.resumes.as_deref())
            .unwrap_or("agent");
        text.push_str(&format!(
            "  · agent: {}",
            super::everything_draw::app_name(app)
        ));
        warn = true;
    } else if p.busy() {
        text.push_str("  · running now");
        warn = true;
    }
    if p.recording {
        text.push_str("  · recording");
        warn = true;
    }
    (text, warn)
}

fn items(action: Action, scope: &Scope, sessions: &[&Session], here: &Here) -> Vec<Item> {
    let mut out = Vec::new();
    for s in sessions {
        let kind = if s.scratch { "lens run" } else { "session" };
        let mut head = format!("{kind} {}", words::clean(&s.name));
        if here.is(s) {
            head.push_str("  · you are here");
        }
        let attached = s.clients.len();
        if attached > 0 {
            head.push_str(&format!("  · {attached} attached"));
        }
        // One window holding one pane reads as one line: what runs in it.
        if let ([w], Action::Stop | Action::Kill, Scope::Sessions(_) | Scope::Daemon) =
            (s.windows.as_slice(), action, scope)
            && let [p] = w.panes.as_slice()
        {
            let (tags, warn) = pane_tags(p);
            out.push(Item {
                depth: 0,
                text: format!("{head}  ·  {}{tags}", pane_text(p)),
                warn: warn || attached > 0 || here.is(s),
            });
            continue;
        }
        out.push(Item {
            depth: 0,
            text: head,
            warn: attached > 0 || here.is(s),
        });
        if action == Action::Detach {
            for c in &s.clients {
                let kind = if c.share {
                    "a share-link guest (can come back while the link lives)"
                } else if c.read_only {
                    "a read-only viewer"
                } else {
                    "a terminal"
                };
                out.push(Item {
                    depth: 1,
                    text: format!("{kind}, {}×{}", c.cols, c.rows),
                    warn: false,
                });
            }
            continue;
        }
        for w in &s.windows {
            let in_scope = match scope {
                Scope::Window(id, _) => *id == w.id,
                Scope::Pane(id, _) => w.panes.iter().any(|p| p.id == *id),
                _ => true,
            };
            if !in_scope {
                continue;
            }
            out.push(Item {
                depth: 1,
                text: format!("window {} {}", w.index, words::clean(&w.name)),
                warn: false,
            });
            for p in &w.panes {
                if matches!(scope, Scope::Pane(id, _) if *id != p.id) {
                    continue;
                }
                out.push(pane_item(p, 2));
            }
        }
    }
    out
}

fn title(
    action: Action,
    scope: &Scope,
    label: &str,
    sessions: &[&Session],
    ends: &Ends,
    on_daemon: bool,
) -> String {
    let n = |k: usize, one: &str| format!("{k} {one}{}", if k == 1 { "" } else { "s" });
    let name = |i: usize| {
        sessions
            .get(i)
            .map_or(String::new(), |s| words::clean(&s.name))
    };
    match (action, scope) {
        (Action::Detach, _) if !on_daemon => format!(
            "Detach {} from session {}",
            n(ends.clients.len(), "client"),
            name(0)
        ),
        (Action::Detach, _) => format!("Detach {} from {label}", n(ends.clients.len(), "client")),
        (Action::Stop, _) => format!(
            "Stop daemon {label}: {} end",
            n(ends.panes.len(), "program")
        ),
        (Action::Kill, Scope::Sessions(s)) if on_daemon => format!(
            "Kill every session on {label}: {}, {}",
            n(s.len(), "session"),
            n(ends.panes.len(), "pane")
        ),
        (Action::Kill, Scope::Sessions(_)) => {
            format!("Kill session {} ({})", name(0), n(ends.panes.len(), "pane"))
        }
        (Action::Kill, Scope::Window(..)) => {
            format!(
                "Kill a window of {} ({})",
                name(0),
                n(ends.panes.len(), "pane")
            )
        }
        (Action::Kill, _) => format!("Kill a pane of {}", name(0)),
        (Action::Upgrade, _) => format!("Upgrade daemon {label}"),
    }
}

fn consequence(
    action: Action,
    scope: &Scope,
    label: &str,
    ov: &crate::overview::Overview,
    ends: &Ends,
    on_daemon: bool,
) -> String {
    match (action, scope) {
        (Action::Detach, _) => "Every program keeps running. Attach again any time.".into(),
        (Action::Stop, _) if !ov.restores => format!(
            "Every program ends, and nothing comes back: {label} does not save its sessions ([restore] workspace is off)."
        ),
        (Action::Stop, _) => {
            let agents: Vec<String> = ov
                .sessions
                .iter()
                .flat_map(Session::panes)
                .filter(|p| ends.panes.contains_key(&p.id))
                .filter_map(|p| p.resumes.as_deref().map(words::clean))
                .collect();
            let back = if agents.is_empty() {
                "No program restarts by itself".to_string()
            } else {
                format!("Only these resume where they were: {}", agents.join(", "))
            };
            format!(
                "A stop is not a kill. Every program ends now. The sessions come back the next time a shux command reaches {label}: same names and layout, a fresh shell in each pane's last directory, old scrollback above it. {back}; unsaved work in editors is lost."
            )
        }
        (Action::Kill, _) if on_daemon => format!(
            "Gone for good: every session listed ends and is never restored. {label} keeps running; S stops it."
        ),
        (Action::Kill, _) => "Gone for good: it is not saved and never comes back.".into(),
        (Action::Upgrade, _) => "Nothing ends now.".into(),
    }
}

/// A needs-you row standing for `p`, to go there the way a row does.
pub fn row_for(s: &Session, w: &Window, p: &Pane) -> Row {
    Row {
        key: String::new(),
        group: Group::Need,
        kind: None,
        app: None,
        text: None,
        command: None,
        exit_code: None,
        signal: None,
        pane_id: p.id.clone(),
        window_id: w.id.clone(),
        session_id: s.id.clone(),
        session: s.name.clone(),
        window: w.name.clone(),
        window_index: w.index,
        pane_index: p.index,
        panes_in_window: w.panes.len(),
        program: Some(p.program.clone()),
        since: 0,
    }
}

/// `30s`, `45m`, `2h`, `1d`, or a bare number of hours, in milliseconds.
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    let (n, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, "h"),
    };
    let n: u64 = n.parse().ok()?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.checked_mul(secs * 1000)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::overview::{Agent, Client, Overview};

    pub(crate) fn pane(id: &str, agent: bool, quiet_ms: u64) -> Pane {
        Pane {
            id: id.into(),
            version: 1,
            index: 1,
            active: true,
            cols: 80,
            rows: 24,
            program: "bash -l".into(),
            foreground: agent.then(|| "claude".into()),
            foreground_job: Some(agent),
            cwd: "/tmp".into(),
            running: false,
            quiet_ms,
            last_command: None,
            exited: None,
            agent: agent.then(|| Agent {
                app: Some("claude-code".into()),
                state: "working".into(),
            }),
            resumes: None,
            recording: false,
            cpu_pct: None,
            rss_bytes: 0,
        }
    }

    pub(crate) fn session(id: &str, panes: Vec<Pane>, clients: usize) -> Session {
        Session {
            id: id.into(),
            version: 1,
            name: format!("name-{id}"),
            created_at_ms: 0,
            clients: (0..clients)
                .map(|i| Client {
                    id: format!("{id}-c{i}"),
                    cols: 120,
                    rows: 34,
                    read_only: false,
                    share: false,
                    attached_at_ms: 0,
                })
                .collect(),
            windows: vec![Window {
                id: format!("{id}-w"),
                version: 1,
                index: 1,
                name: "w".into(),
                active: true,
                panes,
            }],
            scratch: false,
        }
    }

    pub(crate) fn daemon(instance: &str, sessions: Vec<Session>) -> Daemon {
        Daemon {
            instance: instance.into(),
            label: format!("d-{instance}"),
            socket: "/nonexistent/s.sock".into(),
            runtime_dir: "/nonexistent".into(),
            counts: Default::default(),
            reach: Reach::Live,
            rows: Vec::new(),
            overview: Some(Box::new(Overview {
                instance: instance.into(),
                label: format!("d-{instance}"),
                restores: true,
                sessions,
                ..Overview::default()
            })),
            overview_fresh: true,
            overview_why: None,
            pid: 0,
            started_at_ms: 0,
        }
    }

    fn press(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    pub(crate) fn select(screen: &mut Screen, id: NodeId) {
        screen.all.selected = Some(id);
        screen.all.moved = true;
        screen.all_reselect();
    }

    pub(crate) fn all(daemons: Vec<Daemon>) -> Screen {
        let mut screen = Screen::new(daemons);
        screen.view = View::All;
        screen
    }

    /// Presses `key` and, if a dialog opens, draws it with room for its
    /// whole list.
    fn open(screen: &mut Screen, key: char) {
        open_with_room(screen, key, None);
    }

    /// Presses `key` and draws the dialog it opens with `room` list rows.
    fn open_with_room(screen: &mut Screen, key: char, room: Option<usize>) {
        screen.all_key(press(KeyCode::Char(key)), 10);
        if let Some(d) = screen.all.dialog.as_mut() {
            let room = room.unwrap_or(d.items.len());
            d.fit(room);
        }
    }

    fn type_in(screen: &mut Screen, text: &str) {
        for c in text.chars() {
            screen.all_key(press(KeyCode::Char(c)), 10);
        }
    }

    #[test]
    fn killing_a_session_with_an_agent_needs_its_name_typed_and_y_does_nothing() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session(
                "s",
                vec![pane("p1", true, 0), pane("p2", false, 0)],
                0,
            )],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open(&mut screen, 'K');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert_eq!(d.needs.as_deref(), Some("name-s"));
        assert!(
            d.items.iter().any(|i| i.warn && i.text.contains("agent")),
            "{:?}",
            d.items
        );
        assert!(
            d.consequence
                .ends_with("An agent runs in it, so type its name:"),
            "{}",
            d.consequence
        );
        // `y` is text here, never a confirmation.
        assert_eq!(screen.all_key(press(KeyCode::Char('y')), 10), Effect::None);
        assert_eq!(screen.all_key(press(KeyCode::Enter), 10), Effect::None);
        assert!(
            screen.all.dialog.is_some(),
            "a wrong name closed the dialog"
        );
        screen.all_key(press(KeyCode::Backspace), 10);
        type_in(&mut screen, "name-s");
        match screen.all_key(press(KeyCode::Enter), 10) {
            Effect::Act(plans) => {
                assert_eq!(plans.len(), 1);
                assert_eq!(plans[0].action, Action::Kill);
                assert_eq!(plans[0].scope, Scope::Sessions(vec![("s".into(), 1)]));
                let dying: Vec<&String> = plans[0].ends.panes.keys().collect();
                assert_eq!(dying, ["p1", "p2"]);
            }
            other => panic!("typing the name did not act: {other:?}"),
        }
    }

    #[test]
    fn a_plain_session_kills_on_y_and_a_bare_enter_cancels() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open(&mut screen, 'K');
        assert_eq!(
            screen.all.dialog.as_ref().and_then(|d| d.needs.clone()),
            None
        );
        assert_eq!(screen.all_key(press(KeyCode::Enter), 10), Effect::None);
        assert!(screen.all.dialog.is_none(), "Enter is No");
        open(&mut screen, 'K');
        assert!(matches!(
            screen.all_key(press(KeyCode::Char('y')), 10),
            Effect::Act(_)
        ));
    }

    #[test]
    fn a_dialog_cannot_be_confirmed_before_its_whole_list_was_on_screen() {
        let panes = (0..6).map(|i| pane(&format!("p{i}"), false, 0)).collect();
        let mut screen = all(vec![daemon("i", vec![session("s", panes, 0)])]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open_with_room(&mut screen, 'K', Some(3));
        assert_eq!(screen.all_key(press(KeyCode::Char('y')), 10), Effect::None);
        assert!(screen.flash().is_some_and(|f| f.contains("more below")));
        assert!(screen.all.dialog.is_some());
        // End would skip the middle: only paging through counts as read.
        screen.all_key(press(KeyCode::End), 10);
        assert_eq!(screen.all_key(press(KeyCode::Char('y')), 10), Effect::None);
        // Eight lines, two read a page: the marker holds each page's third row.
        for _ in 0..2 {
            screen.all_key(press(KeyCode::PageDown), 10);
        }
        assert_eq!(screen.all_key(press(KeyCode::Char('y')), 10), Effect::None);
        screen.all_key(press(KeyCode::PageDown), 10);
        assert!(matches!(
            screen.all_key(press(KeyCode::Char('y')), 10),
            Effect::Act(_)
        ));
    }

    #[test]
    fn nothing_is_done_on_a_daemon_that_is_not_answering() {
        let mut d = daemon("i", vec![session("s", vec![pane("p", false, 0)], 0)]);
        d.reach = Reach::Silent;
        let mut screen = all(vec![d]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        for k in ['K', 'D'] {
            screen.all_key(press(KeyCode::Char(k)), 10);
            assert!(screen.all.dialog.is_none(), "{k} opened a dialog");
            assert!(
                screen
                    .flash()
                    .is_some_and(|f| f.contains("d-i is not answering"))
            );
        }
        assert_eq!(screen.all_key(press(KeyCode::Enter), 10), Effect::None);
    }

    #[test]
    fn i_marks_only_sessions_quiet_long_enough_that_run_nothing() {
        let mut recording = pane("e", false, 9_000_000);
        recording.recording = true;
        let mut server = pane("f", false, 9_000_000);
        server.program = "python3 -m http.server".into();
        let mut script = pane("g", false, 9_000_000);
        script.program = "/bin/bash -lc ./serve.sh".into();
        let mut login = pane("h", false, 9_000_000);
        login.program = "bash --rcfile /tmp/rc -i".into();
        let mut deploy = pane("k", false, 9_000_000);
        deploy.program = "bash deploy.sh".into();
        let mut screen = all(vec![daemon(
            "i",
            vec![
                session("old", vec![pane("a", false, 9_000_000)], 0),
                session("agent", vec![pane("b", true, 9_000_000)], 0),
                session("watched", vec![pane("c", false, 9_000_000)], 1),
                session("recent", vec![pane("d", false, 1_000)], 0),
                session("rec", vec![recording], 0),
                session("server", vec![server], 0),
                session("script", vec![script], 0),
                session("login", vec![login], 0),
                session("deploy", vec![deploy], 0),
            ],
        )]);
        screen.all_key(press(KeyCode::Char('i')), 10);
        screen.all_key(press(KeyCode::Enter), 10);
        let marked: Vec<&str> = screen.all.marks.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(marked, ["login", "old"]);
    }

    #[test]
    fn i_marks_neither_a_shared_session_nor_the_one_you_are_in() {
        let mut d = daemon(
            "i",
            vec![
                session("old", vec![pane("a", false, 9_000_000)], 0),
                session("shared", vec![pane("b", false, 9_000_000)], 0),
                session("mine", vec![pane("c", false, 9_000_000)], 0),
            ],
        );
        if let Some(ov) = d.overview.as_mut() {
            ov.shares.links.push(crate::overview::Link {
                session_id: "shared".into(),
                expires_in_ms: 60_000,
                viewers: 0,
            });
        }
        let mut screen = all(vec![d]);
        screen.all.here.session = Some("mine".into());
        screen.all_key(press(KeyCode::Char('i')), 10);
        screen.all_key(press(KeyCode::Enter), 10);
        let marked: Vec<&str> = screen.all.marks.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(marked, ["old"]);
    }

    #[test]
    fn killing_a_session_someone_is_attached_to_needs_its_name_typed() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 1)],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open(&mut screen, 'K');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert_eq!(d.needs.as_deref(), Some("name-s"));
        assert!(
            d.consequence.contains("Someone is attached"),
            "{}",
            d.consequence
        );
        assert_eq!(screen.all_key(press(KeyCode::Char('y')), 10), Effect::None);
        assert!(screen.all.dialog.is_some(), "y alone confirmed");
    }

    /// A refused daemon keeps its last overview, of an older build here, and
    /// still nothing is done on it.
    #[test]
    fn nothing_is_done_on_a_refused_daemon() {
        let mut d = other_build(
            daemon("i", vec![session("s", vec![pane("p", false, 0)], 0)]),
            "0.73.2",
            &["session.kill", "client.list"],
        );
        d.reach = Reach::Refused("its socket is not a socket of ours".into());
        let mut screen = all(vec![d]);
        for (node, k) in [
            (NodeId::Session("i".into(), "s".into()), 'K'),
            (NodeId::Daemon("i".into()), 'S'),
            (NodeId::Daemon("i".into()), 'K'),
        ] {
            select(&mut screen, node);
            screen.all_key(press(KeyCode::Char(k)), 10);
            assert!(screen.all.dialog.is_none(), "{k} opened a dialog");
            assert!(
                screen
                    .flash()
                    .is_some_and(|f| f.contains("cannot be trusted")),
                "{k}: {:?}",
                screen.flash()
            );
        }
    }

    #[test]
    fn i_marks_no_session_whose_panes_it_cannot_vouch_for() {
        let mut gone = pane("a", false, 9_000_000);
        gone.exited = Some(crate::overview::Exited {
            code: Some(0),
            signal: None,
        });
        let mut unknown = pane("b", false, 9_000_000);
        unknown.foreground_job = None;
        let mut job = pane("c", false, 9_000_000);
        job.foreground_job = Some(true);
        let mut screen = all(vec![daemon(
            "i",
            vec![
                session("old", vec![pane("d", false, 9_000_000)], 0),
                session("gone", vec![gone], 0),
                session("unknown", vec![unknown], 0),
                session("job", vec![job], 0),
            ],
        )]);
        screen.all_key(press(KeyCode::Char('i')), 10);
        screen.all_key(press(KeyCode::Enter), 10);
        let marked: Vec<&str> = screen.all.marks.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(marked, ["old"]);
    }

    #[test]
    fn a_bulk_kill_keeps_the_protected_sessions_and_needs_kill_n_typed() {
        let mut screen = all(vec![daemon(
            "i",
            vec![
                session("old", vec![pane("a", false, 0)], 0),
                session("agent", vec![pane("b", true, 0)], 0),
                session("watched", vec![pane("c", false, 0)], 1),
            ],
        )]);
        for s in ["old", "agent", "watched"] {
            screen.all.marks.insert(("i".into(), s.into()));
        }
        open(&mut screen, 'K');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert_eq!(d.kept, ["d-i › name-agent", "d-i › name-watched"]);
        assert_eq!(d.needs.as_deref(), Some("kill 1"));
        assert_eq!(d.plans.len(), 1);
        assert_eq!(d.plans[0].scope, Scope::Sessions(vec![("old".into(), 1)]));
        assert_eq!(d.plans[0].ends.panes.keys().collect::<Vec<_>>(), ["a"]);
        assert_eq!(screen.all_key(press(KeyCode::Char('y')), 10), Effect::None);
        screen.all_key(press(KeyCode::Backspace), 10);
        type_in(&mut screen, "kill 1");
        assert!(matches!(
            screen.all_key(press(KeyCode::Enter), 10),
            Effect::Act(_)
        ));
    }

    #[test]
    fn a_long_bulk_list_reads_one_line_a_session_and_takes_no_typing_unread() {
        let ids: Vec<String> = (0..12).map(|i| format!("s{i}")).collect();
        let mut screen = all(vec![daemon(
            "i",
            ids.iter()
                .map(|s| session(s, vec![pane(&format!("p{s}"), false, 0)], 0))
                .collect(),
        )]);
        for s in &ids {
            screen.all.marks.insert(("i".into(), s.clone()));
        }
        open_with_room(&mut screen, 'K', Some(4));
        let d = screen.all.dialog.as_ref().expect("a dialog");
        // A daemon line, then each session with what runs in it.
        assert_eq!(d.items.len(), 1 + ids.len(), "{:?}", d.items);
        assert_eq!(d.items[1].text, "session name-s0  ·  bash -l");
        type_in(&mut screen, "kill 12");
        let d = screen.all.dialog.as_ref().expect("still open");
        assert_eq!(d.typed, "", "typed before the list was read");
        assert!(screen.flash().is_some_and(|f| f.contains("more below")));
    }

    #[test]
    fn leaving_the_view_drops_the_marks() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        screen.all.marks.insert(("i".into(), "s".into()));
        screen.all_key(press(KeyCode::Char('a')), 10);
        assert_eq!(screen.view, View::Need);
        assert!(screen.all.marks.is_empty());
    }

    #[test]
    fn the_session_you_are_in_always_needs_its_name() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session(
                "s",
                vec![pane("p", false, 0), pane("q", false, 0)],
                0,
            )],
        )]);
        screen.all.here.pane = Some("p".into());
        select(
            &mut screen,
            NodeId::Pane("i".into(), "s".into(), "s-w".into(), "p".into()),
        );
        open(&mut screen, 'K');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert!(d.here);
        assert_eq!(d.plans[0].scope, Scope::Pane("p".into(), 1));
        assert_eq!(d.needs.as_deref(), Some("name-s"));
    }

    #[test]
    fn killing_the_last_pane_kills_its_session_and_says_so() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 1)],
        )]);
        screen.all.toggled.insert("s".into());
        select(
            &mut screen,
            NodeId::Pane("i".into(), "s".into(), "s-w".into(), "p".into()),
        );
        open(&mut screen, 'K');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert_eq!(d.plans[0].scope, Scope::Sessions(vec![("s".into(), 1)]));
        assert!(d.title.starts_with("Kill session name-s"), "{}", d.title);
        assert!(
            d.consequence.starts_with("It is the session's only pane"),
            "{}",
            d.consequence
        );
        screen.all.dialog = None;
        open(&mut screen, 'D');
        let d = screen.all.dialog.as_ref().expect("a detach dialog");
        assert!(!d.consequence.contains("ends"), "{}", d.consequence);
    }

    #[test]
    fn stop_is_only_on_a_daemon_row_needs_its_label_and_says_it_is_not_a_kill() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open(&mut screen, 'S');
        assert!(screen.all.dialog.is_none());
        select(&mut screen, NodeId::Daemon("i".into()));
        open(&mut screen, 'S');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert_eq!(d.needs.as_deref(), Some("d-i"));
        assert_eq!(d.plans[0].scope, Scope::Daemon);
        assert!(d.consequence.contains("not a kill"), "{}", d.consequence);
        assert!(d.consequence.contains("come back"), "{}", d.consequence);
    }

    /// `d` as a daemon of `version` read through older calls that serve
    /// `methods`.
    fn other_build(mut d: Daemon, version: &str, methods: &[&str]) -> Daemon {
        if let Some(ov) = d.overview.as_mut() {
            ov.version = version.into();
            ov.legacy = Some(methods.iter().map(|m| ((*m).into(), Vec::new())).collect());
        }
        d
    }

    #[test]
    fn a_shell_on_another_build_is_unknown_to_scripts_not_idle() {
        let p = pane("p", false, 0);
        assert_eq!(pane_state_word(&p, false), "idle");
        assert_eq!(pane_state_word(&p, true), "unknown");
    }

    #[test]
    fn a_kill_its_build_cannot_do_is_refused_before_any_dialog_with_what_can() {
        let d = daemon("i", vec![session("s", vec![pane("p", false, 0)], 0)]);
        let mut screen = all(vec![other_build(d, "0.60.0", &["session.list"])]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open(&mut screen, 'K');
        assert!(screen.all.dialog.is_none());
        let said = screen.flash().unwrap_or_default().to_owned();
        assert!(
            said.contains("older build 0.60.0") && said.contains("has no session.kill"),
            "{said}"
        );
        assert!(said.contains("(S)") && said.contains("(U)"), "{said}");
    }

    #[test]
    fn u_upgrades_an_older_build_when_idle_and_refuses_a_newer_one() {
        let s = || vec![session("s", vec![pane("p", false, 0)], 0)];
        let mut screen = all(vec![
            other_build(daemon("old", s()), "0.1.0", &["session.list"]),
            other_build(daemon("new", s()), "999.0.0", &["session.list"]),
        ]);
        select(&mut screen, NodeId::Daemon("old".into()));
        open(&mut screen, 'U');
        let d = screen.all.dialog.as_ref().expect("an upgrade dialog");
        assert!(d.title.contains("older build 0.1.0"), "{}", d.title);
        assert!(
            d.consequence.starts_with("Nothing ends now"),
            "{}",
            d.consequence
        );
        assert_eq!(d.needs, None);
        assert_eq!(d.plans[0].action, Action::Upgrade);
        assert!(d.plans[0].ends.panes.is_empty(), "an upgrade ends nothing");
        screen.all.dialog = None;
        select(&mut screen, NodeId::Daemon("new".into()));
        open(&mut screen, 'U');
        assert!(screen.all.dialog.is_none());
        let said = screen.flash().unwrap_or_default().to_owned();
        assert!(said.contains("newer build 999.0.0"), "{said}");
        assert!(!said.contains("too old"), "{said}");
    }

    #[test]
    fn marked_daemons_stop_together_with_their_count_typed() {
        let s = |n: &str| vec![session(n, vec![pane(&format!("{n}p"), false, 0)], 0)];
        let mut screen = all(vec![
            daemon("a", s("x")),
            daemon("b", s("y")),
            daemon("c", s("z")),
        ]);
        for i in ["a", "c"] {
            select(&mut screen, NodeId::Daemon(i.into()));
            screen.all_key(press(KeyCode::Char(' ')), 10);
        }
        open(&mut screen, 'K');
        assert!(screen.all.dialog.is_none(), "K is for sessions");
        open(&mut screen, 'S');
        let d = screen.all.dialog.as_ref().expect("a bulk stop");
        assert_eq!(d.title, "Stop 2 daemons: 2 programs end");
        assert_eq!(d.needs.as_deref(), Some("stop 2"));
        let stopped: Vec<&str> = d.plans.iter().map(|p| p.instance.as_str()).collect();
        assert_eq!(stopped, ["a", "c"]);
        assert!(
            d.plans
                .iter()
                .all(|p| p.scope == Scope::Daemon && p.action == Action::Stop)
        );
    }

    #[test]
    fn a_stop_where_nothing_is_saved_says_nothing_comes_back() {
        let mut d = daemon("i", vec![session("s", vec![pane("p", false, 0)], 0)]);
        if let Some(ov) = d.overview.as_mut() {
            ov.restores = false;
        }
        let mut screen = all(vec![d]);
        select(&mut screen, NodeId::Daemon("i".into()));
        open(&mut screen, 'S');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert!(
            d.consequence.contains("nothing comes back"),
            "{}",
            d.consequence
        );
    }

    #[test]
    fn k_on_a_daemon_kills_every_session_and_leaves_the_daemon() {
        let mut screen = all(vec![daemon(
            "i",
            vec![
                session("a", vec![pane("p", false, 0)], 0),
                session("b", vec![pane("q", false, 0)], 0),
            ],
        )]);
        select(&mut screen, NodeId::Daemon("i".into()));
        open(&mut screen, 'K');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert_eq!(
            d.plans[0].scope,
            Scope::Sessions(vec![("a".into(), 1), ("b".into(), 1)])
        );
        assert_eq!(d.needs.as_deref(), Some("d-i"));
        // Only what was listed: a session made meanwhile is not in the kill.
        assert!(
            d.consequence.contains("every session listed ends"),
            "{}",
            d.consequence
        );
        assert!(d.consequence.contains("keeps running"), "{}", d.consequence);
        screen.all.dialog = None;
        open(&mut screen, 'D');
        assert_eq!(
            screen.flash(),
            Some("Nobody is attached to any session on d-i")
        );
    }

    #[test]
    fn a_bulk_act_does_the_screens_own_daemon_last() {
        let mut screen = all(vec![
            daemon("a", vec![session("here", vec![pane("p", false, 0)], 1)]),
            daemon("b", vec![session("x", vec![pane("q", false, 0)], 1)]),
        ]);
        screen.all.here.session = Some("here".into());
        screen.all.marks.insert(("a".into(), "here".into()));
        screen.all.marks.insert(("b".into(), "x".into()));
        open(&mut screen, 'D');
        let d = screen.all.dialog.as_ref().expect("a dialog");
        assert!(d.here);
        let order: Vec<&str> = d.plans.iter().map(|p| p.instance.as_str()).collect();
        assert_eq!(order, ["b", "a"]);
    }

    #[test]
    fn a_filter_lands_on_its_first_match_and_clearing_it_keeps_your_place() {
        let mut screen = all(vec![daemon(
            "i",
            ["a", "b", "c"]
                .iter()
                .map(|s| session(s, vec![pane(&format!("p{s}"), false, 0)], 0))
                .collect(),
        )]);
        select(&mut screen, NodeId::Daemon("i".into()));
        screen.all_key(press(KeyCode::Char('/')), 10);
        type_in(&mut screen, "name-b");
        let b = NodeId::Session("i".into(), "b".into());
        assert_eq!(screen.all.selected, Some(b.clone()));
        // Down onto its window, shown because the filter opens everything.
        screen.all_key(press(KeyCode::Enter), 10);
        screen.all_key(press(KeyCode::Down), 10);
        assert!(matches!(screen.all.selected, Some(NodeId::Window(..))));
        screen.all_key(press(KeyCode::Esc), 10);
        assert_eq!(
            screen.all.selected,
            Some(b),
            "folded away: its session holds it"
        );
    }

    #[test]
    fn after_a_kill_the_cursor_takes_the_next_row_not_the_daemon() {
        let sessions = |ids: &[&str]| -> Vec<Session> {
            ids.iter()
                .map(|s| session(s, vec![pane(&format!("p{s}"), false, 0)], 0))
                .collect()
        };
        let mut screen = all(vec![daemon("i", sessions(&["a", "b", "c"]))]);
        select(&mut screen, NodeId::Session("i".into(), "b".into()));
        let after = daemon("i", sessions(&["a", "c"]));
        screen.overview("i", Ok(after.overview.expect("an overview")), 1);
        assert_eq!(
            screen.all.selected,
            Some(NodeId::Session("i".into(), "c".into()))
        );
    }

    #[test]
    fn a_stop_from_here_keeps_its_own_message_and_another_daemon_leaving_is_news() {
        let mut ours = daemon("i", vec![session("s", vec![pane("p", false, 0)], 0)]);
        ours.rows = vec![crate::attention_screen::screen::tests::row(
            "r",
            crate::attention_screen::words::Group::Need,
            0,
            "w",
        )];
        let other = daemon("j", vec![session("t", vec![pane("q", false, 0)], 0)]);
        let mut screen = all(vec![ours, other.clone()]);
        select(&mut screen, NodeId::Daemon("i".into()));
        open(&mut screen, 'S');
        type_in(&mut screen, "d-i");
        assert!(matches!(
            screen.all_key(press(KeyCode::Enter), 10),
            Effect::Act(_)
        ));
        screen.registry(vec![other.clone()]);
        assert!(
            screen
                .flash()
                .is_some_and(|f| f.starts_with("Stop daemon d-i")),
            "{:?}",
            screen.flash()
        );
        screen.registry(vec![other.clone()]);
        screen.say("d-j is not answering (refused); nothing was done".into());
        screen.registry(vec![]);
        assert_eq!(
            screen.flash(),
            Some("d-j is not answering (refused); nothing was done"),
            "what an action did not do outranks that the daemon left"
        );
        screen.registry(vec![other]);
        screen.say("Marks cleared".into());
        screen.registry(vec![]);
        assert_eq!(screen.flash(), Some("d-j has stopped"));
    }

    #[test]
    fn a_message_answers_only_the_key_before_it() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open(&mut screen, 'D');
        assert!(screen.flash().is_some_and(|m| m.contains("Nobody")));
        screen.all_key(press(KeyCode::Down), 10);
        assert_eq!(screen.flash(), None);
    }

    #[test]
    fn esc_goes_back_to_the_view_you_came_from_then_closes() {
        let mut screen = Screen::new(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        screen.key(press(KeyCode::Char('a')), 10, false);
        assert_eq!(screen.view, View::All);
        assert_eq!(screen.all_key(press(KeyCode::Esc), 10), Effect::None);
        assert_eq!(screen.view, View::Need);
        assert_eq!(screen.key(press(KeyCode::Esc), 10, false), Effect::Close);
        // Opened on everything (`--all`), Esc closes it.
        let mut screen = all(vec![]);
        assert_eq!(screen.all_key(press(KeyCode::Esc), 10), Effect::Close);
    }

    #[test]
    fn the_view_opens_on_the_session_you_are_in_until_you_move() {
        let mut screen = all(vec![daemon(
            "i",
            vec![
                session("a", vec![pane("p", false, 0)], 0),
                session("b", vec![pane("q", false, 0)], 0),
            ],
        )]);
        screen.all.here.session = Some("b".into());
        screen.all_reselect();
        assert_eq!(
            screen.all.selected,
            Some(NodeId::Session("i".into(), "b".into()))
        );
        screen.all_key(press(KeyCode::Up), 10);
        screen.all_reselect();
        assert_eq!(
            screen.all.selected,
            Some(NodeId::Session("i".into(), "a".into()))
        );
    }

    #[test]
    fn durations_parse_and_nonsense_does_not() {
        assert_eq!(parse_duration("2h"), Some(7_200_000));
        assert_eq!(parse_duration("30m"), Some(1_800_000));
        assert_eq!(parse_duration("1d"), Some(86_400_000));
        assert_eq!(parse_duration("3"), Some(10_800_000));
        assert_eq!(parse_duration("2x"), None);
        assert_eq!(parse_duration(""), None);
    }

    /// Someone attaching after the confirm changes what a kill or stop ends,
    /// so the re-read before acting refuses it.
    #[test]
    fn a_watcher_who_arrives_after_the_confirm_is_a_change() {
        let alone = vec![session("s", vec![pane("p", false, 0)], 0)];
        let watched = vec![session("s", vec![pane("p", false, 0)], 1)];
        for (action, scope) in [
            (Action::Kill, Scope::Sessions(vec![("s".into(), 1)])),
            (Action::Kill, Scope::Pane("p".into(), 1)),
            (Action::Stop, Scope::Daemon),
        ] {
            assert_ne!(
                ends(action, &scope, &alone),
                ends(action, &scope, &watched),
                "{action:?} {scope:?}"
            );
        }
    }

    /// A typed confirm: a bare Enter is No, and a mistyped name stays in the
    /// field to be fixed rather than typed again.
    #[test]
    fn a_typed_confirm_cancels_on_a_bare_enter_and_keeps_a_typo() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", true, 0)], 0)],
        )]);
        select(&mut screen, NodeId::Session("i".into(), "s".into()));
        open(&mut screen, 'K');
        assert_eq!(
            screen.all.dialog.as_ref().and_then(|d| d.needs.clone()),
            Some("name-s".into())
        );
        screen.all_key(press(KeyCode::Enter), 10);
        assert!(screen.all.dialog.is_none(), "Enter is No");

        open(&mut screen, 'K');
        type_in(&mut screen, "name-x");
        screen.all_key(press(KeyCode::Enter), 10);
        let d = screen.all.dialog.as_ref().expect("still asking");
        assert_eq!(d.typed, "name-x");
        screen.all_key(press(KeyCode::Backspace), 10);
        type_in(&mut screen, "s");
        assert!(matches!(
            screen.all_key(press(KeyCode::Enter), 10),
            Effect::Act(_)
        ));
    }

    /// A daemon this screen stopped leaves with the result, and a registry
    /// that still lists it for a moment does not bring it back.
    #[test]
    fn a_stopped_daemon_leaves_at_once_and_stays_gone() {
        let mut screen = all(vec![
            daemon("i", vec![session("s", vec![pane("p", false, 0)], 0)]),
            daemon("j", Vec::new()),
        ]);
        select(&mut screen, NodeId::Daemon("i".into()));
        open(&mut screen, 'S');
        type_in(&mut screen, "d-i");
        assert!(matches!(
            screen.all_key(press(KeyCode::Enter), 10),
            Effect::Act(_)
        ));
        screen.stopped("i");
        let ids = |s: &Screen| {
            s.daemons
                .iter()
                .map(|d| d.instance.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&screen), ["j"]);
        screen.registry(vec![daemon("i", Vec::new()), daemon("j", Vec::new())]);
        assert_eq!(ids(&screen), ["j"], "the registry brought it back");
        screen.registry(vec![daemon("j", Vec::new())]);
        assert!(screen.all.stopping.is_empty());
    }

    /// A daemon with no sessions can still be stopped; there is nothing on
    /// it to kill.
    #[test]
    fn an_empty_daemon_can_be_stopped() {
        let mut screen = all(vec![daemon("j", Vec::new())]);
        select(&mut screen, NodeId::Daemon("j".into()));
        open(&mut screen, 'S');
        let d = screen.all.dialog.as_ref().expect("a stop dialog");
        assert_eq!(d.needs.as_deref(), Some("d-j"));
        assert_eq!(d.items.len(), 1);
        screen.all.dialog = None;
        open(&mut screen, 'K');
        assert!(screen.all.dialog.is_none());
        assert_eq!(screen.flash(), Some("d-j has no sessions"));
    }

    /// Searching for a daemon's name lands on the daemon, where S stops it.
    #[test]
    fn a_filter_naming_a_daemon_lands_on_its_row() {
        let mut screen = all(vec![daemon(
            "i",
            vec![session("s", vec![pane("p", false, 0)], 0)],
        )]);
        screen.all_key(press(KeyCode::Char('/')), 10);
        type_in(&mut screen, "d-i");
        assert_eq!(screen.all.selected, Some(NodeId::Daemon("i".into())));
    }

    /// A duration that does not parse stays in the prompt to be fixed, and
    /// any character it holds is kept as typed.
    #[test]
    fn a_bad_duration_stays_in_the_prompt_to_be_fixed() {
        let mut screen = all(vec![daemon("i", Vec::new())]);
        screen.all_key(press(KeyCode::Char('i')), 10);
        screen.all_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), 10);
        type_in(&mut screen, "1.5h");
        screen.all_key(press(KeyCode::Enter), 10);
        assert_eq!(
            screen.all.prompt.as_ref().map(|p| p.text.as_str()),
            Some("1.5h")
        );
        assert!(screen.flash().is_some_and(|f| f.contains("Not a duration")));
    }

    /// `i` under a filter marks only the sessions the filter shows.
    #[test]
    fn quiet_marking_keeps_to_what_the_filter_shows() {
        let quiet = |id: &str| session(id, vec![pane(&format!("{id}p"), false, 10_800_000)], 0);
        let mut screen = all(vec![daemon("i", vec![quiet("a"), quiet("b")])]);
        screen.all_key(press(KeyCode::Char('/')), 10);
        type_in(&mut screen, "name-a");
        screen.all_key(press(KeyCode::Enter), 10);
        screen.all_key(press(KeyCode::Char('i')), 10);
        screen.all_key(press(KeyCode::Enter), 10);
        let marks: Vec<_> = screen.all.marks.iter().cloned().collect();
        assert_eq!(marks, [("i".to_owned(), "a".to_owned())]);
    }

    /// A read begun before a kill and answered after the read begun since
    /// does not bring the killed session back.
    #[test]
    fn an_overview_read_before_a_kill_does_not_undo_it() {
        let before = daemon(
            "i",
            vec![
                session("s", vec![pane("p", false, 0)], 0),
                session("t", vec![pane("q", false, 0)], 0),
            ],
        );
        let after = daemon("i", vec![session("t", vec![pane("q", false, 0)], 0)]);
        let mut screen = all(vec![before.clone()]);
        screen.overview("i", Ok(after.overview.expect("an overview")), 2);
        screen.overview("i", Ok(before.overview.expect("an overview")), 1);
        screen.overview("i", Err("no answer within 5s".into()), 1);
        let killed = screen
            .nodes()
            .iter()
            .any(|n| matches!(n, Node::Session(_, s) if s.id == "s"));
        assert!(!killed, "the killed session is listed again");
        assert!(screen.daemons[0].overview_fresh);
    }

    /// q while confirmed kills are under way says so instead of closing on
    /// them; only once the last has ended does q close.
    #[test]
    fn q_waits_for_every_confirmed_action_to_end() {
        let mut screen = all(vec![daemon(
            "i",
            vec![
                session("s", vec![pane("p", false, 0)], 0),
                session("t", vec![pane("r", false, 0)], 0),
            ],
        )]);
        for s in ["s", "t"] {
            select(&mut screen, NodeId::Session("i".into(), s.into()));
            open(&mut screen, 'K');
            assert!(matches!(
                screen.all_key(press(KeyCode::Char('y')), 10),
                Effect::Act(_)
            ));
        }
        screen.acted();
        assert_eq!(screen.all_key(press(KeyCode::Char('q')), 10), Effect::None);
        assert!(
            screen
                .flash()
                .is_some_and(|f| f.contains("Still carrying out"))
        );
        screen.acted();
        assert_eq!(screen.all_key(press(KeyCode::Char('q')), 10), Effect::Close);
    }

    /// The last pane of a window killed hands the cursor to the pane above
    /// it, not to the next window's row.
    #[test]
    fn after_a_pane_kill_the_cursor_stays_among_its_siblings() {
        let two = |panes: &[&str]| {
            let mut s = session("s", panes.iter().map(|p| pane(p, false, 0)).collect(), 0);
            let mut w2 = s.windows[0].clone();
            (w2.id, w2.index, w2.panes) = ("w2".into(), 2, vec![pane("q", false, 0)]);
            s.windows.push(w2);
            daemon("i", vec![s])
        };
        let mut screen = all(vec![two(&["p1", "p2"])]);
        screen.all.toggled.insert("s".into());
        select(
            &mut screen,
            NodeId::Pane("i".into(), "s".into(), "s-w".into(), "p2".into()),
        );
        let after = two(&["p1"]);
        screen.overview("i", Ok(after.overview.expect("an overview")), 1);
        assert_eq!(
            screen.all.selected,
            Some(NodeId::Pane(
                "i".into(),
                "s".into(),
                "s-w".into(),
                "p1".into()
            ))
        );
    }
}
