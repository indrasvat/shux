//! Read standard-size glyph bitmaps written by the build script.

pub(crate) const PRIMARY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/primary-glyphs.bin"));
pub(crate) const EMOJI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/emoji-glyphs.bin"));
pub(crate) const SYMBOLS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/symbol-glyphs.bin"));

pub(crate) struct Glyph {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) xmin: i32,
    pub(crate) ymin: i32,
    pub(crate) bitmap: &'static [u8],
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("build-time glyph table word"))
}

pub(crate) fn primary_cell() -> (u32, u32, f32) {
    (
        read_u32(&PRIMARY[..4]),
        read_u32(&PRIMARY[4..8]),
        f32::from_bits(read_u32(&PRIMARY[8..12])),
    )
}

pub(crate) fn glyph(
    data: &'static [u8],
    scalar: u32,
    cell_w: u32,
    cell_h: u32,
    span_w: u32,
) -> Option<Glyph> {
    if read_u32(&data[..4]) != cell_w || read_u32(&data[4..8]) != cell_h {
        return None;
    }
    let count = read_u32(&data[12..16]) as usize;
    let (index, pixels) = data[16..].split_at(count * 20);
    let (records, _) = index.as_chunks::<20>();
    let found = records
        .binary_search_by_key(&scalar, |entry| read_u32(&entry[..4]))
        .ok()?;
    let span = match span_w {
        width if width == cell_w => &records[found][4..12],
        width if width == 2 * cell_w => &records[found][12..20],
        _ => return None,
    };
    let offset = read_u32(&span[..4]) as usize;
    let width = u32::from(span[4]);
    let height = u32::from(span[5]);
    Some(Glyph {
        width,
        height,
        xmin: i32::from(i8::from_le_bytes([span[6]])),
        ymin: i32::from(i8::from_le_bytes([span[7]])),
        bitmap: &pixels[offset..offset + (width * height) as usize],
    })
}
