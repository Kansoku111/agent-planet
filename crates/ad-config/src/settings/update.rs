//! A `settings.update` patch from the UI (the old app's `planSettingsUpdate`).
//! Only the fields in the patch are checked, so older saved values stay usable.

use std::collections::HashSet;

use ad_core::PermissionMode;
use ad_provider_chat::local::{LocalModel, is_model_id, normalize_base_url};
use serde_json::{Map, Value};

use super::team::is_claude_model;
use super::{
    CUSTOM_MODEL_CALLS_MAX, CUSTOM_MODEL_CHECK_MAX, CUSTOM_MODEL_NAME_MAX,
    CUSTOM_MODEL_REVISIONS_MAX, CUSTOM_MODELS_MAX, CustomInstructionItem, CustomModel,
    INSTRUCTION_MODEL_MAX, INSTRUCTION_MODELS_MAX, InstructionTargets,
    LOCAL_LLM_MAX_CONTEXT_WINDOW, LOCAL_LLM_MAX_INSTRUCTION_BYTES, LOCAL_LLM_MAX_MAX_OUTPUT,
    LOCAL_LLM_MIN_CONTEXT_WINDOW, LOCAL_LLM_MIN_MAX_OUTPUT, LocalLlmSettings, LocalLlmThinking,
    MAX_TEAM_PRESETS, MAX_TEAM_TAGS, Settings, SideChatChoice, SubagentRoute, SubagentRoutes,
    TeamPreset, TeamTag, Theme, ToolMode, UsageCurrency, same_tag,
};
use crate::model_value::{current_model_value, harness_of, parse_model_value};

pub const SKILL_BUTTONS_MAX: usize = 5;
pub const INSTRUCTIONS_MAX: usize = 10_000;
pub const INSTRUCTION_TITLE_MAX: usize = 100;
pub const TM_PARENT_HARNESS_MAX: usize = 4000;
pub const TM_CHILD_HARNESS_MAX: usize = 2000;
pub const CONTEXT_CHOICES: [u64; 11] = [
    4096, 8192, 16_384, 32_768, 64_000, 128_000, 200_000, 272_000, 400_000, 500_000, 1_000_000,
];
const LOCAL_MODELS_MAX: usize = 100;

type Result<T> = std::result::Result<T, String>;

/// The length the UI counts (JavaScript's), in UTF-16 units.
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn record<'a>(value: &'a Value, name: &str) -> Result<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| format!("{name} はオブジェクトで指定してください"))
}

fn boolean(value: &Value, name: &str) -> Result<bool> {
    value
        .as_bool()
        .ok_or_else(|| format!("{name} は boolean で指定してください"))
}

/// A workspace id of the Anthropic Console, or none. Empty text clears it.
pub fn anthropic_workspace_id(text: &str) -> Result<Option<String>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let rest = text.strip_prefix("wrkspc_").unwrap_or_default();
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("ワークスペース ID は wrkspc_ で始まる英数字です".into());
    }
    Ok(Some(text.to_owned()))
}

