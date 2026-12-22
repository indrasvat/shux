//! What the compositor writes to the terminal a user is attached from.
//!
//! shux cannot audit this by rendering it itself — `shux-raster` clips while
//! compositing, so anything shux EMITS is never drawn by one in a shux-rendered
//! check. These tests read the bytes; `make test-gui-terminal` photographs a
//! real terminal drawing them.

use std::collections::HashMap;
use std::io::Cursor;

use shux_core::layout::{Direction, LayoutNode, WindowLayout};
use shux_core::model::PaneId;
use shux_ui::{BorderStyle, CompositorConfig, MultiPaneFrame, RenderCompositor};
use shux_vt::VirtualTerminal;
use uuid::Uuid;

fn pane(n: u128) -> PaneId {
    PaneId::from_uuid(Uuid::from_u128(n))
}

fn make_compositor(width: u16, height: u16) -> RenderCompositor<Cursor<Vec<u8>>> {
    let cfg = CompositorConfig {
        show_border: false,
        status_bar_height: 0,
        border_style: BorderStyle::None,
        ..Default::default()
    };
    let mut c = RenderCompositor::new(width, height, Cursor::new(Vec::new()), cfg);
    c.set_graphics(true);
    // A terminal whose cells are the declared size, as kitty's are at its
    // default font.
    let (w, h) = shux_vt::DECLARED_CELL_PIXELS;
    c.set_cell_pixels(Some((w as u16, h as u16)));
    c
}

/// A real kitty transmit-and-display command, as a pane's application sends it:
/// `f=24` raw RGB, chunked at the protocol's 4096, with `a=T` repeated on every
/// continuation the way `kitten icat` does.
fn kitty_rgb(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    use base64::Engine as _;
    let mut px = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..w * h {
        px.extend_from_slice(&rgb);
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&px);
    let bytes = b64.as_bytes();
    let total = bytes.len().div_ceil(4096).max(1);
    let mut out = Vec::new();
    for (i, chunk) in bytes.chunks(4096).enumerate() {
        let more = u8::from(i + 1 < total);
        out.extend_from_slice(
            format!(
                "\x1b_Ga=T,f=24,s={w},v={h},t=d,m={more};{}\x1b\\",
                std::str::from_utf8(chunk).unwrap()
            )
            .as_bytes(),
        );
    }
    out
}

fn frame<'a>(
    layout: &'a LayoutNode,
    vts: &'a HashMap<PaneId, &'a VirtualTerminal>,
    focused: PaneId,
) -> MultiPaneFrame<'a> {
    MultiPaneFrame {
        layout,
        zoom: None,
        focused,
        vts,
        chrome: None,
        status_bar: None,
        geometry: None,
    }
}

/// Bytes written since the last call, and reset.
fn drain(c: &mut RenderCompositor<Cursor<Vec<u8>>>) -> String {
    let buf = std::mem::take(c.inner_mut().get_mut());
    c.inner_mut().set_position(0);
    String::from_utf8_lossy(&buf).into_owned()
}

/// The graphics COMMANDS written, in order. Continuation chunks carry only
/// `m=`/`q=` and are not commands, so counting them would make every assertion
/// here a function of the payload size.
fn graphics(out: &str) -> Vec<String> {
    out.split("\x1b_G")
        .skip(1)
        .map(|rest| rest.split(';').next().unwrap_or("").to_string())
        .filter(|k| k.starts_with("a="))
        .collect()
}

#[test]
fn an_image_in_a_pane_reaches_the_attached_terminal() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(18, 38, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let out = drain(&mut c);
    let cmds = graphics(&out);

    assert_eq!(cmds.len(), 1, "expected one transmit, got {cmds:?}");
    let cmd = &cmds[0];
    assert!(cmd.starts_with("a=T,f=24"), "{cmd}");
    assert!(cmd.contains("s=18,v=38"), "{cmd}");
    // 18x38 at the declared 9x19 cell is exactly 2x2 cells.
    assert!(cmd.contains("c=2,r=2"), "{cmd}");
    // Without C=1 kitty advances the cursor and scrolls the user's whole
    // screen for an image at the bottom margin; without q=2 its `OK` is
    // decoded as keystrokes and typed into the pane.
    assert!(cmd.contains("C=1"), "{cmd}");
    assert!(cmd.contains("q=2"), "{cmd}");
    // A negative z draws the picture UNDER text: the attach client writes
    // copy mode, the help sheet and the toasts into the frame after the
    // images, and the protocol's default would cover them. Below its floor,
    // kitty would draw it under cell backgrounds too.
    assert!(cmd.contains(&format!(",z={Z0},")), "{cmd}");
}

/// The `z` of the lowest picture: the floor of the band kitty draws under
/// text but above cell backgrounds. Each picture painted later is one above.
const Z0: i32 = -(1 << 30);

