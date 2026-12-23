//! What a terminal types, read by the attach client (issue #410): the same
//! keys however the bytes are split between reads, and each key, put in the
//! form a pane asked for, is in that form already.
#![no_main]
use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use shux_ui::input::{Input, Tokenizer};
use shux_ui::keyboard::{KeyEncoding, for_overlay, for_pane};

#[derive(Debug, Arbitrary)]
struct Case<'a> {
    kitty: u8,
    modify_other_keys: u8,
    application_cursor: bool,
    widened: bool,
    chunk: u8,
    typed: &'a [u8],
}

/// Everything typed, each paste in one piece.
fn read(typed: &[u8], chunk: usize) -> Vec<Input> {
    let mut tokenizer = Tokenizer::default();
    let mut inputs: Vec<Input> = Vec::new();
    let mut add = |input: Input| match (inputs.last_mut(), input) {
        (Some(Input::Paste { text, more: open @ true }), Input::Paste { text: next, more }) => {
            text.extend(next);
            *open = more;
        }
        (_, input) => inputs.push(input),
    };
    for bytes in typed.chunks(chunk) {
        tokenizer.push(bytes).into_iter().for_each(&mut add);
    }
    tokenizer.flush().into_iter().for_each(&mut add);
    inputs
}

fuzz_target!(|case: Case| {
    let inputs = read(case.typed, case.typed.len().max(1));
    let split = read(case.typed, usize::from(case.chunk % 16) + 1);
    // A paste still open differs in how much of it was ready to go out.
    let closed = |inputs: &[Input]| !matches!(inputs.last(), Some(Input::Paste { more: true, .. }));
    if closed(&inputs) && closed(&split) {
        assert_eq!(inputs, split);
    }

    let asked = KeyEncoding {
        kitty: case.kitty % 32,
        modify_other_keys: case.modify_other_keys % 3,
        application_cursor: case.application_cursor,
        application_keypad: false,
    };
    for input in inputs {
        let Input::Key { raw, .. } = input else { continue };
        for_overlay(&raw);
        let sent = for_pane(&raw, asked, case.widened);
        // A shifted key no keyboard has would be lost with its alternates.
        let alternates = raw.split(|&b| b == b';').next().is_some_and(|code| code.contains(&b':'));
        if !sent.is_empty() && !alternates {
            assert_eq!(for_pane(&sent, asked, case.widened), sent, "{asked:?}: {raw:?}");
        }
    }
});