pub(super) fn apply(settings: &mut Settings, patch: &Value) -> Result<()> {
    let patch = record(patch, "patch")?;
    let current = settings.clone();
    let next = settings;

    if let Some(value) = patch.get("providerVisibility") {
        for (provider, visible) in record(value, "providerVisibility")? {
            if provider == "command-code-claude"
                || !crate::catalog::PROVIDER_LABELS
                    .iter()
                    .any(|(id, _)| id == provider)
            {
                return Err("表示設定のプロバイダーが不正です".into());
            }
            next.provider_visibility.insert(
                provider.clone(),
                boolean(visible, "providerVisibility の値")?,
            );
        }
    }
    if let Some(value) = patch.get("modelVisibility") {
        // Merged per model, so quick toggles cannot undo each other.
        for (model, visible) in record(value, "modelVisibility")? {
            if model.trim().is_empty() {
                return Err("モデルの値は空にできません".into());
            }
            let visible = boolean(visible, "modelVisibility の値")?;
            next.model_visibility
                .insert(current_model_value(model), visible);
        }
    }
    skills(next, patch)?;
    if let Some(value) = patch.get("contextLimits") {
        let value = record(value, "contextLimits")?;
        let size = |choice: &Value| -> Result<Option<u64>> {
            if choice.is_null() {
                return Ok(None);
            }
            choice
                .as_u64()
                .filter(|n| CONTEXT_CHOICES.contains(n))
                .map(Some)
                .ok_or_else(|| "選べないコンテキストサイズです".into())
        };
        if let Some(models) = value.get("models") {
            for (key, choice) in record(models, "contextLimits.models")? {
                let (provider, id) = rpi_model(key).ok_or("Rpi のモデルを指定してください")?;
                let model = crate::model_value::model_value(&provider, &id);
                next.context_limits.models.insert(model, size(choice)?);
            }
        }
        for (provider, limit) in [
            ("openai-codex", &mut next.context_limits.openai_codex),
            ("anthropic", &mut next.context_limits.anthropic),
        ] {
            let Some(choice) = value.get(provider) else {
                continue;
            };
            *limit = size(choice)?;
        }
    }
    if let Some(value) = patch.get("taskPresets") {
        task_presets(next, record(value, "taskPresets")?)?;
    }
    if let Some(value) = patch.get("sideChatChoices") {
        side_chat_choices(next, record(value, "sideChatChoices")?)?;
    }
    if let Some(value) = patch.get("subagentRoutes") {
        next.subagent_routes = merge_routes(&current.subagent_routes, value)?;
    }
    if patch.contains_key("customInstructions") || patch.contains_key("customInstructionsEnabled") {
        return Err("カスタム指示の設定形式が変わりました。画面を開き直してください。".into());
    }
    if let Some(value) = patch.get("customInstructionItems") {
        let latest =
            serde_json::to_value(&current.custom_instruction_items).map_err(|e| e.to_string())?;
        if patch.get("customInstructionItemsBase") != Some(&latest) {
            return Err(
                "カスタム指示が別の画面で更新されました。最新の内容を確認してください。".into(),
            );
        }
        next.custom_instruction_items = instructions(value)?;
    }
    if let Some(value) = patch.get("localLlm") {
        if let Some(id) = value
            .get("connectionId")
            .and_then(Value::as_str)
            .filter(|id| *id != "main")
        {
            let profile = next
                .local_connections
                .get_mut(id)
                .ok_or("接続先が見つかりません")?;
            if value.get("baseURL").is_some() || value.get("models").is_some() {
                return Err("接続先の変更はローカル LLM 設定で行ってください".into());
            }
            *profile = merge_local_llm(profile, value)?;
        } else {
            next.local_llm = merge_local_llm(&current.local_llm, value)?;
        }
    }
    if let Some(value) = patch.get("customModels") {
        // A stale editor must not drop a model another window added.
        let latest = serde_json::to_value(&current.custom_models).map_err(|e| e.to_string())?;
        if patch.get("customModelsBase") != Some(&latest) {
            return Err(
                "カスタムモデルが別の画面で更新されました。最新の内容を確認してください。".into(),
            );
        }
        next.custom_models = custom_models(value)?;
    }
    if let Some(value) = patch.get("agentTeams") {
        next.agent_teams = current.agent_teams.merged(value)?;
    }
    if let Some(value) = patch.get("teamPresets") {
        team_presets(next, record(value, "teamPresets")?)?;
    }
    if let Some(value) = patch.get("promptPresets") {
        super::prompt::merge(&mut next.prompt_presets, record(value, "promptPresets")?)?;
    }
    if let Some(value) = patch.get("teamTags") {
        team_tags(next, record(value, "teamTags")?)?;
    }
    for (key, enabled_key, side, max, text, enabled) in [
        (
            "tmParentHarness",
            "tmParentHarnessEnabled",
            "親",
            TM_PARENT_HARNESS_MAX,
            &mut next.tm_parent_harness,
            &mut next.tm_parent_harness_enabled,
        ),
        (
            "tmChildHarness",
            "tmChildHarnessEnabled",
            "子",
            TM_CHILD_HARNESS_MAX,
            &mut next.tm_child_harness,
            &mut next.tm_child_harness_enabled,
        ),
    ] {
        if let Some(value) = patch.get(key) {
            let value = value
                .as_str()
                .ok_or_else(|| format!("TMの{side}ハーネスは文字列で指定してください"))?;
            if length(value) > max {
                return Err(format!(
                    "TMの{side}ハーネスは {} 文字までです",
                    thousands(max)
                ));
            }
            *text = value.to_owned();
        }
        if let Some(value) = patch.get(enabled_key) {
            *enabled = boolean(value, enabled_key)?;
        }
    }
    for (key, field) in [
        ("notifications", &mut next.notifications),
        ("browserTool", &mut next.browser_tool),
        ("browserHeadless", &mut next.browser_headless),
        ("desktopTool", &mut next.desktop_tool),
        ("imageTool", &mut next.image_tool),
        ("historyTool", &mut next.history_tool),
        ("modelAutoUpdate", &mut next.model_auto_update),
        ("subagentsEnabled", &mut next.subagents_enabled),
        ("commandCodeZdr", &mut next.command_code_zdr),
        ("claudeCodeMode", &mut next.claude_code_mode),
    ] {
        if let Some(value) = patch.get(key) {
            *field = boolean(value, key)?;
        }
    }
    if let Some(value) = patch.get("browserKind") {
        next.browser_kind = choose::<super::BrowserKind>(value, "browserKind")?;
    }
    if let Some(value) = patch.get("theme") {
        next.theme = choose::<Theme>(value, "theme")?;
    }
    if let Some(value) = patch.get("usageCurrency") {
        next.usage_currency = choose::<UsageCurrency>(value, "usageCurrency")?;
    }
    if let Some(value) = patch.get("defaultPermissionMode") {
        next.default_permission_mode = choose::<PermissionMode>(value, "defaultPermissionMode")?;
    }
    if let Some(value) = patch.get("defaultToolMode") {
        next.default_tool_mode = choose::<ToolMode>(value, "defaultToolMode")?;
    }
    if let Some(value) = patch.get("usdJpyRate") {
        next.usd_jpy_rate = match value {
            Value::Null => None,
            _ => Some(
                value
                    .as_f64()
                    .filter(|rate| rate.is_finite() && *rate > 0.0)
                    .ok_or("1 USDあたりの円は正の数で指定してください")?,
            ),
        };
    }
    if (patch.contains_key("usageCurrency") || patch.contains_key("usdJpyRate"))
        && next.usage_currency == UsageCurrency::Jpy
        && next.usd_jpy_rate.is_none()
    {
        return Err("JPY表示には1 USDあたりの円を設定してください".into());
    }
    // Model values are opaque here; effort names come from the catalog.
    for (key, field) in [
        ("defaultModel", &mut next.default_model),
        ("lastWorkspace", &mut next.last_workspace),
    ] {
        match patch.get(key) {
            None => {}
            Some(Value::Null) => *field = None,
            Some(Value::String(text)) => {
                *field = Some(if key == "defaultModel" {
                    current_model_value(text)
                } else {
                    text.clone()
                })
            }
            Some(_) => return Err(format!("{key} は文字列または null で指定してください")),
        }
    }
    if let Some(value) = patch.get("defaultEffort") {
        next.default_effort = value
            .as_str()
            .ok_or("defaultEffort は文字列で指定してください")?
            .to_owned();
    }
    Ok(())
}

