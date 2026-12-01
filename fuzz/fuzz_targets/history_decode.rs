//! Any bytes a daemon could find as a pane's saved scrollback (issue #330):
//! decoding never panics, and an accepted file seeds a terminal that saves
//! back to a file that decodes (see `shux_vt::fuzz_history`).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| shux_vt::fuzz_history(data));
