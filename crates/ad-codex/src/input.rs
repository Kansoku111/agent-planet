//! What a message becomes in Codex: the text, the skills it names with `$` and the images.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::server::AppServer;

/// An uploaded image, already checked by the caller to be one of the app's attachments.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
    /// The attachment's file name.
    pub file: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub name: String,
}

/// A skill Codex offers (`SkillOption` in web/src/types.ts).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: String,
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-')
}

/// The `$name`s of a message: at the start or after a space or `(`, as the old app (and
/// Codex's own composer) read them. A name may hold dots between its parts.
pub fn skill_names(text: &str) -> HashSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut names = HashSet::new();
    for (at, &c) in chars.iter().enumerate() {
        let opens = at == 0 || chars[at - 1].is_whitespace() || chars[at - 1] == '(';
        if c != '$' || !opens {
            continue;
        }
        let mut name = String::new();
        let mut next = at + 1;
        while let Some(&c) = chars.get(next) {
            let joins =
                c == '.' && !name.is_empty() && chars.get(next + 1).copied().is_some_and(name_char);
            if !name_char(c) && !joins {
                break;
            }
            name.push(c);
            next += 1;
        }
        if !name.is_empty() {
            names.insert(name);
        }
    }
    names
}

/// Paths are compared as Windows and the old app did: without a trailing separator.
fn same_folder(a: &str, b: &str) -> bool {
    let normal = |path: &str| {
        let path = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
        let text = path
            .to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .to_string();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    normal(a) == normal(b)
}

/// The enabled skills Codex offers in `workspace` (`skills/list`). The server must be leased.
pub async fn list_skills(server: &AppServer, workspace: &str) -> anyhow::Result<Vec<Skill>> {
    let reply = server
        .request("skills/list", json!({ "cwds": [workspace] }))
        .await?;
    let data = reply["data"].as_array().context("no skill list")?;
    let entry = data
        .iter()
        .find(|entry| {
            entry["cwd"]
                .as_str()
                .is_some_and(|cwd| same_folder(cwd, workspace))
        })
        .or_else(|| data.first());
    let text = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let mut skills: Vec<Skill> = entry
        .and_then(|entry| entry["skills"].as_array())
        .into_iter()
        .flatten()
        .filter(|skill| skill["enabled"] != false)
        .filter_map(|skill| {
            Some(Skill {
                name: text(&skill["name"])?,
                description: text(&skill["interface"]["shortDescription"])
                    .or_else(|| text(&skill["shortDescription"]))
                    .or_else(|| text(&skill["description"]))
                    .unwrap_or_default(),
                path: text(&skill["path"])?,
            })
        })
        .collect();
    skills.sort_by_cached_key(|skill| (skill.name.to_lowercase(), skill.name.clone()));
    Ok(skills)
}

fn text_item(text: &str) -> Value {
    json!({ "type": "text", "text": text, "text_elements": [] })
}

/// The `input` of `turn/start` and `turn/steer`. The server must be leased. A `$name` also
/// goes as a skill item, as Codex's own composer sends it, so that the skill is loaded even
/// where a mention alone is not resolved; a failed lookup leaves the message as plain text.
pub async fn build(
    server: &AppServer,
    text: &str,
    images: &[Image],
    attachments: &Path,
    workspace: &str,
) -> Vec<Value> {
    let mut input = Vec::new();
    if !text.is_empty() {
        input.push(text_item(text));
        let names = skill_names(text);
        if !names.is_empty() {
            match list_skills(server, workspace).await {
                Ok(skills) => input.extend(
                    skills
                        .into_iter()
                        .filter(|skill| names.contains(&skill.name))
                        .map(|skill| json!({ "type": "skill", "name": skill.name, "path": skill.path })),
                ),
                Err(error) => tracing::warn!("cannot read the Codex skills: {error}"),
            }
        }
    }
    input.extend(images.iter().map(|image| {
        json!({ "type": "localImage", "path": attachments.join(&image.file).to_string_lossy() })
    }));
    input
}

/// A text item that is not the user's message.
pub fn context_item(text: &str) -> Value {
    text_item(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dollar_names_are_read_like_the_old_app() {
        let found = |text: &str| {
            let mut names: Vec<String> = skill_names(text).into_iter().collect();
            names.sort();
            names
        };
        assert_eq!(found("$a ($b) c$d \u{3000}$e:f-g_1"), ["a", "b", "e:f-g_1"]);
        assert_eq!(
            found("use $plugin:skill.v2. Then $x."),
            ["plugin:skill.v2", "x"]
        );
        assert_eq!(found("$ $. $$y cost: 5$"), Vec::<String>::new());
        assert_eq!(found("$名前"), Vec::<String>::new());
    }
}
