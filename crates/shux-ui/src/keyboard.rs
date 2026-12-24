//! What a key's bytes mean, and the form a pane's program asked for them in.
//!
//! The terminal is kept in the focused pane's keyboard modes, so what it types
//! is already right and passes through. [`for_pane`] changes a key only when
//! the terminal typed it for other modes: just before a focus change reached
//! it, or because the user's bindings need more told apart.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use shux_vt::TerminalModes;

use crate::keys::{KeyPress, KeyValue, Modifiers, NamedKey};

const ESC: u8 = 0x1b;

// The kitty keyboard protocol's flags.
const DISAMBIGUATE: u8 = 1;
const EVENTS: u8 = 2;
const ALTERNATES: u8 = 4;
const ALL_KEYS: u8 = 8;
const TEXT: u8 = 16;

// Keys by their numbers in the protocol.
const MENU: u32 = 57363;
/// The one keypad key kitty has no other form of.
const KEYPAD_SEPARATOR: u32 = 57416;

// The protocol's modifier bits, once the 1 it adds is taken off.
const SHIFT: u16 = 1;
const ALT: u16 = 2;
const CTRL: u16 = 4;
const SUPER: u16 = 8;
const HYPER: u16 = 16;
const META: u16 = 32;
const CAPS_LOCK: u16 = 64;
const LOCKS: u16 = CAPS_LOCK | 128;

/// The keyboard modes of a terminal, or those a pane's program asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyEncoding {
    /// kitty keyboard protocol flags.
    pub kitty: u8,
    /// xterm's `modifyOtherKeys` level.
    pub modify_other_keys: u8,
    /// DECCKM.
    pub application_cursor: bool,
    /// DECKPAM.
    pub application_keypad: bool,
}

impl KeyEncoding {
    pub fn of(modes: &TerminalModes) -> Self {
        Self {
            kitty: modes.kitty_keyboard_flags(),
            modify_other_keys: modes.keyboard.modify_other_keys,
            application_cursor: modes.application_cursor_keys,
            application_keypad: modes.application_keypad,
        }
    }

    /// The modes to put a terminal in for these to be served, when the user's
    /// bindings need keys told apart that a legacy terminal runs together, or
    /// a held key told from one typed again.
    pub fn widened(self, disambiguate: bool, repeats: bool) -> Self {
        let mut kitty = self.kitty;
        // ALTERNATES too: only the terminal knows what its layout makes of Shift.
        if disambiguate || repeats {
            kitty |= DISAMBIGUATE | ALTERNATES;
        }
        if repeats {
            kitty |= EVENTS;
        }
        Self { kitty, ..self }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// `CSI code ; mods u`
    Unicode,
    /// `CSI 27 ; mods ; code ~`
    Modify,
    /// `CSI 1 ; mods X`, or `ESC O X`
    Letter(u8),
    /// `CSI n ; mods ~`
    Tilde,
}

/// A key the terminal sent as an escape sequence of its own.
#[derive(Debug, Clone, Copy)]
struct Sequence<'a> {
    form: Form,
    /// `ESC O`, not `CSI`.
    ss3: bool,
    /// The key's Unicode code, or the number before a `~`.
    code: u32,
    /// What Shift makes of the key on the user's layout.
    shifted: Option<char>,
    /// The key in its place on a US layout, where it is another.
    base: Option<char>,
    mods: u16,
    /// 1 press, 2 repeat, 3 release, where the terminal said.
    event: Option<u16>,
    text: &'a str,
}

impl<'a> Sequence<'a> {
    fn read(token: &'a [u8]) -> Option<Self> {
        if let &[ESC, b'O', x @ (b'A'..=b'F' | b'H' | b'P'..=b'S')] = token {
            return Some(Self {
                ss3: true,
                ..Self::key(Form::Letter(x), 1, 0)
            });
        }
        let (&last, params) = token.strip_prefix(b"\x1b[")?.split_last()?;
        let params = std::str::from_utf8(params).ok()?;
        let mut fields = params.split(';');
        let number = |s: Option<&str>| s?.parse::<u32>().ok();
        let mut codes = fields.next()?.split(':');
        let first = codes.next();
        let mut alternate = || number(codes.next()).and_then(char::from_u32);
        let (shifted, base) = (alternate(), alternate());
        let (second, third) = (fields.next(), fields.next().unwrap_or(""));
        if fields.next().is_some() {
            return None;
        }
        let mut held = second.unwrap_or("").split(':');
        let mods = match held.next() {
            None | Some("") => 0,
            mods => u16::try_from(number(mods)?).ok()?.saturating_sub(1),
        };
        let event = match held.next() {
            None | Some("") => None,
            event => Some(u16::try_from(number(event)?).ok()?),
        };
        let code = number(first);
        let key = |form, code| Self {
            shifted,
            base,
            event,
            ..Self::key(form, code, mods)
        };
        match last {
            b'u' => {
                let printable = |c: &str| {
                    let c = c.parse().ok().and_then(char::from_u32);
                    c.is_some_and(|c| !c.is_control())
                };
                let text = third.is_empty() || third.split(':').all(printable);
                text.then_some(Self {
                    text: third,
                    ..key(Form::Unicode, code?)
                })
            }
            b'~' if code == Some(27) && !third.is_empty() => {
                // The character, where the other forms have the key: small with
                // Shift held if Caps Lock is on.
                let c = char::from_u32(number(Some(third))?)?;
                Some(Self {
                    shifted: (mods & SHIFT != 0 && !c.is_lowercase()).then_some(c),
                    ..Self::key(Form::Modify, unshifted(c) as u32, mods)
                })
            }
            b'~' => Some(key(Form::Tilde, code?)),
            b'A'..=b'F' | b'H' | b'P'..=b'S' if matches!(first, Some("" | "1")) => {
                Some(key(Form::Letter(last), 1))
            }
            _ => None,
        }
    }

