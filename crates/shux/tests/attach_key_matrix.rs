//! A program in a pane reads the bytes it would read in a bare terminal
//! (issue #410), whatever keyboard modes it asked for.
//!
//! One pane program runs twice: in a pane behind a real `shux session attach`,
//! and straight on a PTY. [`terminal_model`] plays the terminal for both. It
//! reads what is written to it, keeps the keyboard modes it was asked for, and
//! types each key as kitty, Ghostty or a legacy-only terminal does in them.

mod terminal_model;

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nix::fcntl::{F_SETFD, F_SETFL, FdFlag, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::pty::Winsize;
use shux_testkit::BUDGET;
use shux_vt::VirtualTerminal;

use shux_ui::keyboard::{KeyEncoding, for_pane};
use terminal_model::{
    ALT, CAPS_LOCK, CTRL, Code, Event, HYPER, Key, LOCKS, META, Modes, NUM_LOCK, SCROLL_LOCK,
    SEPARATOR, SHIFT, SUPER, Terminal,
};

const SCREEN: Winsize = Winsize {
    ws_row: 30,
    ws_col: 100,
    ws_xpixel: 0,
    ws_ypixel: 0,
};

/// F12 leads, so every other key is one the pane should get.
const DEFAULT_KEYS: &str = "[keys]\nprefix = \"f12\"\n";

/// A legacy terminal sends Return for this key, so telling it apart takes
/// more than the pane's program may have asked for.
const BOUND: Key = Key {
    code: Code::Enter,
    mods: CTRL | SHIFT,
};
/// With the `Alt` shortcuts too: see [`TAKEN`].
const BOUND_KEYS: &str = "[keys]\nprefix = \"f12\"\npreset = \"alt\"\n\
    [keybindings]\n\"ctrl-shift-enter\" = \"new-window\"\n";

struct Daemon {
    dir: tempfile::TempDir,
}

impl Daemon {
    fn new(config: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let config_dir = dir.path().join("config/shux");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(config_dir.join("config.toml"), config).expect("write config");
        std::fs::create_dir(dir.path().join("run")).expect("runtime dir");
        Self { dir }
    }

    fn shux(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_shux"));
        command
            .env("XDG_RUNTIME_DIR", self.dir.path().join("run"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env_remove("SHUX_SOCKET")
            .env("SHELL", "/bin/sh");
        command
    }

    fn create_session(&self, name: &str, command: &str) {
        let params = serde_json::json!({ "name": name, "command": command }).to_string();
        let out = self
            .shux()
            .args(["rpc", "call", "session.create", "--params", &params])
            .output()
            .expect("run shux");
        assert!(
            out.status.success(),
            "session.create: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let pid = std::fs::read_to_string(self.dir.path().join("run/shux/shux.pid"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        if let Some(pid) = pid
            && !shux_testkit::terminate(pid)
            && !std::thread::panicking()
        {
            panic!("daemon {pid} survived SIGTERM");
        }
    }
}

/// A program on a terminal that types what `kind` would.
struct Typist {
    kind: Terminal,
    attached: bool,
    keys: std::fs::File,
    output: Arc<Mutex<Vec<u8>>>,
    process: std::process::Child,
}

impl Drop for Typist {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Typist {
    fn run(kind: Terminal, attached: bool, mut command: Command) -> Self {
        let pty = nix::pty::openpty(Some(&SCREEN), None).expect("openpty");
        for fd in [&pty.master, &pty.slave] {
            fcntl(fd, F_SETFD(FdFlag::FD_CLOEXEC)).expect("set FD_CLOEXEC");
        }
        let slave: OwnedFd = pty.slave;
        let dup = || Stdio::from(slave.try_clone().expect("dup slave"));
        let process = command
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(dup())
            .stdout(dup())
            .stderr(dup())
            .spawn()
            .expect("spawn");
        drop(slave);
        let keys = std::fs::File::from(pty.master);
        fcntl(&keys, F_SETFL(OFlag::O_NONBLOCK)).expect("set O_NONBLOCK");
        let output = Arc::new(Mutex::new(Vec::new()));
        let (mut screen, sink) = (keys.try_clone().expect("clone master"), output.clone());
        // Ends when the program is killed: nothing else holds its terminal.
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                let mut fds = [PollFd::new(screen.as_fd(), PollFlags::POLLIN)];
                let _ = poll(&mut fds, PollTimeout::NONE);
                match screen.read(&mut buf) {
                    Ok(n) if n > 0 => sink
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    _ => break,
                }
            }
        });
        Self {
            kind,
            attached,
            keys,
            output,
            process,
        }
    }

    fn output(&self) -> MutexGuard<'_, Vec<u8>> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The modes this terminal is in once `text` is on its screen, in a frame
    /// written to the end.
    fn modes_once_drawn(&self, text: &str) -> Modes {
        shux_testkit::wait_for(&format!("{text:?} to be drawn"), || {
            let output = self.output();
            let begun = output.windows(8).rposition(|w| w == b"\x1b[?2026h");
            let ended = output.windows(8).rposition(|w| w == b"\x1b[?2026l");
            if begun > ended {
                return None;
            }
            shows(&output, text).then(|| Modes::after(&output))
        })
    }

    /// The modes this terminal is in once `end` ended its program, which a
    /// shell in modes [`SHELL`] had started.
    fn modes_left_by(&mut self, end: &mut Command) -> Modes {
        assert!(end.output().expect("run shux").status.success());
        shux_testkit::wait_for("the attach to exit", || {
            self.process.try_wait().expect("wait")
        });
        let left = || Modes::after(&[SHELL.request().as_bytes(), &self.output()].concat());
        // Its last bytes may still be on their way to `output`.
        shux_testkit::poll_until(MIRRORED, || left() == SHELL);
        left()
    }

    fn type_bytes(&mut self, mut rest: &[u8]) {
        while !rest.is_empty() {
            let n = shux_testkit::wait_for("the terminal to take more input", || {
                match self.keys.write(rest) {
                    Ok(n) => Some(n),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
                    Err(e) => panic!("type: {e}"),
                }
            });
            rest = &rest[n..];
        }
    }
}

#[derive(Clone, Copy)]
enum Row {
    Key(Key),
    Paste(&'static str),
}

/// Whether a terminal sent `output` has `text` on its screen.
fn shows(output: &[u8], text: &str) -> bool {
    let mut vt = VirtualTerminal::new(usize::from(SCREEN.ws_row), usize::from(SCREEN.ws_col));
    vt.process(output);
    let grid = vt.grid();
    (0..grid.rows()).any(|r| {
        let row = grid.visible_row(r);
        let line: String = (0..row.len()).map(|c| row[c].ch).collect();
        line.contains(text)
    })
}

impl std::fmt::Display for Row {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Row::Key(key) => write!(f, "{key}"),
            Row::Paste(text) => write!(f, "paste {text:?}"),
        }
    }
}

/// A shell that asked for the kitty protocol itself, as fish does.
const SHELL: Modes = Modes {
    kitty: 5,
    modify_other: false,
    app_cursor: false,
    brackets: false,
};

/// With `Alt`, the shortcuts [`BOUND_KEYS`] turns on among the matrix's keys.
const TAKEN: [Code; 9] = [
    Code::Enter,
    Code::Tab,
    Code::Char('p'),
    Code::Char('2'),
    Code::Char('-'),
    Code::Cursor(b'A'),
    Code::Cursor(b'B'),
    Code::Cursor(b'C'),
    Code::Cursor(b'D'),
];

/// Every key the matrix types, but for `bound` those that `kind` types in
/// `modes` just as it does one shux takes.
fn rows(kind: Terminal, modes: Modes, bound: bool) -> Vec<Row> {
    let press = |key| kind.encode(modes, key, Event::Press);
    let taken = TAKEN.map(|code| press(Key { code, mods: ALT }));
    let taken = |key| bound && (key == BOUND || taken.contains(&press(key)));
    let codes = [Code::Enter, Code::Tab, Code::Backspace, Code::Esc]
        .into_iter()
        .chain(" aimqop2/[];-`".chars().map(Code::Char))
        .chain(b"ABCDHF".iter().map(|&x| Code::Cursor(x)))
        .chain([2, 3, 5, 6].map(Code::Tilde))
        .chain((1..=11).map(Code::F));
    let mut rows = Vec::new();
    for code in codes {
        for mods in 0..=(SHIFT | ALT | CTRL) {
            let key = Key { code, mods };
            if !taken(key) {
                rows.push(Row::Key(key));
            }
        }
    }
    rows.extend(["é", "日本語", "👩‍💻"].map(|text| {
        Row::Key(Key {
            code: Code::Text(text),
            mods: 0,
        })
    }));
    rows.extend(["one\ttwo\nthree\x03é", "[A[13;2u"].map(Row::Paste));
    rows
}

/// Typed after each row, twice: `ESC [` and `ESC O` swallow the first.
const FENCE: Key = Key {
    code: Code::Char('z'),
    mods: 0,
};

/// The rows' bytes, each held, let go, and followed by the fence.
fn typed(kind: Terminal, modes: Modes, rows: &[Row]) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        match row {
            Row::Key(key) => {
                for event in [Event::Press, Event::Repeat, Event::Release] {
                    out.extend(kind.encode(modes, *key, event));
                }
            }
            Row::Paste(text) => out.extend(kind.paste(modes, text)),
        }
        for _ in 0..2 {
            out.extend(kind.encode(modes, FENCE, Event::Press));
        }
    }
    out
}

