//! What a terminal types for a key, as kitty, Ghostty and a legacy-only
//! terminal encode it, and the keyboard modes a program has put it in.
//!
//! Every rule is a port of the function named beside it: `key_encoding.c` in
//! kitty at 95e51d83, and `key_encode.zig`, `function_keys.zig` and
//! `kitty.zig` under `src/input` in Ghostty at d8983371, both of 2026-12-23,
//! with Option acting as Alt. It shares nothing with shux, so that a mistake in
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
    /// A key of a US layout: its unshifted character.
    Char(char),
    /// A key of another layout: its character, what Shift makes of it, and the
    /// character of the US key in its place.
    Other(char, char, char),
    Enter,
    Tab,
    Backspace,
    Esc,
    /// `CSI 1 ; m X`: arrows, Home, End.
    Cursor(u8),
    /// `CSI n ; m ~`.
    Tilde(u8),
    F(u8),
    /// A keypad key, by its number in the kitty protocol.
    Pad(u32),
    Menu,
    /// A key with no text, nor any form outside the kitty protocol: its number.
    Special(u32),
    /// A modifier or lock key by itself: its number.
    Modifier(u32),
    /// Text an input method commits, with no key behind it.
    Text(&'static str),
}

pub const SHIFT: u8 = 1;
pub const ALT: u8 = 2;
pub const CTRL: u8 = 4;
pub const SUPER: u8 = 8;
/// Ghostty knows neither this nor Meta.
pub const HYPER: u8 = 16;
pub const META: u8 = 32;
pub const CAPS_LOCK: u8 = 64;
pub const NUM_LOCK: u8 = 128;
pub const LOCKS: u8 = CAPS_LOCK | NUM_LOCK;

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
        for (bit, name) in [
            (NUM_LOCK, "numlock+"),
            (CAPS_LOCK, "capslock+"),
            (META, "meta-"),
            (HYPER, "hyper-"),
            (SUPER, "super-"),
            (CTRL, "ctrl-"),
            (ALT, "alt-"),
            (SHIFT, "shift-"),
        ] {
            if self.mods & bit != 0 {
                write!(f, "{name}")?;
            }
        }
        match self.code {
            Code::Char(' ') => write!(f, "space"),
            Code::Char(c) | Code::Other(c, ..) => write!(f, "{c}"),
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

/// The byte Ctrl makes of `c`: kitty's `ctrled_key`, Ghostty's `ctrlSeq`.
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

/// The character `key` types with nothing but Shift and the locks counted, as
/// macOS has it: with Caps Lock on, Shift still makes a capital.
fn character(key: Key) -> Option<char> {
    let shift = key.mods & SHIFT != 0;
    let (plain, shifted) = match key.code {
        Code::Char(c) => (c, shifted(c)),
        Code::Other(c, shifted, _) => (c, shifted),
        Code::Pad(n) => {
            let c = pad_character(n)?;
            (c, c)
        }
        _ => return None,
    };
    let mut capital = plain.to_uppercase();
    Some(match (capital.next(), capital.next()) {
        _ if shift => shifted,
        (Some(capital), None) if key.mods & CAPS_LOCK != 0 => capital,
        _ => plain,
    })
}

/// What a keypad key types with Num Lock on.
pub fn pad_character(number: u32) -> Option<char> {
    match number {
        57399..=57413 => "0123456789./*-+".chars().nth(number as usize - 57399),
        57415 => Some('='),
        57416 => Some(','),
        _ => None,
    }
}

/// The text both terminals attach to `key`: none once a modifier other than
/// Shift is held (kitty's `xkb_glfw.c`, Ghostty's `consumed_mods`).
pub fn text_of(key: Key) -> String {
    match key.code {
        Code::Text(t) => t.to_string(),
        _ if key.mods & !(SHIFT | LOCKS) != 0 => String::new(),
        _ => character(key).map(String::from).unwrap_or_default(),
    }
}

/// A key's number and final byte in the kitty protocol, where a character does
/// not give it: the table in kitty's `encode_function_key`, and in Ghostty's
/// `kitty.zig`.
fn functional(code: Code) -> Option<(u32, char)> {
    Some(match code {
        Code::Enter => (13, 'u'),
        Code::Tab => (9, 'u'),
        Code::Backspace => (127, 'u'),
        Code::Esc => (27, 'u'),
        Code::Cursor(x) => (1, char::from(x)),
        Code::Tilde(n) => (n.into(), '~'),
        Code::F(n @ (1 | 2 | 4)) => (1, char::from(b'P' + n - 1)),
        Code::F(n @ 1..=12) => (f_number(n).into(), '~'),
        Code::F(n) => (57376 + u32::from(n) - 13, 'u'),
        Code::Menu => (57363, 'u'),
        Code::Pad(n) | Code::Special(n) | Code::Modifier(n) => (n, 'u'),
        Code::Char(_) | Code::Other(..) | Code::Text(_) => return None,
    })
}

/// The number before `~` of a function key outside the kitty protocol, by
/// Ghostty's `function_keys.zig`.
fn f_number(n: u8) -> u8 {
    match n {
        3 => 13,
        5 => 15,
        6..=10 => n + 11,
        11..=14 => n + 12,
        15 | 16 => n + 13,
        17..=20 => n + 14,
        _ => n + 21,
    }
}

/// Enter, Tab, Backspace and Escape as kitty's
/// `legacy_functional_key_encoding_with_modifiers` has them.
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

fn is_c0(code: Code) -> bool {
    matches!(code, Code::Enter | Code::Tab | Code::Backspace | Code::Esc)
}

/// kitty's `encode_printable_ascii_key_legacy`; `None` where it has no form.
fn kitty_ascii(key: char, shifted: Option<char>, mut mods: u8) -> Option<Vec<u8>> {
    let mut c = key;
    if mods & SHIFT != 0
        && let Some(s) = shifted
        && (mods & CTRL == 0 || !key.is_ascii_lowercase())
    {
        c = s;
        mods &= !SHIFT;
    }
    if c == ' ' && matches!(mods, m if m == CTRL | SHIFT || m == ALT | SHIFT) {
        mods &= !SHIFT;
    }
    let control = || ctrled(c).unwrap_or(c as u8);
    match mods {
        0 => Some(vec![c as u8]),
        ALT => Some(vec![0x1b, c as u8]),
        CTRL => Some(vec![control()]),
        m if m == CTRL | ALT => Some(vec![0x1b, control()]),
        _ => None,
    }
}

fn control_of(c: char) -> String {
    ctrled(c).map_or(c, char::from).to_string()
}

/// Terminal.app and its like: Ctrl-Shift-letter is Ctrl-letter.
fn legacy_only(modes: Modes, key: Key) -> Vec<u8> {
    let Key { code, mods } = key;
    let text = text_of(key);
    if !text.is_empty() {
        return text.into_bytes();
    }
    let held = Key {
        mods: mods & SHIFT,
        ..key
    };
    if let Some(typed) = character(held) {
        let body = match code {
            _ if mods & CTRL == 0 => typed.to_string(),
            Code::Other(.., base) if !typed.is_ascii() => control_of(base),
            Code::Char(c) if c.is_ascii_lowercase() => control_of(c),
            _ => control_of(typed.to_ascii_lowercase()),
        };
        let alt = if mods & ALT != 0 { "\x1b" } else { "" };
        return format!("{alt}{body}").into_bytes();
    }
    kitty(Modes { kitty: 0, ..modes }, key, Event::Press)
}

/// The fields of `CSI key:shifted:base ; mods:event ; text X`.
#[derive(Default)]
struct Csi<'a> {
    number: u32,
    shifted: Option<char>,
    base: Option<char>,
    mods: u8,
    event: Option<Event>,
    text: &'a str,
}