fn choose<T: serde::de::DeserializeOwned>(value: &Value, key: &str) -> Result<T> {
    serde_json::from_value(value.clone()).map_err(|_| format!("{key} の値が不正です"))
}

fn thousands(number: usize) -> String {
    if number >= 1000 {
        format!("{},{:03}", number / 1000, number % 1000)
    } else {
        number.to_string()
    }
}

fn skill_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || length(name) > 1000 {
        return Err("skill の名前が不正です".into());
    }
    Ok(())
}

fn skills(next: &mut Settings, patch: &Map<String, Value>) -> Result<()> {
    let too_many = || format!("お気に入りの skill は{SKILL_BUTTONS_MAX}個までです");
    if let Some(value) = patch.get("skillButtons") {
        let list = value
            .as_array()
            .filter(|list| list.len() <= SKILL_BUTTONS_MAX)
            .ok_or_else(too_many)?;
        let mut names = Vec::new();
        for name in list {
            let name = name.as_str().ok_or("skill の名前が不正です")?;
            skill_name(name)?;
            if names.iter().any(|kept| kept == name) {
                return Err("同じ skill が重複しています".into());
            }
            names.push(name.to_owned());
        }
        next.skill_buttons = names;
    }
    // Toggles by name, from a page older than the ordered list.
    if let Some(value) = patch.get("favoriteSkills") {
        for (name, favorite) in record(value, "favoriteSkills")? {
            skill_name(name)?;
            let favorite = boolean(favorite, "favoriteSkills の値")?;
            let position = next.skill_buttons.iter().position(|kept| kept == name);
            match (favorite, position) {
                (true, None) => next.skill_buttons.push(name.clone()),
                (false, Some(at)) => {
                    next.skill_buttons.remove(at);
                }
                _ => {}
            }
        }
        if next.skill_buttons.len() > SKILL_BUTTONS_MAX {
            return Err(too_many());
        }
    }
    Ok(())
}

/// Merged by name (`null` removes), so that one window's save cannot drop the
/// presets another saved. A name saved again keeps its place.
fn team_presets(next: &mut Settings, patch: &Map<String, Value>) -> Result<()> {
    for (name, value) in patch {
        let at = next.team_presets.iter().position(|kept| kept.name == *name);
        if value.is_null() {
            if let Some(at) = at {
                next.team_presets.remove(at);
            }
            continue;
        }
        let preset = TeamPreset::checked(name, value)?;
        match at {
            Some(at) => next.team_presets[at] = preset,
            None if next.team_presets.len() < MAX_TEAM_PRESETS => next.team_presets.push(preset),
            None => return Err(format!("プリセットは {MAX_TEAM_PRESETS} 個までです")),
        }
    }
    Ok(())
}

