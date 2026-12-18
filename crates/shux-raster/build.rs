use std::io::Write;
use std::path::{Path, PathBuf};

use fontdue::{Font, FontSettings};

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
    println!("cargo:rustc-check-cfg=cfg(shux_fallback_bitmaps)");
    if matching_arch {
        println!("cargo:rustc-cfg=shux_fallback_bitmaps");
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
            write_glyphs(&out.join(cache), &font, cell_w, cell_h)?;
        } else {
            std::fs::write(out.join(cache), [0u8; 12])?;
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
    cell_w: u32,
    cell_h: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut chars: Vec<_> = font.chars().keys().copied().collect();
    chars.sort_unstable();
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    // Header, sorted 16-byte scalar records, then concatenated alpha masks.
    out.write_all(&cell_w.to_le_bytes())?;
    out.write_all(&cell_h.to_le_bytes())?;
    out.write_all(&u32::try_from(chars.len())?.to_le_bytes())?;
    let mut pixels = Vec::new();
    for ch in chars {
        out.write_all(&(ch as u32).to_le_bytes())?;
        for span_w in [cell_w, 2 * cell_w] {
            let (metrics, bitmap) =
                fit::fit_and_rasterize(font, ch, fit::SNAPSHOT_FONT_SIZE, span_w, cell_h);
            out.write_all(&u32::try_from(pixels.len())?.to_le_bytes())?;
            out.write_all(&[u8::try_from(metrics.width)?, u8::try_from(metrics.height)?])?;
            pixels.extend(bitmap);
        }
    }
    out.write_all(&pixels)?;
    out.flush()?;
    Ok(())
}
