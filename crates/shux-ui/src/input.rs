//! The terminal's input, split into keys, mouse events and pastes with every
//! key's bytes kept as they were typed.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use tokio::sync::mpsc;

use crate::keyboard;

/// How long bytes that are a key by themselves and the start of a longer one
/// (`ESC`, `ESC [`, `ESC O`) wait for the rest.
// timeout-allow: Only this parser waits for it.
const ESC_WAIT: Duration = Duration::from_millis(10);

/// How long any other unfinished sequence waits before it is passed on.
// timeout-allow: Only this parser waits for it.
const SEQUENCE_WAIT: Duration = Duration::from_millis(500);

/// A sequence still unfinished at this length is passed on as it is.
const MAX_SEQUENCE: usize = 1024;

/// Bytes of a paste per piece. A pane's input channel counts pieces as well as
/// bytes, so a paste is gathered up to this before it is passed on.
pub const PASTE_CHUNK: usize = 64 * 1024;

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const ESC: u8 = 0x1b;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// One key, as typed. `key` is `None` for a sequence no key is known to
    /// send, which is still the pane's to read.
    Key {
        raw: Vec<u8>,
        key: Option<KeyEvent>,
    },
    Mouse(MouseEvent),
    /// The next piece of a paste; `more` on every piece but the last.
    Paste {
        text: Vec<u8>,
        more: bool,
    },
    Focus(bool),
    /// The terminal changed size.
    Resize,
}

impl Input {
    fn key(raw: &[u8]) -> Self {
        Self::Key {
            raw: raw.to_vec(),
            key: keyboard::decode(raw),
        }
    }

    /// This as crossterm reports it, for a screen of shux's own; `None` for a
    /// paste, which such a screen does not take.
    pub fn event(self) -> Option<Event> {
        match self {
            Self::Key { key, .. } => key.map(Event::Key),
            Self::Mouse(mouse) => Some(Event::Mouse(mouse)),
            Self::Paste { .. } => None,
            Self::Focus(true) => Some(Event::FocusGained),
            Self::Focus(false) => Some(Event::FocusLost),
            Self::Resize => {
                let (cols, rows) = crate::terminal::size().unwrap_or_default();
                Some(Event::Resize(cols, rows))
            }
        }
    }
}

/// What starts the unread bytes.
enum Step {
    /// These many bytes are this, or nothing anyone should see.
    Take(usize, Option<Input>),
    PasteStart,
    /// More bytes are needed to tell.
    Wait,
}

/// Splits a terminal's bytes, however they were divided into reads.
#[derive(Debug, Default)]
pub struct Tokenizer {
    unread: Vec<u8>,
    pasting: bool,
}

impl Tokenizer {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Input> {
        // Where an end marker split between reads could begin.
        let searched = self.unread.len().saturating_sub(PASTE_END.len() - 1);
        self.unread.extend_from_slice(bytes);
        let (mut out, mut at) = (Vec::new(), 0);
        while at < self.unread.len() {
            let rest = &self.unread[at..];
            if self.pasting {
                let from = searched.saturating_sub(at);
                let end = rest[from..]
                    .windows(PASTE_END.len())
                    .position(|w| w == PASTE_END)
                    .map(|end| from + end);
                let ready = end.unwrap_or(rest.len() - partial_end(rest));
                if end.is_none() && ready < PASTE_CHUNK {
                    break;
                }
                let take = ready.min(PASTE_CHUNK);
                let last = end == Some(take);
                out.push(Input::Paste {
                    text: rest[..take].to_vec(),
                    more: !last,
                });
                at += take;
                if last {
                    at += PASTE_END.len();
                    self.pasting = false;
                }
                continue;
            }
            match step(rest) {
                Step::Take(len, input) => {
                    out.extend(input);
                    at += len;
                }
                Step::PasteStart => {
                    self.pasting = true;
                    at += PASTE_START.len();
                }
                Step::Wait => break,
            }
        }
        self.unread.drain(..at);
        out
    }