/// Merged by tag as the team compares them (without case; `null` removes), so that one
/// window's star cannot drop another's. A tag saved again keeps its place and takes the
/// new spelling; `from` names the tag it renames, whose place it takes.
fn team_tags(next: &mut Settings, patch: &Map<String, Value>) -> Result<()> {
    let position = |tags: &[TeamTag], tag: &str| {
        tags.iter()
            .position(|kept| same_tag(Some(&kept.tag), Some(tag)))
    };
    for (tag, value) in patch {
        let at = position(&next.team_tags, tag);
        if value.is_null() {
            if let Some(at) = at {
                next.team_tags.remove(at);
            }
            continue;
        }
        let starred = TeamTag::checked(tag, value)?;
        let renamed = match value.get("from") {
            None | Some(Value::Null) => None,
            Some(Value::String(from)) => {
                position(&next.team_tags, from).filter(|&old| Some(old) != at)
            }
            Some(_) => return Err("タグの値が不正です".into()),
        };
        match (at, renamed) {
            // Renaming onto another saved tag would drop one of them without asking.
            (Some(_), Some(_)) => return Err(format!("タグ「{tag}」はすでにあります")),
            (Some(at), None) | (None, Some(at)) => next.team_tags[at] = starred,
            (None, None) if next.team_tags.len() < MAX_TEAM_TAGS => next.team_tags.push(starred),
            (None, None) => return Err(format!("☆を付けられるタグは {MAX_TEAM_TAGS} 個までです")),
        }
    }
    Ok(())
}

fn task_presets(next: &mut Settings, patch: &Map<String, Value>) -> Result<()> {
    for role in ["delegate", "review"] {
        next.task_presets.entry(role.to_owned()).or_default();
    }
    for role in [
        "delegate",
        "review",
        "reviewRpi",
        "reviewClaude",
        "reviewAgy",
        "reviewSelected",
    ] {
        let Some(value) = patch.get(role) else {
            continue;
        };
        let value = record(value, &format!("taskPresets.{role}"))?;
        let mut choice = next.task_presets.get(role).cloned().unwrap_or_default();
        for (key, field, max) in [
            ("model", &mut choice.model, 1000),
            ("effort", &mut choice.effort, 100),
        ] {
            match value.get(key) {
                None => {}
                Some(Value::Null) => *field = None,
                Some(Value::String(text)) if length(text) <= max => {
                    *field = Some(if key == "model" {
                        current_model_value(text)
                    } else {
                        text.clone()
                    });
                }
                Some(_) => return Err("プリセットのモデル・推論設定が不正です".into()),
            }
        }
        if let Some(model) = choice.model.as_deref().filter(|m| !m.is_empty()) {
            let claude = model.starts_with("claude:");
            let agy = model.starts_with("agy:");
            if (role == "reviewRpi" && (claude || agy))
                || (role == "reviewClaude" && !claude)
                || (role == "reviewAgy" && !agy)
            {
                return Err("選択したハーネスのモデルを指定してください".into());
            }
        }
        next.task_presets.insert(role.to_owned(), choice);
    }
    Ok(())
}

/// Each kind given is replaced as a whole: a pick is a model and a level together.
fn side_chat_choices(next: &mut Settings, patch: &Map<String, Value>) -> Result<()> {
    let invalid = "サイドチャットのモデル・推論設定が不正です";
    for (kind, value) in patch {
        if !["thread", "team", "codex", "terminal", "agy"].contains(&kind.as_str()) {
            return Err(invalid.into());
        }
        let value = record(value, &format!("sideChatChoices.{kind}"))?;
        let text = |key: &str, max: usize| match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if length(text) <= max => Ok(Some(text.clone())),
            Some(_) => Err(invalid.to_owned()),
        };
        let model = text("model", 1000)?;
        let choice = SideChatChoice {
            // Only side chats on this app's own agent (`thread`, `team`) take its model values.
            model: if kind == "thread" || kind == "team" {
                model.map(|model| current_model_value(&model))
            } else {
                model
            },
            effort: text("effort", 100)?,
        };
        next.side_chat_choices.insert(kind.clone(), choice);
    }
    Ok(())
}