#[test]
fn new_pixels_under_the_same_image_id_are_re_transmitted() {
    // The case a geometry-only signature cannot see, and the one that matters
    // most in practice: terminal-browser redraws `i=1` at an unchanged
    // `s=`/`v=` on every frame, so identical geometry is the steady state.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(18, 38, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let first = graphics(&drain(&mut c));
    assert_eq!(first.len(), 1);

    let mut vt2 = VirtualTerminal::new(10, 20);
    vt2.process(&kitty_rgb(18, 38, [40, 40, 200]));
    let mut vts2 = HashMap::new();
    vts2.insert(p, &vt2);
    c.render_multi_pane(frame(&layout, &vts2, p)).unwrap();
    let second = graphics(&drain(&mut c));

    let transmits: Vec<_> = second.iter().filter(|k| k.starts_with("a=T")).collect();
    assert_eq!(transmits.len(), 1, "new pixels were not sent: {second:?}");
    // The replacement goes to a fresh id and the old one is retired only after
    // it is up: re-transmitting under a live id frees the old image on the
    // FIRST chunk and blanks the pane for the whole transfer.
    let deletes: Vec<_> = second.iter().filter(|k| k.starts_with("a=d")).collect();
    assert_eq!(deletes.len(), 1, "old id not retired: {second:?}");
    let new_id = transmits[0]
        .split(',')
        .find_map(|k| k.strip_prefix("i="))
        .unwrap();
    assert!(
        !deletes[0].contains(&format!("i={new_id},")),
        "deleted the id it just transmitted: {second:?}"
    );
}

#[test]
fn a_picture_taller_than_its_pane_is_cropped_not_squashed() {
    // `c=`/`r=` only ever STRETCH into a cell box; they never crop. Bounding a
    // placement to its pane is the emitter's job, in the source rectangle.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(4, 20);
    // 10 cells tall in a 4-row pane.
    vt.process(&kitty_rgb(18, 190, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 4);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "{cmds:?}");
    let cmd = &cmds[0];

    // Four rows of cells, and a source rectangle of exactly those four rows'
    // worth of pixels — not the whole 190.
    assert!(cmd.contains("r=4"), "{cmd}");
    assert!(cmd.contains("h=76"), "expected h=4*19, got {cmd}");
    assert!(!cmd.contains("h=190"), "sent the whole bitmap: {cmd}");
}

#[test]
fn a_picture_scrolled_above_its_pane_is_drawn_from_where_it_enters() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(6, 20);
    vt.process(&kitty_rgb(18, 190, [200, 40, 40]));
    // Push the anchor above the viewport.
    vt.process(b"\n\n\n\n\n\n\n\n");
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 6);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "the fixture scrolled clean off: {cmds:?}");
    let cmd = &cmds[0];
    let y: u32 = cmd
        .split(',')
        .find_map(|k| k.strip_prefix("y="))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no source y in {cmd}"));
    assert!(y > 0, "top rows above the pane were not skipped: {cmd}");
    assert_eq!(y % 19, 0, "source y is not a whole cell row: {cmd}");
}

#[test]
fn a_second_panes_picture_stays_out_of_its_neighbour() {
    let a = pane(1);
    let b = pane(2);
    let mut wl = WindowLayout::new(a);
    wl.split_pane(a, b, Direction::Vertical, 0.5);
    let layout = wl.tree.clone();
    let mut va = VirtualTerminal::new(10, 40);
    // 30 cells wide in a 20-cell pane. Sized to OVERFLOW: at exactly pane
    // width the horizontal bound is a no-op and this test cannot fail.
    va.process(&kitty_rgb(270, 190, [200, 40, 40]));
    // Cursor home, so the slice starts at column 0 rather than following it.
    va.process(b"\x1b[H");
    let vb = VirtualTerminal::new(10, 40);
    let mut vts = HashMap::new();
    vts.insert(a, &va);
    vts.insert(b, &vb);

    let mut c = make_compositor(40, 10);
    c.render_multi_pane(frame(&layout, &vts, a)).unwrap();
    let out = drain(&mut c);
    let cmds = graphics(&out);
    assert_eq!(cmds.len(), 1, "{cmds:?}");

    let (_, left) = wl
        .compute_rects(shux_core::layout::Rect::new(0, 0, 40, 10))
        .into_iter()
        .find(|(id, _)| *id == a)
        .unwrap();
    let cols: u16 = cmds[0]
        .split(',')
        .find_map(|f| f.strip_prefix("c="))
        .and_then(|v| v.parse().ok())
        .unwrap();
    assert!(
        cols <= left.width,
        "picture spans {cols} cells in a {}-cell pane: {}",
        left.width,
        cmds[0]
    );
}

#[test]
fn a_pane_that_loses_its_picture_has_it_removed_from_the_host() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(18, 38, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    drain(&mut c);

    let empty = VirtualTerminal::new(10, 20);
    let mut vts2 = HashMap::new();
    vts2.insert(p, &empty);
    c.render_multi_pane(frame(&layout, &vts2, p)).unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "{cmds:?}");
    assert!(cmds[0].starts_with("a=d"), "{:?}", cmds[0]);
}

#[test]
fn the_cursor_ends_where_the_frame_wanted_it_not_on_the_picture() {
    // The emit CUPs to each picture. Leaving the cursor there parks the user's
    // caret on the image; forgetting where it is instead costs a hide/show
    // cycle on every frame that follows.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(18, 38, [200, 40, 40]));
    vt.process(b"\x1b[9;7Hx");
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let out = drain(&mut c);

    // The exact target, not merely "not on the picture": asserting only the
    // negative half let a cursor put back at the WRONG place pass.
    let last_cup = out
        .rsplit("\x1b[")
        .find(|t| t.starts_with(|ch: char| ch.is_ascii_digit()) && t.contains('H'))
        .unwrap_or_else(|| panic!("no cursor positioning at all in {out:?}"));
    let (row, col) = last_cup.split('H').next().unwrap().split_once(';').unwrap();
    // `\x1b[9;7Hx` put the pane cursor on row 9, col 8; the frame is 1-based.
    assert_eq!(
        (row, col),
        ("9", "8"),
        "the frame did not leave the cursor where it wanted it"
    );
}