/// What was read for each row: the bytes between fences, in whichever form
/// they arrived.
fn by_row(read: &[u8]) -> Vec<Vec<u8>> {
    let fence = |rest: &[u8]| -> Option<usize> {
        if rest.first() == Some(&b'z') {
            return Some(1);
        }
        let tail = rest.strip_prefix(b"\x1b[122")?;
        let end = tail.iter().position(|b| b.is_ascii_alphabetic())?;
        (tail[end] == b'u').then_some(5 + end + 1)
    };
    let (mut rows, mut row, mut at, mut fenced) = (Vec::new(), Vec::new(), 0, false);
    while at < read.len() {
        if let Some(n) = fence(&read[at..]) {
            (at, fenced) = (at + n, true);
            continue;
        }
        if std::mem::take(&mut fenced) {
            rows.push(std::mem::take(&mut row));
        }
        row.push(read[at]);
        at += 1;
    }
    if fenced {
        rows.push(row);
    }
    rows
}

/// Asks for `modes`, draws the colour probes and `READY`, then keeps what it
/// reads in `got`.
fn pane_program(modes: Modes, got: &Path) -> String {
    format!(
        "stty raw -echo; printf '{}\\033[38;2;1;2;3mRE%s\\033[38;5;208mA%s\\033[34mDY\\033[0m' '' ''; \
         exec cat > '{}'",
        modes.request().replace('\x1b', "\\033"),
        got.display()
    )
}

