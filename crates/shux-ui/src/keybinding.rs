//! Attach keybinding registry.
//!
//! Root and prefix key tables for built-in attach actions, plus user overrides
//! from config. Copy-mode's internal modal keys stay in `copy_mode.rs`.

use std::collections::HashMap;

use crossterm::event::KeyEvent;
use shux_core::config::{DEFAULT_UNLOCK_KEY, KeyPreset, KeysConfig};
use shux_rpc::attach::{ActionArgs, ActionKind};

use crate::keys::{KeyPress, KeyValue, Modifiers, NamedKey, parse_key_notation};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingTarget {
    Action(ActionKind, ActionArgs),
    Detach,
    /// Opens the attention screen; never sent to the daemon.
    Attention,
    /// Toggles lock mode (passes all keys through until unlocked); client-only.
    ToggleLock,
    /// Tombstone from `[keybindings] "<key>" = "none"` — unbinds a key.
    None,
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub key: KeyPress,
    pub target: BindingTarget,
    pub source: BindingSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingSource {
    BuiltIn,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingTable {
    Root,
    Prefix,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeybindingError {
    InvalidKey(String),
    UnknownAction(String),
    DuplicateLeader(String),
    InvalidUnlock(String),
    Conflict {
        table: BindingTable,
        key: String,
        existing: BindingSource,
    },
}

#[derive(Debug, Clone)]
pub struct KeybindingRegistry {
    prefix_notation: String,
    prefix_key: KeyPress,
    prefix2_notation: Option<String>,
    prefix2_key: Option<KeyPress>,
    unlock_notation: String,
    unlock_key: KeyPress,
    preset: KeyPreset,
    root: HashMap<KeyPress, Binding>,
    prefix: HashMap<KeyPress, Binding>,
}

impl KeybindingRegistry {
    #[cfg(test)]
    pub fn new(prefix: &str) -> Result<Self, KeybindingError> {
        Self::with_overrides(prefix, &HashMap::new())
    }

    #[cfg(test)]
    pub fn with_overrides(
        prefix: &str,
        overrides: &HashMap<String, String>,
    ) -> Result<Self, KeybindingError> {
        let keys = KeysConfig {
            prefix: prefix.to_string(),
            ..Default::default()
        };
        Self::from_config(&keys, overrides)
    }

    pub fn from_config(
        keys: &KeysConfig,
        overrides: &HashMap<String, String>,
    ) -> Result<Self, KeybindingError> {
        let prefix_key = parse_key_notation(&keys.prefix)
            .map(KeyPress::canonical)
            .ok_or_else(|| KeybindingError::InvalidKey(keys.prefix.clone()))?;
        let prefix2_key = match &keys.prefix2 {
            Some(p2) => {
                let parsed = parse_key_notation(p2)
                    .map(KeyPress::canonical)
                    .ok_or_else(|| KeybindingError::InvalidKey(p2.clone()))?;
                if parsed == prefix_key {
                    return Err(KeybindingError::DuplicateLeader(p2.clone()));
                }
                Some(parsed)
            }
            None => None,
        };
        let (unlock_notation, unlock_key) = match keys.unlock.as_deref() {
            Some(raw) => {
                let parsed = parse_key_notation(raw)
                    .map(KeyPress::canonical)
                    .ok_or_else(|| KeybindingError::InvalidUnlock(raw.to_string()))?;
                validate_unlock_key(raw, parsed, prefix_key, prefix2_key)?;
                (raw.to_string(), parsed)
            }
            None => default_unlock_key(prefix_key, prefix2_key),
        };

        let mut this = Self {
            prefix_notation: keys.prefix.clone(),
            prefix_key,
            prefix2_notation: keys.prefix2.clone(),
            prefix2_key,
            unlock_notation,
            unlock_key,
            preset: keys.preset,
            root: HashMap::new(),
            prefix: HashMap::new(),
        };
        this.load_defaults()?;
        // Sort user overrides for deterministic validation errors across HashMap seeds.
        let mut entries: Vec<_> = overrides.iter().collect();
        entries.sort_by_key(|(a, _)| *a);
        for (key, action) in entries {
            this.bind_user(key, action)?;
        }
        Ok(this)
    }

    pub fn prefix_key(&self) -> KeyPress {
        self.prefix_key
    }

    pub fn unlock_notation(&self) -> &str {
        &self.unlock_notation
    }

    pub fn resolve_root(&self, key: KeyEvent) -> Option<&BindingTarget> {
        let key = KeyPress::from_crossterm(key)?.canonical();
        self.root
            .get(&key)
            .map(|b| &b.target)
            .filter(|t| !matches!(t, BindingTarget::None))
    }

    pub fn resolve_prefix(&self, key: KeyEvent) -> Option<&BindingTarget> {
        let key = KeyPress::from_crossterm(key)?.canonical();
        self.prefix
            .get(&key)
            .map(|b| &b.target)
            .filter(|t| !matches!(t, BindingTarget::None))
    }

    pub fn is_prefix_key(&self, key: KeyEvent) -> bool {
        self.matching_prefix_notation(key).is_some()
    }

    /// Which leader key (`prefix` or `prefix2`) matched `key`, in config notation.
    pub fn matching_prefix_notation(&self, key: KeyEvent) -> Option<&str> {
        let kp = KeyPress::from_crossterm(key)?.canonical();
        if kp == self.prefix_key {
            Some(&self.prefix_notation)
        } else if self.prefix2_key == Some(kp) {
            self.prefix2_notation.as_deref()
        } else {
            None
        }
    }

    /// Whether `key` leaves lock mode: `[keys].unlock` or any root binding to `lock`.
    pub fn is_unlock_key(&self, key: KeyEvent) -> bool {
        let Some(kp) = KeyPress::from_crossterm(key).map(KeyPress::canonical) else {
            return false;
        };
        kp == self.unlock_key
            || self
                .root
                .get(&kp)
                .is_some_and(|b| b.target == BindingTarget::ToggleLock)
    }

    /// Whether a key bound here looks like another one in a legacy terminal.
    pub fn needs_disambiguation(&self) -> bool {
        self.root
            .values()
            .chain(self.prefix.values())
            .filter(|b| b.target != BindingTarget::None)
            .map(|b| b.key)
            .chain([self.prefix_key, self.unlock_key])
            .chain(self.prefix2_key)
            .any(crate::keyboard::needs_disambiguation)
    }

    /// Key notation currently bound in the prefix table to `target`, if any.
    /// Used to build live leader-armed hints that reflect user overrides/unbinds.
    pub fn prefix_hint_key(&self, target: &BindingTarget) -> Option<String> {
        let mut keys: Vec<String> = self
            .prefix
            .values()
            .filter(|b| &b.target == target)
            .map(|b| short_prefix_key(b.key))
            .collect();
        keys.sort();
        keys.into_iter().next()
    }

    /// Compact summary of live prefix bindings for the leader-armed status bar.
    pub fn leader_hints(&self) -> String {
        let mut parts = Vec::new();
        let sv = if self
            .prefix
            .get(&KeyPress::new(KeyValue::Char('|')).canonical())
            .is_some_and(|b| b.target == action(ActionKind::SplitVertical))
        {
            Some("|".to_string())
        } else {
            self.prefix_hint_key(&action(ActionKind::SplitVertical))
        };
        let sh = self.prefix_hint_key(&action(ActionKind::SplitHorizontal));
        match (sv, sh) {
            (Some(v), Some(h)) => parts.push(format!("{v}/{h} split")),
            (Some(v), None) => parts.push(format!("{v} split")),
            (None, Some(h)) => parts.push(format!("{h} split")),
            (None, None) => {}
        }
        let has_hjkl = [
            ('h', ActionKind::FocusLeft),
            ('j', ActionKind::FocusDown),
            ('k', ActionKind::FocusUp),
            ('l', ActionKind::FocusRight),
        ]
        .iter()
        .all(|&(ch, kind)| {
            self.prefix
                .get(&KeyPress::new(KeyValue::Char(ch)))
                .is_some_and(|b| b.target == action(kind))
        });
        if has_hjkl {
            parts.push("hjkl focus".to_string());
        }
        if let Some(k) = self.prefix_hint_key(&action(ActionKind::KillPane)) {
            parts.push(format!("{k} close"));
        }
        if let Some(k) = self.prefix_hint_key(&BindingTarget::ToggleLock) {
            parts.push(format!("{k} lock"));
        }
        if let Some(k) = self.prefix_hint_key(&action(ActionKind::ToggleHelp)) {
            parts.push(format!("{k} help"));
        }
        parts.push("esc cancel".to_string());
        parts.join(" · ")
    }

    fn load_defaults(&mut self) -> Result<(), KeybindingError> {
        if self.preset == KeyPreset::Alt {
            self.load_alt_preset()?;
        }

        for (key, target) in [
            ("|", action(ActionKind::SplitVertical)),
            ("v", action(ActionKind::SplitVertical)),
            ("-", action(ActionKind::SplitHorizontal)),
            ("s", action(ActionKind::SplitHorizontal)),
            ("space", action(ActionKind::SplitSmart)),
            ("h", action(ActionKind::FocusLeft)),
            ("j", action(ActionKind::FocusDown)),
            ("k", action(ActionKind::FocusUp)),
            ("l", action(ActionKind::FocusRight)),
            ("o", action(ActionKind::FocusNext)),
            ("z", action(ActionKind::ToggleZoom)),
            ("x", action(ActionKind::KillPane)),
            ("c", action(ActionKind::NewWindow)),
            ("n", action(ActionKind::NextWindow)),
            ("p", action(ActionKind::PrevWindow)),
            ("r", action(ActionKind::Redraw)),
            ("left", action(ActionKind::ResizeLeft)),
            ("right", action(ActionKind::ResizeRight)),
            ("up", action(ActionKind::ResizeUp)),
            ("down", action(ActionKind::ResizeDown)),
            ("?", action(ActionKind::ToggleHelp)),
            ("[", action(ActionKind::EnterCopyMode)),
            ("d", BindingTarget::Detach),
            ("a", BindingTarget::Attention),
            ("g", BindingTarget::ToggleLock),
        ] {
            self.insert(BindingTable::Prefix, key, target, BindingSource::BuiltIn)?;
        }
        for idx in 1..=9 {
            self.insert(
                BindingTable::Prefix,
                &idx.to_string(),
                BindingTarget::Action(
                    ActionKind::SwitchToWindow,
                    ActionArgs {
                        window_index: Some(idx),
                        ..Default::default()
                    },
                ),
                BindingSource::BuiltIn,
            )?;
        }
        Ok(())
    }

    fn load_alt_preset(&mut self) -> Result<(), KeybindingError> {
        for (key, target) in [
            ("alt-enter", action(ActionKind::SplitSmart)),
            ("alt-|", action(ActionKind::SplitVertical)),
            ("alt-\\", action(ActionKind::SplitVertical)),
            ("alt+minus", action(ActionKind::SplitHorizontal)),
            ("alt-left", action(ActionKind::FocusLeft)),
            ("alt-h", action(ActionKind::FocusLeft)),
            ("alt-right", action(ActionKind::FocusRight)),
            ("alt-l", action(ActionKind::FocusRight)),
            ("alt-up", action(ActionKind::FocusUp)),
            ("alt-k", action(ActionKind::FocusUp)),
            ("alt-down", action(ActionKind::FocusDown)),
            ("alt-j", action(ActionKind::FocusDown)),
            ("alt-z", action(ActionKind::ToggleZoom)),
            ("alt-x", action(ActionKind::KillPane)),
            ("alt-tab", action(ActionKind::FocusNext)),
            ("alt-n", action(ActionKind::NextWindow)),
            ("alt-p", action(ActionKind::PrevWindow)),
        ] {
            self.insert(BindingTable::Root, key, target, BindingSource::BuiltIn)?;
        }
        for idx in 1..=9 {
            let key = format!("alt-{idx}");
            self.insert(
                BindingTable::Root,
                &key,
                BindingTarget::Action(
                    ActionKind::SwitchToWindow,
                    ActionArgs {
                        window_index: Some(idx),
                        ..Default::default()
                    },
                ),
                BindingSource::BuiltIn,
            )?;
        }
        Ok(())
    }

    fn bind_user(&mut self, key: &str, action_name: &str) -> Result<(), KeybindingError> {
        let (table, key_part) = parse_sequence(key, self.prefix_key, self.prefix2_key)?;
        let target = parse_action(action_name)?;
        // Preserve backward compatibility with configs that left a root binding
        // on the same key as a leader: leader always wins in `KeyRouter`.
        if table == BindingTable::Root
            && target != BindingTarget::None
            && let Some(kp) = parse_key_notation(&key_part).map(KeyPress::canonical)
            && (kp == self.prefix_key || self.prefix2_key == Some(kp))
        {
            return Ok(());
        }
        self.insert(table, &key_part, target, BindingSource::User)
    }

    fn insert(
        &mut self,
        table: BindingTable,
        key: &str,
        target: BindingTarget,
        source: BindingSource,
    ) -> Result<(), KeybindingError> {
        let written =
            parse_key_notation(key).ok_or_else(|| KeybindingError::InvalidKey(key.into()))?;
        let key_press = written.canonical();
        let bindings = match table {
            BindingTable::Root => &mut self.root,
            BindingTable::Prefix => &mut self.prefix,
        };
        if let Some(existing) = bindings.get(&key_press)
            && (source != BindingSource::User || existing.source == BindingSource::User)
        {
            if existing.key == written {
                return Err(KeybindingError::Conflict {
                    table,
                    key: key.into(),
                    existing: existing.source,
                });
            }
            // Two spellings of one key: `alt-shift-h` wins over `alt-H`.
            if existing.key == key_press {
                return Ok(());
            }
        }
        bindings.insert(
            key_press,
            Binding {
                key: written,
                target,
                source,
            },
        );
        Ok(())
    }
}

fn default_unlock_key(prefix: KeyPress, prefix2: Option<KeyPress>) -> (String, KeyPress) {
    for candidate in [DEFAULT_UNLOCK_KEY, "f11", "ctrl-g", "ctrl-\\"] {
        if let Some(kp) = parse_key_notation(candidate).map(KeyPress::canonical)
            && kp != prefix
            && prefix2 != Some(kp)
        {
            return (candidate.to_string(), kp);
        }
    }
    // Every leader slot is at most 2 keys; the 4 candidates above always have a free key.
    unreachable!("default unlock candidates exceed the two leader slots")
}

fn validate_unlock_key(
    raw: &str,
    unlock: KeyPress,
    prefix: KeyPress,
    prefix2: Option<KeyPress>,
) -> Result<(), KeybindingError> {
    if unlock == prefix || prefix2 == Some(unlock) {
        return Err(KeybindingError::InvalidUnlock(format!(
            "{raw:?} matches a leader key"
        )));
    }
    if matches!(
        unlock.key,
        KeyValue::Named(
            NamedKey::CapsLock
                | NamedKey::ScrollLock
                | NamedKey::NumLock
                | NamedKey::PrintScreen
                | NamedKey::Pause
                | NamedKey::Menu
        )
    ) {
        return Err(KeybindingError::InvalidUnlock(format!(
            "{raw:?} cannot be matched by terminal key events"
        )));
    }
    if let KeyValue::Char(ch) = unlock.key
        && (unlock.modifiers.is_empty()
            || unlock.modifiers == Modifiers::NONE.with(Modifiers::SHIFT))
        && !ch.is_control()
    {
        return Err(KeybindingError::InvalidUnlock(format!(
            "{raw:?} is a plain printable key; use a function or modified key such as f12 or ctrl-g"
        )));
    }
    Ok(())
}

fn short_prefix_key(key: KeyPress) -> String {
    if key.modifiers.is_empty() {
        match key.key {
            KeyValue::Char(' ') => "Space".to_string(),
            KeyValue::Char(c) => c.to_string(),
            KeyValue::Named(n) => n.to_string(),
        }
    } else {
        key.to_string()
    }
}

fn action(kind: ActionKind) -> BindingTarget {
    BindingTarget::Action(kind, ActionArgs::default())
}

fn parse_sequence(
    sequence: &str,
    prefix_key: KeyPress,
    prefix2_key: Option<KeyPress>,
) -> Result<(BindingTable, String), KeybindingError> {
    let parts: Vec<_> = sequence.split_whitespace().collect();
    match parts.as_slice() {
        [single] => Ok((BindingTable::Root, (*single).to_string())),
        ["prefix", key] => Ok((BindingTable::Prefix, (*key).to_string())),
        ["prefix2", key] if prefix2_key.is_some() => Ok((BindingTable::Prefix, (*key).to_string())),
        [prefix, key] => {
            let parsed = parse_key_notation(prefix)
                .map(KeyPress::canonical)
                .ok_or_else(|| KeybindingError::InvalidKey((*prefix).into()))?;
            if parsed == prefix_key || prefix2_key == Some(parsed) {
                Ok((BindingTable::Prefix, (*key).to_string()))
            } else {
                Err(KeybindingError::InvalidKey(sequence.into()))
            }
        }
        _ => Err(KeybindingError::InvalidKey(sequence.into())),
    }
}

fn parse_action(name: &str) -> Result<BindingTarget, KeybindingError> {
    let normalized = name.replace(['_', '.'], "-").to_ascii_lowercase();
    let target = match normalized.as_str() {
        "none" | "unbind" => BindingTarget::None,
        "lock" | "toggle-lock" | "lock-mode" => BindingTarget::ToggleLock,
        "split-smart" | "pane-split-smart" => action(ActionKind::SplitSmart),
        "split-vertical" | "pane-split-vertical" => action(ActionKind::SplitVertical),
        "split-horizontal" | "pane-split-horizontal" => action(ActionKind::SplitHorizontal),
        "focus-left" | "pane-focus-left" => action(ActionKind::FocusLeft),
        "focus-right" | "pane-focus-right" => action(ActionKind::FocusRight),
        "focus-up" | "pane-focus-up" => action(ActionKind::FocusUp),
        "focus-down" | "pane-focus-down" => action(ActionKind::FocusDown),
        "focus-next" | "pane-focus-next" => action(ActionKind::FocusNext),
        "focus-prev" | "pane-focus-prev" => action(ActionKind::FocusPrev),
        "toggle-zoom" | "pane-toggle-zoom" => action(ActionKind::ToggleZoom),
        "kill-pane" | "pane-kill" => action(ActionKind::KillPane),
        "new-window" | "window-new" => action(ActionKind::NewWindow),
        "next-window" | "window-next" => action(ActionKind::NextWindow),
        "prev-window" | "previous-window" | "window-prev" => action(ActionKind::PrevWindow),
        "resize-left" | "pane-resize-left" => action(ActionKind::ResizeLeft),
        "resize-right" | "pane-resize-right" => action(ActionKind::ResizeRight),
        "resize-up" | "pane-resize-up" => action(ActionKind::ResizeUp),
        "resize-down" | "pane-resize-down" => action(ActionKind::ResizeDown),
        "redraw" => action(ActionKind::Redraw),
        "toggle-help" | "help" => action(ActionKind::ToggleHelp),
        "copy-mode" | "copy-enter" | "enter-copy-mode" => action(ActionKind::EnterCopyMode),
        "detach" | "session-detach" => BindingTarget::Detach,
        "attention" | "attention-screen" => BindingTarget::Attention,
        _ => return Err(KeybindingError::UnknownAction(name.into())),
    };
    Ok(target)
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;

    #[test]
    fn default_preset_has_no_root_bindings() {
        let reg = KeybindingRegistry::new("ctrl-space").unwrap();
        for code in [
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Char('|'),
            KeyCode::Char('\\'),
            KeyCode::Char('-'),
            KeyCode::Char('h'),
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Char('l'),
            KeyCode::Char('z'),
            KeyCode::Char('x'),
            KeyCode::Char('n'),
            KeyCode::Char('p'),
            KeyCode::Char('1'),
            KeyCode::Char('9'),
        ] {
            assert_eq!(
                reg.resolve_root(KeyEvent::new(code, KeyModifiers::ALT)),
                None,
                "default preset must not intercept Alt+{code:?}"
            );
        }
    }

    #[test]
    fn alt_preset_restores_all_26_legacy_alt_bindings() {
        let keys = KeysConfig {
            preset: KeyPreset::Alt,
            ..Default::default()
        };
        let reg = KeybindingRegistry::from_config(&keys, &HashMap::new()).unwrap();
        for (code, expected) in [
            (KeyCode::Enter, ActionKind::SplitSmart),
            (KeyCode::Char('|'), ActionKind::SplitVertical),
            (KeyCode::Char('\\'), ActionKind::SplitVertical),
            (KeyCode::Char('-'), ActionKind::SplitHorizontal),
            (KeyCode::Left, ActionKind::FocusLeft),
            (KeyCode::Char('h'), ActionKind::FocusLeft),
            (KeyCode::Right, ActionKind::FocusRight),
            (KeyCode::Char('l'), ActionKind::FocusRight),
            (KeyCode::Up, ActionKind::FocusUp),
            (KeyCode::Char('k'), ActionKind::FocusUp),
            (KeyCode::Down, ActionKind::FocusDown),
            (KeyCode::Char('j'), ActionKind::FocusDown),
            (KeyCode::Char('z'), ActionKind::ToggleZoom),
            (KeyCode::Char('x'), ActionKind::KillPane),
            (KeyCode::Tab, ActionKind::FocusNext),
            (KeyCode::Char('n'), ActionKind::NextWindow),
            (KeyCode::Char('p'), ActionKind::PrevWindow),
        ] {
            assert_eq!(
                reg.resolve_root(KeyEvent::new(code, KeyModifiers::ALT)),
                Some(&action(expected)),
                "alt preset missing Alt+{code:?}"
            );
        }
        for idx in 1..=9u16 {
            let ch = char::from_digit(u32::from(idx), 10).unwrap();
            assert_eq!(
                reg.resolve_root(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)),
                Some(&BindingTarget::Action(
                    ActionKind::SwitchToWindow,
                    ActionArgs {
                        window_index: Some(idx),
                        ..Default::default()
                    }
                )),
                "alt preset missing Alt+{idx}"
            );
        }
    }

    #[test]
    fn none_action_unbinds_prefix_and_preset_keys() {
        let keys = KeysConfig {
            preset: KeyPreset::Alt,
            ..Default::default()
        };
        let overrides = HashMap::from([
            ("alt-x".to_string(), "none".to_string()),
            ("prefix x".to_string(), "none".to_string()),
            ("alt-q".to_string(), "none".to_string()),
        ]);
        let reg = KeybindingRegistry::from_config(&keys, &overrides).unwrap();
        assert_eq!(
            reg.resolve_root(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
            None
        );
        assert_eq!(
            reg.resolve_prefix(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            None
        );
        // Other preset bindings remain intact.
        assert_eq!(
            reg.resolve_root(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT)),
            Some(&action(ActionKind::FocusLeft))
        );
    }

    #[test]
    fn default_prefix_binding_resolves_copy_mode_lock_and_windows() {
        let reg = KeybindingRegistry::new("ctrl-space").unwrap();
        assert_eq!(
            reg.resolve_prefix(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE)),
            Some(&action(ActionKind::EnterCopyMode))
        );
        assert_eq!(
            reg.resolve_prefix(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)),
            Some(&BindingTarget::ToggleLock)
        );
        for idx in 1..=9u16 {
            let ch = char::from_digit(u32::from(idx), 10).unwrap();
            assert_eq!(
                reg.resolve_prefix(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                Some(&BindingTarget::Action(
                    ActionKind::SwitchToWindow,
                    ActionArgs {
                        window_index: Some(idx),
                        ..Default::default()
                    }
                ))
            );
        }
    }

    #[test]
    fn prefix2_arms_leader_and_accepts_prefix_overrides() {
        let keys = KeysConfig {
            prefix: "ctrl-space".to_string(),
            prefix2: Some("ctrl-b".to_string()),
            ..Default::default()
        };
        let overrides = HashMap::from([("ctrl-b t".to_string(), "toggle-help".to_string())]);
        let reg = KeybindingRegistry::from_config(&keys, &overrides).unwrap();
        let p1 = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
        let p2 = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert_eq!(reg.matching_prefix_notation(p1), Some("ctrl-space"));
        assert_eq!(reg.matching_prefix_notation(p2), Some("ctrl-b"));
        assert_eq!(
            reg.resolve_prefix(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)),
            Some(&action(ActionKind::ToggleHelp))
        );
    }

    #[test]
    fn rejects_duplicate_leader_and_invalid_unlock_while_keeping_legacy_configs_valid() {
        let dup = KeysConfig {
            prefix: "ctrl-b".into(),
            prefix2: Some("ctrl-b".into()),
            ..Default::default()
        };
        assert!(matches!(
            KeybindingRegistry::from_config(&dup, &HashMap::new()),
            Err(KeybindingError::DuplicateLeader(_))
        ));

        let plain_unlock = KeysConfig {
            unlock: Some("x".into()),
            ..Default::default()
        };
        assert!(matches!(
            KeybindingRegistry::from_config(&plain_unlock, &HashMap::new()),
            Err(KeybindingError::InvalidUnlock(_))
        ));

        let leader_unlock = KeysConfig {
            prefix: "ctrl-space".into(),
            unlock: Some("ctrl-space".into()),
            ..Default::default()
        };
        assert!(matches!(
            KeybindingRegistry::from_config(&leader_unlock, &HashMap::new()),
            Err(KeybindingError::InvalidUnlock(_))
        ));

        // Existing config with `prefix = "f12"` and no explicit `unlock` must still load
        // by picking a non-conflicting default unlock key.
        let legacy_f12 = KeysConfig {
            prefix: "f12".into(),
            unlock: None,
            ..Default::default()
        };
        let reg = KeybindingRegistry::from_config(&legacy_f12, &HashMap::new()).unwrap();
        assert_eq!(reg.unlock_notation(), "f11");
        assert!(reg.is_unlock_key(KeyEvent::new(KeyCode::F(11), KeyModifiers::NONE)));
        assert!(!reg.is_unlock_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)));

        // Existing config with a leftover root binding on the leader still loads,
        // and the leader still wins without shadowing.
        let shadowed_keys = KeysConfig {
            prefix: "ctrl-b".into(),
            ..Default::default()
        };
        let overrides = HashMap::from([("ctrl-b".to_string(), "next-window".to_string())]);
        let reg = KeybindingRegistry::from_config(&shadowed_keys, &overrides).unwrap();
        assert!(reg.is_prefix_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)));
        assert_eq!(
            reg.resolve_root(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            None
        );

        // Unmatchable named keys are rejected as unlock keys.
        for bad in [
            "pause",
            "menu",
            "printscreen",
            "capslock",
            "scrolllock",
            "numlock",
        ] {
            let cfg = KeysConfig {
                unlock: Some(bad.into()),
                ..Default::default()
            };
            assert!(
                matches!(
                    KeybindingRegistry::from_config(&cfg, &HashMap::new()),
                    Err(KeybindingError::InvalidUnlock(_))
                ),
                "{bad} must be rejected as unlock key"
            );
        }

        // `backtab` and `shift-tab` normalize to BackTab+SHIFT so they round-trip.
        for notation in ["backtab", "shift-tab"] {
            let cfg = KeysConfig {
                unlock: Some(notation.into()),
                ..Default::default()
            };
            let reg = KeybindingRegistry::from_config(&cfg, &HashMap::new()).unwrap();
            assert!(
                reg.is_unlock_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
                "{notation} must match crossterm BackTab+SHIFT"
            );
        }
    }

    #[test]
    fn prefix_a_opens_the_attention_screen_and_the_name_binds_it() {
        let reg = KeybindingRegistry::new("ctrl-space").unwrap();
        let a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        assert_eq!(reg.resolve_prefix(a), Some(&BindingTarget::Attention));
        let overrides = HashMap::from([("alt-w".to_string(), "attention".to_string())]);
        let reg = KeybindingRegistry::with_overrides("ctrl-space", &overrides).unwrap();
        let w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::ALT);
        assert_eq!(reg.resolve_root(w), Some(&BindingTarget::Attention));
    }

    #[test]
    fn user_override_adds_root_binding_and_replaces_builtin() {
        let keys = KeysConfig {
            preset: KeyPreset::Alt,
            ..Default::default()
        };
        let overrides = HashMap::from([("alt-h".to_string(), "next-window".to_string())]);
        let reg = KeybindingRegistry::from_config(&keys, &overrides).unwrap();
        let target = reg.resolve_root(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT));
        assert_eq!(target, Some(&action(ActionKind::NextWindow)));
    }

    #[test]
    fn prefix_alias_targets_prefix_table() {
        let overrides = HashMap::from([("prefix t".to_string(), "toggle-help".to_string())]);
        let reg = KeybindingRegistry::with_overrides("ctrl-space", &overrides).unwrap();
        let target = reg.resolve_prefix(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        assert_eq!(target, Some(&action(ActionKind::ToggleHelp)));
    }

    /// Configs that name one key twice loaded before keys had one spelling.
    #[test]
    fn of_two_spellings_of_a_key_the_plain_one_wins() {
        for (other, plain, code) in [
            ("alt-H", "alt-shift-h", KeyCode::Char('H')),
            ("alt-backtab", "alt-shift-tab", KeyCode::BackTab),
        ] {
            let overrides = HashMap::from([
                (other.to_string(), "toggle-help".to_string()),
                (plain.to_string(), "next-window".to_string()),
            ]);
            let reg = KeybindingRegistry::with_overrides("ctrl-space", &overrides).unwrap();
            assert_eq!(
                reg.resolve_root(KeyEvent::new(code, KeyModifiers::ALT | KeyModifiers::SHIFT)),
                Some(&action(ActionKind::NextWindow)),
                "{plain}"
            );
        }
    }

    #[test]
    fn every_key_shux_looks_for_counts_towards_disambiguation() {
        let needs = |keys: &KeysConfig, bound: &[(&str, &str)]| {
            let overrides = bound.iter().map(|(k, a)| (k.to_string(), a.to_string()));
            KeybindingRegistry::from_config(keys, &overrides.collect())
                .unwrap()
                .needs_disambiguation()
        };
        let defaults = KeysConfig::default();
        let alt = KeysConfig {
            preset: KeyPreset::Alt,
            ..Default::default()
        };
        assert!(!needs(&defaults, &[]));
        assert!(!needs(&alt, &[]));
        assert!(needs(&defaults, &[("ctrl-i", "lock")]));
        assert!(!needs(&defaults, &[("ctrl-i", "none")]));
        let ctrl_i = || Some("ctrl-i".to_string());
        let second = KeysConfig {
            prefix2: ctrl_i(),
            ..Default::default()
        };
        assert!(needs(&second, &[]));
        let unlock = KeysConfig {
            unlock: ctrl_i(),
            ..Default::default()
        };
        assert!(needs(&unlock, &[]));
    }

    #[test]
    fn unknown_action_is_rejected() {
        let overrides = HashMap::from([("alt-h".to_string(), "does-not-exist".to_string())]);
        assert!(matches!(
            KeybindingRegistry::with_overrides("ctrl-space", &overrides),
            Err(KeybindingError::UnknownAction(_))
        ));
    }

    #[test]
    fn leader_hints_reflect_unbinds() {
        let overrides = HashMap::from([
            ("prefix x".to_string(), "none".to_string()),
            ("prefix g".to_string(), "none".to_string()),
        ]);
        let reg = KeybindingRegistry::with_overrides("ctrl-space", &overrides).unwrap();
        let hints = reg.leader_hints();
        assert!(!hints.contains("close"), "{hints}");
        assert!(!hints.contains("lock"), "{hints}");
        assert!(hints.contains("esc cancel"), "{hints}");
    }
}