#[test]
fn a_picture_that_is_not_a_whole_number_of_cells_still_claims_the_cells_it_owns() {
    // Every other fixture here is 18x38 -- exactly 2x2 cells -- so none of them
    // can see what happens when a dimension is not a multiple of the cell.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(16, 20, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "{cmds:?}");
    let cmd = &cmds[0];

    // 16px over a 9px cell is 2 cells; 20px over 19px is 2. The same ceiling
    // `shux-vt`'s `place_image` uses to reserve them and `shux-raster` uses to
    // lay them out, so all three paths agree on the footprint.
    assert!(cmd.contains("c=2,r=2"), "{cmd}");
    // …and the source rect is the whole bitmap, not a cell-rounded lie about it.
    assert!(cmd.contains("w=16"), "{cmd}");
    assert!(cmd.contains("h=20"), "{cmd}");
}

#[test]
fn a_full_repaint_re_places_without_re_sending_pixels() {
    // A host that drops placements on a full repaint is the model this emitter
    // defends against, so a repainted frame must re-issue each placement --
    // with an `a=p`, never a re-transmit, which is what the first version of
    // this behaviour was cut for.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(18, 38, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    drain(&mut c);
    // Unchanged frame: silence.
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    assert!(graphics(&drain(&mut c)).is_empty());

    c.force_redraw();
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let out = drain(&mut c);
    let cmds = graphics(&out);
    assert_eq!(cmds.len(), 1, "{cmds:?}");
    assert!(
        cmds[0].starts_with("a=p"),
        "re-sent the pixels: {}",
        cmds[0]
    );
    assert!(
        out.len() < 4096,
        "a re-place cost {} bytes; it should carry no payload",
        out.len()
    );
}

#[test]
fn a_terminal_that_cannot_draw_images_is_sent_none() {
    // Not an optimisation. Measured with a shux attach running inside tmux 3.4:
    // the emitter's own continuation header became the tmux window title --
    // `Gq=2,m=0;AP+H...` where the base build showed `vm` -- rewritten once per
    // frame by any pane that redraws. An outer multiplexer is not a terminal
    // that quietly ignores an APC block.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(18, 38, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.set_graphics(false);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let out = drain(&mut c);
    assert!(
        !out.contains("\x1b_G"),
        "emitted graphics to a terminal that cannot draw them"
    );
    assert!(out.contains('\x1b'), "wrote no cells either");
}

#[test]
fn an_empty_payload_never_becomes_a_host_id_that_was_not_transmitted() {
    // Reachable from pane output: `Assembler` length-checks neither PNG nor a
    // deflated payload, so `printf '\033_Ga=T,f=100,s=18,v=38,t=d;\033\\'` in a
    // pane yields a PLACED image with no bytes. `transmit` writes nothing, the
    // caller counts it as sent, and `live` then names a host id the terminal
    // never heard of -- which never self-heals, because every later unchanged
    // frame compares equal and a repaint places against the phantom.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(18, 38, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let mut transmitted: Vec<String> = ids(&graphics(&drain(&mut c)), "a=T");
    assert_eq!(transmitted.len(), 1);

    let mut empty = VirtualTerminal::new(10, 20);
    empty.process(b"\x1b_Ga=T,f=100,s=18,v=38,t=d;\x1b\\");
    let mut vts2 = HashMap::new();
    vts2.insert(p, &empty);
    c.render_multi_pane(frame(&layout, &vts2, p)).unwrap();
    transmitted.extend(ids(&graphics(&drain(&mut c)), "a=T"));

    // A repaint is where a phantom surfaces: it re-places every live slot.
    c.force_redraw();
    c.render_multi_pane(frame(&layout, &vts2, p)).unwrap();
    let placed = ids(&graphics(&drain(&mut c)), "a=p");
    for id in &placed {
        assert!(
            transmitted.contains(id),
            "placed against host id {id}, which was never transmitted: \
             transmitted={transmitted:?}"
        );
    }
}

/// The `i=` values of every command whose action is `want`.
fn ids(cmds: &[String], want: &str) -> Vec<String> {
    cmds.iter()
        .filter(|k| k.starts_with(want))
        .filter_map(|k| k.split(',').find_map(|f| f.strip_prefix("i=")))
        .map(str::to_string)
        .collect()
}