fn instructions(value: &Value) -> Result<Vec<CustomInstructionItem>> {
    let list = value
        .as_array()
        .ok_or("カスタム指示は配列で指定してください")?;
    let mut ids = HashSet::new();
    let mut total = 0;
    list.iter()
        .map(|item| {
            let item = record(item, "カスタム指示")?;
            let text = |key: &str| item.get(key).and_then(Value::as_str);
            let id = text("id")
                .filter(|id| {
                    (1..=64).contains(&id.len())
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                })
                .ok_or("カスタム指示のIDが不正です")?;
            if !ids.insert(id.to_owned()) {
                return Err("カスタム指示のIDが不正です".to_owned());
            }
            let title = text("title")
                .filter(|title| {
                    !title.trim().is_empty()
                        && length(title) <= INSTRUCTION_TITLE_MAX
                        && !title.contains(['\r', '\n'])
                })
                .ok_or_else(|| format!("題名は1行・{INSTRUCTION_TITLE_MAX}文字までです"))?;
            let body = text("body").ok_or("指示は文字列で指定してください")?;
            total += length(body);
            if total > INSTRUCTIONS_MAX {
                return Err(format!(
                    "本文は合計 {} 文字までです",
                    thousands(INSTRUCTIONS_MAX)
                ));
            }
            let enabled = boolean(
                item.get("enabled").unwrap_or(&Value::Null),
                "カスタム指示のオン・オフ",
            )?;
            let targets = record(item.get("targets").unwrap_or(&Value::Null), "適用先")?;
            let target =
                |key: &str, name: &str| boolean(targets.get(key).unwrap_or(&Value::Null), name);
            let targets = InstructionTargets {
                rpi: target("rpi", "Rpi・Codexの適用先")?,
                claude: target("claude", "Claude Codeの適用先")?,
                // Windows from before Antigravity send no such target.
                agy: match targets.get("agy") {
                    None => false,
                    Some(_) => target("agy", "Antigravityの適用先")?,
                },
            };
            if !targets.rpi && !targets.claude && !targets.agy {
                return Err("適用先を1つ以上選んでください".into());
            }
            Ok(CustomInstructionItem {
                id: id.to_owned(),
                title: title.trim().to_owned(),
                body: body.to_owned(),
                enabled,
                targets,
                models: instruction_models(item.get("models"))?,
            })
        })
        .collect()
}

/// The model names an instruction is kept to: trimmed, without blanks or repeats (case aside).
/// Windows from before them send none.
fn instruction_models(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let list = value
        .as_array()
        .ok_or("モデルは文字列の配列で指定してください")?;
    let mut models: Vec<String> = Vec::new();
    for entry in list {
        let name = entry
            .as_str()
            .ok_or("モデルは文字列の配列で指定してください")?
            .trim();
        if name.is_empty() {
            continue;
        }
        if length(name) > INSTRUCTION_MODEL_MAX || name.contains(['\r', '\n', ',']) {
            return Err(format!(
                "モデル名は1つ{INSTRUCTION_MODEL_MAX}文字までで、改行やカンマを含められません"
            ));
        }
        if !models.iter().any(|seen| seen.eq_ignore_ascii_case(name)) {
            models.push(name.to_owned());
        }
    }
    if models.len() > INSTRUCTION_MODELS_MAX {
        return Err(format!("モデルは{INSTRUCTION_MODELS_MAX}個までです"));
    }
    Ok(models)
}