/// How long an attach may take to put its terminal in the pane's modes.
const MIRRORED: std::time::Duration = std::time::Duration::from_secs(2);

/// The modes the program's terminal is in once it is up.
fn modes_of(typist: &Typist) -> Modes {
    typist.modes_once_drawn("READY");
    // An attach puts its terminal in the pane's modes soon after its first
    // frame. One that never does is the matrix's to report.
    if typist.attached {
        let set = |w: &[u8]| w == b"\x1b[=";
        shux_testkit::poll_until(MIRRORED, || typist.output().windows(3).any(set));
    }
    typist.modes_once_drawn("READY")
}

/// Typed last, to tell the end: some rows may be lost or run together.
const END: &[u8] = "終".as_bytes();

/// All the program read, up to an [`END`] typed now.
fn read_to_the_end(typist: &mut Typist, got: &PathBuf) -> Vec<u8> {
    let mut read = Vec::new();
    let before = std::fs::metadata(got).map_or(0, |file| file.len());
    typist.type_bytes(END);
    let ended = shux_testkit::poll_until(BUDGET, || {
        read = std::fs::read(got).unwrap_or_default();
        read.len() as u64 > before && read.ends_with(END)
    });
    assert!(
        ended,
        "the last key never arrived after {} bytes",
        read.len()
    );
    read.truncate(read.len() - END.len());
    read
}

/// The most macOS returns from one read of a terminal.
const ONE_READ: usize = 1024;

/// Types every row at the program and returns what it read, row by row.
///
/// Each write fits one read and waits for the one before to be read: a key
/// cut in two is passed on as typed when its rest is late.
fn read_by(typist: &mut Typist, rows: &[Row], got: &PathBuf) -> Vec<Vec<u8>> {
    let modes = modes_of(typist);
    let mut writes = vec![Vec::new()];
    for row in rows {
        let next = typed(typist.kind, modes, std::slice::from_ref(row));
        if writes[writes.len() - 1].len() + next.len() + END.len() > ONE_READ {
            writes.push(Vec::new());
        }
        writes.last_mut().unwrap().extend(next);
    }
    let (mut read_rows, mut from) = (Vec::new(), 0);
    for write in writes {
        typist.type_bytes(&write);
        let read = read_to_the_end(typist, got);
        read_rows.extend(by_row(&read[from..]));
        from = read.len() + END.len();
    }
    read_rows
}

/// The modes programs ask for.
const ASKED: [(&str, Modes); 8] = {
    const fn mode(kitty: u8, modify_other: bool, app_cursor: bool, brackets: bool) -> Modes {
        Modes {
            kitty,
            modify_other,
            app_cursor,
            brackets,
        }
    }
    [
        ("legacy", mode(0, false, false, false)),
        ("application cursor keys", mode(0, false, true, true)),
        ("modifyOtherKeys 2", mode(0, true, false, true)),
        ("kitty 1", mode(1, false, false, true)),
        ("kitty 3", mode(3, false, true, false)),
        ("kitty 5", mode(5, false, false, true)),
        ("kitty 5 + modifyOtherKeys 2", mode(5, true, false, true)),
        ("kitty 31", mode(31, false, false, false)),
    ]
};

/// The terminal whose bytes are the form a program that asked for `modes`
/// reads, where shux had `kind` tell more keys apart than that: Ghostty has
/// forms of its own for a program that did not ask for keys to be told apart,
/// and kitty has none for modifyOtherKeys. [`wanted`] says it key by key.
fn reference(kind: Terminal, modes: Modes) -> Terminal {
    match kind {
        Terminal::Legacy => kind,
        _ if modes.kitty == 0 && modes.modify_other => Terminal::Ghostty,
        _ if modes.kitty & (1 | 8) == 0 => Terminal::Kitty,
        _ => kind,
    }
}

