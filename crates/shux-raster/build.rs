use std::io::Write;
use std::path::{Path, PathBuf};

use fontdue::{Font, FontSettings, Metrics};

#[path = "src/fit.rs"]
mod fit;

const PRIMARY: &str = "JetBrainsMonoNerdFontMono-Regular.ttf";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=src/fit.rs");
    let assets = Path::new("assets");
    let primary = load_font(&assets.join(PRIMARY))?;
    let size = fit::SNAPSHOT_FONT_SIZE;
    let cell_w = primary.metrics('M', size).advance_width.ceil().max(1.0) as u32;
    let line = primary
        .horizontal_line_metrics(size)
        .expect("validated metrics");
    let cell_h = line.new_line_size.ceil().max(1.0) as u32;
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    // fontdue has distinct SIMD and scalar backends. On a foreign
    // architecture the runtime rasterizer supplies the target's pixels.
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH")?;
    let matching_arch = target_arch == std::env::consts::ARCH;
    println!("cargo:rustc-check-cfg=cfg(shux_embedded_glyphs)");
    if matching_arch {
        println!("cargo:rustc-cfg=shux_embedded_glyphs");
    }
    let cell = (cell_w, cell_h, line.ascent);
    if matching_arch {
        write_glyphs(&out.join("primary-glyphs.bin"), &primary, cell, true)?;
    } else {
        std::fs::write(out.join("primary-glyphs.bin"), [0u8; 16])?;
    }

    for entry in std::fs::read_dir(assets)? {
        let path = entry?.path();
        if !path
            .extension()
            .is_some_and(|ext| ext == "ttf" || ext == "otf")
            || path.file_name().is_some_and(|name| name == PRIMARY)
        {
            continue;
        }
        let font = load_font(&path)?;
        let cache = match path.file_name().and_then(|name| name.to_str()) {
            Some("NotoEmoji-Regular.ttf") => "emoji-glyphs.bin",
            Some("NotoSansSymbols2-Regular.ttf") => "symbol-glyphs.bin",
            _ => continue,
        };
        if matching_arch {
            write_glyphs(&out.join(cache), &font, cell, false)?;
        } else {
            std::fs::write(out.join(cache), [0u8; 16])?;
        }
    }
    Ok(())
}

fn load_font(path: &Path) -> Result<Font, Box<dyn std::error::Error>> {
    let font = Font::from_bytes(
        std::fs::read(path)?,
        FontSettings {
            scale: fit::SNAPSHOT_FONT_SIZE,
            ..Default::default()
        },
    )
    .map_err(|error| format!("{}: {error}", path.display()))?;
    if font
        .horizontal_line_metrics(fit::SNAPSHOT_FONT_SIZE)
        .is_none()
    {
        return Err(format!("{}: missing horizontal line metrics", path.display()).into());
    }
    Ok(font)
}

fn write_glyphs(
    path: &Path,
    font: &Font,
    (cell_w, cell_h, ascent): (u32, u32, f32),
    primary: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut chars: Vec<_> = font.chars().keys().map(|&ch| ch as u32).collect();
    if primary {
        chars.push(fit::MISSING_GLYPH);
    }
    chars.sort_unstable();
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    // Header, sorted 20-byte scalar records, then concatenated alpha masks.
    out.write_all(&cell_w.to_le_bytes())?;
    out.write_all(&cell_h.to_le_bytes())?;
    out.write_all(&ascent.to_le_bytes())?;
    out.write_all(&u32::try_from(chars.len())?.to_le_bytes())?;
    let mut pixels = Vec::new();
    for scalar in chars {
        out.write_all(&scalar.to_le_bytes())?;
        if primary {
            let (metrics, bitmap) = match char::from_u32(scalar) {
                Some(ch) => font.rasterize(ch, fit::SNAPSHOT_FONT_SIZE),
                None => font.rasterize_indexed(0, fit::SNAPSHOT_FONT_SIZE),
            };
            let record = bitmap_record(&mut pixels, metrics, &bitmap)?;
            out.write_all(&record)?;
            out.write_all(&record)?;
        } else {
            let ch = char::from_u32(scalar).expect("fontdue character");
            for span_w in [cell_w, 2 * cell_w] {
                let (metrics, bitmap) =
                    fit::fit_and_rasterize(font, ch, fit::SNAPSHOT_FONT_SIZE, span_w, cell_h);
                out.write_all(&bitmap_record(&mut pixels, metrics, &bitmap)?)?;
            }
        }
    }
    out.write_all(&pixels)?;
    out.flush()?;
    Ok(())
}

fn bitmap_record(
    pixels: &mut Vec<u8>,
    metrics: Metrics,
    bitmap: &[u8],
) -> Result<[u8; 8], std::num::TryFromIntError> {
    let offset = u32::try_from(pixels.len())?.to_le_bytes();
    pixels.extend_from_slice(bitmap);
    Ok([
        offset[0],
        offset[1],
        offset[2],
        offset[3],
        u8::try_from(metrics.width)?,
        u8::try_from(metrics.height)?,
        i8::try_from(metrics.xmin)?.to_le_bytes()[0],
        i8::try_from(metrics.ymin)?.to_le_bytes()[0],
    ])
}