#[test]
fn one_frame_never_writes_more_bytes_than_the_attach_frame_can_carry() {
    // The daemon ships a whole composited frame as ONE base64 `Render`, and the
    // RPC codec refuses a frame over MAX_FRAME_SIZE. Between `Grid::place`'s
    // 32 MiB ceiling and here, nothing bounded that: one big pane picture made
    // the daemon's send fail, the writer task break, and the client exit -- and
    // a re-attach re-sends every live placement, so the session stayed
    // unattachable until the picture was gone.
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(b"KEEPTHISTEXT");
    // 12 MB of pixels: comfortably inside what shux-vt accepts and places.
    vt.process(&kitty_rgb(2000, 2000, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let out = drain(&mut c);

    let render_frame = out.len().div_ceil(3) * 4;
    assert!(
        render_frame < shux_rpc::codec::MAX_FRAME_SIZE,
        "one frame emitted {} bytes, which the daemon base64s into a {} byte \
         Render; the codec caps a frame at {}",
        out.len(),
        render_frame,
        shux_rpc::codec::MAX_FRAME_SIZE
    );

    // The refusal costs the picture and nothing else. The control is the SAME
    // pane rendered with graphics off, so the only thing that can differ is the
    // emission -- an assertion that "some escape was written" is satisfied by
    // the full redraw whether or not a single cell survived.
    let mut c2 = make_compositor(20, 10);
    c2.set_graphics(false);
    c2.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    assert_eq!(
        out,
        drain(&mut c2),
        "refusing the picture disturbed the cells"
    );
}

/// A grid taller than its pane is drawn from a cursor-following row offset; a
/// picture in it must be placed with that offset too, on the row its text is.
#[test]
fn a_picture_in_a_grid_taller_than_its_pane_moves_with_its_text() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(20, 20);
    vt.process(b"\x1b[16;1H");
    vt.process(&kitty_rgb(18, 19, [40, 200, 40]));
    // Cursor on the last grid row: the 6-row pane shows grid rows 14..20.
    vt.process(b"\x1b[20;1H");
    let mut vts = HashMap::new();
    vts.insert(p, &vt);

    let mut c = make_compositor(20, 6);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let out = drain(&mut c);
    let cmds = graphics(&out);
    assert_eq!(cmds.len(), 1, "the picture was not placed: {cmds:?}");
    let before = &out[..out.find("\x1b_G").expect("a graphics command")];
    let cup = before.rsplit("\x1b[").next().unwrap_or("");
    let row: u16 = cup
        .split(';')
        .next()
        .and_then(|r| r.parse().ok())
        .unwrap_or_else(|| panic!("no cursor move before the picture: {cup:?}"));
    // Grid row 15 (0-based) at offset 14 is screen row 1, CUP row 2.
    assert_eq!(row, 2, "picture placed at screen row {row}: {cup:?}");
}

/// `a=t` of a `w` x `h` RGB image under `i=id`, then the given `a=p`.
fn transmit_then_put(id: u32, w: u32, h: u32, put: &str) -> Vec<u8> {
    use base64::Engine as _;
    let px = vec![120u8; (w * h * 3) as usize];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&px);
    let mut out = format!("\x1b_Ga=t,f=24,s={w},v={h},i={id};{b64}\x1b\\").into_bytes();
    out.extend_from_slice(format!("\x1b_G{put}\x1b\\").as_bytes());
    out
}

fn emitted(put: &str, w: u32, h: u32) -> String {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&transmit_then_put(5, w, h, put));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);
    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "{cmds:?}");
    cmds[0].clone()
}

/// A put's crop is the part of the image the host is told to show.
#[test]
fn a_cropped_put_sends_its_crop_as_the_source_rectangle() {
    let cmd = emitted("a=p,i=5,x=9,y=38,w=9,h=38", 18, 190);
    assert!(cmd.contains("x=9,y=38,w=9,h=38,c=1,r=2"), "{cmd}");
}

/// A put fitted to cells is sent as the cells it covers and the source that
/// fills them; the host does the scaling.
#[test]
fn a_scaled_put_sends_its_cells_and_the_source_that_fills_them() {
    let cmd = emitted("a=p,i=5,c=4", 18, 38);
    assert!(cmd.contains("y=0,w=18,h=38,c=4,r=4"), "{cmd}");
}

/// A put letterboxed into a wider box is sent as the cells the picture covers,
/// so a terminal that stretches into `c` x `r` (kitty 0.32) draws it as one
/// that letterboxes does.
#[test]
fn a_letterboxed_put_sends_only_the_cells_its_picture_covers() {
    // 9x38 px fitted into 6x4 cells: the height binds, the width is 2 cells.
    let cmd = emitted("a=p,i=5,c=6,r=4", 9, 38);
    assert!(cmd.contains("y=0,w=9,h=38,c=2,r=4"), "{cmd}");
}

/// An upscaled picture clipped above and below still sends a source of at
/// least one pixel row: rounding both ends down sent nothing at all.
#[test]
fn a_clipped_upscaled_put_still_sends_a_source_row() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    // A grid far taller than its two-row pane; the view follows the cursor.
    let mut vt = VirtualTerminal::new(30, 20);
    vt.process(b"\x1b[11;1H");
    // 1x2 px fitted to 10 columns: 90x180 px, about ten rows from row 10.
    vt.process(&transmit_then_put(5, 1, 2, "a=p,i=5,c=10,r=30,C=1"));
    vt.process(b"\x1b[13;1H");
    let mut vts = HashMap::new();
    vts.insert(p, &vt);
    let mut c = make_compositor(20, 2);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "the visible part was not sent: {cmds:?}");
}

/// The same for the right edge: one visible column of a 1x1 picture blown up
/// to ten is still sent.
#[test]
fn a_right_clipped_upscaled_put_still_sends_a_source_column() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(b"\x1b[1;20H");
    vt.process(&transmit_then_put(5, 1, 1, "a=p,i=5,c=10,r=10,C=1"));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);
    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "the visible column was not sent: {cmds:?}");
    assert!(cmds[0].contains("w=1,"), "{}", cmds[0]);
}