    /// How long the unread bytes may wait for more before [`Self::flush`];
    /// `None` when there are none, or when only more bytes can end them.
    pub fn wait(&self) -> Option<Duration> {
        match self.unread[..] {
            [] => None,
            _ if self.pasting => None,
            // A mouse report is never typed by hand.
            [ESC, b'[', b'<' | b'M', ..] => None,
            [ESC] | [ESC, ESC | b'[' | b'O'] | [ESC, ESC, b'[' | b'O'] => Some(ESC_WAIT),
            _ => Some(SEQUENCE_WAIT),
        }
    }

    /// No more is coming for the unread bytes: they are what was typed.
    pub fn flush(&mut self) -> Option<Input> {
        if self.pasting || self.unread.is_empty() {
            return None;
        }
        Some(Input::key(&std::mem::take(&mut self.unread)))
    }
}

/// How many of the last bytes could begin an end marker.
fn partial_end(bytes: &[u8]) -> usize {
    (1..PASTE_END.len())
        .rev()
        .find(|&n| bytes.ends_with(&PASTE_END[..n]))
        .unwrap_or(0)
}

fn step(bytes: &[u8]) -> Step {
    let key = |len: usize| Step::Take(len, Some(Input::key(&bytes[..len])));
    match bytes {
        [ESC] | [ESC, ESC | b'O'] | [ESC, ESC, b'[' | b'O'] => Step::Wait,
        [ESC, b'[', ..] => csi(bytes),
        [ESC, b'O', 0x20..=0x7e, ..] => key(3),
        [ESC, b'O', ..] => key(2),
        // Alt held on a key with a sequence of its own. Anything else after
        // two escapes is not part of them.
        [ESC, ESC, b'[' | b'O', ..] => match step(&bytes[1..]) {
            Step::Take(len, Some(Input::Key { key: Some(_), .. })) => key(len + 1),
            Step::Wait if bytes.len() < MAX_SEQUENCE && !mouse(&bytes[1..]) => Step::Wait,
            _ => key(1),
        },
        [ESC, ESC, ..] => key(2),
        [ESC, rest @ ..] => match character(rest) {
            Some(len) => key(1 + len),
            None => Step::Wait,
        },
        _ => match character(bytes) {
            Some(len) => key(len),
            None => Step::Wait,
        },
    }
}

fn mouse(bytes: &[u8]) -> bool {
    matches!(bytes, [ESC, b'[', b'<' | b'M', ..])
}

/// The length of the character `bytes` starts with, one byte if it is none;
/// `None` if the rest of it has not come.
fn character(bytes: &[u8]) -> Option<usize> {
    let len = match bytes[0] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Some(1),
    };
    let have = &bytes[..len.min(bytes.len())];
    match std::str::from_utf8(have) {
        Ok(_) => Some(len),
        Err(e) if e.error_len().is_none() => None,
        Err(_) => Some(1),
    }
}

