//! What a terminal types for a key, as kitty, Ghostty and a legacy-only
//! terminal encode it, and the keyboard modes a program has put it in.
//!
//! Written from `kitty/key_encoding.c` and Ghostty's `input/key_encode.zig`
//! and `input/function_keys.zig` (both read 2026-12-22), for a US layout with
//! Option acting as Meta. It shares nothing with shux, so that a mistake in
//! shux's own tables cannot hide here.

/// The keyboard modes of a terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    /// kitty progressive enhancement flags.
    pub kitty: u8,
    /// xterm `modifyOtherKeys` 2.
    pub modify_other: bool,
    /// DECCKM.
    pub app_cursor: bool,
    /// Mode 2004.
    pub brackets: bool,
}

impl Modes {
    /// The sequences a program prints to ask for these modes.
    pub fn request(self) -> String {
        let mut out = String::new();
        if self.kitty != 0 {
            out += &format!("\x1b[>{}u", self.kitty);
        }
        if self.modify_other {
            out += "\x1b[>4;2m";
        }
        if self.app_cursor {
            out += "\x1b[?1h\x1b=";
        }
        if self.brackets {
            out += "\x1b[?2004h";
        }
        out
    }

    /// The modes a terminal is in once it has been sent `output`.
    pub fn after(output: &[u8]) -> Self {
        let mut modes = Modes::default();
        let mut stacks = [vec![0u8], vec![0u8]];
        let mut alt = 0;
        let mut rest = output;
        while let Some(at) = rest.windows(2).position(|w| w == b"\x1b[") {
            rest = &rest[at + 2..];
            let Some(end) = rest.iter().position(|b| (0x40..=0x7e).contains(b)) else {
                break;
            };
            let (body, last) = (&rest[..end], rest[end]);
            rest = &rest[end + 1..];
            let Some((&mark, params)) = body.split_first() else {
                continue;
            };
            let params: Vec<u16> = String::from_utf8_lossy(params)
                .split(';')
                .map(|p| p.parse().unwrap_or(0))
                .collect();
            let stack = &mut stacks[alt];
            match (mark, last) {
                (b'>', b'u') => stack.push(params[0] as u8),
                (b'<', b'u') => {
                    for _ in 0..params[0].max(1) {
                        stack.pop();
                    }
                    if stack.is_empty() {
                        stack.push(0);
                    }
                }
                (b'=', b'u') => {
                    let (flags, now) = (params[0] as u8, stack.last_mut().expect("never empty"));
                    *now = flags;
                }
                (b'>', b'm') if params[0] == 4 => modes.modify_other = params.get(1) == Some(&2),
                (b'?', b'h' | b'l') => {
                    let on = last == b'h';
                    for p in params {
                        match p {
                            1 => modes.app_cursor = on,
                            2004 => modes.brackets = on,
                            1049 => alt = usize::from(on),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        modes.kitty = *stacks[alt].last().expect("never empty");
        modes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminal {
    Ghostty,
    Kitty,
    /// Knows neither the kitty protocol nor modifyOtherKeys, as Terminal.app.
    Legacy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// The key's unshifted character.
    Char(char),
    Enter,
    Tab,
    Backspace,
    Esc,
    /// `CSI 1 ; m X`: arrows, Home, End.
    Cursor(u8),
    /// `CSI n ; m ~`.
    Tilde(u8),
    F(u8),
    /// Text an input method commits, with no key behind it.
    Text(&'static str),
}

pub const SHIFT: u8 = 1;
pub const ALT: u8 = 2;
pub const CTRL: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub code: Code,
    pub mods: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Press = 1,
    Repeat = 2,
    Release = 3,
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (bit, name) in [(CTRL, "ctrl-"), (ALT, "alt-"), (SHIFT, "shift-")] {
            if self.mods & bit != 0 {
                write!(f, "{name}")?;
            }
        }
        match self.code {
            Code::Char(' ') => write!(f, "space"),
            Code::Char(c) => write!(f, "{c}"),
            Code::Cursor(b'A') => write!(f, "up"),
            Code::Cursor(b'B') => write!(f, "down"),
            Code::Cursor(b'C') => write!(f, "right"),
            Code::Cursor(b'D') => write!(f, "left"),
            Code::Cursor(b'H') => write!(f, "home"),
            Code::Cursor(_) => write!(f, "end"),
            Code::Tilde(2) => write!(f, "insert"),
            Code::Tilde(3) => write!(f, "delete"),
            Code::Tilde(5) => write!(f, "pageup"),
            Code::Tilde(_) => write!(f, "pagedown"),
            Code::Text(t) => write!(f, "text {t}"),
            other => write!(f, "{}", format!("{other:?}").to_lowercase()),
        }
    }
}

/// The character Shift makes of `c` on a US layout.
pub fn shifted(c: char) -> char {
    const PAIRS: &str = "1!2@3#4$5%6^7&8*9(0)-_=+[{]}\\|;:'\",<.>/?`~";
    if c.is_ascii_lowercase() {
        return c.to_ascii_uppercase();
    }
    let mut chars = PAIRS.chars();
    while let (Some(plain), Some(shift)) = (chars.next(), chars.next()) {
        if plain == c {
            return shift;
        }
    }
    c
}

/// The byte Ctrl makes of `c`, from the kitty spec's table.
fn ctrled(c: char) -> Option<u8> {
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

impl Terminal {
    /// What the terminal types for `event` on `key` in `modes`.
    pub fn encode(self, modes: Modes, key: Key, event: Event) -> Vec<u8> {
        match self {
            Terminal::Legacy if event == Event::Release => Vec::new(),
            Terminal::Legacy => legacy_only(modes, key),
            Terminal::Kitty => kitty(modes, key, event),
            Terminal::Ghostty if modes.kitty != 0 => ghostty_kitty(modes, key, event),
            Terminal::Ghostty if event == Event::Release => Vec::new(),
            Terminal::Ghostty => ghostty_legacy(modes, key),
        }
    }

    /// What the terminal types for a paste: these all replace or drop ESC, and
    /// send Return for a newline when the program did not ask for brackets.
    pub fn paste(self, modes: Modes, text: &str) -> Vec<u8> {
        if modes.brackets {
            format!("\x1b[200~{text}\x1b[201~").into_bytes()
        } else {
            text.replace('\n', "\r").into_bytes()
        }
    }
}

pub fn text_of(key: Key) -> String {
    match key.code {
        Code::Char(c) if key.mods & SHIFT != 0 => shifted(c).to_string(),
        Code::Char(c) => c.to_string(),
        Code::Text(t) => t.to_string(),
        _ => String::new(),
    }
}

/// The unmodified form of a function key outside the kitty protocol.
fn plain_function(modes: Modes, code: Code) -> Vec<u8> {
    match code {
        Code::Cursor(x) => vec![0x1b, if modes.app_cursor { b'O' } else { b'[' }, x],
        Code::Tilde(n) => format!("\x1b[{n}~").into_bytes(),
        Code::F(n @ 1..=4) => vec![0x1b, b'O', b'P' + n - 1],
        Code::F(n) => format!("\x1b[{}~", f_number(n)).into_bytes(),
        _ => unreachable!("{code:?} is not a function key"),
    }
}

fn f_number(n: u8) -> u8 {
    match n {
        3 => 13,
        5 => 15,
        6..=10 => n + 11,
        _ => n + 12,
    }
}

/// A function key as `CSI n ; mods[:event] X`. Ghostty spells out a press
/// (`:1`) for the forms that end in a letter.
fn csi_function(code: Code, mods: u8, event: Option<Event>, spell_press: bool) -> Vec<u8> {
    let (n, last) = match code {
        Code::Cursor(x) => (1, char::from(x)),
        Code::F(n @ (1 | 2 | 4)) => (1, char::from(b'P' + n - 1)),
        Code::F(n) => (f_number(n), '~'),
        Code::Tilde(n) => (n, '~'),
        _ => unreachable!("{code:?} is not a function key"),
    };
    let event = event.filter(|&e| e != Event::Press || (spell_press && last != '~'));
    match event {
        Some(e) => format!("\x1b[{n};{}:{}{last}", mods + 1, e as u8),
        None if mods != 0 => format!("\x1b[{n};{}{last}", mods + 1),
        None if n == 1 => format!("\x1b[{last}"),
        None => format!("\x1b[{n}{last}"),
    }
    .into_bytes()
}

/// Enter, Tab, Backspace and Escape by the kitty spec's C0 table.
fn c0_key(code: Code, mods: u8) -> Vec<u8> {
    let main: &[u8] = match code {
        Code::Enter => b"\r",
        Code::Esc => b"\x1b",
        Code::Backspace if mods & CTRL != 0 => b"\x08",
        Code::Backspace => b"\x7f",
        _ if mods & SHIFT != 0 => b"\x1b[Z",
        _ => b"\t",
    };
    let alt: &[u8] = if mods & ALT != 0 { b"\x1b" } else { b"" };
    [alt, main].concat()
}

fn c0_number(code: Code) -> Option<u32> {
    match code {
        Code::Enter => Some(13),
        Code::Tab => Some(9),
        Code::Backspace => Some(127),
        Code::Esc => Some(27),
        _ => None,
    }
}

/// A text key with modifiers by the kitty spec's legacy rules, or `None` where
/// the legacy encoding has no form for it.
fn legacy_text(c: char, mods: u8) -> Option<Vec<u8>> {
    let letter = c.is_ascii_lowercase();
    let (mut c, mut mods) = (c, mods);
    if mods & SHIFT != 0 && (shifted(c) != c || c == ' ') && !(mods & CTRL != 0 && letter) {
        c = shifted(c);
        mods &= !SHIFT;
    }
    let body = if mods & CTRL != 0 {
        vec![ctrled(c).unwrap_or(c as u8)]
    } else {
        c.to_string().into_bytes()
    };
    match mods {
        0 | CTRL => Some(body),
        ALT => Some([b"\x1b", &body[..]].concat()),
        m if m == CTRL | ALT => Some([b"\x1b", &body[..]].concat()),
        _ => None,
    }
}

/// Terminal.app and its like: Ctrl-Shift-letter is Ctrl-letter.
fn legacy_only(modes: Modes, key: Key) -> Vec<u8> {
    let Key { code, mods } = key;
    match code {
        Code::Char(c) => {
            let mods = if mods & CTRL != 0 && c.is_ascii_lowercase() {
                mods & !SHIFT
            } else {
                mods
            };
            legacy_text(c, mods).expect("Shift was folded")
        }
        Code::Text(t) => t.into(),
        _ if c0_number(code).is_some() => c0_key(code, mods),
        _ if mods == 0 => plain_function(modes, code),
        _ => csi_function(code, mods, None, false),
    }
}

/// `CSI key[:shifted] ; mods[:event] ; text u`.
fn csi_u(
    number: u32,
    shifted: Option<char>,
    mods: u8,
    event: Option<Event>,
    text: &str,
) -> Vec<u8> {
    let mut out = format!("\x1b[{number}");
    if let Some(s) = shifted {
        out += &format!(":{}", s as u32);
    }
    let event = event.filter(|&e| e != Event::Press);
    if mods != 0 || event.is_some() {
        out += &format!(";{}", mods + 1);
        if let Some(e) = event {
            out += &format!(":{}", e as u8);
        }
    } else if !text.is_empty() {
        out += ";";
    }
    for (i, c) in text.chars().enumerate() {
        out += &format!("{}{}", if i == 0 { ';' } else { ':' }, c as u32);
    }
    out += "u";
    out.into_bytes()
}

fn kitty(modes: Modes, key: Key, event: Event) -> Vec<u8> {
    let Key { code, mods } = key;
    let flag = |bit: u8| modes.kitty & bit != 0;
    let (disambiguate, events, alternates, all, embed) =
        (flag(1), flag(2), flag(4), flag(8), flag(16));
    if event == Event::Release && !events {
        return Vec::new();
    }
    let sent_event = events.then_some(event);
    let text = if mods & (CTRL | ALT) == 0 {
        text_of(key)
    } else {
        String::new()
    };
    if !all && !text.is_empty() && event != Event::Release {
        return text.into_bytes();
    }
    let legacy = !events && !disambiguate && !all;
    match code {
        Code::Text(_) if event == Event::Release => Vec::new(),
        Code::Text(_) => csi_u(0, None, 0, None, if embed { &text } else { "" }),
        Code::Char(c) => {
            let shift_to = (alternates && mods & SHIFT != 0 && shifted(c) != c).then(|| shifted(c));
            let simple = (event == Event::Press || !events) && shift_to.is_none();
            if simple
                && !disambiguate
                && !all
                && let Some(bytes) = legacy_text(c, mods)
            {
                return bytes;
            }
            let text = if embed && event != Event::Release {
                &text[..]
            } else {
                ""
            };
            csi_u(c as u32, shift_to, mods, sent_event, text)
        }
        _ => {
            if let Some(number) = c0_number(code) {
                let is_esc = code == Code::Esc;
                if mods == 0 && !all && !(is_esc && disambiguate) {
                    return if event == Event::Release && !is_esc {
                        Vec::new()
                    } else if event == Event::Release {
                        csi_u(number, None, 0, sent_event, "")
                    } else {
                        c0_key(code, 0)
                    };
                }
                if legacy {
                    return c0_key(code, mods);
                }
                return csi_u(number, None, mods, sent_event, "");
            }
            if legacy && mods == 0 {
                plain_function(modes, code)
            } else {
                csi_function(code, mods, sent_event, false)
            }
        }
    }
}

fn ghostty_kitty(modes: Modes, key: Key, event: Event) -> Vec<u8> {
    let Key { code, mods } = key;
    let flag = |bit: u8| modes.kitty & bit != 0;
    let (events, alternates, all, embed) = (flag(2), flag(4), flag(8), flag(16));
    let c0 = c0_number(code);
    if event == Event::Release && (!events || (!all && c0.is_some() && code != Code::Esc)) {
        return Vec::new();
    }
    let sent_event = events.then_some(event);
    // Shift that only chose the character is not a modifier of the text.
    let text = text_of(key);
    let plain_text = !text.is_empty() && mods & (CTRL | ALT) == 0;
    match code {
        Code::Text(t) if event != Event::Release => return t.into(),
        Code::Text(_) => return Vec::new(),
        _ => {}
    }
    if !all && event != Event::Release {
        if mods == 0 && c0.is_some() && code != Code::Esc {
            return c0_key(code, 0);
        }
        if plain_text {
            return text.into_bytes();
        }
    }
    match code {
        Code::Char(c) => {
            let shift_to = (alternates && mods & SHIFT != 0 && shifted(c) != c).then(|| shifted(c));
            let text = if embed && plain_text && event != Event::Release {
                &text[..]
            } else {
                ""
            };
            csi_u(c as u32, shift_to, mods, sent_event, text)
        }
        _ => match c0 {
            Some(number) => csi_u(number, None, mods, sent_event, ""),
            None => csi_function(code, mods, sent_event, true),
        },
    }
}

fn ghostty_legacy(modes: Modes, key: Key) -> Vec<u8> {
    let Key { code, mods } = key;
    let other = |number: u32| format!("\x1b[27;{};{number}~", mods + 1).into_bytes();
    match code {
        Code::Text(t) => t.into(),
        Code::Char(c) => {
            let typed = if mods & SHIFT != 0 { shifted(c) } else { c };
            if modes.modify_other
                && mods != 0
                && (mods != SHIFT || typed == ' ' || (0x40..=0x7f).contains(&(typed as u32)))
            {
                return other(typed as u32);
            }
            // A letter keeps its Shift; punctuation spent it on the character.
            let letter = c.is_ascii_lowercase();
            if mods & CTRL != 0 {
                let c0 = ctrled(typed).filter(|_| {
                    !(letter && mods & SHIFT != 0) && !matches!(typed, 'i' | 'm' | '[' | '@')
                });
                let Some(byte) = c0 else {
                    let shift = if letter || typed == c {
                        mods
                    } else {
                        mods & !SHIFT
                    };
                    let number = if letter { c } else { typed };
                    return csi_u(number as u32, None, shift, None, "");
                };
                return if mods & ALT != 0 {
                    vec![0x1b, byte]
                } else {
                    vec![byte]
                };
            }
            let mut out = if mods & ALT != 0 { vec![0x1b] } else { vec![] };
            out.extend(typed.to_string().bytes());
            out
        }
        Code::Backspace => match (modes.modify_other, mods) {
            (_, 0 | CTRL) | (false, _) => c0_key(code, mods),
            _ => other(127),
        },
        Code::Tab => match (modes.modify_other, mods) {
            (_, 0) | (false, SHIFT | ALT) => c0_key(code, mods),
            _ => other(9),
        },
        Code::Enter | Code::Esc => match (modes.modify_other, mods) {
            (_, 0) | (false, ALT) => c0_key(code, mods),
            _ => other(c0_number(code).expect("a C0 key")),
        },
        _ if mods == 0 => plain_function(modes, code),
        _ => csi_function(code, mods, None, false),
    }
}
