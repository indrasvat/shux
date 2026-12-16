//! The skills CLI the installer runs skips a SKILL.md whose frontmatter a
//! strict YAML parser rejects, so every skill the repo ships must load in one.

use std::path::{Path, PathBuf};

use yaml_rust2::YamlLoader;

fn skill_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in ["skills", ".claude/skills"] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
            continue;
        };
        for e in entries.flatten() {
            let f = e.path().join("SKILL.md");
            if f.is_file() {
                out.push(f);
            }
        }
    }
    out.sort();
    out
}

/// What a strict parser makes of `text`'s frontmatter, or why it cannot.
fn frontmatter_problems(text: &str) -> Vec<String> {
    let Some((front, _)) = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
    else {
        return vec!["no `---` frontmatter".into()];
    };
    let docs = match YamlLoader::load_from_str(front) {
        Ok(docs) => docs,
        Err(e) => return vec![e.to_string()],
    };
    ["name", "description"]
        .into_iter()
        .filter(|key| {
            docs.first()
                .and_then(|d| d[*key].as_str())
                .is_none_or(str::is_empty)
        })
        .map(|key| format!("`{key}` is not a non-empty string"))
        .collect()
}

#[test]
fn every_skill_frontmatter_loads_as_strict_yaml() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files = skill_files(&root);
    assert!(
        files.iter().any(|f| f.ends_with("skills/shux/SKILL.md")),
        "the shux skill was not found: {files:?}"
    );
    let bad: Vec<String> = files
        .iter()
        .flat_map(|f| {
            let text = std::fs::read_to_string(f).expect("read SKILL.md");
            frontmatter_problems(&text)
                .into_iter()
                .map(move |why| format!("{}: {why}", f.display()))
        })
        .collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
