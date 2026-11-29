//! OSC 7577 reports as `VirtualTerminal` hands them on: the exact received
//! body, never interpreted, and nothing a pane can see changes because of it.

use proptest::prelude::*;
use shux_vt::{FrameEnvelope, MaskSet, VirtualTerminal};

/// A body with a control byte inside: its mac covers that byte, so it must
/// reach the owner as received (vte, and 7501's body, drop it).
const BODY: &[u8] = b"pid=7:time=1795543200:argv=bnZpbQ==\x01:mac=00";

fn frame(vt: &VirtualTerminal) -> (String, String, String) {
    (
        FrameEnvelope::from_terminal(vt, &MaskSet::new()).to_canonical_json(),
        vt.capture_text(None),
        format!("{:?}", vt.cursor()),
    )
}

fn report(st: bool) -> Vec<u8> {
    let mut seq = b"\x1b]7577;".to_vec();
    seq.extend_from_slice(BODY);
    seq.extend_from_slice(if st { b"\x1b\\" } else { b"\x07" });
    seq
}

#[test]
fn the_exact_body_arrives_whatever_the_reads() {
    for st in [true, false] {
        let mut stream = b"before ".to_vec();
        stream.extend(report(st));
        stream.extend_from_slice(b" after");
        for split in 0..=stream.len() {
            let mut vt = VirtualTerminal::new(24, 80);
            vt.process_with_responses(&stream[..split]);
            vt.process_with_responses(&stream[split..]);
            assert_eq!(
                vt.take_resume_reports(),
                vec![BODY.to_vec()],
                "st={st} split={split}"
            );
            assert!(vt.take_resume_reports().is_empty(), "taken once");
        }
    }
}

#[test]
fn a_report_that_did_not_arrive_whole_is_never_handed_on() {
    let mut oversized = b"\x1b]7577;".to_vec();
    oversized.resize(5000, b'a');
    oversized.extend_from_slice(b"\x1b\\");
    let aborted = [&b"\x1b]7577;"[..], BODY, b"\x18", b"tail\x1b\\"].concat();
    let unterminated = [&b"\x1b]7577;"[..], BODY].concat();
    for bytes in [oversized, aborted, unterminated] {
        let mut vt = VirtualTerminal::new(24, 80);
        vt.process_with_responses(&bytes);
        assert!(vt.take_resume_reports().is_empty());
    }
    // A number that only reads 7577 once control bytes are dropped is not one.
    let mut vt = VirtualTerminal::new(24, 80);
    vt.process_with_responses(b"\x1b]75\x0177;pid=1\x1b\\");
    assert!(vt.take_resume_reports().is_empty());
}

#[test]
fn pending_reports_are_bounded_and_keep_the_newest() {
    let mut vt = VirtualTerminal::new(24, 80);
    let big = |i: usize| format!("\x1b]7577;{i:04}{}\x1b\\", "a".repeat(3000)).into_bytes();
    let many: Vec<u8> = (0..100).flat_map(big).collect();
    vt.process_with_responses(&many);
    let kept = vt.take_resume_reports();
    assert!(kept.iter().map(Vec::len).sum::<usize>() <= 64 * 1024);
    assert!(
        kept.last().unwrap().starts_with(b"0099"),
        "the newest is kept"
    );
    assert!(kept.len() < 100);
}

#[test]
fn empty_reports_count_against_the_bound() {
    let mut vt = VirtualTerminal::new(24, 80);
    vt.process_with_responses(&b"\x1b]7577;\x1b\\".repeat(100_000));
    let kept = vt.take_resume_reports().len();
    assert!(
        kept * std::mem::size_of::<Vec<u8>>() <= 64 * 1024,
        "{kept} kept"
    );
}

fn text() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(
        prop_oneof![4 => 0x20u8..0x7f, 1 => Just(b'\n'), 1 => Just(0x1b)],
        0..40,
    )
}

proptest! {
    /// A report is invisible: the frame, scrollback and cursor are what the
    /// same stream draws without it, however the reads fall.
    #[test]
    fn a_report_changes_nothing_a_pane_shows(
        before in text(),
        after in text(),
        st in any::<bool>(),
        cut in any::<prop::sample::Index>(),
    ) {
        let plain = [before.as_slice(), b"\x1b\\", after.as_slice()].concat();
        let with = [before.as_slice(), b"\x1b\\", &report(st), after.as_slice()].concat();
        let mut a = VirtualTerminal::new(24, 80);
        a.process_with_responses(&plain);
        let mut b = VirtualTerminal::new(24, 80);
        let at = cut.index(with.len() + 1);
        b.process_with_responses(&with[..at]);
        b.process_with_responses(&with[at..]);
        prop_assert_eq!(frame(&a), frame(&b));
    }
}

#[test]
fn unverified_junk_never_crowds_out_a_later_report_in_the_same_read() {
    let mut vt = VirtualTerminal::new(24, 80);
    let mut bytes = b"\x1b]7577;junk\x1b\\".repeat(16);
    bytes.extend(report(true));
    vt.process_with_responses(&bytes);
    assert!(vt.take_resume_reports().iter().any(|r| r == BODY));
}