fn csi(bytes: &[u8]) -> Step {
    let body = &bytes[2..];
    match body {
        // `ESC [ [` begins the Linux console's F1 to F5.
        [] | [b'['] => return Step::Wait,
        [b'[', b'A'..=b'E', ..] => return Step::Take(4, Some(Input::key(&bytes[..4]))),
        // X10 mouse reports: three bytes after the M.
        [b'M', ..] => {
            return match body {
                [_, button, col, row, ..] => {
                    let cell = |b: &u8| u16::from(b.saturating_sub(33));
                    let button = u16::from(button.saturating_sub(32));
                    let mouse = mouse_event(button, cell(col), cell(row), false);
                    Step::Take(6, mouse.map(Input::Mouse))
                }
                _ => Step::Wait,
            };
        }
        _ => {}
    }
    let shown = &body[..body.len().min(MAX_SEQUENCE - 2)];
    let Some(end) = shown.iter().position(|b| !(0x20..=0x3f).contains(b)) else {
        return if bytes.len() < MAX_SEQUENCE {
            Step::Wait
        } else {
            Step::Take(MAX_SEQUENCE, Some(Input::key(&bytes[..MAX_SEQUENCE])))
        };
    };
    if !(0x40..=0x7e).contains(&body[end]) {
        // Cut short: what came is passed on, and the rest starts afresh.
        return Step::Take(2 + end, Some(Input::key(&bytes[..2 + end])));
    }
    let len = 2 + end + 1;
    let input = match (&body[..end], body[end]) {
        (b"200", b'~') => return Step::PasteStart,
        // An end with no start.
        (b"201", b'~') => None,
        (b"", b'I') => Some(Input::Focus(true)),
        (b"", b'O') => Some(Input::Focus(false)),
        ([b'<', params @ ..], last @ (b'M' | b'm')) => {
            sgr_mouse(params, last == b'm').map(Input::Mouse)
        }
        // The terminal's answers and reports, which no key sends.
        ([b'?' | b'>' | b'<' | b'=', ..], _) => None,
        _ => Some(Input::key(&bytes[..len])),
    };
    Step::Take(len, input)
}

fn sgr_mouse(params: &[u8], release: bool) -> Option<MouseEvent> {
    let mut numbers = std::str::from_utf8(params).ok()?.split(';');
    let mut next = || numbers.next()?.parse::<u16>().ok();
    let (button, col, row) = (next()?, next()?, next()?);
    mouse_event(
        button,
        col.saturating_sub(1),
        row.saturating_sub(1),
        release,
    )
}

/// xterm's button code: the button in bits 0, 1, 6 and 7, Shift, Alt and Ctrl
/// in 2 to 4, and motion in 5.
fn mouse_event(code: u16, column: u16, row: u16, release: bool) -> Option<MouseEvent> {
    let button = match code & 0b11 {
        0 => Some(MouseButton::Left),
        1 => Some(MouseButton::Middle),
        2 => Some(MouseButton::Right),
        _ => None,
    };
    let kind = match (code & 0b1100_0000, code & 0b10_0000 != 0, button) {
        (0, false, Some(button)) if release => MouseEventKind::Up(button),
        (0, false, Some(button)) => MouseEventKind::Down(button),
        // X10 reports no button on release.
        (0, false, None) => MouseEventKind::Up(MouseButton::Left),
        (0, true, Some(button)) => MouseEventKind::Drag(button),
        (0, true, None) => MouseEventKind::Moved,
        (64, _, _) => match code & 0b11 {
            0 => MouseEventKind::ScrollUp,
            1 => MouseEventKind::ScrollDown,
            2 => MouseEventKind::ScrollLeft,
            _ => MouseEventKind::ScrollRight,
        },
        _ => return None,
    };
    let mut modifiers = KeyModifiers::empty();
    modifiers.set(KeyModifiers::SHIFT, code & 4 != 0);
    modifiers.set(KeyModifiers::ALT, code & 8 != 0);
    modifiers.set(KeyModifiers::CONTROL, code & 16 != 0);
    Some(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    })
}

/// What was typed, the last frame drawn by then, and when it was read.
pub type Typed = (Input, Option<u64>, Instant);

/// The terminal keys are read from: stdin when it is one, else `/dev/tty`.
/// `None` once it has hung up.
pub fn terminal() -> Option<OwnedFd> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use std::io::IsTerminal;
    use std::os::unix::fs::OpenOptionsExt;
    let stdin = io::stdin();
    let keys: OwnedFd = if stdin.is_terminal() {
        stdin.as_fd().try_clone_to_owned().ok()?
    } else {
        // On macOS a plain open of a hung-up terminal never returns.
        let tty = std::fs::File::options()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open("/dev/tty")
            .ok()?;
        fcntl(&tty, FcntlArg::F_SETFL(OFlag::empty())).ok()?;
        tty.into()
    };
    // Stdout as well: macOS polls `/dev/tty` as invalid, hung up or not.
    let gone = hung_up(keys.as_fd()) || hung_up(io::stdout().as_fd());
    (!gone).then_some(keys)
}