/// What a host that honours `c,r` draws from the emitter: a picture that is
/// not a whole number of cells keeps its origin and is fitted to its ceil
/// footprint, at most one cell larger, never past it.
#[test]
fn a_host_draws_a_non_cell_multiple_picture_within_one_cell_of_its_size() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(&kitty_rgb(64, 48, [200, 40, 40]));
    let mut vts = HashMap::new();
    vts.insert(p, &vt);
    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();

    let mut host = VirtualTerminal::new(10, 20);
    host.process(drain(&mut c).as_bytes());
    let inner = &vt.grid().placements()[0];
    let outer = &host.grid().placements()[0];
    assert_eq!(
        (outer.abs_row, outer.col),
        (inner.abs_row, inner.col),
        "origin moved"
    );
    let (dw, dh) = shux_vt::DECLARED_CELL_PIXELS;
    let (w, h) = outer.geometry.drawn_px(dw, dh);
    assert_eq!((w, h), (72, 54), "64x48 fitted to its 8x3-cell footprint");
    assert!(
        w - 64 < dw && h - 48 < dh,
        "more than a cell larger: {w}x{h}"
    );
}

/// A moderately upscaled picture clipped at a pane edge keeps its scale on a
/// host to within one source pixel: the source rectangle is whole pixels, so
/// a slice that ends mid-pixel is rounded outward, never lost.
#[test]
fn a_clipped_scaled_put_keeps_its_scale_on_the_host() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    // A grid taller than its two-row pane; the view follows the cursor.
    let mut vt = VirtualTerminal::new(30, 20);
    vt.process(b"\x1b[11;1H");
    // 20x20 px fitted to 4 columns: drawn 36x36, rows 10 and 11.
    vt.process(&transmit_then_put(5, 20, 20, "a=p,i=5,c=4,C=1"));
    vt.process(b"\x1b[13;1H");
    let mut vts = HashMap::new();
    vts.insert(p, &vt);
    let mut c = make_compositor(20, 2);
    c.render_multi_pane(frame(&layout, &vts, p)).unwrap();

    let mut host = VirtualTerminal::new(2, 20);
    host.process(drain(&mut c).as_bytes());
    let outer = &host.grid().placements()[0];
    let (dw, dh) = shux_vt::DECLARED_CELL_PIXELS;
    let (w, h) = outer.geometry.drawn_px(dw, dh);
    // The visible slice is 36 px wide and the 17 px left of the second row.
    let scale = 36.0 / 20.0;
    assert!(
        (w as f64 - 36.0).abs() <= scale && (h as f64 - 17.0).abs() <= scale + 1.0,
        "the clipped slice was drawn {w}x{h}, not about 36x17"
    );
}

/// A pane cropped on both axes shows its picture at the cell the slice draws
/// it in; once the whole picture is left of the slice it is taken down from
/// the attached terminal, not shifted onto other cells.
#[test]
fn a_picture_moves_with_the_slice_on_both_axes_and_leaves_with_its_origin() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(12, 60);
    // One 9x19 cell at row 8, column 30; then the cursor to row 10, column 35.
    vt.process(b"\x1b[9;31H");
    vt.process(&kitty_rgb(9, 19, [0, 200, 0]));
    vt.process(b"\x1b[11;36H");
    let mut c = make_compositor(20, 6);
    {
        let vts = HashMap::from([(p, &vt)]);
        c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
        assert_eq!(c.pane_views()[&p].col_offset, 16);
        assert_eq!(c.pane_views()[&p].row_offset, 5);
    }
    let out = drain(&mut c);
    assert!(
        out.contains("\x1b[4;15H\x1b_Ga=T"),
        "placed at row 8-5, column 30-16: {:?}",
        graphics(&out)
    );

    vt.process(b"\x1b[11;56H");
    {
        let vts = HashMap::from([(p, &vt)]);
        c.render_multi_pane(frame(&layout, &vts, p)).unwrap();
        assert_eq!(c.pane_views()[&p].col_offset, 36);
    }
    let cmds = graphics(&drain(&mut c));
    assert_eq!(cmds.len(), 1, "{cmds:?}");
    assert!(cmds[0].starts_with("a=d"), "taken down: {cmds:?}");
}

/// A slice scrolled two cells right of and one below a cropped picture's
/// origin shows its bottom-right part from the pane's top-left cell, under
/// the host id it already has: a put, no pixels. Scrolling back re-puts it
/// whole.
#[test]
fn a_picture_left_of_and_above_the_slice_is_cropped_in_place() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(12, 60);
    // 54x76 px, shown as its (9,19,36,38) crop: 4x2 cells at row 3, column 10.
    vt.process(b"\x1b[4;11H");
    vt.process(&transmit_then_put(
        5,
        54,
        76,
        "a=p,i=5,x=9,y=19,w=36,h=38,C=1",
    ));
    vt.process(b"\x1b[1;1H");
    let mut c = make_compositor(20, 6);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let first = graphics(&drain(&mut c));
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].contains("x=9,y=19,w=36,h=38,c=4,r=2"), "{first:?}");
    let id = &ids(&first, "a=T")[0];

    // Cursor at row 9, column 31: the slice starts at row 4, column 12.
    vt.process(b"\x1b[10;32H");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let out = drain(&mut c);
    assert_eq!(c.pane_views()[&p].row_offset, 4);
    assert_eq!(c.pane_views()[&p].col_offset, 12);
    let put =
        format!("\x1b[1;1H\x1b_Ga=p,i={id},p=1,C=1,q=2,z={Z0},x=27,y=38,w=18,h=19,c=2,r=1\x1b\\");
    assert!(
        out.contains(&put),
        "expected {put:?} in {:?}",
        graphics(&out)
    );
    assert_eq!(graphics(&out).len(), 1, "{:?}", graphics(&out));

    vt.process(b"\x1b[1;1H");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let out = drain(&mut c);
    let put =
        format!("\x1b[4;11H\x1b_Ga=p,i={id},p=1,C=1,q=2,z={Z0},x=9,y=19,w=36,h=38,c=4,r=2\x1b\\");
    assert!(
        out.contains(&put),
        "expected {put:?} in {:?}",
        graphics(&out)
    );
    assert_eq!(graphics(&out).len(), 1, "{:?}", graphics(&out));
}