/// The whole list. A role is a model of any harness, never a custom model: one inside another
/// would nest without end.
fn custom_models(value: &Value) -> Result<Vec<CustomModel>> {
    let list = value
        .as_array()
        .filter(|list| list.len() <= CUSTOM_MODELS_MAX)
        .ok_or_else(|| {
            format!("カスタムモデルは {CUSTOM_MODELS_MAX} 個までの配列で指定してください")
        })?;
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    list.iter()
        .map(|item| {
            let item = record(item, "カスタムモデル")?;
            let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or_default();
            let id = text("id");
            if !crate::model_value::is_custom_id(id) || !ids.insert(id.to_owned()) {
                return Err("カスタムモデルのIDが不正です".to_owned());
            }
            let name = text("name").trim();
            if name.is_empty()
                || length(name) > CUSTOM_MODEL_NAME_MAX
                || name.contains(['\r', '\n'])
            {
                return Err(format!("名前は1行・{CUSTOM_MODEL_NAME_MAX}文字までです"));
            }
            if !names.insert(name.to_owned()) {
                return Err(format!(
                    "「{name}」という名前のカスタムモデルがすでにあります"
                ));
            }
            let role = |key: &str, label: &str| {
                let value = current_model_value(text(key));
                match harness_of(&value) {
                    Some(_) => Ok(value),
                    None => Err(format!("「{name}」の{label}を選んでください")),
                }
            };
            let orchestrator = role("orchestrator", "指揮役")?;
            let worker = role("worker", "作業役")?;
            let effort = |key: &str, label: &str| {
                let level = text(key);
                if length(level) > 100 {
                    return Err(format!("{label}の推論レベルが不正です"));
                }
                Ok(level.to_owned())
            };
            let max_calls = match item.get("maxCalls") {
                None | Some(Value::Null) => super::CUSTOM_MODEL_CALLS_DEFAULT,
                Some(calls) => calls
                    .as_u64()
                    .filter(|calls| (1..=u64::from(CUSTOM_MODEL_CALLS_MAX)).contains(calls))
                    .and_then(|calls| u32::try_from(calls).ok())
                    .ok_or_else(|| format!("上限回数は 1〜{CUSTOM_MODEL_CALLS_MAX} 回です"))?,
            };
            let max_revisions = match item.get("maxRevisions") {
                None | Some(Value::Null) => super::CUSTOM_MODEL_REVISIONS_DEFAULT,
                Some(count) => count
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n <= CUSTOM_MODEL_REVISIONS_MAX)
                    .ok_or_else(|| {
                        format!("差し戻し上限は 0〜{CUSTOM_MODEL_REVISIONS_MAX} 回です")
                    })?,
            };
            let check_command = text("checkCommand").trim().to_owned();
            if length(&check_command) > CUSTOM_MODEL_CHECK_MAX {
                return Err(format!(
                    "検証コマンドは {} 文字までです",
                    thousands(CUSTOM_MODEL_CHECK_MAX)
                ));
            }
            Ok(CustomModel {
                id: id.to_owned(),
                name: name.to_owned(),
                orchestrator,
                orchestrator_effort: effort("orchestratorEffort", "指揮役")?,
                worker,
                worker_effort: effort("workerEffort", "作業役")?,
                max_calls,
                max_revisions,
                check_command,
            })
        })
        .collect()
}