    fn key(form: Form, code: u32, mods: u16) -> Self {
        Self {
            form,
            ss3: false,
            code,
            shifted: None,
            base: None,
            mods,
            event: None,
            text: "",
        }
    }

    /// The modifiers held, without the locks.
    fn held(&self) -> u16 {
        self.mods & !LOCKS
    }

    fn released(&self) -> bool {
        self.event == Some(3)
    }

    /// Enter, Tab or Backspace with nothing held: typed as itself unless every
    /// key is reported.
    fn is_early(&self) -> bool {
        self.is_character() && matches!(self.code, 9 | 13 | 127) && self.held() == 0
    }

    fn is_character(&self) -> bool {
        matches!(self.form, Form::Unicode | Form::Modify)
    }

    /// A modifier or lock key by itself.
    fn is_modifier(&self) -> bool {
        self.form == Form::Unicode && matches!(self.code, 57358..=57360 | 57441..=57454)
    }

    /// A modifier by itself, which is told of only where every key is. Ghostty
    /// counts Scroll Lock as any other key, told apart with the rest.
    fn is_untold_modifier(&self, all: bool, apart: bool) -> bool {
        self.is_modifier() && !all && !(apart && self.code == 57359)
    }

    /// The key's character, as Shift makes it, on a US layout where the
    /// terminal does not say.
    fn character(&self, shift: bool) -> Option<char> {
        let c = char::from_u32(self.code).filter(|&c| is_text(c) && self.is_character())?;
        Some(if shift {
            self.shifted.unwrap_or_else(|| shifted(c))
        } else {
            c
        })
    }

    /// The character this types, in the case Shift and Caps Lock make of it.
    fn typed(&self) -> Option<char> {
        let shift = self.mods & SHIFT != 0;
        let caps = self.mods & CAPS_LOCK != 0 && self.held() & !SHIFT == 0;
        let caps = caps && char::from_u32(self.code).is_some_and(char::is_alphabetic);
        self.character(shift != caps)
    }

    /// The bytes of a key that types itself whatever the modes, unless every
    /// key is reported: text, with at most Shift held, and [`Self::is_early`].
    fn plain(&self) -> Option<Vec<u8>> {
        if self.is_early() {
            return Some(vec![self.code as u8]);
        }
        if self.held() & !SHIFT != 0 {
            return None;
        }
        if self.text.is_empty() {
            return self.typed().map(|c| c.to_string().into_bytes());
        }
        let text = self.text.split(':');
        let text: Option<String> = text.map(|c| char::from_u32(c.parse().ok()?)).collect();
        text.map(String::into_bytes)
    }

    /// The bytes a terminal in legacy mode types, by the kitty protocol's
    /// table; `None` if legacy mode has none for this key.
    fn legacy(&self, application_cursor: bool) -> Option<Vec<u8>> {
        let held = self.held();
        let (shift, ctrl) = (held & SHIFT != 0, held & CTRL != 0);
        match self.form {
            Form::Letter(x) if self.mods == 0 => {
                let ss3 = application_cursor || matches!(x, b'P'..=b'S');
                return Some(vec![ESC, if ss3 { b'O' } else { b'[' }, x]);
            }
            Form::Tilde if self.mods == 0 && self.code == 13 => return Some(b"\x1bOR".to_vec()),
            Form::Letter(_) | Form::Tilde => return Some(self.sequence(false)),
            _ if self.code == MENU => {
                return Some(Self::key(Form::Tilde, 29, self.mods).sequence(false));
            }
            _ => {}
        }
        let body = match self.code {
            13 | 27 => vec![self.code as u8],
            127 => vec![if ctrl { 0x08 } else { 0x7f }],
            9 if shift => b"\x1b[Z".to_vec(),
            9 => vec![b'\t'],
            _ if held & !(SHIFT | ALT | CTRL) != 0 => return None,
            _ => {
                let key = self.character(false)?;
                let shifts = shift && !(ctrl && key.is_ascii_lowercase());
                let mut c = self.character(shifts)?;
                let chord = held & (ALT | CTRL) == ALT | CTRL;
                // Shift makes nothing of the key, unless the character is its work.
                let made = self.form == Form::Modify && self.shifted == Some(c);
                if shift && c == key && if c == ' ' { chord } else { !made } {
                    return None;
                }
                if !c.is_ascii() {
                    c = self.base.filter(|base| !shift && base.is_ascii())?;
                }
                match ctrl.then(|| control(c)).flatten() {
                    Some(byte) => vec![byte],
                    None => c.to_string().into_bytes(),
                }
            }
        };
        let lead: &[u8] = if held & ALT != 0 { &[ESC] } else { &[] };
        Some([lead, &body].concat())
    }