impl Csi<'_> {
    /// kitty's `serialize`, and Ghostty's `encodeFull`: a press is not spelled
    /// out, and a 1 with nothing after it is left off before a letter.
    fn write(&self, last: char) -> Vec<u8> {
        use std::fmt::Write;
        let mut out = String::from("\x1b[");
        let event = self.event.filter(|&e| e != Event::Press);
        let second = self.mods != 0 || event.is_some();
        if self.number != 1 || second || !self.text.is_empty() {
            let _ = write!(out, "{}", self.number);
        }
        match (self.shifted, self.base) {
            (Some(s), Some(b)) => write!(out, ":{}:{}", s as u32, b as u32),
            (Some(s), None) => write!(out, ":{}", s as u32),
            (None, Some(b)) => write!(out, "::{}", b as u32),
            (None, None) => Ok(()),
        }
        .expect("a String takes it");
        if second {
            let _ = write!(out, ";{}", u16::from(self.mods) + 1);
            if let Some(e) = event {
                let _ = write!(out, ":{}", e as u8);
            }
        } else if !self.text.is_empty() {
            out.push(';');
        }
        for (i, c) in self.text.chars().enumerate() {
            let _ = write!(out, "{}{}", if i == 0 { ';' } else { ':' }, c as u32);
        }
        out.push(last);
        out.into_bytes()
    }
}

