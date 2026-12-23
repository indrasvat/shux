//! How a program asked for its keys to be encoded: the kitty keyboard
//! protocol's flags and xterm's `modifyOtherKeys`.

use crate::parser::{TerminalModes, VtHandler};

/// Entries the kitty protocol's flag stack holds, as in kitty.
const DEPTH: usize = 8;

/// The five flags the protocol defines.
const FLAGS: u16 = 0b1_1111;

/// One screen's stack of kitty keyboard flags, bounded whatever a program
/// pushes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FlagStack {
    flags: [u8; DEPTH],
    top: usize,
}

impl FlagStack {
    /// Pushing past the end drops the oldest entry.
    fn push(&mut self, flags: u8) {
        if self.top + 1 == DEPTH {
            self.flags.rotate_left(1);
        } else {
            self.top += 1;
        }
        self.flags[self.top] = flags;
    }

    /// Popping past the bottom resets the flags.
    fn pop(&mut self, count: usize) {
        self.top = match self.top.checked_sub(count) {
            Some(top) => top,
            None => {
                self.flags[0] = 0;
                0
            }
        };
    }

    fn set(&mut self, flags: u8, how: u16) {
        let now = &mut self.flags[self.top];
        match how {
            1 => *now = flags,
            2 => *now |= flags,
            3 => *now &= !flags,
            _ => {}
        }
    }
}

/// The key encoding one program asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyboardModes {
    /// The main screen's flags and the alternate screen's.
    kitty: [FlagStack; 2],
    /// The level of `modifyOtherKeys`: 0, 1 or 2.
    pub modify_other_keys: u8,
}

impl TerminalModes {
    /// The kitty keyboard flags in force on the screen that is showing.
    pub fn kitty_keyboard_flags(&self) -> u8 {
        let stack = self.keyboard.kitty[usize::from(self.alternate_screen)];
        stack.flags[stack.top]
    }
}

impl VtHandler<'_> {
    /// Runs the keyboard-mode CSI sequences. False if this is not one.
    pub(crate) fn keyboard_csi(
        &mut self,
        params: &[u16],
        intermediates: &[u8],
        action: char,
    ) -> bool {
        let param = |idx: usize| params.get(idx).copied().unwrap_or(0);
        let flags = (param(0) & FLAGS) as u8;
        let live = self.modes.kitty_keyboard_flags();
        let stack = &mut self.modes.keyboard.kitty[usize::from(self.modes.alternate_screen)];
        match (action, intermediates) {
            ('u', [b'>']) => stack.push(flags),
            ('u', [b'<']) => stack.pop(usize::from(param(0).max(1))),
            ('u', [b'=']) => stack.set(flags, params.get(1).copied().unwrap_or(1)),
            ('u', [b'?']) => self.push_response(format!("\x1b[?{live}u")),
            // XTMODKEYS. No resource named resets them all; a resource with no
            // value resets that one.
            ('m', [b'>']) if matches!(param(0), 0 | 4) => {
                self.modes.keyboard.modify_other_keys = match param(1) {
                    level @ (1 | 2) if param(0) == 4 => level as u8,
                    _ => 0,
                };
            }
            ('n', [b'>']) if param(0) == 4 => self.modes.keyboard.modify_other_keys = 0,
            // XTQMODKEYS.
            ('m', [b'?']) if param(0) == 4 => {
                let level = self.modes.keyboard.modify_other_keys;
                self.push_response(format!("\x1b[>4;{level}m"));
            }
            // DECSTR, for the keys only: the rest of a soft reset is not
            // implemented. The kitty flags outlive it, as in Ghostty.
            ('p', [b'!']) => {
                self.modes.application_cursor_keys = false;
                self.modes.application_keypad = false;
                self.modes.keyboard.modify_other_keys = 0;
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::VirtualTerminal;

    /// The flags after `bytes`, as the program would be told them.
    fn flags(vt: &mut VirtualTerminal, bytes: &str) -> String {
        vt.process(bytes.as_bytes());
        let mut replies = vt.process_with_responses(b"\x1b[?u");
        assert_eq!(replies.len(), 1, "one query, one reply");
        String::from_utf8(replies.remove(0)).expect("ASCII")
    }

    #[test]
    fn kitty_flags_follow_the_protocol() {
        let vt = &mut VirtualTerminal::new(4, 20);
        for (bytes, want, what) in [
            ("", 0, "off at first"),
            ("\x1b[>5u", 5, "push"),
            ("\x1b[=2;2u", 7, "add"),
            ("\x1b[=1;3u", 6, "remove"),
            ("\x1b[=8u", 8, "replace"),
            ("\x1b[>u", 0, "push nothing"),
            ("\x1b[<u", 8, "pop one"),
            ("\x1b[?1049h", 0, "the alternate screen has its own"),
            ("\x1b[>1u", 1, "push there"),
            ("\x1b[?1049l", 8, "the main screen's come back"),
            ("\x1b[?1049h", 1, "and so do the alternate screen's"),
            ("\x1b[<9u", 0, "pop past the bottom"),
            ("\x1b[=3u\x1b[<9u", 0, "which resets the bottom entry too"),
            ("\x1b[>127u", 31, "only the defined flags"),
            ("\x1b[!p", 31, "a soft reset keeps them"),
            ("\x1bc", 0, "a full reset clears them"),
        ] {
            assert_eq!(flags(vt, bytes), format!("\x1b[?{want}u"), "{what}");
        }
    }

    #[test]
    fn pushing_past_the_end_drops_the_oldest_flags() {
        let vt = &mut VirtualTerminal::new(4, 20);
        for n in 1..=9 {
            vt.process(format!("\x1b[>{n}u").as_bytes());
        }
        assert_eq!(flags(vt, "\x1b[<6u"), "\x1b[?3u");
        assert_eq!(flags(vt, "\x1b[<u"), "\x1b[?2u", "the oldest kept");
        assert_eq!(flags(vt, "\x1b[<u"), "\x1b[?0u");
    }

    #[test]
    fn modify_other_keys_is_set_reset_and_reported() {
        let vt = &mut VirtualTerminal::new(4, 20);
        for (bytes, want) in [
            ("\x1b[>4;2m", 2),
            ("\x1b[>4;1m", 1),
            ("\x1b[>4m", 0),
            ("\x1b[>4;2m\x1b[>1;3m", 2),
            ("\x1b[>m", 0),
            ("\x1b[>4;2m\x1b[>4n", 0),
            ("\x1b[>4;2m\x1b[!p", 0),
        ] {
            vt.process(bytes.as_bytes());
            assert_eq!(
                vt.process_with_responses(b"\x1b[?4m"),
                [format!("\x1b[>4;{want}m").into_bytes()],
                "after {bytes:?}"
            );
        }
    }

    #[test]
    fn a_soft_reset_leaves_application_keys() {
        let mut vt = VirtualTerminal::new(4, 20);
        vt.process(b"\x1b[?1h\x1b=\x1b[?2004h\x1b[!p");
        let modes = vt.modes();
        assert!(!modes.application_cursor_keys && !modes.application_keypad);
        assert!(modes.bracketed_paste, "not one of the key modes");
    }
}