/// One key for every rule either terminal has, and every key of the US layout.
fn every_key(kind: Terminal) -> Vec<Code> {
    // Cyrillic, German and French keys: what they type, with Shift, and the US
    // key in their place.
    const OTHERS: [(char, char, char); 7] = [
        ('с', 'С', 'c'),
        ('ö', 'Ö', ';'),
        ('ß', '?', '-'),
        ('7', '/', '7'),
        ('&', '1', '1'),
        ('é', '2', '2'),
        ('a', 'A', 'q'),
    ];
    let mut keys = vec![Code::Enter, Code::Tab, Code::Backspace, Code::Esc];
    keys.extend(
        " abcdefghijklmnopqrstuvwxyz0123456789`-=[]\\;',./"
            .chars()
            .map(Code::Char),
    );
    keys.extend(OTHERS.map(|(c, shifted, base)| Code::Other(c, shifted, base)));
    keys.extend(b"ABCDHF".iter().map(|&x| Code::Cursor(x)));
    keys.extend([2, 3, 5, 6].map(Code::Tilde));
    keys.extend((1..=25).map(Code::F));
    keys.extend((57399..=57427).map(Code::Pad));
    keys.extend([57358, SCROLL_LOCK, 57360, 57441, 57448].map(Code::Modifier));
    // Print Screen and Pause; Ghostty types nothing for the media keys.
    keys.extend([57361, 57362].map(Code::Special));
    if kind == Terminal::Kitty {
        keys.push(Code::Special(57428));
    }
    keys.extend([Code::Menu, Code::Text("é")]);
    keys
}

/// Every key held with every set of modifiers, and with each lock on.
fn every_key_held(kind: Terminal) -> Vec<Key> {
    let mut mods: Vec<u8> = (0..=(SHIFT | ALT | CTRL | SUPER)).collect();
    if kind == Terminal::Legacy {
        mods.truncate(usize::from(SUPER));
    }
    if kind == Terminal::Kitty {
        mods.extend([HYPER, META, HYPER | SHIFT]);
    }
    let mut keys = Vec::new();
    for code in every_key(kind) {
        for &mods in &mods {
            for locks in [0, CAPS_LOCK, NUM_LOCK, LOCKS] {
                if mods == 0 || !matches!(code, Code::Text(_)) {
                    let mods = mods | locks;
                    keys.push(Key { code, mods });
                }
            }
        }
    }
    keys
}

/// Every set of keyboard modes a program can ask for that bears on `key`.
fn every_mode(key: Key) -> impl Iterator<Item = Modes> {
    let cursor = matches!(key.code, Code::Cursor(_) | Code::Pad(_));
    (0..32u8 * 4).filter_map(move |n| {
        (n & 64 == 0 || cursor).then_some(Modes {
            kitty: n & 31,
            modify_other: n & 32 != 0,
            app_cursor: n & 64 != 0,
            brackets: false,
        })
    })
}

fn encoding(modes: Modes) -> KeyEncoding {
    KeyEncoding {
        kitty: modes.kitty,
        modify_other_keys: if modes.modify_other { 2 } else { 0 },
        application_cursor: modes.app_cursor,
        application_keypad: false,
    }
}

const EVENTS: [Event; 3] = [Event::Press, Event::Repeat, Event::Release];

/// What a program that asked for `asked` is to read for `key`, where shux had
/// `kind` tell more keys apart: what the terminal would type at it bare, or
/// the form named, for the reason given.
fn wanted(
    kind: Terminal,
    asked: Modes,
    key: Key,
    event: Event,
    bare: Vec<u8>,
) -> (Vec<u8>, &'static str) {
    let kitty = |key| Terminal::Kitty.encode(asked, key, event);
    let held = key.mods & !LOCKS;
    let xterm = matches!(key.code, Code::F(13..) | Code::Special(_));
    if asked.kitty == 0 && asked.modify_other {
        let text = terminal_model::text_of(key);
        return match key.code {
            _ if held == SHIFT && !text.is_empty() && event != Event::Release => (
                text.into_bytes(),
                "Shift and a character over modifyOtherKeys 2: the character",
            ),
            _ if xterm => (
                kitty(key),
                "F13 to F25, Print Screen, Pause: as kitty types them",
            ),
            _ if kind == Terminal::Kitty => (
                Terminal::Ghostty.encode(asked, key, event),
                "kitty ignores modifyOtherKeys: what the program asked for",
            ),
            _ => (bare, ""),
        };
    }
    if kind == Terminal::Kitty || asked.kitty & (1 | 8) != 0 {
        return (bare, "");
    }
    if asked.kitty != 0 {
        const FLAGS: &str = "a program that asked for kitty flags but not 1 or 8: as kitty, \
             which tells keys apart for those two alone";
        let shift = held & SHIFT != 0;
        return match key.code {
            // Ghostty never says these were let go of.
            Code::Enter | Code::Tab | Code::Backspace if event == Event::Release => (bare, ""),
            // The same in both, but for a press Ghostty spells out.
            Code::Cursor(_) | Code::F(1..=4) if asked.kitty & 2 != 0 => (bare, ""),
            // Nor does it name the US key where Shift types the same character,
            Code::Other(c, shifted, base) if shift && shifted == base => {
                let code = Code::Other(c, shifted, c);
                (kitty(Key { code, ..key }), FLAGS)
            }
            // and it has Shift make a character of a keypad key.
            Code::Pad(SEPARATOR) if shift && asked.kitty & 4 != 0 => {
                let bytes = String::from_utf8(kitty(key)).expect("text");
                (bytes.replace("57416", "57416:44").into_bytes(), FLAGS)
            }
            _ => (kitty(key), FLAGS),
        };
    }
    let own = match key.code {
        Code::Enter | Code::Tab | Code::Esc => {
            "Ghostty's own forms of Enter, Tab and Esc with a modifier: as kitty"
        }
        Code::Pad(_) => "Ghostty drops the modifiers of a keypad character: as kitty",
        _ if xterm => "F13 to F25, Print Screen, Pause: as kitty types them",
        _ if held & SUPER != 0 => "Ghostty types nothing for Super and a character: as kitty",
        _ if held & CTRL != 0 => {
            "Ghostty's own forms of Ctrl and a key with no control byte: as kitty"
        }
        Code::Other(..) => "Alt on another alphabet, in Ghostty: the US key, as kitty",
        _ if held & ALT != 0 => "Alt and a letter with Caps Lock on, in Ghostty: as kitty",
        _ => "",
    };
    (kitty(key), own)
}