/// A whole picture cropped from the left and then restored is put back with
/// no `x=`, as it was first placed.
#[test]
fn a_restored_picture_omits_a_zero_source_x() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(12, 60);
    vt.process(b"\x1b[4;11H");
    vt.process(&kitty_rgb(36, 38, [40, 200, 40]));
    vt.process(b"\x1b[1;1H");
    let mut c = make_compositor(20, 6);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let id = &ids(&graphics(&drain(&mut c)), "a=T")[0];

    vt.process(b"\x1b[1;32H");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let out = drain(&mut c);
    let put =
        format!("\x1b[4;1H\x1b_Ga=p,i={id},p=1,C=1,q=2,z={Z0},x=18,y=0,w=18,h=38,c=2,r=2\x1b\\");
    assert!(
        out.contains(&put),
        "expected {put:?} in {:?}",
        graphics(&out)
    );

    vt.process(b"\x1b[1;1H");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let out = drain(&mut c);
    let put = format!("\x1b[4;11H\x1b_Ga=p,i={id},p=1,C=1,q=2,z={Z0},y=0,w=36,h=38,c=4,r=2\x1b\\");
    assert!(
        out.contains(&put),
        "expected {put:?} in {:?}",
        graphics(&out)
    );
}

/// In a right-hand pane a picture left of its slice still sits at a positive
/// frame column; it is cropped at its own pane's left edge, never drawn over
/// the neighbour.
#[test]
fn a_right_hand_panes_picture_is_cropped_at_its_own_left_edge() {
    let (a, b) = (pane(1), pane(2));
    let mut wl = WindowLayout::new(a);
    wl.split_pane(a, b, Direction::Vertical, 0.5);
    let layout = wl.tree.clone();
    let rect = layout
        .compute_rects(shux_ui::pane_viewport(
            shux_core::layout::Rect::new(0, 0, 40, 6),
            BorderStyle::None,
            false,
        ))
        .into_iter()
        .find(|(id, _)| *id == b)
        .unwrap()
        .1;
    let va = VirtualTerminal::new(6, 20);
    let mut vb = VirtualTerminal::new(12, 60);
    vb.process(b"\x1b[4;11H");
    vb.process(&kitty_rgb(36, 38, [40, 200, 40]));
    // The slice starts two columns right of the picture's origin.
    let cursor_col = 10 + 2 + usize::from(rect.width) - 1;
    vb.process(format!("\x1b[1;{}H", cursor_col + 1).as_bytes());
    let mut c = make_compositor(40, 6);
    c.render_multi_pane(frame(&layout, &HashMap::from([(a, &va), (b, &vb)]), b))
        .unwrap();
    assert_eq!(c.pane_views()[&b].col_offset, 12);
    let out = drain(&mut c);
    let cmds = graphics(&out);
    assert_eq!(cmds.len(), 1, "{cmds:?}");
    assert!(cmds[0].contains("x=18,y=0,w=18,h=38,c=2,r=2"), "{cmds:?}");
    let cup = format!("\x1b[4;{}H\x1b_Ga=T", rect.x + 1);
    assert!(
        out.contains(&cup),
        "not at the pane's left edge: {cup:?} {cmds:?}"
    );
}

/// A picture that scrolls clean out of its slice is taken down; the one
/// beside it, still on screen, is moved under the id it already has rather
/// than sent again.
#[test]
fn retiring_one_picture_does_not_re_send_the_next() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(12, 60);
    vt.process(b"\x1b[1;1H");
    vt.process(&kitty_rgb(9, 19, [200, 40, 40]));
    vt.process(b"\x1b[1;5H");
    vt.process(&kitty_rgb(36, 19, [40, 40, 200]));
    vt.process(b"\x1b[1;1H");
    let mut c = make_compositor(20, 6);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let first = graphics(&drain(&mut c));
    assert_eq!(first.len(), 2, "{first:?}");
    let sent = ids(&first, "a=T");

    // The slice starts at column 3: the first picture is gone, the second
    // moves from column 4 to 1.
    vt.process(b"\x1b[1;23H");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let out = drain(&mut c);
    let mut cmds = graphics(&out);
    cmds.sort();
    // The second keeps the `z` above the first it was given.
    let put = format!(
        "a=p,i={},p=1,C=1,q=2,z={},y=0,w=36,h=19,c=4,r=1",
        sent[1],
        Z0 + 1
    );
    let delete = format!("a=d,d=I,i={},q=2\x1b\\", sent[0]);
    assert_eq!(cmds.len(), 2, "{cmds:?}");
    assert!(
        cmds[0].starts_with(&delete) && cmds[1].starts_with(&put),
        "expected a delete of {} and a put of {}: {cmds:?}",
        sent[0],
        sent[1]
    );
    assert!(out.contains(&format!("\x1b[1;2H\x1b_G{put}")), "{cmds:?}");
}