    /// The bytes xterm's `modifyOtherKeys` 2 has for this key, if it has any.
    fn modified(&self) -> Option<Vec<u8>> {
        let held = self.held();
        let code = match self.code {
            127 if held == CTRL => return Some(vec![0x08]),
            code @ (9 | 13 | 27 | 127) if held != 0 && self.is_character() => code,
            _ => {
                let c = self.character(false)?;
                let upper = held & SHIFT != 0 || (self.mods & CAPS_LOCK != 0 && c.is_alphabetic());
                self.character(upper).filter(|_| held != 0)? as u32
            }
        };
        Some(format!("\x1b[27;{};{code}~", held + 1).into_bytes())
    }

    /// The key as `CSI`, with all it carries but, unless wanted, `alternates`.
    fn sequence(&self, alternates: bool) -> Vec<u8> {
        let mut out = String::from("\x1b[");
        let mut second = String::new();
        if self.mods != 0 || self.event.is_some() {
            second = format!(";{}", self.mods + 1);
            if let Some(event) = self.event {
                second += &format!(":{event}");
            }
        } else if !self.text.is_empty() {
            second = ";".into();
        }
        let last = match self.form {
            Form::Letter(x) => char::from(x),
            Form::Tilde => '~',
            Form::Unicode | Form::Modify => 'u',
        };
        if !(matches!(self.form, Form::Letter(_)) && second.is_empty()) {
            out += &self.code.to_string();
        }
        if alternates {
            let (shifted, base) = self.alternates();
            let shifted = shifted.map(|c| (c as u32).to_string());
            if let Some(base) = base {
                out += &format!(":{}:{}", shifted.unwrap_or_default(), base as u32);
            } else if let Some(shifted) = shifted {
                out += &format!(":{shifted}");
            }
        }
        out += &second;
        if !self.text.is_empty() {
            out += &format!(";{}", self.text);
        }
        out.push(last);
        out.into_bytes()
    }

    fn alternates(&self) -> (Option<char>, Option<char>) {
        let other = |c: &char| *c as u32 != self.code;
        (self.shifted.filter(other), self.base.filter(other))
    }

    /// The key in the form a program that asked for `asked` reads, as kitty
    /// would type it; empty if such a program is not told of it.
    fn write(&self, asked: KeyEncoding) -> Vec<u8> {
        let flag = |bits| asked.kitty & bits != 0;
        let untold = self.is_untold_modifier(flag(ALL_KEYS), flag(DISAMBIGUATE));
        if untold || (self.released() && !flag(EVENTS)) {
            return Vec::new();
        }
        let modify = asked.kitty == 0 && asked.modify_other_keys == 2;
        let mut key = *self;
        if !flag(DISAMBIGUATE | ALL_KEYS)
            && (modify || self.code != KEYPAD_SEPARATOR)
            && let Some(plain) = keypad(self.code)
        {
            // Ghostty types these as if nothing were held.
            let bare = modify && matches!(self.code, 57399..=57414);
            key = Self {
                mods: if bare { 0 } else { self.mods },
                event: self.event,
                ..plain
            };
        }
        if !flag(ALL_KEYS)
            && let Some(bytes) = key.plain()
        {
            if !self.released() {
                return bytes;
            }
            if key.is_early() {
                return Vec::new();
            }
        }
        if modify && let Some(bytes) = key.modified() {
            return bytes;
        }
        // Alternates alone do not bring in the locks.
        if !flag(!ALTERNATES) {
            key.mods = key.held();
        }
        if !flag(EVENTS) {
            key.event = None;
        }
        if !flag(TEXT) {
            key.text = "";
        }
        let alternates = flag(ALTERNATES) && key.alternates() != (None, None);
        let legacy = match key.code {
            _ if flag(DISAMBIGUATE | ALL_KEYS) => false,
            27 if key.is_character() && key.mods == 0 => true,
            _ if !flag(EVENTS) && key.character(false).is_none() => true,
            // Text stays itself while nothing more is to be said of it.
            _ => {
                key.character(false).is_some()
                    && key.event.is_none_or(|event| event == 1)
                    && !alternates
                    && key.mods & LOCKS == 0
            }
        };
        legacy
            .then(|| key.legacy(asked.application_cursor))
            .flatten()
            .unwrap_or_else(|| key.sequence(alternates))
    }

