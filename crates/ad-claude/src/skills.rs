//! The skills Claude Code itself offers as `/name`, for the CL task's picker
//! (the old server/claude-skills.js). Claude Code has no command that lists
//! them, so its folders are read the way it reads them. A personal skill wins
//! over a project one of the same name. Plugin and managed skills are not
//! listed; typing their name still works in the terminal.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use yaml_rust2::{Yaml, YamlLoader};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
}

/// The mapping in the frontmatter; empty without one. `None` when it cannot be
/// read as a mapping.
fn frontmatter(text: &str) -> Option<Yaml> {
    let empty = || Some(Yaml::Hash(Default::default()));
    let Some(rest) = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))
    else {
        return empty();
    };
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            let parsed = YamlLoader::load_from_str(&rest[..end]).ok()?;
            return match parsed.into_iter().next() {
                Some(yaml @ Yaml::Hash(_)) => Some(yaml),
                None => empty(),
                Some(_) => None,
            };
        }
        end += line.len();
    }
    empty()
}

fn read_folder(root: &Path) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut folders: Vec<String> = entries
        .flatten()
        .filter(|entry| !entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    folders.sort_by_key(|name| name.to_lowercase());
    folders
        .into_iter()
        .filter_map(|folder| {
            let text = std::fs::read_to_string(root.join(&folder).join("SKILL.md")).ok()?;
            let meta = frontmatter(&text)?;
            if meta["user-invocable"] == Yaml::Boolean(false) {
                return None;
            }
            let name = meta["name"]
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map_or(folder, str::to_string);
            Some(Skill {
                name,
                description: meta["description"].as_str().unwrap_or_default().to_string(),
            })
        })
        .collect()
}

pub fn list(claude_home: &Path, workspace: &Path) -> Vec<Skill> {
    let mut winners = BTreeMap::new();
    let roots = [
        claude_home.join("skills"),
        workspace.join(".claude").join("skills"),
    ];
    for root in roots {
        for skill in read_folder(&root) {
            winners
                .entry((skill.name.to_lowercase(), skill.name.clone()))
                .or_insert(skill);
        }
    }
    winners.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, folder: &str, text: &str) {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), text).unwrap();
    }

    #[test]
    fn personal_and_project_skills_are_listed_by_name() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let personal = home.path().join("skills");
        let local = project.path().join(".claude").join("skills");
        write(
            &personal,
            "b",
            "---\nname: beta\ndescription: personal\n---\nbody",
        );
        write(
            &local,
            "other",
            "---\r\nname: beta\r\ndescription: project\r\n---\r\n",
        );
        write(&local, "Alpha", "no frontmatter");
        write(&local, "hidden", "---\nuser-invocable: false\n---\n");
        write(&local, ".system", "---\nname: dot\n---\n");
        write(&local, "broken", "---\n: [\n---\n");
        write(&local, "list", "---\n- a\n---\n");
        write(&local, "unclosed", "---\nname: never");
        std::fs::write(local.join("file.md"), "x").unwrap();
        std::fs::create_dir(local.join("empty")).unwrap();
        let found: Vec<(String, String)> = list(home.path(), project.path())
            .into_iter()
            .map(|skill| (skill.name, skill.description))
            .collect();
        let expected = [("Alpha", ""), ("beta", "personal"), ("unclosed", "")]
            .map(|(name, description)| (name.to_string(), description.to_string()));
        assert_eq!(found, expected);
    }
}
