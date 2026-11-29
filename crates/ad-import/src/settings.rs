//! Putting the old settings into this app's. What the user already set up here stays: a
//! value is taken only where this app still has its default, and lists gain only what they
//! lack. The old settings themselves are read by ad-config (`legacy::read_settings`).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use ad_config::Settings;
use ad_config::settings::{CustomInstructionItem, INSTRUCTIONS_MAX, SKILL_BUTTONS_MAX};
use serde_json::{Map, Value};

use crate::paths::{PathMap, Place};

/// The old app kept this many recent folders.
const WORKSPACES_MAX: usize = 30;

/// Keys that are put together item by item, or on purpose not taken.
const MERGED: [&str; 10] = [
    "workspaces",
    "hiddenProjects",
    "lastWorkspace",
    "projectNames",
    "projectColors",
    "customInstructionItems",
    "modelVisibility",
    "skillButtons",
    "taskPresets",
    "remoteAccess",
];

/// How the UI calls a setting, for the list of those left as they are.
fn label(key: &str) -> &str {
    match key {
        "theme" => "テーマ",
        "usageCurrency" | "usdJpyRate" => "使用量の通貨",
        "defaultModel" => "既定のモデル",
        "defaultEffort" => "既定の推論レベル",
        "defaultPermissionMode" => "既定の権限",
        "codexDefaults" => "GP の既定",
        "usageFallbackRoutes" => "利用上限の切り替え先",
        "notifications" => "デスクトップ通知",
        "anthropicWorkspaceId" => "Claude のワークスペース",
        "browserTool" | "browserBackend" | "browserHeadless" => "ブラウザ操作",
        "desktopTool" => "デスクトップ操作",
        "imageTool" => "画像生成",
        "historyTool" => "会話履歴の検索",
        "claudeCodeMode" => "Claude Code のモード",
        "contextLimits" => "コンテキストサイズ",
        "subagentsEnabled" | "subagentRoutes" => "サブエージェント",
        "modelAutoUpdate" => "モデルの自動更新",
        "localLlm" => "ローカル LLM",
        "commandCodeZdr" => "Command Code の ZDR",
        "agentTeams"
        | "tmParentHarness"
        | "tmChildHarness"
        | "tmParentHarnessEnabled"
        | "tmChildHarnessEnabled" => "エージェントチーム",
        other => other,
    }
}

/// Moves the saved folders into this app's "My PC" and drops those inside the old data.
/// Returns what was dropped, for the user.
pub(crate) fn move_paths(settings: &mut Settings, paths: &PathMap) -> Vec<String> {
    let mut dropped = Vec::new();
    let new_my_pc = paths.new_my_pc().to_string_lossy().into_owned();
    // `None` for a folder this app must not work in.
    let mut moved = |path: &str| match paths.place(path) {
        Place::MyPc(new) => Some(new),
        Place::InsideOldData => {
            if !dropped.iter().any(|known| known == path) {
                dropped.push(path.to_owned());
            }
            None
        }
        Place::Elsewhere => Some(path.to_owned()),
    };
    for list in [&mut settings.workspaces, &mut settings.hidden_projects] {
        let mut seen = HashSet::new();
        *list = list
            .iter()
            .filter_map(|path| moved(path))
            .filter(|path| *path != new_my_pc && seen.insert(path.clone()))
            .collect();
    }
    settings.last_workspace = settings.last_workspace.take().and_then(|path| moved(&path));
    fn rekey<T>(map: &mut BTreeMap<String, T>, moved: &mut dyn FnMut(&str) -> Option<String>) {
        for (path, value) in std::mem::take(map) {
            if let Some(path) = moved(&path) {
                map.entry(path).or_insert(value);
            }
        }
    }
    rekey(&mut settings.project_names, &mut moved);
    rekey(&mut settings.project_colors, &mut moved);
    dropped
}