/// With the terminal in more modes than the program asked for, for a binding or
/// while the leader is held, the program still reads what it would have in a
/// bare terminal: every key, held with every modifier and lock, pressed,
/// repeated and let go, over every mode. [`wanted`] has the exceptions.
fn every_key_takes_the_form_asked_for(kind: Terminal) {
    let mut wrong = std::collections::BTreeMap::<String, (usize, Vec<String>)>::new();
    let mut named = std::collections::BTreeMap::<&str, usize>::new();
    for key in every_key_held(kind) {
        // Each encoding serves as the bare form of one mode and as what is
        // typed in the modes widened to it.
        let typed: Vec<_> = every_mode(key)
            .map(|modes| EVENTS.map(|event| kind.encode(modes, key, event)))
            .collect();
        for (n, asked) in every_mode(key).enumerate() {
            for (e, event) in EVENTS.into_iter().enumerate() {
                let bare = &typed[n][e];
                let (want, name) = wanted(kind, asked, key, event, bare.clone());
                if want != *bare {
                    *named.entry(name).or_default() += 1;
                }
                // The kitty flags are the low bits of `n`.
                let mut last = n;
                for (widened, why) in [(n | 5, "a binding"), (n | 7, "the leader held")] {
                    if widened == last {
                        continue;
                    }
                    last = widened;
                    let typed = &typed[widened][e];
                    let have = match &typed[..] {
                        [] => Vec::new(),
                        typed => for_pane(typed, encoding(asked), true),
                    };
                    if have == want {
                        continue;
                    }
                    let (of, other) = (asked.kitty, asked.modify_other);
                    let of = format!("kitty {of:2}, modifyOtherKeys {other}, {why}");
                    let (count, shown) = wrong.entry(of).or_default();
                    *count += 1;
                    if shown.len() < 12 {
                        shown.push(format!(
                            "    {key} {event:?}: typed {}, pane {}, bare {}",
                            typed.escape_ascii(),
                            have.escape_ascii(),
                            want.escape_ascii()
                        ));
                    }
                }
            }
        }
    }
    println!("{kind:?}, not as bare: {named:#?}");
    let total: usize = wrong.values().map(|(count, _)| count).sum();
    let mut report = format!("{total} wrong in {kind:?}\n");
    for (of, (count, shown)) in &wrong {
        report += &format!("  {of}: {count} wrong\n{}\n", shown.join("\n"));
    }
    assert!(total == 0, "{report}");
    assert!(
        !named.contains_key(""),
        "an exception with no name: {named:#?}"
    );
}

#[test]
fn every_key_takes_the_form_asked_for_in_ghostty() {
    every_key_takes_the_form_asked_for(Terminal::Ghostty);
}

#[test]
fn every_key_takes_the_form_asked_for_in_kitty() {
    every_key_takes_the_form_asked_for(Terminal::Kitty);
}

/// While the terminal is in the modes the program asked for, or knows none of
/// those shux added, no byte it types is changed.
#[test]
fn what_a_terminal_types_in_the_modes_asked_for_is_untouched() {
    for kind in [Terminal::Ghostty, Terminal::Kitty, Terminal::Legacy] {
        for key in every_key_held(kind) {
            for asked in every_mode(key) {
                for event in EVENTS {
                    let typed = kind.encode(asked, key, event);
                    for widened in [false, true] {
                        if typed.is_empty() || (widened && kind != Terminal::Legacy) {
                            continue;
                        }
                        let have = for_pane(&typed, encoding(asked), widened);
                        if have == typed {
                            continue;
                        }
                        // But for Ctrl and Super with a letter or Space: Ghostty leaves
                        // Super out, so the bytes are those of Ctrl and that key from
                        // a terminal still in the last pane's modes.
                        let letter = matches!(key.code, Code::Char(c) | Code::Other(c, ..) if c.is_alphabetic() || c == ' ');
                        let other = Key {
                            mods: key.mods & !SUPER,
                            ..key
                        };
                        assert!(
                            kind == Terminal::Ghostty
                                && letter
                                && key.mods & (CTRL | SUPER) == CTRL | SUPER
                                && asked.kitty == 0
                                && have == reference(kind, asked).encode(asked, other, event),
                            "{kind:?}, {asked:?}, widened {widened}: {key} {event:?}: typed {}, pane {}",
                            typed.escape_ascii(),
                            have.escape_ascii()
                        );
                    }
                }
            }
        }
    }
}