/// A placement its application can address, put again elsewhere under the
/// same ids, moves on the host under the id it has: a put, no pixels.
#[test]
fn an_addressable_placement_put_elsewhere_moves_without_a_re_send() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(b"\x1b[2;3H");
    vt.process(&transmit_then_put(5, 18, 19, "a=p,i=5,p=3,C=1"));
    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let id = &ids(&graphics(&drain(&mut c)), "a=T")[0];

    vt.process(b"\x1b[5;7H\x1b_Ga=p,i=5,p=3,C=1\x1b\\");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let out = drain(&mut c);
    let put = format!("\x1b[5;7H\x1b_Ga=p,i={id},p=1,C=1,q=2,z={Z0},y=0,w=18,h=19,c=2,r=1\x1b\\");
    assert!(
        out.contains(&put),
        "expected {put:?} in {:?}",
        graphics(&out)
    );
    assert_eq!(graphics(&out).len(), 1, "{:?}", graphics(&out));
}

/// One frame's graphics after the slice moves, for a pane holding `vt`, to a
/// client whose cells are `cell` pixels.
fn after_scroll_in(vt: &mut VirtualTerminal, to: &[u8], cell: Option<(u16, u16)>) -> String {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut c = make_compositor(20, 6);
    c.set_cell_pixels(cell);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &*vt)]), p))
        .unwrap();
    drain(&mut c);
    vt.process(to);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &*vt)]), p))
        .unwrap();
    drain(&mut c)
}

/// An upscaled picture cut mid source pixel by the slice's edge starts at
/// its next whole source pixel, placed where that pixel truly begins:
/// `X=`/`Y=` inside the first cell, in the pixels of the CLIENT's cells, as
/// the terminal applies them.
#[test]
fn a_left_cropped_upscaled_put_keeps_its_band_edges() {
    // 4x1 px fitted to 5 columns: 11.25 declared px a pixel. One cell cut
    // off: pixel 1 truly begins a quarter cell in, 4.5 px of an 18 px cell.
    let mut vt = VirtualTerminal::new(12, 60);
    vt.process(b"\x1b[1;4H");
    vt.process(&transmit_then_put(5, 4, 1, "a=p,i=5,c=5,r=1,C=1"));
    vt.process(b"\x1b[1;1H");
    let out = after_scroll_in(&mut vt, b"\x1b[1;24H", Some((18, 38)));
    assert!(
        out.contains("\x1b[1;1H\x1b_Ga=p,") && out.contains(",x=1,y=0,w=3,h=1,c=4,r=1,X=4\x1b\\"),
        "{:?}",
        graphics(&out)
    );

    // 1x4 px fitted to 2 columns, 72 declared px tall. One row cut off:
    // pixel 2 truly begins 17/19 of a row in, 34 px of a 38 px cell.
    let mut vt = VirtualTerminal::new(12, 20);
    vt.process(b"\x1b[3;1H");
    vt.process(&transmit_then_put(5, 1, 4, "a=p,i=5,c=2,C=1"));
    vt.process(b"\x1b[1;1H");
    let out = after_scroll_in(&mut vt, b"\x1b[9;1H", Some((18, 38)));
    assert!(
        out.contains("\x1b[1;1H\x1b_Ga=p,") && out.contains(",y=2,w=1,h=2,c=2,r=3,Y=34\x1b\\"),
        "{:?}",
        graphics(&out)
    );
}

/// A client that never said how big its cells are in pixels cannot be told
/// where inside a cell a picture begins. Its first whole pixel is drawn from
/// the next cell edge, no `X=`: the picture stays, no more than a cell short.
#[test]
fn a_mid_cell_crop_starts_at_the_next_cell_for_a_client_of_unknown_cell_size() {
    // 4x1 px fitted to 5 columns, one cell cut off: pixel 1 begins a
    // quarter cell into the slice, and no pixel on a cell edge follows.
    let mut vt = VirtualTerminal::new(12, 60);
    vt.process(b"\x1b[1;4H");
    vt.process(&transmit_then_put(5, 4, 1, "a=p,i=5,c=5,r=1,C=1"));
    vt.process(b"\x1b[1;1H");
    let out = after_scroll_in(&mut vt, b"\x1b[1;24H", None);
    assert!(
        out.contains("\x1b[1;2H\x1b_Ga=p,") && out.contains(",x=1,y=0,w=3,h=1,c=3,r=1\x1b\\"),
        "{:?}",
        graphics(&out)
    );
}