fn hung_up(terminal: BorrowedFd<'_>) -> bool {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    // macOS reports POLLHUP only on an fd polled for an event.
    let mut fds = [PollFd::new(terminal, PollFlags::POLLIN)];
    poll(&mut fds, PollTimeout::ZERO).is_ok_and(|n| n > 0)
        && fds[0]
            .revents()
            .is_some_and(|r| r.intersects(PollFlags::POLLHUP | PollFlags::POLLERR))
}

/// Reads the terminal from now until the receiver is dropped or the terminal
/// hangs up, which closes the channel. `stamp` is taken as bytes are read and
/// goes with everything in them. `focused` follows the terminal even while
/// nothing receives.
pub fn start(
    stamp: impl Fn() -> Option<u64> + Send + 'static,
    focused: Arc<AtomicBool>,
) -> io::Result<mpsc::Receiver<Typed>> {
    let terminal =
        terminal().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no terminal to read"))?;
    let resized = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let (chunk_tx, chunks) = mpsc::channel(16);
    let (tx, rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        read_chunks(&terminal, |bytes| {
            chunk_tx
                .blocking_send((bytes, stamp(), Instant::now()))
                .is_ok()
        });
    });
    tokio::spawn(split_chunks(chunks, resized, focused, tx));
    Ok(rx)
}

/// Hands on what `terminal` sends until it ends or `take` says stop.
fn read_chunks(terminal: &OwnedFd, mut take: impl FnMut(Vec<u8>) -> bool) {
    use nix::errno::Errno;
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    let mut buf = vec![0u8; PASTE_CHUNK];
    loop {
        match nix::unistd::read(terminal, &mut buf) {
            Ok(n) if n > 0 => {
                if !take(buf[..n].to_vec()) {
                    return;
                }
            }
            Err(Errno::EINTR) => {}
            // Whoever shares the terminal left it non-blocking.
            Err(Errno::EAGAIN) => {
                let mut fds = [PollFd::new(terminal.as_fd(), PollFlags::POLLIN)];
                let ready = poll(&mut fds, PollTimeout::NONE);
                let broken = fds[0]
                    .revents()
                    .is_some_and(|r| r.contains(PollFlags::POLLNVAL));
                if broken || !matches!(ready, Ok(_) | Err(Errno::EINTR)) {
                    return;
                }
            }
            // A hung-up terminal reads as its end on macOS, EIO on Linux.
            Ok(_) | Err(_) => return,
        }
    }
}

