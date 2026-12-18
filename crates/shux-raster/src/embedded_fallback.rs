//! Read the standard-size fallback bitmaps written by the build script.

pub(crate) const EMOJI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/emoji-glyphs.bin"));
pub(crate) const SYMBOLS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/symbol-glyphs.bin"));

pub(crate) struct Glyph {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bitmap: &'static [u8],
}

pub(crate) fn glyph(
    data: &'static [u8],
    ch: char,
    cell_w: u32,
    cell_h: u32,
    span_w: u32,
) -> Option<Glyph> {
    fn read_u32(bytes: &[u8]) -> u32 {
        u32::from_le_bytes(bytes.try_into().expect("build-time glyph table word"))
    }

    if read_u32(&data[..4]) != cell_w || read_u32(&data[4..8]) != cell_h {
        return None;
    }
    let count = read_u32(&data[8..12]) as usize;
    let (index, pixels) = data[12..].split_at(count * 16);
    let (records, _) = index.as_chunks::<16>();
    let found = records
        .binary_search_by_key(&(ch as u32), |entry| read_u32(&entry[..4]))
        .ok()?;
    let span = match span_w {
        width if width == cell_w => &records[found][4..10],
        width if width == 2 * cell_w => &records[found][10..16],
        _ => return None,
    };
    let offset = read_u32(&span[..4]) as usize;
    let width = u32::from(span[4]);
    let height = u32::from(span[5]);
    Some(Glyph {
        width,
        height,
        bitmap: &pixels[offset..offset + (width * height) as usize],
    })
}
