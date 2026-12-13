//! Prompt presets: instruction texts the user keeps to paste into a task, shared by every
//! screen (PC and phone), so they live in the settings rather than in one browser.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const MAX_PROMPT_PRESETS: usize = 100;
pub const PROMPT_PRESET_ID_MAX: usize = 64;
pub const PROMPT_PRESET_NAME_MAX: usize = 60;
pub const PROMPT_PRESET_TEXT_MAX: usize = 20_000;
/// A path no real file system goes past; only here to keep a damaged value out.
const PROMPT_PRESET_WORKSPACE_MAX: usize = 4096;

type Result<T> = std::result::Result<T, String>;

/// The presets a new install starts with. Only a settings file without the key gets them:
/// once saved, even an empty list stays as it is.
const DEFAULT_PRESETS: &str = include_str!("prompt-presets.json");

/// One preset. `workspace` is the project (path) it belongs to; `None` is every project's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPreset {
    pub id: String,
    pub name: String,
    pub text: String,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub favorite: bool,
}

pub(super) fn default_presets() -> Vec<PromptPreset> {
    // The file is checked by a test, so a bad edit cannot ship.
    serde_json::from_str(DEFAULT_PRESETS).unwrap_or_default()
}

/// The length the UI counts (JavaScript's), in UTF-16 units.
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn checked_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > PROMPT_PRESET_ID_MAX
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "指示文プリセットの ID は英数字・_・- の {PROMPT_PRESET_ID_MAX} 文字までで指定してください"
        ));
    }
    Ok(())
}

fn field<'a>(entry: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>> {
    match entry.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(format!(
            "指示文プリセットの {key} は文字列で指定してください"
        )),
    }
}

impl PromptPreset {
    /// A preset the user saves. A field the patch leaves out keeps the saved preset's value
    /// (a new one needs `name` and `text`), so a window that edits one field cannot reset
    /// the others.
    fn checked(id: &str, value: &Value, kept: Option<&PromptPreset>) -> Result<PromptPreset> {
        let entry = value.as_object().ok_or("指示文プリセットの値が不正です")?;
        let name = match field(entry, "name")? {
            Some(name) => {
                let name = name.trim();
                if name.is_empty()
                    || length(name) > PROMPT_PRESET_NAME_MAX
                    || name.chars().any(char::is_control)
                {
                    return Err(format!(
                        "指示文プリセットの名前は 1〜{PROMPT_PRESET_NAME_MAX} 文字、1 行で指定してください"
                    ));
                }
                name.to_owned()
            }
            None => kept
                .map(|kept| kept.name.clone())
                .ok_or("指示文プリセットには名前が必要です")?,
        };
        // Kept as typed: line breaks and indentation are part of an instruction.
        let text = match field(entry, "text")? {
            Some(text) => {
                if text.trim().is_empty() || length(text) > PROMPT_PRESET_TEXT_MAX {
                    return Err(format!(
                        "指示文プリセットの本文は 1〜{PROMPT_PRESET_TEXT_MAX} 文字で指定してください"
                    ));
                }
                text.to_owned()
            }
            None => kept
                .map(|kept| kept.text.clone())
                .ok_or("指示文プリセットには本文が必要です")?,
        };
        let workspace = match entry.get("workspace") {
            None => kept.and_then(|kept| kept.workspace.clone()),
            Some(Value::Null) => None,
            Some(Value::String(path)) => {
                if path.trim().is_empty()
                    || length(path) > PROMPT_PRESET_WORKSPACE_MAX
                    || path.chars().any(char::is_control)
                {
                    return Err("指示文プリセットのワークスペースが不正です".into());
                }
                Some(path.clone())
            }
            Some(_) => {
                return Err(
                    "指示文プリセットの workspace は文字列か null で指定してください".into(),
                );
            }
        };
        let favorite = match entry.get("favorite") {
            None => kept.is_some_and(|kept| kept.favorite),
            Some(Value::Bool(favorite)) => *favorite,
            Some(_) => {
                return Err("指示文プリセットの favorite は boolean で指定してください".into());
            }
        };
        Ok(PromptPreset {
            id: id.to_owned(),
            name,
            text,
            workspace,
            favorite,
        })
    }
}

/// Merged by id (`null` removes), so that one window's edit cannot drop another's preset.
/// A preset saved again keeps its place. Nothing is applied if any entry is wrong.
pub(super) fn merge(presets: &mut Vec<PromptPreset>, patch: &Map<String, Value>) -> Result<()> {
    let mut next = presets.clone();
    for id in patch.keys() {
        checked_id(id)?;
    }
    // Removals first, so a patch that swaps entries does not trip the limit.
    for (id, value) in patch {
        if value.is_null() {
            next.retain(|kept| kept.id != *id);
        }
    }
    for (id, value) in patch {
        if value.is_null() {
            continue;
        }
        let at = next.iter().position(|kept| kept.id == *id);
        let preset = PromptPreset::checked(id, value, at.map(|at| &next[at]))?;
        match at {
            Some(at) => next[at] = preset,
            None if next.len() < MAX_PROMPT_PRESETS => next.push(preset),
            None => {
                return Err(format!(
                    "指示文プリセットは {MAX_PROMPT_PRESETS} 個までです"
                ));
            }
        }
    }
    *presets = next;
    Ok(())
}