async fn split_chunks(
    mut chunks: mpsc::Receiver<(Vec<u8>, Option<u64>, Instant)>,
    mut resized: tokio::signal::unix::Signal,
    focused: Arc<AtomicBool>,
    out: mpsc::Sender<Typed>,
) {
    let mut tokenizer = Tokenizer::default();
    let mut stamp = (None, Instant::now());
    loop {
        // Never waited for with nothing unread.
        let wait = tokenizer.wait();
        let inputs = tokio::select! {
            biased;
            chunk = tokio::time::timeout(wait.unwrap_or(Duration::MAX), chunks.recv()) => match chunk {
                Ok(Some((bytes, frame, at))) => {
                    stamp = (frame, at);
                    tokenizer.push(&bytes)
                }
                Ok(None) => break,
                Err(_) => tokenizer.flush().into_iter().collect(),
            },
            _ = resized.recv() => vec![Input::Resize],
        };
        for input in &inputs {
            if let Input::Focus(gained) = input {
                focused.store(*gained, Ordering::Release);
            }
        }
        for input in inputs {
            if out.send((input, stamp.0, stamp.1)).await.is_err() {
                return;
            }
        }
    }
    if let Some(last) = tokenizer.flush() {
        let _ = out.send((last, stamp.0, stamp.1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode;

    fn keys(raws: &[&str]) -> Vec<Input> {
        raws.iter().map(|raw| Input::key(raw.as_bytes())).collect()
    }

    fn paste(text: &str, more: bool) -> Input {
        Input::Paste {
            text: text.into(),
            more,
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) -> Input {
        Input::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        })
    }

    /// `bytes` split everywhere they could be between two reads, and into
    /// single bytes: what they are does not depend on it.
    fn splits_into(bytes: &str, want: &[Input]) {
        let bytes = bytes.as_bytes();
        for at in 0..bytes.len() {
            let mut tokenizer = Tokenizer::default();
            let mut got = tokenizer.push(&bytes[..at]);
            got.extend(tokenizer.push(&bytes[at..]));
            assert_eq!(
                got,
                want,
                "{:?} split at {at}",
                bytes.escape_ascii().to_string()
            );
        }
        let mut tokenizer = Tokenizer::default();
        let got: Vec<_> = bytes.iter().flat_map(|&b| tokenizer.push(&[b])).collect();
        assert_eq!(
            got,
            want,
            "{:?} byte by byte",
            bytes.escape_ascii().to_string()
        );
        assert_eq!(tokenizer.wait(), None, "nothing is left waiting");
    }

    #[test]
    fn each_key_keeps_its_own_bytes() {
        let typed = [
            "a",
            "é",
            "日",
            "\r",
            "\0",
            "\x1ba",
            "\x1bé",
            "\x1b\r",
            "\x1b\x1b",
            "x",
            "\x1b[A",
            "\x1bOA",
            "\x1b[1;5C",
            "\x1b[13;2u",
            "\x1b[27;2;13~",
            "\x1b[97:65;2:3;65u",
            "\x1b\x1b[Z",
            "\x1b\x1bOA",
            "\x1b[[A",
            "\x1b]",
            "\x1bP",
            "\x1b_",
            "\x1b[99z",
            "b",
        ];
        splits_into(&typed.concat(), &keys(&typed));
    }

    #[test]
    fn what_no_key_sends_reaches_nobody_as_a_key() {
        splits_into(
            "\x1b[?1;2c\x1b[>0;95;0c\x1b[?5u\x1b[I\x1b[O\x1b[201~q",
            &[Input::Focus(true), Input::Focus(false), Input::key(b"q")],
        );
        // An Escape just before a report is still an Escape.
        splits_into(
            "\x1b\x1b[?5u\x1b\x1b[200~x\x1b[201~",
            &[Input::key(b"\x1b"), Input::key(b"\x1b"), paste("x", false)],
        );
    }

    #[test]
    fn mouse_reports_decode() {
        use MouseEventKind::{Down, Drag, Moved, ScrollDown, ScrollUp, Up};
        let none = KeyModifiers::NONE;
        splits_into(
            "\x1b[<0;5;7M\x1b[<34;1;1M\x1b[<2;300;9m\x1b[<64;2;2M\x1b[<81;2;2M\x1b[<35;4;4M\x1b[M &!\x1b[M#&!k",
            &[
                mouse(Down(MouseButton::Left), 4, 6, none),
                mouse(Drag(MouseButton::Right), 0, 0, none),
                mouse(Up(MouseButton::Right), 299, 8, none),
                mouse(ScrollUp, 1, 1, none),
                mouse(ScrollDown, 1, 1, KeyModifiers::CONTROL),
                mouse(Moved, 3, 3, none),
                mouse(Down(MouseButton::Left), 5, 0, none),
                mouse(Up(MouseButton::Left), 5, 0, none),
                Input::key(b"k"),
            ],
        );
    }

    #[test]
    fn a_paste_is_text_whatever_is_in_it() {
        splits_into(
            "a\x1b[200~\x1b[A\x03\r\x1b[20é\x1b[201\x1b[201~b",
            &[
                Input::key(b"a"),
                paste("\x1b[A\x03\r\x1b[20é\x1b[201", false),
                Input::key(b"b"),
            ],
        );
        splits_into("\x1b[200~\x1b[201~", &[paste("", false)]);
    }

    #[test]
    fn a_long_paste_goes_out_in_pieces_before_it_ends() {
        let mut tokenizer = Tokenizer::default();
        assert!(tokenizer.push(b"\x1b[200~").is_empty());
        let most = vec![b'x'; PASTE_CHUNK - 1];
        assert!(tokenizer.push(&most).is_empty(), "gathered");
        // The end marker's first bytes may be text yet.
        let pieces = tokenizer.push(b"y\x1b[201");
        let [Input::Paste { text, more: true }] = &pieces[..] else {
            panic!("one piece, more to come: {}", pieces.len());
        };
        assert_eq!((text.len(), text.last()), (PASTE_CHUNK, Some(&b'y')));
        assert_eq!(tokenizer.push(b"~"), [paste("", false)]);
    }

    #[test]
    fn an_unfinished_sequence_is_passed_on_once_its_wait_is_over() {
        for (typed, wait) in [
            ("\x1b", ESC_WAIT),
            ("\x1b[", ESC_WAIT),
            ("\x1bO", ESC_WAIT),
            ("\x1b\x1b", ESC_WAIT),
            ("\x1b[1;", SEQUENCE_WAIT),
        ] {
            let mut tokenizer = Tokenizer::default();
            assert_eq!(tokenizer.push(typed.as_bytes()), []);
            assert_eq!(tokenizer.wait(), Some(wait), "{typed:?}");
            assert_eq!(tokenizer.flush(), Some(Input::key(typed.as_bytes())));
            assert_eq!(tokenizer.wait(), None, "nothing is left");
        }
        let mut tokenizer = Tokenizer::default();
        tokenizer.push(&"é".as_bytes()[..1]);
        assert_eq!(tokenizer.wait(), Some(SEQUENCE_WAIT), "half a character");
        // Only its own end ends a mouse report or a paste.
        for typed in ["\x1b[<0;5", "\x1b[200~ab"] {
            let mut tokenizer = Tokenizer::default();
            tokenizer.push(typed.as_bytes());
            assert_eq!(tokenizer.wait(), None, "{typed:?}");
        }
    }

    #[test]
    fn a_sequence_that_never_ends_is_bounded() {
        let mut tokenizer = Tokenizer::default();
        let endless = [b"\x1b[".as_slice(), &[b'1'; 4 * MAX_SEQUENCE]].concat();
        let held: usize = endless
            .chunks(100)
            .map(|chunk| {
                tokenizer.push(chunk);
                tokenizer.unread.len()
            })
            .max()
            .expect("chunks");
        assert!(held < MAX_SEQUENCE, "held {held} bytes");
    }

    #[tokio::test(start_paused = true)]
    async fn escape_waits_for_the_rest_of_a_sequence_and_no_longer() {
        let (chunks, rx) = mpsc::channel(4);
        let (tx, mut inputs) = mpsc::channel(4);
        let resized = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
            .expect("signal");
        tokio::spawn(split_chunks(rx, resized, Default::default(), tx));
        let begun = tokio::time::Instant::now();
        let read = Instant::now();
        chunks.send((vec![ESC], Some(1), read)).await.expect("send");
        let typed = inputs.recv().await.expect("an input");
        assert_eq!(typed, (Input::key(b"\x1b"), Some(1), read));
        assert_eq!(begun.elapsed().as_millis(), ESC_WAIT.as_millis());

        for part in [b"\x1b".to_vec(), b"[A".to_vec()] {
            chunks.send((part, None, read)).await.expect("send");
        }
        let (input, ..) = inputs.recv().await.expect("an input");
        assert_eq!(input.event(), Some(Event::Key(KeyCode::Up.into())));
    }
}
