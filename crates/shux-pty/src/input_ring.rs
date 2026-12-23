//! Keeps unread terminal input from wrapping the ring macOS holds it in.
//!
//! The ring is 1,024 bytes and restarts once it is empty. When a program goes
//! from raw to line mode, macOS copies the unread input onto itself, and input
//! that wraps past the ring's end is damaged (`ttypend()` in XNU's `tty.c`).
//! So input goes out in runs of at most [`InputRing::LIMIT`] bytes, each
//! started once the program has read the one before.

use std::os::fd::{AsRawFd, BorrowedFd};

use nix::sys::termios::{LocalFlags, SpecialCharacterIndices, tcgetattr};

#[derive(Default)]
pub(crate) struct InputRing {
    /// How far into the ring the last byte written landed, at most.
    used: usize,
    /// How many bytes the unfinished last line holds, at most.
    line: usize,
}

impl InputRing {
    /// Below 1,022, where macOS stops taking input: room for an interrupt key.
    const LIMIT: usize = 1000;

    /// How much of `data` may be written now. 0: the program must read first.
    pub(crate) fn room(&mut self, pty: BorrowedFd<'_>, data: &[u8]) -> std::io::Result<usize> {
        if unread(pty)? != 0 {
            return Ok(data.len().min(Self::LIMIT.saturating_sub(self.used)));
        }
        // Only line mode leaves an unfinished line out of the count. Asked
        // again after the mode, for a program that just left line mode.
        if self.line > 0
            && !tcgetattr(pty)?.local_flags.contains(LocalFlags::ICANON)
            && unread(pty)? == 0
        {
            self.line = 0;
        }
        self.used = self.line;
        // No read can clear that line, so its next piece may always go. It
        // cannot wrap: the line starts the ring, and macOS cuts it at 1,024.
        let data = &data[..data.len().min(Self::LIMIT)];
        let piece = data.iter().position(|b| ends_line(*b));
        let piece = piece.map_or(data.len(), |end| end + 1);
        Ok(piece.max(data.len().min(Self::LIMIT.saturating_sub(self.used))))
    }

    pub(crate) fn wrote(&mut self, data: &[u8]) {
        self.used += data.len();
        self.line = match data.iter().rposition(|b| ends_line(*b)) {
            Some(i) => data.len() - i - 1,
            None => self.line + data.len(),
        };
    }
}

/// How much input the program can read now.
fn unread(pty: BorrowedFd<'_>) -> std::io::Result<nix::libc::c_int> {
    let mut unread = 0;
    // SAFETY: FIONREAD writes one int through a pointer live for the call.
    if unsafe { nix::libc::ioctl(pty.as_raw_fd(), nix::libc::FIONREAD, &mut unread) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unread)
}

/// Whether `key` makes the terminal signal the program and discard the
/// program's unread input. True raw mode has no such key.
pub(crate) fn signals(pty: BorrowedFd<'_>, key: u8) -> bool {
    use SpecialCharacterIndices::{VINTR, VQUIT, VSUSP};
    let Ok(modes) = tcgetattr(pty) else {
        return false;
    };
    let flags = modes.local_flags;
    flags.contains(LocalFlags::ISIG)
        && !flags.contains(LocalFlags::NOFLSH)
        && key != nix::libc::_POSIX_VDISABLE
        && [VINTR, VQUIT, VSUSP]
            .iter()
            .any(|&i| modes.control_chars[i as usize] == key)
}

/// CR too: line mode reads it as a newline, and terminals paste it for one.
fn ends_line(byte: u8) -> bool {
    matches!(byte, b'\n' | b'\r')
}