/// kitty's `encode_glfw_key_event`.
fn kitty(modes: Modes, key: Key, event: Event) -> Vec<u8> {
    let flag = |bit: u8| modes.kitty & bit != 0;
    let (disambiguate, events, all) = (flag(1), flag(2), flag(8));
    let Key { mut code, mods } = key;
    if matches!(code, Code::Modifier(_)) && !all {
        return Vec::new();
    }
    if !disambiguate && !all {
        code = without_pad(code);
    }
    let text = text_of(key);
    if !all && !text.is_empty() && event != Event::Release {
        return text.into_bytes();
    }
    // `encode_key`.
    if event == Event::Release && !events {
        return Vec::new();
    }
    // `convert_glfw_mods`: alternates alone do not bring the locks in.
    let mods = if modes.kitty & !4 == 0 {
        mods & !LOCKS
    } else {
        mods
    };
    let csi = Csi {
        mods,
        event: events.then_some(event),
        text: if flag(16) && event != Event::Release {
            &text
        } else {
            ""
        },
        ..Csi::default()
    };
    if functional(code).is_some() {
        return kitty_function(modes, code, event, csi);
    }
    let (key, shifted, base) = match code {
        Code::Char(c) => (c, Some(shifted(c)).filter(|&s| s != c), None),
        Code::Other(c, shifted, base) => (
            c,
            Some(shifted).filter(|&s| s != c),
            Some(base).filter(|&b| b != c),
        ),
        _ if event == Event::Release => return Vec::new(),
        _ => ('\0', None, None),
    };
    let shifted = shifted.filter(|_| mods & SHIFT != 0);
    let alternates = flag(4) && (shifted.is_some() || base.is_some());
    let repeats = events && event != Event::Press;
    if !repeats && !alternates && csi.text.is_empty() && !disambiguate && !all {
        let ascii = |c: char| c == ' ' || c.is_ascii_graphic();
        let plain = if ascii(key) || shifted.is_some_and(ascii) {
            kitty_ascii(key, shifted, mods)
        } else {
            base.filter(|&b| ascii(b) && [CTRL, ALT, CTRL | ALT].contains(&mods))
                .and_then(|b| kitty_ascii(b, None, mods))
        };
        if let Some(bytes) = plain {
            return bytes;
        }
    }
    Csi {
        number: key as u32,
        shifted: shifted.filter(|_| alternates),
        base: base.filter(|_| alternates),
        ..csi
    }
    .write('u')
}

/// kitty's `convert_kp_key_to_normal_key`: all but the separator.
fn without_pad(code: Code) -> Code {
    match code {
        Code::Pad(57414) => Code::Enter,
        Code::Pad(57416 | 57427) => code,
        Code::Pad(n @ 57417..=57420) => Code::Cursor(b"DCAB"[n as usize - 57417]),
        Code::Pad(n @ 57421..=57422) => Code::Tilde((n - 57416) as u8),
        Code::Pad(57423) => Code::Cursor(b'H'),
        Code::Pad(57424) => Code::Cursor(b'F'),
        Code::Pad(n @ 57425..=57426) => Code::Tilde((n - 57423) as u8),
        Code::Pad(n) => {
            let c = pad_character(n).expect("a keypad character");
            Code::Other(c, c, c)
        }
        code => code,
    }
}