fn merge_local_llm(current: &LocalLlmSettings, value: &Value) -> Result<LocalLlmSettings> {
    let value = record(value, "localLlm")?;
    let mut next = current.clone();
    if let Some(base_url) = value.get("baseURL") {
        next.base_url = match base_url {
            Value::Null => None,
            other => {
                let text = other.as_str().unwrap_or_default();
                Some(normalize_base_url(text).map_err(|error| error.to_string())?)
            }
        };
    }
    if let Some(list) = value.get("models") {
        let list = list
            .as_array()
            .filter(|list| list.len() <= LOCAL_MODELS_MAX)
            .ok_or_else(|| {
                format!("localLlm.models は {LOCAL_MODELS_MAX} 件までの配列で指定してください")
            })?;
        let mut models = Vec::new();
        for model in list {
            let id = model["id"]
                .as_str()
                .filter(|id| is_model_id(id))
                .ok_or("使えないモデル ID です")?;
            let positive = |key: &str, message: &str| match &model[key] {
                Value::Null => Ok(None),
                value => value
                    .as_u64()
                    .filter(|number| *number > 0)
                    .map(Some)
                    .ok_or_else(|| message.to_owned()),
            };
            let context_window = positive(
                "contextWindow",
                "contextWindow は正の整数で指定してください",
            )?;
            let message = "maxTokens はコンテキスト長以下の正の整数で指定してください";
            let max_tokens = positive("maxTokens", message)?;
            if max_tokens
                .zip(context_window)
                .is_some_and(|(max, context)| max > context)
            {
                return Err(message.into());
            }
            models.push(LocalModel {
                id: id.to_owned(),
                context_window,
                max_tokens,
                timings_per_token: model["timingsPerToken"] == true,
            });
        }
        next.models = models;
    }
    // No server means no models either; other preferences stay saved for the next connection.
    if next.base_url.is_none() {
        next.models.clear();
    }
    for (key, field) in [
        ("basicTools", &mut next.basic_tools),
        ("builtinMcp", &mut next.builtin_mcp),
        ("externalMcp", &mut next.external_mcp),
        ("skillCatalog", &mut next.skill_catalog),
        ("goals", &mut next.goals),
        ("subagents", &mut next.subagents),
        ("webSearch", &mut next.web_search),
        ("compactPrompt", &mut next.compact_prompt),
        ("aggressivePrune", &mut next.aggressive_prune),
        ("applyPersonalize", &mut next.apply_personalize),
        ("supportsImages", &mut next.supports_images),
    ] {
        if let Some(flag) = value.get(key) {
            *field = boolean(flag, &format!("localLlm.{key}"))?;
        }
    }
    if let Some(bytes) = value.get("instructionMaxBytes") {
        let parsed = bytes
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n <= LOCAL_LLM_MAX_INSTRUCTION_BYTES)
            .ok_or_else(|| {
                format!(
                    "指示ファイルの上限は 0〜{} バイトの整数で指定してください",
                    thousands(LOCAL_LLM_MAX_INSTRUCTION_BYTES)
                )
            })?;
        next.instruction_max_bytes = parsed;
    }
    if let Some(text) = value.get("customInstructions") {
        let text = text
            .as_str()
            .ok_or("ローカル LLM 専用の指示は文字列で指定してください")?;
        if length(text) > INSTRUCTIONS_MAX {
            return Err(format!(
                "ローカル LLM 専用の指示は {} 文字までです",
                thousands(INSTRUCTIONS_MAX)
            ));
        }
        next.custom_instructions = text.to_owned();
    }
    if let Some(text) = value.get("ptcInstructions") {
        let text = text
            .as_str()
            .ok_or("PTC のときの指示は文字列で指定してください")?;
        if length(text) > INSTRUCTIONS_MAX {
            return Err(format!(
                "PTC のときの指示は {} 文字までです",
                thousands(INSTRUCTIONS_MAX)
            ));
        }
        next.ptc_instructions = text.to_owned();
    }
    if let Some(window) = value.get("contextWindow") {
        next.context_window = match window {
            Value::Null => None,
            other => Some(
                other
                    .as_u64()
                    .filter(|n| {
                        (LOCAL_LLM_MIN_CONTEXT_WINDOW..=LOCAL_LLM_MAX_CONTEXT_WINDOW).contains(n)
                    })
                    .ok_or_else(|| {
                        format!(
                            "コンテキスト長は {}〜{} の整数で指定してください",
                            LOCAL_LLM_MIN_CONTEXT_WINDOW, LOCAL_LLM_MAX_CONTEXT_WINDOW
                        )
                    })?,
            ),
        };
    }
    if let Some(max_output) = value.get("maxOutput") {
        next.max_output = match max_output {
            Value::Null => None,
            other => Some(
                other
                    .as_u64()
                    .filter(|n| (LOCAL_LLM_MIN_MAX_OUTPUT..=LOCAL_LLM_MAX_MAX_OUTPUT).contains(n))
                    .ok_or_else(|| {
                        format!(
                            "最大出力トークン数は {}〜{} の整数で指定してください",
                            LOCAL_LLM_MIN_MAX_OUTPUT, LOCAL_LLM_MAX_MAX_OUTPUT
                        )
                    })?,
            ),
        };
    }
    if let (Some(max_output), Some(context_window)) = (next.max_output, next.context_window)
        && max_output > context_window
    {
        return Err("最大出力トークン数はコンテキスト長以下で指定してください".into());
    }
    if let Some(thinking) = value.get("thinking") {
        next.thinking = choose::<LocalLlmThinking>(thinking, "localLlm.thinking")?;
    }
    if let Some(chars) = value.get("thinkingReplayChars") {
        next.thinking_replay_chars = match chars {
            Value::Null => None,
            other => Some(
                other
                    .as_u64()
                    .filter(|n| *n <= 1_000_000)
                    .ok_or("thinkingReplayChars は 0〜1000000 の整数で指定してください")?
                    as usize,
            ),
        };
    }
    if let Some(temperature) = value.get("temperature") {
        next.temperature = match temperature {
            Value::Null => None,
            other => {
                let parsed = other
                    .as_f64()
                    .filter(|n| n.is_finite() && (0.0..=2.0).contains(n))
                    .ok_or("temperature は 0〜2 の数値で指定してください")?;
                Some(parsed as f32)
            }
        };
    }
    Ok(next)
}

// ------------------------------------------------------------ subagent routes

const ROUTE_KINDS: [&str; 3] = ["rpi", "cl", "gp"];
/// Where a kind's subagents may go: a kind of task, or Antigravity's `agy`, which runs only as a
/// subagent.
const ROUTE_TARGETS: [&str; 4] = ["rpi", "cl", "gp", "agy"];

fn rpi_model(model: &str) -> Option<(String, String)> {
    parse_model_value(model).filter(|(provider, id)| {
        crate::catalog::PROVIDER_LABELS
            .iter()
            .any(|(key, _)| *key == provider)
            && if provider == "local-llm" {
                ad_provider_chat::local::is_local_choice(id)
            } else {
                is_model_id(id)
            }
    })
}

fn route_model_ok(target: &str, model: &str) -> bool {
    match target {
        "rpi" => rpi_model(model).is_some(),
        "cl" => model.strip_prefix("claude:").is_some_and(is_claude_model),
        "gp" => model.strip_prefix("codex:").is_some_and(plain_id),
        "agy" => model.strip_prefix("agy:").is_some_and(plain_id),
        _ => false,
    }
}

