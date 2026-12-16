//! The skills CLI the installer runs skips a SKILL.md whose frontmatter a
//! strict YAML parser rejects, so every skill the repo ships must load in one.

use std::path::{Path, PathBuf};

use yaml_rust2::YamlLoader;

/// Every SKILL.md under `dir`, at any depth, as the skills CLI finds them.
fn skill_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for e in entries {
        let path = e.expect("directory entry").path();
        if path.is_dir() {
            skill_files(&path, out);
        } else if path.file_name().is_some_and(|n| n == "SKILL.md") {
            out.push(path);
        }
    }
}

/// `text`'s frontmatter `name`, or why a strict parser cannot give one with
/// a description.
fn frontmatter_name(text: &str) -> Result<String, String> {
    let text = text.replace("\r\n", "\n");
    let (front, _) = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .ok_or("no `---` frontmatter")?;
    let docs = YamlLoader::load_from_str(front).map_err(|e| e.to_string())?;
    let doc = docs.first().ok_or("empty frontmatter")?;
    let field = |key: &str| {
        doc[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(format!("`{key}` is not a non-empty string"))
    };
    field("description")?;
    field("name")
}

#[test]
fn every_skill_frontmatter_loads_as_strict_yaml() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for dir in ["skills", ".claude/skills"] {
        skill_files(&root.join(dir), &mut files);
    }
    let mut bad = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).expect("read SKILL.md");
        match frontmatter_name(&text) {
            Err(why) => bad.push(format!("{}: {why}", f.display())),
            // The installer asks the skills CLI for it by this name.
            Ok(name) if f.ends_with("skills/shux/SKILL.md") && name != "shux" => {
                bad.push(format!("{}: named `{name}`, not `shux`", f.display()));
            }
            Ok(_) => {}
        }
    }
    assert!(
        files.iter().any(|f| f.ends_with("skills/shux/SKILL.md")),
        "the shux skill was not found: {files:?}"
    );
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