/// The keypad's middle key, with Num Lock off.
const PAD_BEGIN: Code = Code::Pad(57427);

/// kitty's `encode_function_key`.
fn kitty_function(modes: Modes, code: Code, event: Event, csi: Csi) -> Vec<u8> {
    let flag = |bit: u8| modes.kitty & bit != 0;
    let (disambiguate, all) = (flag(1), flag(8));
    let legacy = modes.kitty & (1 | 2 | 8) == 0;
    let (number, last) = match code {
        PAD_BEGIN => (1, 'E'),
        Code::Menu if legacy => (29, '~'),
        _ => functional(code).expect("a function key"),
    };
    let ss3 = |x: char| vec![0x1b, b'O', x as u8];
    if modes.app_cursor && legacy && csi.mods == 0 && "ABCDEFH".contains(last) {
        return ss3(last);
    }
    if csi.mods == 0 {
        if !disambiguate && !all && code == Code::Esc {
            return b"\x1b".to_vec();
        }
        if legacy && let Code::F(n @ 1..=4) = code {
            return ss3(char::from(b'P' + n - 1));
        }
    } else if legacy && is_c0(code) {
        return c0_key(code, csi.mods);
    }
    if csi.mods & !LOCKS == 0 && !all && is_c0(code) && code != Code::Esc {
        return if event == Event::Release {
            Vec::new()
        } else {
            c0_key(code, 0)
        };
    }
    Csi { number, ..csi }.write(last)
}

/// Ghostty's `kitty`: any flag at all has it tell keys apart.
fn ghostty_kitty(modes: Modes, key: Key, event: Event) -> Vec<u8> {
    let flag = |bit: u8| modes.kitty & bit != 0;
    let (events, all) = (flag(2), flag(8));
    let Key { code, mods } = key;
    let early = is_c0(code) && code != Code::Esc;
    if event == Event::Release && (!events || (!all && early)) {
        return Vec::new();
    }
    let text = text_of(key);
    if !all && event != Event::Release {
        if early && mods & !LOCKS == 0 {
            return c0_key(code, 0);
        }
        if !text.is_empty() {
            return text.into_bytes();
        }
    }
    let entry = match code {
        Code::Char(c) | Code::Other(c, ..) => (c as u32, 'u'),
        Code::Text(_) if event == Event::Release => return Vec::new(),
        Code::Text(t) => return t.into(),
        // `kitty.zig` does not count Scroll Lock among the modifiers.
        Code::Modifier(n) if !all && n != SCROLL_LOCK => return Vec::new(),
        _ => functional(code).expect("a function key"),
    };
    let mut csi = Csi {
        number: entry.0,
        mods,
        event: events.then_some(event),
        text: if flag(16) && event != Event::Release {
            &text
        } else {
            ""
        },
        ..Csi::default()
    };
    if flag(4)
        && let Some(typed) = character(key)
    {
        let base = match code {
            Code::Other(.., base) => Some(base),
            Code::Pad(_) => character(key),
            _ => None,
        };
        csi.shifted = Some(typed).filter(|&t| t as u32 != csi.number && mods & SHIFT != 0);
        csi.base = base.filter(|&b| b as u32 != csi.number && b != typed);
    }
    // `encodeSpecial` spells out a press.
    if !matches!(entry.1, 'u' | '~') && csi.event == Some(Event::Press) {
        let press = format!("\x1b[1;{}:1{}", u16::from(mods) + 1, entry.1);
        return press.into_bytes();
    }
    csi.write(entry.1)
}

pub const SCROLL_LOCK: u32 = 57359;
/// The keypad's separator, on keyboards that have one.
pub const SEPARATOR: u32 = 57416;