pub(crate) struct Merged {
    pub settings: Settings,
    /// Settings changed here already, which the old values did not replace.
    pub kept: Vec<String>,
    pub notes: Vec<String>,
}

fn object(settings: &Settings) -> Map<String, Value> {
    match serde_json::to_value(settings) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// `imported` over `current`; `defaults` are those of a new installation of this app.
pub(crate) fn merge(
    current: &Settings,
    imported: &Settings,
    defaults: &Settings,
) -> Result<Merged, serde_json::Error> {
    let (mut kept, mut notes) = (Vec::new(), Vec::new());
    let (old, base) = (object(imported), object(defaults));
    let mut merged = object(current);
    for (key, value) in &old {
        if MERGED.contains(&key.as_str()) || base.get(key) == Some(value) {
            continue;
        }
        let here = merged.get(key);
        if here.is_none() || here == base.get(key) {
            merged.insert(key.clone(), value.clone());
        } else if here != Some(value) {
            let name = label(key).to_owned();
            if !kept.contains(&name) {
                kept.push(name);
            }
        }
    }
    let mut out: Settings = serde_json::from_value(Value::Object(merged))?;

    let hidden: HashSet<&String> = current.hidden_projects.iter().collect();
    for path in &imported.workspaces {
        if !out.workspaces.contains(path) && !hidden.contains(path) {
            out.workspaces.push(path.clone());
        }
    }
    out.workspaces.truncate(WORKSPACES_MAX);
    for path in &imported.hidden_projects {
        if !out.hidden_projects.contains(path) && !current.workspaces.contains(path) {
            out.hidden_projects.push(path.clone());
        }
    }
    if out.last_workspace.is_none() {
        out.last_workspace.clone_from(&imported.last_workspace);
    }
    for (path, name) in &imported.project_names {
        out.project_names
            .entry(path.clone())
            .or_insert_with(|| name.clone());
    }
    for (path, color) in &imported.project_colors {
        // A new installation gives "My PC" a tint: the old one's choice replaces it.
        let untouched = current.project_colors.get(path) == defaults.project_colors.get(path);
        if untouched {
            out.project_colors.insert(path.clone(), *color);
        }
    }
    for (model, shown) in &imported.model_visibility {
        out.model_visibility.entry(model.clone()).or_insert(*shown);
    }
    for skill in &imported.skill_buttons {
        if out.skill_buttons.len() < SKILL_BUTTONS_MAX && !out.skill_buttons.contains(skill) {
            out.skill_buttons.push(skill.clone());
        }
    }
    for (role, choice) in &imported.task_presets {
        let untouched = current.task_presets.get(role).is_none_or(|here| {
            Some(here) == defaults.task_presets.get(role) || *here == Default::default()
        });
        if untouched {
            out.task_presets.insert(role.clone(), choice.clone());
        }
    }
    merge_instructions(
        &mut out.custom_instruction_items,
        &imported.custom_instruction_items,
        &mut notes,
    );
    // Turning phone access on opens a port: the user does that here, not an import.
    if imported.remote_access && !out.remote_access {
        notes.push(
            "スマホから使う設定は自動ではオンにしません。使う場合は設定の「スマホ」でオンにして接続し直してください。".into(),
        );
    }
    Ok(Merged {
        settings: out,
        kept,
        notes,
    })
}

fn length(items: &[CustomInstructionItem]) -> usize {
    items
        .iter()
        .map(|item| item.body.encode_utf16().count())
        .sum()
}

/// Adds the old standing instructions that are not here, within the app's limit.
fn merge_instructions(
    here: &mut Vec<CustomInstructionItem>,
    old: &[CustomInstructionItem],
    notes: &mut Vec<String>,
) {
    for item in old {
        if here
            .iter()
            .any(|known| known.title == item.title && known.body == item.body)
        {
            continue;
        }
        if length(here) + item.body.encode_utf16().count() > INSTRUCTIONS_MAX {
            notes.push(format!(
                "パーソナライズの「{}」は、本文の合計が上限（{INSTRUCTIONS_MAX} 字）を超えるため取り込みませんでした。",
                item.title
            ));
            continue;
        }
        let mut item = item.clone();
        if here.iter().any(|known| known.id == item.id) {
            item.id = uuid::Uuid::new_v4().simple().to_string();
        }
        here.push(item);
    }
}

/// Names and tints of the projects of newly imported tasks, when the settings were merged by
/// an earlier import. Only what this app does not have yet.
pub(crate) fn add_project_looks(settings: &mut Settings, old: &Settings, projects: &[String]) {
    for path in projects {
        if Path::new(path).as_os_str().is_empty() {
            continue;
        }
        if let Some(name) = old.project_names.get(path) {
            settings
                .project_names
                .entry(path.clone())
                .or_insert_with(|| name.clone());
        }
        if let Some(color) = old.project_colors.get(path) {
            settings
                .project_colors
                .entry(path.clone())
                .or_insert(*color);
        }
    }
}

#[cfg(test)]
mod tests {
    use ad_config::settings::{InstructionTargets, Theme};
    use serde_json::json;

    use super::*;

    fn item(id: &str, title: &str, body: &str) -> CustomInstructionItem {
        CustomInstructionItem {
            id: id.into(),
            title: title.into(),
            body: body.into(),
            enabled: true,
            targets: InstructionTargets {
                dsh: true,
                claude: false,
            },
        }
    }

    #[test]
    fn what_was_changed_here_stays_and_lists_only_grow() {
        let defaults = Settings::for_new_install(Path::new("/new/my-pc"));
        let mut current = defaults.clone();
        current.theme = Theme::Light;
        current.workspaces = vec!["/b".into(), "/mine".into()];
        current.hidden_projects = vec!["/hidden-here".into()];
        current.custom_instruction_items = vec![item("legacy", "新版", "new text")];
        let mut old = defaults.clone();
        old.theme = Theme::System;
        old.default_model = Some(r#"["anthropic","claude-opus-4-5"]"#.into());
        old.workspaces = vec!["/a".into(), "/b".into(), "/hidden-here".into()];
        old.hidden_projects = vec!["/mine".into()];
        old.project_colors = BTreeMap::from([("/new/my-pc".into(), 3), ("/a".into(), 5)]);
        old.custom_instruction_items = vec![item("legacy", "旧", "old text")];
        old.remote_access = true;
        old.other.insert("fastModePeriods".into(), json!({}));

        let merged = merge(&current, &old, &defaults).unwrap();
        let settings = merged.settings;
        assert_eq!(settings.theme, Theme::Light);
        assert_eq!(merged.kept, ["テーマ"]);
        assert_eq!(settings.default_model, old.default_model);
        assert_eq!(settings.workspaces, ["/b", "/mine", "/a"]);
        assert_eq!(settings.hidden_projects, ["/hidden-here"]);
        assert_eq!(settings.project_colors["/new/my-pc"], 3);
        assert_eq!(settings.project_colors["/a"], 5);
        assert_eq!(settings.custom_instruction_items.len(), 2);
        assert_ne!(settings.custom_instruction_items[1].id, "legacy");
        assert!(!settings.remote_access);
        assert_eq!(merged.notes.len(), 1);
        assert_eq!(settings.other["fastModePeriods"], json!({}));
        // Once more over the result changes nothing.
        let again = merge(&settings, &old, &defaults).unwrap();
        assert_eq!(again.settings, settings);
    }

    #[test]
    fn instructions_past_the_limit_are_named() {
        let mut here = vec![item("a", "A", &"x".repeat(INSTRUCTIONS_MAX - 1))];
        let mut notes = Vec::new();
        merge_instructions(&mut here, &[item("b", "B", "yy")], &mut notes);
        assert_eq!(here.len(), 1);
        assert!(notes[0].contains("「B」"));
    }
}