    /// Whether some terminal in the modes `asked` types the key in this form.
    fn is_typed_in(&self, asked: KeyEncoding) -> bool {
        let flag = |bits| asked.kitty & bits != 0;
        let more = (self.event.is_some() && !flag(EVENTS))
            || (self.alternates() != (None, None)
                && self.form == Form::Unicode
                && !flag(ALTERNATES))
            || (!self.text.is_empty() && !flag(TEXT))
            || (self.mods & LOCKS != 0 && asked.kitty == 0)
            || self.is_untold_modifier(flag(ALL_KEYS), asked.kitty != 0);
        if more {
            return false;
        }
        if asked.kitty != 0 {
            let itself = self.plain().is_some() && (!self.released() || self.is_early());
            return self.form != Form::Modify && (flag(ALL_KEYS) || !itself);
        }
        match self.form {
            // Ghostty types these in legacy mode too.
            Form::Modify => asked.modify_other_keys > 0 || matches!(self.code, 9 | 13 | 27 | 127),
            Form::Letter(b'A'..=b'H') => self.mods != 0 || self.ss3 == asked.application_cursor,
            // Some terminals use the unmodified ones for other keys.
            Form::Letter(_) | Form::Tilde => true,
            Form::Unicode if self.code == KEYPAD_SEPARATOR => self.held() != 0,
            Form::Unicode => {
                // Ghostty, for a key Ctrl makes no byte of, or that of another,
                // and with Super held too; kitty, for the keypad. Letters and
                // Space are left out: Ctrl-C from the last pane has to arrive.
                let held = |bits| self.held() & bits != 0;
                let own = |c: char| {
                    let other = matches!(c, 'i' | 'm' | '[' | '@') || control(c).is_none();
                    let symbol = !c.is_alphabetic() && c != ' ';
                    let pad = c.is_ascii_digit() || "./*-+=".contains(c);
                    held(CTRL) && (other || symbol && !held(SHIFT))
                        || held(SHIFT) && held(ALT | CTRL) && pad
                };
                keypad(self.code).is_none()
                    && self.plain().is_none()
                    && (self.character(false).is_some_and(own) || self.legacy(false).is_none())
            }
        }
    }
}

/// `token`, one key as the terminal typed it, in the form a program that asked
/// for `asked` reads it; empty if such a program is not told of it.
/// `widened` says the terminal was asked for more than that.
pub fn for_pane(token: &[u8], asked: KeyEncoding, widened: bool) -> Vec<u8> {
    let Some(key) = Sequence::read(token) else {
        return token.to_vec();
    };
    // A terminal that took what it was asked for beyond `asked` types neither.
    let ignored = key.form == Form::Modify || key.ss3;
    if (!widened || ignored) && key.is_typed_in(asked) {
        return token.to_vec();
    }
    key.write(asked)
}

/// An arrow, Home or End with nothing held, as a terminal types it unasked.
fn is_cursor_key(token: &[u8]) -> bool {
    matches!(token, [ESC, b'[', b'A'..=b'D' | b'F' | b'H'])
}

/// Whether [`type_cursor_keys`] has anything to do in `bytes`.
pub fn has_cursor_keys(bytes: &[u8]) -> bool {
    bytes.windows(3).any(is_cursor_key)
}

/// Puts each such key in `bytes` in the form a program that asked for `asked`
/// reads, which is as long.
pub fn type_cursor_keys(bytes: &mut [u8], asked: KeyEncoding) {
    for at in 0..bytes.len().saturating_sub(2) {
        let key = &mut bytes[at..at + 3];
        if is_cursor_key(key) {
            key.copy_from_slice(&for_pane(key, asked, false));
        }
    }
}

/// `token` for shux's own screens over a pane, which read legacy keys; empty
/// for a key those have none for.
pub fn for_overlay(token: &[u8]) -> Vec<u8> {
    let Some(key) = Sequence::read(token) else {
        return token.to_vec();
    };
    if key.released() || key.is_modifier() {
        return Vec::new();
    }
    let key = Sequence {
        mods: key.mods,
        ..keypad(key.code).unwrap_or(key)
    };
    let mods = key.held();
    key.plain()
        .or_else(|| Sequence { mods, ..key }.legacy(false))
        .unwrap_or_default()
}

/// Whether `token` types something: not a release, nor a modifier by itself.
pub fn is_press(token: &[u8]) -> bool {
    Sequence::read(token).is_none_or(|key| !key.released() && !key.is_modifier())
}