fn matrix(kind: Terminal) {
    let mut report = String::new();
    for (bindings, config) in [("default", DEFAULT_KEYS), ("user", BOUND_KEYS)] {
        let bound = bindings == "user";
        let daemon = Daemon::new(config);
        for (at, (name, modes)) in ASKED.into_iter().enumerate() {
            let got = |side: &str| daemon.dir.path().join(format!("{side}{at}"));
            let bare = if bound { reference(kind, modes) } else { kind };
            let rows = rows(bare, modes, bound);
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &pane_program(modes, &got("bare"))]);
            let mut want = read_by(&mut Typist::run(bare, false, command), &rows, &got("bare"));
            assert_eq!(want.len(), rows.len(), "the bare terminal lost a row");
            if bound && modes.modify_other && modes.kitty == 0 {
                // A terminal that tells keys apart types these as plain text.
                for (row, want) in rows.iter().zip(&mut want) {
                    if let Row::Key(
                        key @ Key {
                            code: Code::Char(_),
                            mods: SHIFT,
                        },
                    ) = *row
                    {
                        *want = terminal_model::text_of(key).repeat(2).into_bytes();
                    }
                }
            }

            let session = format!("s{at}");
            daemon.create_session(&session, &pane_program(modes, &got("pane")));
            let mut typist = attach_in(kind, &daemon, &session, &[]);
            let have = read_by(&mut typist, &rows, &got("pane"));

            let left = typist.modes_left_by(daemon.shux().args(["session", "kill", &session]));
            if left != SHELL {
                report += &format!("\n{kind:?}, {bindings} bindings, {name}: left {left:?}\n");
            }

            let wrong: Vec<_> = (0..rows.len())
                .filter(|&r| have.get(r) != Some(&want[r]))
                .collect();
            if wrong.is_empty() {
                continue;
            }
            report += &format!(
                "\n{kind:?}, {bindings} bindings, {name}: {} of {} rows differ\n",
                wrong.len(),
                rows.len()
            );
            for r in wrong {
                let have = have.get(r).map(|b| b.escape_ascii().to_string());
                report += &format!(
                    "  {:<24} bare {:<36} pane {}\n",
                    rows[r].to_string(),
                    want[r].escape_ascii().to_string(),
                    have.as_deref().unwrap_or("nothing")
                );
            }
        }
    }
    assert!(report.is_empty(), "{report}");
}

#[test]
fn a_pane_reads_what_a_bare_ghostty_sends() {
    matrix(Terminal::Ghostty);
}

#[test]
fn a_pane_reads_what_a_bare_kitty_sends() {
    matrix(Terminal::Kitty);
}

#[test]
fn a_pane_reads_what_a_bare_legacy_terminal_sends() {
    matrix(Terminal::Legacy);
}

/// What Neovim asks for: key releases are reported too.
const RELEASES: Modes = Modes {
    kitty: 3,
    modify_other: false,
    app_cursor: true,
    brackets: true,
};

fn attach(daemon: &Daemon, session: &str, flags: &[&str]) -> Typist {
    attach_in(Terminal::Kitty, daemon, session, flags)
}

fn attach_in(kind: Terminal, daemon: &Daemon, session: &str, flags: &[&str]) -> Typist {
    let mut command = daemon.shux();
    command.args(["session", "attach", session]).args(flags);
    Typist::run(kind, true, command)
}