/// Ghostty's `pcStyleFunctionKey`, over the tables in `function_keys.zig`. The
/// keypad is numeric whatever DECKPAM says, by mode 1035's default.
fn ghostty_function(modes: Modes, code: Code, mods: u8) -> Option<Vec<u8>> {
    let modified = |number: u8, last: char| {
        let csi = Csi {
            number: number.into(),
            mods,
            ..Csi::default()
        };
        csi.write(last)
    };
    let code = match code {
        Code::Pad(57414) => return Some(b"\r".to_vec()),
        Code::Pad(n @ 57399..=57413) => {
            return pad_character(n).map(|c| vec![c as u8]);
        }
        Code::Pad(57415 | 57416) => return None,
        PAD_BEGIN => Code::Cursor(b'E'),
        code => without_pad(code),
    };
    Some(match code {
        Code::Cursor(x) if mods == 0 && modes.app_cursor => vec![0x1b, b'O', x],
        Code::Cursor(x) => modified(1, char::from(x)),
        Code::Tilde(n) => modified(n, '~'),
        Code::Menu => modified(29, '~'),
        Code::F(n @ 1..=4) if mods == 0 => vec![0x1b, b'O', b'P' + n - 1],
        Code::F(n @ (1 | 2 | 4)) => modified(1, char::from(b'P' + n - 1)),
        Code::F(n) => modified(f_number(n), '~'),
        _ if is_c0(code) => {
            let plain = match (code, mods & !SUPER) {
                (_, 0) if mods == 0 => true,
                (Code::Backspace, CTRL) if mods == CTRL => true,
                (Code::Backspace, _) => !modes.modify_other,
                (Code::Tab, SHIFT | ALT) | (Code::Enter | Code::Esc, ALT) => {
                    !modes.modify_other && mods & SUPER == 0
                }
                _ => false,
            };
            if plain {
                c0_key(code, mods)
            } else {
                let (number, _) = functional(code).expect("a function key");
                format!("\x1b[27;{};{number}~", mods + 1).into_bytes()
            }
        }
        _ => return None,
    })
}

/// Ghostty's `legacy`, on macOS with Option as Alt.
fn ghostty_legacy(modes: Modes, key: Key) -> Vec<u8> {
    let (code, mods) = (key.code, key.mods & !LOCKS);
    if let Some(bytes) = ghostty_function(modes, code, mods) {
        return bytes;
    }
    let (plain, typed) = match (code, character(key)) {
        (Code::Text(t), _) => return t.into(),
        (Code::Char(c) | Code::Other(c, ..), Some(typed)) => (c, typed),
        (_, Some(typed)) => (typed, typed),
        _ => return Vec::new(),
    };
    // xterm's `ModifyOtherKeys`, as copied there.
    let (held, number) = (mods != 0, typed as u32);
    if modes.modify_other
        && held
        && ((0x40..=0x7f).contains(&number) || mods & !SHIFT != 0 || typed == ' ')
    {
        return format!("\x1b[27;{};{number}~", mods + 1).into_bytes();
    }
    let escape = |rest: String| {
        if mods & ALT != 0 {
            format!("\x1b{rest}")
        } else {
            rest
        }
    };
    if mods & CTRL != 0 {
        // `ctrlSeq`.
        let base = match code {
            Code::Other(.., base) if !typed.is_ascii() => (mods & !ALT == CTRL).then_some(base),
            _ => Some(typed).filter(char::is_ascii),
        };
        let capital = base.is_some_and(|c| c.is_ascii_uppercase() && mods & SHIFT != 0);
        let byte = base
            .map(|c| if c.is_ascii_uppercase() { plain } else { c })
            .filter(|c| !capital && mods & SUPER == 0 && !matches!(c, 'i' | 'm' | '['))
            .filter(|&c| c != '@' || mods & SHIFT == 0)
            .and_then(ctrled);
        if let Some(byte) = byte {
            return escape(char::from(byte).to_string()).into_bytes();
        }
        let char = if mods & SHIFT != 0 {
            typed.to_ascii_lowercase()
        } else {
            typed
        };
        let shift = if char == plain { SHIFT } else { 0 };
        let csi = Csi {
            number: char as u32,
            mods: mods & (ALT | CTRL | shift),
            ..Csi::default()
        };
        return csi.write('u');
    }
    // `legacyAltPrefix`: the character, or the key's own where it is not ASCII.
    match mods {
        m if m & ALT != 0 => escape(if typed.is_ascii() { typed } else { plain }.into()),
        m if m & SUPER != 0 => String::new(),
        _ => typed.into(),
    }
    .into_bytes()
}
