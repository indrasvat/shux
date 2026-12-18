use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=assets");
    for entry in std::fs::read_dir("assets")? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|ext| ext == "ttf" || ext == "otf")
        {
            validate(&path)?;
        }
    }
    Ok(())
}

fn validate(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let font = fontdue::Font::from_bytes(std::fs::read(path)?, fontdue::FontSettings::default())
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if font.horizontal_line_metrics(14.0).is_none() {
        return Err(format!("{}: missing horizontal line metrics", path.display()).into());
    }
    Ok(())
}