/// The leader and a user's binding work over any program, in any terminal that
/// can tell their keys apart. What is typed around them reaches the program as
/// it asked, on the user's own layout: Shift+7 is `/` here, not a US `&`.
fn leader_and_binding_fire(kind: Terminal) {
    let key = |code, mods| Key { code, mods };
    let ctrl = |c| key(Code::Char(c), CTRL);
    let detach = "[keybindings]\n\"ctrl-shift-enter\" = \"detach\"\n";
    let bound = format!("[keys]\nprefix = \"ctrl-;\"\n{detach}");
    let mut cases = vec![(false, String::new(), ctrl(' '))];
    if kind != Terminal::Legacy {
        cases.push((true, bound, ctrl(';')));
    }
    let german = |typed: Vec<u8>| {
        let typed = String::from_utf8(typed).expect("text");
        typed.replace("38", "47").replace('&', "/").into_bytes()
    };
    let seven = key(Code::Char('7'), ALT | SHIFT);
    // Releases alone: no program is known to ask, and terminals differ on it.
    let releases = Modes {
        kitty: 2,
        ..Modes::default()
    };
    let asked = ASKED.into_iter().chain([("kitty 2", releases)]);
    for (bound, config, leader) in cases {
        let daemon = Daemon::new(&format!("{config}\n"));
        for (at, (name, asked)) in asked.clone().enumerate() {
            let case = format!("{kind:?}, {name}, bound {bound}");
            let got = daemon.dir.path().join(format!("got{at}"));
            let session = format!("s{at}");
            daemon.create_session(&session, &pane_program(asked, &got));
            let mut typist = attach_in(kind, &daemon, &session, &[]);
            let settled = modes_of(&typist);
            let press = |typist: &mut Typist, key, event| {
                let modes = Modes::after(&typist.output());
                typist.type_bytes(&german(kind.encode(modes, key, event)));
            };
            let reads = |by: Terminal| german(by.encode(asked, seven, Event::Press));

            press(&mut typist, seven, Event::Press);
            let mut want = reads(if bound { reference(kind, asked) } else { kind });

            // Held, not tapped twice: F9 is what the leader takes.
            press(&mut typist, leader, Event::Press);
            let told = || Modes::after(&typist.output()).kitty & 7 == 7;
            assert!(
                shux_testkit::poll_until(BUDGET, told),
                "{case}: the leader never led"
            );
            if kind != Terminal::Legacy {
                press(&mut typist, leader, Event::Repeat);
                press(&mut typist, leader, Event::Repeat);
            }
            // Typed on before the terminal is told that F9 ended it, then after.
            let led = Modes::after(&typist.output());
            for key in [key(Code::F(9), 0), seven] {
                typist.type_bytes(&german(kind.encode(led, key, Event::Press)));
            }
            shux_testkit::wait_until("the terminal back in the modes asked for", || {
                Modes::after(&typist.output()) == settled
            });
            press(&mut typist, seven, Event::Press);
            let after = want.clone();
            want.extend(reads(reference(kind, asked)));
            want.extend(after);
            press(&mut typist, leader, Event::Release);

            let read = read_to_the_end(&mut typist, &got);
            assert_eq!(
                read.escape_ascii().to_string(),
                want.escape_ascii().to_string(),
                "{case}"
            );

            if bound {
                press(&mut typist, BOUND, Event::Press);
            } else {
                press(&mut typist, leader, Event::Press);
                press(&mut typist, key(Code::Char('d'), 0), Event::Press);
            }
            let left = shux_testkit::poll_until(BUDGET, || {
                typist.process.try_wait().expect("wait").is_some()
            });
            assert!(left, "{case}: never detached");
        }
    }
}

#[test]
fn the_leader_and_a_binding_fire_in_ghostty() {
    leader_and_binding_fire(Terminal::Ghostty);
}

#[test]
fn the_leader_and_a_binding_fire_in_kitty() {
    leader_and_binding_fire(Terminal::Kitty);
}

#[test]
fn the_leader_fires_in_a_legacy_terminal() {
    leader_and_binding_fire(Terminal::Legacy);
}

/// Letting go of a key is never the leader or a shortcut: the pane that asked
/// for releases gets it.
#[test]
fn a_key_let_go_is_never_a_shortcut() {
    let daemon = Daemon::new("");
    let got = daemon.dir.path().join("got");
    daemon.create_session("s", &pane_program(RELEASES, &got));
    let mut typist = attach(&daemon, "s", &[]);
    let modes = modes_of(&typist);
    let key = |code, mods| Key { code, mods };
    let (leader, x) = (key(Code::Char(' '), CTRL), key(Code::Char('x'), 0));
    let up = Code::Cursor(b'A');
    let mut want = Vec::new();
    for (key, event, panes) in [
        // Twice sends one on. Letting go of it must not lead: `x` closes a pane.
        (leader, Event::Press, false),
        (leader, Event::Release, false),
        (leader, Event::Press, true),
        (leader, Event::Release, true),
        (x, Event::Press, true),
        (x, Event::Release, true),
        // `x` is let go of after the leader is pressed.
        (x, Event::Press, true),
        (leader, Event::Press, false),
        (x, Event::Release, true),
        (leader, Event::Release, false),
        (leader, Event::Press, true),
        (leader, Event::Release, true),
        // Alt goes down before the arrow comes up.
        (key(up, 0), Event::Press, true),
        (key(up, ALT), Event::Release, true),
    ] {
        let bytes = Terminal::Kitty.encode(modes, key, event);
        typist.type_bytes(&bytes);
        if panes {
            want.extend(bytes);
        }
    }
    let read = read_to_the_end(&mut typist, &got);
    assert_eq!(
        read.escape_ascii().to_string(),
        want.escape_ascii().to_string()
    );
}

/// Unless asked to tell, a terminal repeats a held key as if it were typed
/// again. Holding the leader is still not tapping it twice.
#[test]
fn holding_the_leader_is_not_tapping_it_twice() {
    let daemon = Daemon::new("[keys]\nprefix_timeout_ms = 0\n");
    let leader = Key {
        code: Code::Char(' '),
        mods: CTRL,
    };
    let kitty = Modes {
        kitty: 1,
        ..Modes::default()
    };
    for (at, asked) in [Modes::default(), kitty].into_iter().enumerate() {
        let got = daemon.dir.path().join(format!("got{at}"));
        let session = format!("s{at}");
        daemon.create_session(&session, &pane_program(asked, &got));
        let mut typist = attach(&daemon, &session, &[]);
        assert_eq!(modes_of(&typist).kitty, asked.kitty);
        // The first hold only leads. The second is the pane's, every time.
        for _ in 0..2 {
            for event in [Event::Press, Event::Repeat, Event::Repeat, Event::Release] {
                let modes = Modes::after(&typist.output());
                typist.type_bytes(&Terminal::Kitty.encode(modes, leader, event));
                let told = || Modes::after(&typist.output()).kitty & 2 != 0;
                assert!(
                    shux_testkit::poll_until(BUDGET, || told() == (event != Event::Release)),
                    "{asked:?}: after {event:?}"
                );
            }
        }
        assert_eq!(
            read_to_the_end(&mut typist, &got)
                .escape_ascii()
                .to_string(),
            Terminal::Kitty
                .encode(asked, leader, Event::Press)
                .repeat(3)
                .escape_ascii()
                .to_string()
        );
    }
}