/// Whether a legacy terminal types `key` as it does some other key, or not at
/// all.
pub fn needs_disambiguation(key: KeyPress) -> bool {
    let key = key.canonical();
    let mods = [
        (Modifiers::SHIFT, SHIFT),
        (Modifiers::ALT, ALT),
        (Modifiers::CTRL, CTRL),
        (Modifiers::SUPER, SUPER),
    ]
    .into_iter()
    .filter(|&(held, _)| key.modifiers.contains(held))
    .map(|(_, bit)| bit)
    .sum();
    let (form, code) = match key.key {
        KeyValue::Char(c) => (Form::Unicode, c as u32),
        KeyValue::Named(named) => match named {
            NamedKey::Backspace => (Form::Unicode, 127),
            NamedKey::Enter => (Form::Unicode, 13),
            NamedKey::Tab => (Form::Unicode, 9),
            NamedKey::Escape => (Form::Unicode, 27),
            // Function keys carry their modifiers in legacy mode too.
            _ => return false,
        },
    };
    let key_of = Sequence::key(form, code, mods);
    key_of
        .plain()
        .or_else(|| key_of.legacy(false))
        .and_then(|bytes| decode(&bytes))
        .and_then(KeyPress::from_crossterm)
        .is_none_or(|typed| typed.canonical() != key)
}

/// The key `token` stands for, with the meaning crossterm gives it; `None` for
/// a sequence no key is known to send.
pub fn decode(token: &[u8]) -> Option<KeyEvent> {
    let ctrl = |c: u8| KeyEvent::new(KeyCode::Char(c.into()), KeyModifiers::CONTROL);
    match *token {
        [] => None,
        [0] => Some(ctrl(b' ')),
        [b'\r'] => Some(KeyCode::Enter.into()),
        [b'\t'] => Some(KeyCode::Tab.into()),
        [ESC] => Some(KeyCode::Esc.into()),
        [0x7f] => Some(KeyCode::Backspace.into()),
        [c @ 1..=26] => Some(ctrl(c - 1 + b'a')),
        [c @ 0x1c..=0x1f] => Some(ctrl(c - 0x1c + b'4')),
        [ESC, b'[', b'Z'] => Some(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        // The Linux console's F1 to F5.
        [ESC, b'[', b'[', x @ b'A'..=b'E'] => Some(KeyCode::F(x - b'A' + 1).into()),
        [ESC, b'[' | b'O', _, ..] => event_of(&Sequence::read(token)?),
        [ESC, ref rest @ ..] => {
            let mut key = decode(rest)?;
            key.modifiers |= KeyModifiers::ALT;
            Some(key)
        }
        _ => {
            let mut chars = std::str::from_utf8(token).ok()?.chars();
            let c = chars.next().filter(|_| chars.next().is_none())?;
            let shift = if c.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            Some(KeyEvent::new(KeyCode::Char(c), shift))
        }
    }
}

fn event_of(key: &Sequence) -> Option<KeyEvent> {
    if key.mods & (HYPER | META) != 0 {
        return None;
    }
    let mut mods = KeyModifiers::empty();
    for (bit, flag) in [
        (SHIFT, KeyModifiers::SHIFT),
        (ALT, KeyModifiers::ALT),
        (CTRL, KeyModifiers::CONTROL),
        (SUPER, KeyModifiers::SUPER),
    ] {
        mods.set(flag, key.mods & bit != 0);
    }
    let key = &Sequence {
        mods: key.mods,
        event: key.event,
        ..keypad(key.code).unwrap_or(*key)
    };
    let code = match key.form {
        Form::Letter(x) => match x {
            b'A' => KeyCode::Up,
            b'B' => KeyCode::Down,
            b'C' => KeyCode::Right,
            b'D' => KeyCode::Left,
            b'H' => KeyCode::Home,
            b'F' => KeyCode::End,
            b'P'..=b'S' => KeyCode::F(x - b'P' + 1),
            _ => return None,
        },
        Form::Tilde => match u8::try_from(key.code).ok()? {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            n @ 11..=15 => KeyCode::F(n - 10),
            n @ 17..=21 => KeyCode::F(n - 11),
            n @ 23..=26 => KeyCode::F(n - 12),
            n @ 28..=29 => KeyCode::F(n - 13),
            n @ 31..=34 => KeyCode::F(n - 14),
            n @ 42..=46 => KeyCode::F(n - 21),
            _ => return None,
        },
        Form::Unicode | Form::Modify => match key.code {
            13 => KeyCode::Enter,
            9 if key.mods & SHIFT != 0 => KeyCode::BackTab,
            9 => KeyCode::Tab,
            27 => KeyCode::Esc,
            127 => KeyCode::Backspace,
            57376..=57398 => KeyCode::F((key.code - 57376 + 13) as u8),
            _ => {
                let typed = key.typed()?;
                if typed as u32 != key.code {
                    mods.remove(KeyModifiers::SHIFT);
                }
                KeyCode::Char(typed)
            }
        },
    };
    let kind = match key.event {
        Some(2) => KeyEventKind::Repeat,
        Some(3) => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    };
    Some(KeyEvent::new_with_kind(code, mods, kind))
}

/// Keys whose press shux took for itself, so that the rest of what the
/// terminal says of them is not the pane's either.
#[derive(Default)]
pub struct Taken {
    keys: Vec<KeyCode>,
    /// Until a key is pressed in this attach, a release is of one pressed
    /// before it, such as the Return that started it.
    pressed: bool,
}

impl Taken {
    /// The physical key, whatever Shift makes of it.
    pub(crate) fn code(key: KeyEvent) -> KeyCode {
        match key.code {
            KeyCode::Char(c) => KeyCode::Char(unshifted(c)),
            KeyCode::BackTab => KeyCode::Tab,
            code => code,
        }
    }

    pub fn take(&mut self, key: KeyEvent) {
        let code = Self::code(key);
        if !self.keys.contains(&code) {
            self.keys.push(code);
        }
    }

    /// Whether `key` only goes on with a press shux took. A held key that is
    /// `bound` by itself acts again.
    pub fn swallows(&mut self, key: KeyEvent, bound: bool) -> bool {
        let code = Self::code(key);
        let taken = self.keys.iter().position(|&k| k == code);
        match key.kind {
            KeyEventKind::Repeat => taken.is_some() && !bound,
            KeyEventKind::Release => {
                if let Some(at) = taken {
                    self.keys.swap_remove(at);
                }
                taken.is_some() || !self.pressed
            }
            KeyEventKind::Press => {
                self.pressed = true;
                if let Some(at) = taken {
                    self.keys.swap_remove(at);
                }
                false
            }
        }
    }
}

/// A character rather than a control or one of the private-use codes the kitty
/// protocol gives keys with none.
fn is_text(c: char) -> bool {
    !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(&c)
}

/// What a keypad key's own code stands for.
fn keypad(code: u32) -> Option<Sequence<'static>> {
    const TEXT: &[u8; 15] = b"0123456789./*-+";
    let key = |form, code| Some(Sequence::key(form, code, 0));
    // Shift makes nothing else of it.
    let text = |c: char| {
        Some(Sequence {
            shifted: Some(c),
            ..Sequence::key(Form::Unicode, c.into(), 0)
        })
    };
    match code {
        57399..=57413 => text(TEXT[(code - 57399) as usize].into()),
        57414 => key(Form::Unicode, 13),
        57415 => text('='),
        57416 => text(','),
        57417 => key(Form::Letter(b'D'), 1),
        57418 => key(Form::Letter(b'C'), 1),
        57419 => key(Form::Letter(b'A'), 1),
        57420 => key(Form::Letter(b'B'), 1),
        57421 => key(Form::Tilde, 5),
        57422 => key(Form::Tilde, 6),
        57423 => key(Form::Letter(b'H'), 1),
        57424 => key(Form::Letter(b'F'), 1),
        57425 => key(Form::Tilde, 2),
        57426 => key(Form::Tilde, 3),
        57427 => key(Form::Letter(b'E'), 1),
        _ => None,
    }
}