/// The same down the rows, where the next pixel on a cell edge is two rows
/// further: it starts one row in, not two.
#[test]
fn a_mid_row_crop_loses_no_more_than_a_row_for_a_client_of_unknown_cell_size() {
    // 12x16 px fitted to 19 columns: 14.25 declared px a pixel, a pixel on a
    // row edge every four. One row cut off: pixel 2 begins half a row in;
    // pixel 4 is the next on an edge, two rows in.
    let mut vt = VirtualTerminal::new(12, 20);
    vt.process(b"\x1b[3;1H");
    vt.process(&transmit_then_put(5, 12, 16, "a=p,i=5,c=19,C=1"));
    vt.process(b"\x1b[1;1H");
    let out = after_scroll_in(&mut vt, b"\x1b[9;1H", None);
    assert!(
        out.contains("\x1b[2;1H\x1b_Ga=p,") && out.contains(",y=2,w=12,") && !out.contains(",Y="),
        "{:?}",
        graphics(&out)
    );
}

/// Two anonymous pictures at one cell: deleting the first leaves the second
/// where it was on the host, not sent again.
#[test]
fn deleting_one_of_two_stacked_pictures_does_not_re_send_the_other() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(b"\x1b[3;3H");
    vt.process(&transmit_then_put(72, 9, 19, "a=p,i=72,C=1"));
    vt.process(&transmit_then_put(73, 9, 19, "a=p,i=73,C=1"));
    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let sent = ids(&graphics(&drain(&mut c)), "a=T");
    assert_eq!(sent.len(), 2, "{sent:?}");

    vt.process(b"\x1b_Ga=d,d=I,i=72,q=2\x1b\\");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let cmds = graphics(&drain(&mut c));
    assert_eq!(ids(&cmds, "a=T"), Vec::<String>::new(), "re-sent: {cmds:?}");
    assert_eq!(ids(&cmds, "a=d"), vec![sent[0].clone()], "{cmds:?}");

    // The terminal may have skipped the update that retired the first ID.
    c.redraw_after_drop();
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let recovered = graphics(&drain(&mut c));
    assert!(
        ids(&recovered, "a=d").contains(&sent[0]),
        "the dropped frame's deleted picture was left on screen: {recovered:?}"
    );
    assert_eq!(ids(&recovered, "a=T").len(), 1, "{recovered:?}");
}

/// A picture with an image id but no placement id, moved by its
/// application, is put again under its host id rather than sent again.
#[test]
fn a_moved_picture_without_a_placement_id_is_put_not_re_sent() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(b"\x1b[3;3H");
    vt.process(&transmit_then_put(80, 9, 19, "a=p,i=80,C=1"));
    let mut c = make_compositor(20, 10);
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let id = &ids(&graphics(&drain(&mut c)), "a=T")[0];

    vt.process(b"\x1b_Ga=d,d=i,i=80,q=2\x1b\\\x1b[5;10H\x1b_Ga=p,i=80,C=1,q=2\x1b\\");
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let out = drain(&mut c);
    let put = format!("\x1b[5;10H\x1b_Ga=p,i={id},p=1,");
    assert!(
        out.contains(&put),
        "expected {put:?} in {:?}",
        graphics(&out)
    );
    assert_eq!(graphics(&out).len(), 1, "{:?}", graphics(&out));
}

/// The `z=` each host id was last given in `cmds`, oldest first.
fn last_z(cmds: &[String], z: &mut HashMap<String, i64>) {
    for k in cmds {
        let field = |name: &str| k.split(',').find_map(|f| f.strip_prefix(name));
        if let (Some(id), Some(at)) = (field("i="), field("z=")) {
            z.insert(id.to_string(), at.parse().expect("z"));
        }
    }
}

/// Two pictures over one cell stack on the host as the raster paints them,
/// the later one on top, whichever host id is older: a picture put again
/// goes on top though the host already holds it.
#[test]
fn stacked_pictures_keep_the_rasters_order_on_the_host() {
    let p = pane(1);
    let layout = LayoutNode::leaf(p);
    let mut vt = VirtualTerminal::new(10, 20);
    vt.process(b"\x1b[3;3H");
    vt.process(&transmit_then_put(72, 9, 19, "a=p,i=72,C=1"));
    vt.process(&transmit_then_put(73, 9, 19, "a=p,i=73,C=1"));
    let mut c = make_compositor(20, 10);
    let mut z = HashMap::new();
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let first = graphics(&drain(&mut c));
    let sent = ids(&first, "a=T");
    assert_eq!(sent.len(), 2, "{first:?}");
    last_z(&first, &mut z);
    assert!(
        z[&sent[0]] < z[&sent[1]],
        "the first drawn on top: {first:?}"
    );

    // The first is put again: the raster paints it last, on top.
    vt.process(b"\x1b_Ga=d,d=i,i=72,q=2\x1b\\\x1b[3;3H\x1b_Ga=p,i=72,C=1,q=2\x1b\\");
    assert_eq!(
        vt.grid().placements().last().map(|q| q.image_id),
        Some(72),
        "setup: the re-put is not last"
    );
    c.render_multi_pane(frame(&layout, &HashMap::from([(p, &vt)]), p))
        .unwrap();
    let second = graphics(&drain(&mut c));
    assert_eq!(
        ids(&second, "a=T"),
        Vec::<String>::new(),
        "re-sent: {second:?}"
    );
    last_z(&second, &mut z);
    assert!(
        z[&sent[0]] > z[&sent[1]],
        "the re-put picture is under the other on the host: {first:?} then {second:?}"
    );
    for at in z.values() {
        assert!(
            (-(1 << 30)..=-1).contains(at),
            "z={at} leaves the band under text"
        );
    }
}