/// Locked, shux keeps only the key that unlocks, so the leader is a key like
/// any other, held and let go included.
#[test]
fn a_locked_attach_passes_the_leader_on() {
    let daemon = Daemon::new("[keys]\npreset = \"alt\"\n");
    let key = |code, mods| Key { code, mods };
    let leader = key(Code::Char(' '), CTRL);
    for (at, modes) in [Modes::default(), RELEASES].into_iter().enumerate() {
        let got = daemon.dir.path().join(format!("got{at}"));
        let session = format!("s{at}");
        daemon.create_session(&session, &pane_program(modes, &got));
        let mut typist = attach(&daemon, &session, &[]);
        let modes = modes_of(&typist);
        let type_key = |typist: &mut Typist, key, event| {
            let bytes = Terminal::Kitty.encode(modes, key, event);
            typist.type_bytes(&bytes);
            bytes
        };
        type_key(&mut typist, leader, Event::Press);
        type_key(&mut typist, key(Code::Char('g'), 0), Event::Press);
        typist.modes_once_drawn("LOCKED");

        let mut want = Vec::new();
        for key in [leader, key(Code::Char('x'), ALT), key(Code::Enter, ALT)] {
            for event in [Event::Press, Event::Repeat, Event::Release] {
                want.extend(type_key(&mut typist, key, event));
            }
        }
        assert_eq!(
            read_to_the_end(&mut typist, &got)
                .escape_ascii()
                .to_string(),
            want.escape_ascii().to_string()
        );
    }
}

/// The attention screen may lead to a daemon that sets no keyboard modes, so
/// it hands the terminal over with none, and the pane's return with it.
#[test]
fn the_attention_screen_takes_the_terminal_out_of_the_panes_modes() {
    let daemon = Daemon::new(DEFAULT_KEYS);
    daemon.create_session("s", &pane_program(RELEASES, Path::new("/dev/null")));
    let mut typist = attach(&daemon, "s", &[]);
    let mirrored = modes_of(&typist);
    assert_eq!((mirrored.kitty, mirrored.app_cursor), (3, true));

    typist.type_bytes(b"\x1b[24~a");
    let there = typist.modes_once_drawn("Nothing is waiting on you");
    assert_eq!((there.kitty, there.app_cursor), (0, false));

    typist.type_bytes(b"q");
    let back = || {
        let modes = Modes::after(&typist.output());
        (modes.kitty, modes.app_cursor) == (3, true)
    };
    assert!(
        shux_testkit::poll_until(BUDGET, back),
        "the pane's modes never came back"
    );
}

/// Keys only the kitty protocol tells apart still lead where nothing typed
/// reaches the pane, or the pane may not choose the terminal's modes.
#[test]
fn a_leader_that_needs_the_kitty_protocol_works_read_only_and_plain() {
    let daemon = Daemon::new("[keys]\nprefix = \"ctrl-enter\"\n");
    daemon.create_session("s", &pane_program(RELEASES, Path::new("/dev/null")));
    for flags in [
        &["--read-only"][..],
        &["--plain"],
        &["--read-only", "--plain"],
    ] {
        let mut typist = attach(&daemon, "s", flags);
        let modes = modes_of(&typist);
        assert_eq!((modes.kitty, modes.app_cursor), (5, false), "{flags:?}");
        let leader = Key {
            code: Code::Enter,
            mods: CTRL,
        };
        typist.type_bytes(&Terminal::Kitty.encode(modes, leader, Event::Press));
        typist.type_bytes(b"d");
        let left = shux_testkit::poll_until(BUDGET, || {
            typist.process.try_wait().expect("wait").is_some()
        });
        assert!(left, "{flags:?}: the leader, then d, never detached");
    }
}

/// Esc only closes things in a watcher's attach, in whichever form it comes.
#[test]
fn escape_is_not_refused_read_only() {
    const REFUSED: &str = "keys are not sent";
    let daemon = Daemon::new("[keys]\nprefix = \"ctrl-enter\"\n");
    daemon.create_session("s", &pane_program(RELEASES, Path::new("/dev/null")));
    let mut typist = attach(&daemon, "s", &["--read-only"]);
    let modes = modes_of(&typist);
    let press = |code, mods| Terminal::Kitty.encode(modes, Key { code, mods }, Event::Press);

    typist.type_bytes(&press(Code::Esc, 0));
    typist.type_bytes(&press(Code::Enter, CTRL));
    typist.type_bytes(b"?");
    typist.modes_once_drawn("Force full redraw");
    assert!(!shows(&typist.output(), REFUSED), "Esc was refused");

    // Any other key is, so the notice above would have shown.
    typist.type_bytes(b"qk");
    typist.modes_once_drawn(REFUSED);
}