/// Each key of a US layout that Shift makes a symbol of, then that symbol.
const SYMBOLS: &[u8] = b"1!2@3#4$5%6^7&8*9(0)-_=+[{]}\\|;:'\",<.>/?`~";

/// What Shift makes of `c`, on a US layout where it is a symbol.
fn shifted(c: char) -> char {
    pair(c, 0).unwrap_or_else(|| single(c, c.to_uppercase()))
}

/// The key of `c` without Shift, on a US layout where it is a symbol.
pub(crate) fn unshifted(c: char) -> char {
    pair(c, 1).unwrap_or_else(|| single(c, c.to_lowercase()))
}

fn pair(c: char, side: usize) -> Option<char> {
    SYMBOLS
        .as_chunks::<2>()
        .0
        .iter()
        .find(|pair| char::from(pair[side]) == c)
        .map(|pair| char::from(pair[1 - side]))
}

fn single(c: char, mut mapped: impl Iterator<Item = char>) -> char {
    match (mapped.next(), mapped.next()) {
        (Some(one), None) => one,
        _ => c,
    }
}

/// The byte Ctrl makes of `c`, by the kitty protocol's table.
fn control(c: char) -> Option<u8> {
    Some(match c {
        ' ' | '2' | '@' => 0,
        'a'..='z' => c as u8 & 0x1f,
        '3' | '[' => 27,
        '4' | '\\' => 28,
        '5' | ']' => 29,
        '6' | '^' | '~' => 30,
        '7' | '/' | '_' => 31,
        '8' | '?' => 127,
        '0' | '1' | '9' => c as u8,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::parse_key_notation;

    const LEGACY: KeyEncoding = KeyEncoding {
        kitty: 0,
        modify_other_keys: 0,
        application_cursor: false,
        application_keypad: false,
    };

    fn kitty(flags: u8) -> KeyEncoding {
        KeyEncoding {
            kitty: flags,
            ..LEGACY
        }
    }

    fn shown(bytes: &[u8]) -> String {
        bytes.escape_ascii().to_string()
    }

    /// Keys the terminal typed for the pane focused before, or for the user's
    /// bindings, in the form the pane that gets them asked for.
    #[test]
    fn a_key_typed_for_other_modes_takes_the_form_the_pane_asked_for() {
        let modify = KeyEncoding {
            modify_other_keys: 2,
            ..LEGACY
        };
        let application = KeyEncoding {
            application_cursor: true,
            ..LEGACY
        };
        for (typed, asked, want) in [
            // From a kitty pane into a legacy one.
            ("\x1b[13;2u", LEGACY, "\r"),
            ("\x1b[13;3u", LEGACY, "\x1b\r"),
            ("\x1b[9;2u", LEGACY, "\x1b[Z"),
            ("\x1b[27u", LEGACY, "\x1b"),
            ("\x1b[127;5u", LEGACY, "\x08"),
            ("\x1b[99;5u", LEGACY, "\x03"),
            ("\x1b[97;3u", LEGACY, "\x1ba"),
            ("\x1b[97:65;2u", LEGACY, "A"),
            ("\x1b[92;4u", LEGACY, "\x1b|"),
            ("\x1b[97;65u", LEGACY, "A"),
            ("\x1b[97;133u", LEGACY, "\x01"),
            ("\x1b[0;;233u", LEGACY, "é"),
            ("\x1b[57414u", LEGACY, "\r"),
            ("\x1b[57400u", LEGACY, "1"),
            ("\x1b[57419;5u", LEGACY, "\x1b[1;5A"),
            ("\x1b[97;1:2u", LEGACY, "a"),
            ("\x1b[97;1:3u", LEGACY, ""),
            ("\x1b[57441;2u", LEGACY, ""),
            ("\x1b[1;5:1C", LEGACY, "\x1b[1;5C"),
            ("\x1b[3;1:2~", LEGACY, "\x1b[3~"),
            ("\x1b[A", application, "\x1bOA"),
            ("\x1bOA", LEGACY, "\x1b[A"),
            // modifyOtherKeys names the character, not the key: Caps Lock is
            // on in the first, and Shift made a symbol of an unknown key.
            ("\x1b[27;4;111~", LEGACY, "\x1bO"),
            ("\x1b[27;4;47~", LEGACY, "\x1b/"),
            ("\x1b[27;6;111~", LEGACY, "\x1b[111;6u"),
            // No legacy form: as kitty types it.
            ("\x1b[97;6u", LEGACY, "\x1b[97;6u"),
            ("\x1b[97;9u", LEGACY, "\x1b[97;9u"),
            // What Ghostty types in legacy mode is not another pane's.
            ("\x1b[27;2;13~", LEGACY, "\x1b[27;2;13~"),
            ("\x1b[105;5u", LEGACY, "\x1b[105;5u"),
            // Nor is what it types for Ctrl, Super and 4, or kitty for Ctrl,
            // Shift and 0 on the keypad.
            ("\x1b[52;5u", LEGACY, "\x1b[52;5u"),
            ("\x1b[48;6u", LEGACY, "\x1b[48;6u"),
            // Into a pane at modifyOtherKeys 2.
            ("\x1b[13;2u", modify, "\x1b[27;2;13~"),
            // kitty, which has no modifyOtherKeys, types this one anyway.
            ("\x1b[97;6u", modify, "\x1b[97;6u"),
            ("\x1b[97;5:2u", modify, "\x1b[27;5;97~"),
            ("\x1b[127;5u", modify, "\x08"),
            ("\x1b[97;2u", modify, "A"),
            ("\x1b[27u", modify, "\x1b"),
            ("\x1b[97;5:3u", modify, ""),
            // Into a kitty pane that asked for less, or from modifyOtherKeys.
            ("\x1b[27;2;13~", kitty(1), "\x1b[13;2u"),
            ("\x1b[27;6;65~", kitty(1), "\x1b[97;6u"),
            ("\x1b[27;1;13~", kitty(1), "\r"),
            ("\x1b[97;;97u", kitty(1), "a"),
            ("\x1b[13u", kitty(1), "\r"),
            ("\x1b[13;1:3u", kitty(3), ""),
            ("\x1b[97:65;6:2;65u", kitty(1), "\x1b[97;6u"),
            ("\x1b[97:65;6:2;65u", kitty(7), "\x1b[97:65;6:2u"),
            ("\x1b[97;5:3u", kitty(1), ""),
            ("\x1b[57441;2u", kitty(1), ""),
            ("\x1b[27u", kitty(1), "\x1b[27u"),
            ("\x03", kitty(5), "\x03"),
        ] {
            let got = for_pane(typed.as_bytes(), asked, false);
            assert_eq!(
                shown(&got),
                shown(want.as_bytes()),
                "{typed:?} for {asked:?}"
            );
        }
    }

    #[test]
    fn keys_told_apart_for_a_binding_reach_a_legacy_pane_as_it_knows_them() {
        for (typed, want) in [
            ("\x1b[105;5u", "\t"),
            ("\x1b[91;5u", "\x1b"),
            ("\x1b[13;5u", "\r"),
            ("\x1b[45;5u", "-"),
            ("\x1b[P", "\x1bOP"),
            ("\x1b[13~", "\x1bOR"),
            ("\x1b[97;6u", "\x1b[97;6u"),
            // The leader, held.
            ("\x1b[32;5:2u", "\0"),
            // Alt-Shift-7 on a German layout.
            ("\x1b[55:47;4u", "\x1b/"),
        ] {
            let got = for_pane(typed.as_bytes(), LEGACY, true);
            assert_eq!(shown(&got), shown(want.as_bytes()), "{typed:?}");
        }
    }

    #[test]
    fn what_follows_a_press_shux_took_is_shuxs_too() {
        let key = |form: &str| decode(form.as_bytes()).expect("a key");
        let mut taken = Taken::default();
        assert!(
            taken.swallows(key("\x1b[13;1:3u"), false),
            "a Return from before"
        );
        assert!(!taken.swallows(key("\x1b[104;4u"), false));
        taken.take(key("\x1b[104;4u"));
        // Shift went up first.
        assert!(taken.swallows(key("\x1b[104;3:2u"), false));
        assert!(
            !taken.swallows(key("\x1b[104;3:2u"), true),
            "a held binding"
        );
        assert!(!taken.swallows(key("\x1b[106;1:3u"), false), "another key");
        assert!(taken.swallows(key("\x1b[104;1:3u"), false));
        assert!(!taken.swallows(key("\x1b[104;1:3u"), false), "over by now");
    }

    /// What the program asked for stays as it is, and only what shux needs is
    /// added, whatever that was.
    #[test]
    fn a_terminal_is_widened_the_same_over_every_program() {
        let modify = |kitty| KeyEncoding {
            kitty,
            modify_other_keys: 2,
            ..LEGACY
        };
        assert_eq!(kitty(1).widened(false, false), kitty(1));
        for (asked, told_apart, repeats) in [(0, 5, 7), (1, 5, 7), (2, 7, 7), (31, 31, 31)] {
            for of in [kitty, modify] {
                assert_eq!(of(asked).widened(true, false), of(told_apart));
                assert_eq!(of(asked).widened(false, true), of(repeats));
            }
        }
        assert_eq!(for_pane(b"\x1b[105;5u", modify(0), true), b"\x1b[27;5;105~");
    }

    #[test]
    fn bindings_a_legacy_terminal_cannot_tell_apart_are_found() {
        let needs =
            |notation: &str| needs_disambiguation(parse_key_notation(notation).expect("a key"));
        for key in [
            "ctrl-space",
            "alt-enter",
            "alt-|",
            "ctrl-b",
            "alt-shift-h",
            "f5",
            "backtab",
            "ctrl-shift-left",
            "alt-H",
            "?",
            "alt-minus",
        ] {
            assert!(!needs(key), "{key}");
        }
        for key in [
            "shift-enter",
            "ctrl-enter",
            "ctrl-i",
            "ctrl-shift-a",
            "ctrl-1",
            "super-k",
            "ctrl-tab",
            "shift-space",
        ] {
            assert!(needs(key), "{key}");
        }
    }

    /// Shift shows in the character even when the terminal does not send it, and
    /// a key held with Hyper or Meta is not that key alone.
    #[test]
    fn a_key_decodes_to_the_character_it_types() {
        for (typed, want) in [
            ("\x1b[107;2u", Some('K')),
            ("\x1b[107:75;2u", Some('K')),
            ("\x1b[107;65u", Some('K')),
            ("\x1b[107;66u", Some('k')),
            ("\x1b[47;2u", Some('?')),
            ("\x1b[120;17u", None),
            ("\x1b[120;33u", None),
        ] {
            let code = decode(typed.as_bytes()).map(|key| key.code);
            assert_eq!(code, want.map(KeyCode::Char), "{typed:?}");
        }
    }

    /// A binding matches in whichever form the terminal types its key.
    #[test]
    fn every_form_of_a_key_is_the_same_press() {
        for (notation, forms) in [
            (
                "alt-|",
                &["\x1b|", "\x1b[92;4u", "\x1b[92:124;4u", "\x1b[27;4;124~"][..],
            ),
            (
                "alt-shift-h",
                &["\x1bH", "\x1b[104;4u", "\x1b[104:72;4u", "\x1b[27;4;72~"],
            ),
            (
                "ctrl-space",
                &["\0", "\x1b[32;5u", "\x1b[27;5;32~", "\x1b[32;197u"],
            ),
            (
                "shift-enter",
                &["\x1b[13;2u", "\x1b[27;2;13~", "\x1b[13;2:2u"],
            ),
            ("backtab", &["\x1b[Z", "\x1b[9;2u", "\x1b[27;2;9~"]),
            ("alt-left", &["\x1b[1;3D", "\x1b\x1b[D", "\x1b\x1bOD"]),
            ("f3", &["\x1bOR", "\x1b[13~", "\x1b[R"]),
        ] {
            let want = parse_key_notation(notation).expect("a key").canonical();
            for form in forms {
                let got = decode(form.as_bytes()).and_then(KeyPress::from_crossterm);
                assert_eq!(
                    got.map(KeyPress::canonical),
                    Some(want),
                    "{notation} as {form:?}"
                );
            }
        }
    }
}