/// A model ID of Codex's or Antigravity's list.
fn plain_id(id: &str) -> bool {
    id.len() <= 100
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn checked_route(target: &Value, model: &Value, effort: &Value) -> Result<SubagentRoute> {
    let target = target
        .as_str()
        .filter(|target| ROUTE_TARGETS.contains(target))
        .ok_or("サブエージェントの種類が不正です")?;
    let model = match model {
        Value::Null => None,
        Value::String(model)
            if length(model) <= 1000 && route_model_ok(target, &current_model_value(model)) =>
        {
            Some(current_model_value(model))
        }
        _ => return Err("この種類では使えないモデルです".into()),
    };
    let effort = match effort {
        Value::Null => None,
        Value::String(effort) if length(effort) <= 100 => Some(effort.clone()),
        _ => return Err("使えない推論レベルです".into()),
    };
    Ok(SubagentRoute {
        target: target.to_owned(),
        effort: effort.filter(|_| model.is_some()),
        model,
    })
}

fn route_mut<'a>(routes: &'a mut SubagentRoutes, parent: &str) -> &'a mut SubagentRoute {
    match parent {
        "rpi" => &mut routes.rpi,
        "cl" => &mut routes.cl,
        _ => &mut routes.gp,
    }
}

/// The routes after a patch of `{rpi?, cl?, gp?}`, each a partial route. A new
/// target clears the model the patch does not replace: it belongs to one kind.
fn merge_routes(current: &SubagentRoutes, patch: &Value) -> Result<SubagentRoutes> {
    let patch = patch
        .as_object()
        .ok_or("subagentRoutes はオブジェクトで指定してください")?;
    let mut next = current.clone();
    for parent in ROUTE_KINDS {
        let Some(change) = patch.get(parent) else {
            continue;
        };
        let change = change
            .as_object()
            .ok_or("サブエージェントの設定が不正です")?;
        let base = route_mut(&mut next, parent).clone();
        let moved = change
            .get("target")
            .is_some_and(|target| target.as_str() != Some(&base.target));
        let kept = |value: Option<String>| value.map_or(Value::Null, Value::String);
        let pick = |key: &str, value: Option<String>| match change.get(key) {
            Some(value) => value.clone(),
            None if moved => Value::Null,
            None => kept(value),
        };
        let target = change
            .get("target")
            .cloned()
            .unwrap_or_else(|| Value::String(base.target.clone()));
        *route_mut(&mut next, parent) = checked_route(
            &target,
            &pick("model", base.model.clone()),
            &pick("effort", base.effort.clone()),
        )?;
    }
    Ok(next)
}

/// Saved routes, or the ones a save from before routes implies. A damaged route
/// falls back to the kind's own subagents.
pub(super) fn saved_routes(saved: &Map<String, Value>) -> SubagentRoutes {
    let mut routes = SubagentRoutes::default();
    let Some(stored) = saved.get("subagentRoutes").filter(|v| !v.is_null()) else {
        return routes_from_legacy(saved);
    };
    for parent in ROUTE_KINDS {
        let route = &stored[parent];
        let model = route["model"].as_str();
        // A retired provider's route stays visible: resetting it would change
        // the billing route without the user knowing.
        if route["target"] == "rpi"
            && model
                .and_then(parse_model_value)
                .is_some_and(|(p, _)| p == "openscale")
        {
            *route_mut(&mut routes, parent) = SubagentRoute {
                target: "rpi".into(),
                model: model.map(str::to_owned),
                effort: route["effort"].as_str().map(str::to_owned),
            };
        } else if route.is_object()
            && let Ok(checked) = checked_route(&route["target"], &route["model"], &route["effort"])
        {
            *route_mut(&mut routes, parent) = checked;
        }
    }
    routes
}

/// Saves from before routes kept a model per provider. A GPT model keeps working
/// where it did. With both set, GPT wins: its route is covered by the ChatGPT
/// subscription, so no billing route changes unnoticed.
fn routes_from_legacy(saved: &Map<String, Value>) -> SubagentRoutes {
    let defaults = SubagentRoutes::default();
    let Some((provider, model)) = ["openai-codex", "anthropic"].iter().find_map(|provider| {
        let model = saved.get("subagentModels")?.get(*provider)?.as_str()?;
        (!model.is_empty()).then_some((*provider, model))
    }) else {
        return defaults;
    };
    let effort = saved
        .get("subagentEfforts")
        .and_then(|efforts| efforts.get(provider))
        .cloned()
        .unwrap_or(Value::Null);
    let value = Value::String(crate::model_value::model_value(provider, model));
    let Ok(route) = checked_route(&Value::String("rpi".into()), &value, &effort) else {
        return defaults;
    };
    let mut routes = defaults;
    // Claude Code only ever had the GPT route.
    if provider == "openai-codex" {
        routes.cl = route.clone();
    }
    routes.rpi = route;
    routes
}
