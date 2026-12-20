//! Settings of the agent teams (設定 → エージェントチーム): who leads, and the models
//! the leader may start children on. The rules and messages started from the old
//! app's `server/team-config.js`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const MAX_CHILDREN_LIMIT: u32 = 24;
pub const MAX_TEAM_MODELS: usize = 24;
pub const MAX_TEAM_PRESETS: usize = 20;
pub const TEAM_PRESET_NAME_MAX: usize = 40;
pub const MAX_TEAM_TAGS: usize = 30;
/// A role tag stays short: the leader's list and the panel's chips show it whole.
pub const TEAM_TAG_MAX: usize = 12;
/// The leader reads every role's instructions in its own prompt, so each stays short.
pub const TEAM_ROLE_HARNESS_MAX: usize = 500;

/// Team providers by their settings key. `gpt`, `claudeApi`, `deepseek` and the
/// others run this app's own agent; `claude` runs Claude Code, `codex` the
/// Codex CLI, `agy` Antigravity's CLI. Antigravity always runs as its own harness
/// (a child headless, a leader over ACP with the team's tools as an MCP server); its
/// terms forbid only serving another agent loop as a model.
pub const TEAM_PROVIDERS: [&str; 10] = [
    "gpt",
    "codex",
    "claude",
    "claudeApi",
    "deepseek",
    "opencodeGo",
    "commandCode",
    "commandCodeClaude",
    "local",
    "agy",
];

/// A child of a custom model (設定 → カスタムモデル): its model is the custom model's id. Only a
/// child takes it: a leader already hands work to children, and a second way to delegate would
/// split the work between two kinds of helper.
pub const CUSTOM_PROVIDER: &str = "custom";

/// Providers removed from the app. Saved choices of them are kept as they are,
/// so that their work is never moved to another provider or billing route.
pub const RETIRED_PROVIDERS: [(&str, &str); 1] = [("openscale", "OpenScale")];

/// Leaders other than GPT and Claude keep their model in `rpiLeader`.
const RPI_LEADERS: [&str; 8] = [
    "codex",
    "agy",
    "claudeApi",
    "deepseek",
    "opencodeGo",
    "commandCode",
    "commandCodeClaude",
    "local",
];

const PERSONALIZE_MODES: [&str; 3] = ["off", "leader", "all"];

/// A team provider's name in messages, the retired ones included.
pub fn provider_name(key: &str) -> &str {
    match key {
        "gpt" => "GPT",
        "codex" => "Codex",
        "claude" => "Claude",
        "claudeApi" => "Claude（API）",
        "deepseek" => "DeepSeek",
        "opencodeGo" => "OpenCode Go",
        "commandCode" => "Command Code",
        "commandCodeClaude" => "Command Code（Claude）",
        "local" => "ローカル LLM",
        "agy" => "Antigravity",
        CUSTOM_PROVIDER => "カスタムモデル",
        other => RETIRED_PROVIDERS
            .iter()
            .find(|(retired, _)| *retired == other)
            .map_or(other, |(_, name)| name),
    }
}

fn is_retired(key: &str) -> bool {
    RETIRED_PROVIDERS.iter().any(|(retired, _)| *retired == key)
}

fn retired_error(keys: &[&str]) -> String {
    let names: Vec<&str> = keys.iter().map(|key| provider_name(key)).collect();
    format!(
        "{} は廃止されました。別のプロバイダーを選んでください",
        names.join("・")
    )
}

/// A Claude Code alias (`opus`, `sonnet[1m]`) or full model name.
pub(crate) fn is_claude_model(text: &str) -> bool {
    id_like(text, 80, |c| {
        c.is_ascii_alphanumeric() || ".-[]".contains(c)
    })
}

/// A model id of this app's own providers (`gpt-6-luna`).
fn is_plain_model(text: &str) -> bool {
    id_like(text, 80, |c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn id_like(text: &str, max: usize, allowed: impl Fn(char) -> bool) -> bool {
    text.len() <= max
        && text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.chars().all(allowed)
}

fn model_ok(provider: &str, model: &str) -> bool {
    match provider {
        "claude" => is_claude_model(model),
        CUSTOM_PROVIDER => crate::model_value::is_custom_id(model),
        // A local server's ids may carry a tag or a path (qwen3:8b).
        "local" => ad_provider_chat::local::is_local_choice(model),
        "commandCode" | "commandCodeClaude" => ad_provider_chat::local::is_model_id(model),
        _ => is_plain_model(model),
    }
}

/// Reasoning levels are the catalog's (or `claude --effort`'s) words.
fn is_effort(text: &str) -> bool {
    !text.is_empty() && text.len() <= 16 && text.bytes().all(|b| b.is_ascii_lowercase())
}

/// A leader's model and reasoning level (`None`: the default).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaderChoice {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// A model and reasoning level (`None`: the default) the leader may start a child on,
/// optionally as a role the user named: the leader picks a role by its tag, and a child
/// of it is told the role's instructions after the children's harness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamModel {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

impl TeamModel {
    /// A choice without a role.
    pub fn plain(provider: &str, model: &str, effort: Option<&str>) -> TeamModel {
        TeamModel {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
            tag: None,
            harness: None,
        }
    }

    /// Whether a child of this provider, model, level and tag was started as this choice
    /// (tags compare without case, as the leader may type them either way).
    pub fn same_slot(
        &self,
        provider: &str,
        model: &str,
        effort: Option<&str>,
        tag: Option<&str>,
    ) -> bool {
        self.provider == provider
            && self.model == model
            && self.effort.as_deref() == effort
            && same_tag(self.tag.as_deref(), tag)
    }
}

/// Tags compare without case; no tag matches only no tag.
pub fn same_tag(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => false,
    }
}

/// A named set of child models and how many children may be open, which the user
/// loads into a team's settings. It is kept apart from [`TeamSettings`], which each
/// new team replaces with its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamPreset {
    pub name: String,
    pub max_children: u32,
    pub models: Vec<TeamModel>,
}

impl TeamPreset {
    /// A preset the user saves, held to the same rules as a team's own choices.
    pub(super) fn checked(name: &str, value: &Value) -> Result<TeamPreset, String> {
        if name.is_empty()
            || name != name.trim()
            || name.encode_utf16().count() > TEAM_PRESET_NAME_MAX
            || name.chars().any(char::is_control)
        {
            return Err(format!(
                "プリセット名は {TEAM_PRESET_NAME_MAX} 文字までで指定してください"
            ));
        }
        if value.get("maxChildren").is_none()
            || value["models"].as_array().is_none_or(Vec::is_empty)
        {
            return Err("プリセットには子のモデルと数が必要です".into());
        }
        let team = TeamSettings::default().merged(value)?;
        Ok(TeamPreset {
            name: name.to_owned(),
            max_children: team.max_children,
            models: team.models,
        })
    }
}

/// A role the user starred to call up again in later teams: its tag and what its children
/// are told. Kept apart from [`TeamSettings`], which each new team replaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamTag {
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

impl TeamTag {
    /// A starred role, held to the same rules as a child model's role.
    pub(super) fn checked(tag: &str, value: &Value) -> Result<TeamTag, String> {
        let name = Value::String(tag.to_owned());
        let tag = match role_text(Some(&name), TEAM_TAG_MAX, true) {
            Ok(Some(text)) if text == tag => text,
            _ => {
                return Err(format!(
                    "タグは {TEAM_TAG_MAX} 文字まで、1 行で指定してください"
                ));
            }
        };
        let entry = value.as_object().ok_or("タグの値が不正です")?;
        let harness =
            role_text(entry.get("harness"), TEAM_ROLE_HARNESS_MAX, false).map_err(|()| {
                format!("タグのハーネスは {TEAM_ROLE_HARNESS_MAX} 文字までで指定してください")
            })?;
        Ok(TeamTag { tag, harness })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamSettings {
    pub leader_provider: String,
    /// `native` or `ptc`: the tools of the team's own tasks (its children, and a leader that
    /// is a task), as the old app had it. Claude Code and Codex members keep their own.
    pub tool_mode: String,
    /// Who the standing instructions apply to: `off`, `leader` or `all`.
    pub personalize_mode: String,
    pub models: Vec<TeamModel>,
    pub leader: LeaderChoice,
    pub gpt_leader: LeaderChoice,
    pub rpi_leader: Option<TeamModel>,
    pub leader_bypass: bool,
    pub max_children: u32,
    /// Retired providers that earlier saved settings still turned on for children.
    pub retired_providers: Vec<String>,
    pub batch_reports: bool,
    pub lean_children: bool,
}

impl Default for TeamSettings {
    /// No child model is chosen, so that nothing runs, bills or signs in without a
    /// choice.
    fn default() -> Self {
        TeamSettings {
            leader_provider: "claude".into(),
            tool_mode: "native".into(),
            personalize_mode: "all".into(),
            models: Vec::new(),
            leader: LeaderChoice {
                model: Some("opus".into()),
                effort: None,
            },
            gpt_leader: LeaderChoice {
                model: None,
                effort: Some("high".into()),
            },
            rpi_leader: None,
            leader_bypass: true,
            max_children: 6,
            retired_providers: Vec::new(),
            batch_reports: true,
            lean_children: false,
        }
    }
}

fn object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// A saved optional string: absent or of another type keeps `fallback`.
fn saved_text(map: &Map<String, Value>, key: &str, fallback: &Option<String>) -> Option<String> {
    match map.get(key) {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Null) => None,
        _ => fallback.clone(),
    }
}

/// A saved role field: blank is none.
fn saved_role_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn saved_model(value: &Value) -> Option<TeamModel> {
    Some(TeamModel {
        provider: value["provider"].as_str()?.to_owned(),
        model: value["model"].as_str()?.to_owned(),
        effort: value["effort"].as_str().map(str::to_owned),
        tag: saved_role_text(&value["tag"]),
        harness: saved_role_text(&value["harness"]),
    })
}

fn saved_models(list: &Value) -> Vec<TeamModel> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(saved_model)
        .collect()
}

/// The child models of a save without `models`. Such saves chose them in one of two
/// ways, as `modelMode` said: the list `freeModels`, or a "low" and a "mid" model per
/// provider. The latter become the entries such a team could start, so that no work
/// moves to another model or billing route.
fn earlier_models(saved: &Map<String, Value>) -> Vec<TeamModel> {
    if saved.get("modelMode").and_then(Value::as_str) == Some("free") {
        return saved
            .get("freeModels")
            .map(saved_models)
            .unwrap_or_default();
    }
    let empty = Map::new();
    let mut models: Vec<TeamModel> = Vec::new();
    for provider in TEAM_PROVIDERS {
        let Some(block) = saved.get(provider).and_then(object) else {
            continue;
        };
        if block.get("enabled") != Some(&Value::Bool(true)) {
            continue;
        }
        for (tier, claude_model, gpt_effort) in
            [("low", "haiku", "medium"), ("mid", "sonnet", "high")]
        {
            let slot = block.get(tier).and_then(object).unwrap_or(&empty);
            if slot.get("enabled") == Some(&Value::Bool(false)) {
                continue;
            }
            // What such a save left out meant these defaults.
            let model = saved_text(
                slot,
                "model",
                &(provider == "claude").then(|| claude_model.to_owned()),
            );
            let effort = saved_text(
                slot,
                "effort",
                &matches!(provider, "gpt" | "codex").then(|| gpt_effort.to_owned()),
            );
            let Some(model) = model.filter(|model| !model.is_empty()) else {
                continue;
            };
            let entry = TeamModel {
                provider: provider.to_owned(),
                model,
                effort,
                tag: None,
                harness: None,
            };
            if !models.contains(&entry) {
                models.push(entry);
            }
        }
    }
    models
}

impl TeamSettings {
    /// Saved team settings with every field present (older saves lack some).
    /// Used for stored teams as well as for the settings.
    pub fn from_saved(saved: &Value) -> TeamSettings {
        let mut next = TeamSettings::default();
        let empty = Map::new();
        let value = object(saved).unwrap_or(&empty);
        let text = |key: &str| value.get(key).and_then(Value::as_str);
        // A retired leader is kept: resetting it would move the team to another billing route.
        if let Some(leader) = text("leaderProvider")
            && (TEAM_PROVIDERS.contains(&leader) || is_retired(leader))
        {
            next.leader_provider = leader.to_owned();
        }
        // Kept as the old app saved it (its default was `ptc`); anything else is native.
        if text("toolMode") == Some("ptc") {
            next.tool_mode = "ptc".into();
        }
        if let Some(mode) = text("personalizeMode").filter(|mode| PERSONALIZE_MODES.contains(mode))
        {
            next.personalize_mode = mode.to_owned();
        }
        for (key, leader) in [
            ("leader", &mut next.leader),
            ("gptLeader", &mut next.gpt_leader),
        ] {
            if let Some(saved) = value.get(key).and_then(object) {
                leader.model = saved_text(saved, "model", &leader.model);
                leader.effort = saved_text(saved, "effort", &leader.effort);
            }
        }
        // A team saved before the rename to Rpi keeps its leader under `dshLeader`.
        next.rpi_leader = value
            .get("rpiLeader")
            .or_else(|| value.get("dshLeader"))
            .and_then(saved_model);
        match value.get("models") {
            Some(list) => next.models = saved_models(list),
            None => {
                next.models = earlier_models(value);
                // A GPT leader without a model of its own led with the GPT "mid" or "low".
                if next.gpt_leader.model.is_none() {
                    next.gpt_leader.model = ["mid", "low"]
                        .iter()
                        .find_map(|tier| value.get("gpt")?.get(tier)?.get("model")?.as_str())
                        .map(str::to_owned);
                }
            }
        }
        let flag =
            |key: &str, fallback: bool| value.get(key).and_then(Value::as_bool).unwrap_or(fallback);
        next.leader_bypass = flag("leaderBypass", next.leader_bypass);
        next.batch_reports = flag("batchReports", next.batch_reports);
        next.lean_children = flag("leanChildren", next.lean_children);
        if let Some(count) = value.get("maxChildren").and_then(Value::as_u64) {
            next.max_children = u32::try_from(count).unwrap_or(next.max_children);
        }
        next.retired_providers = match value.get("retiredProviders").and_then(Value::as_array) {
            Some(list) => {
                let mut kept: Vec<String> = Vec::new();
                for name in list.iter().filter_map(Value::as_str) {
                    if is_retired(name) && !kept.iter().any(|kept| kept == name) {
                        kept.push(name.to_owned());
                    }
                }
                kept
            }
            // Saves from before the removal kept the provider's block turned on.
            None => RETIRED_PROVIDERS
                .iter()
                .filter(|(name, _)| {
                    value
                        .get(*name)
                        .is_some_and(|block| block["enabled"] == true)
                })
                .map(|(name, _)| (*name).to_owned())
                .collect(),
        };
        next
    }

    /// These settings with a patch applied; any invalid field refuses all of it.
    /// The list may be empty here; a team checks [`Self::check_children`] before it
    /// runs.
    pub fn merged(&self, patch: &Value) -> Result<TeamSettings, String> {
        let patch = object(patch).ok_or("agentTeams はオブジェクトで指定してください")?;
        let mut next = self.clone();
        if let Some(value) = patch.get("models") {
            let list = value
                .as_array()
                .filter(|list| list.len() <= MAX_TEAM_MODELS)
                .ok_or_else(|| format!("子のモデルは {MAX_TEAM_MODELS} 個まで選べます"))?;
            let mut picked: Vec<TeamModel> = Vec::new();
            for entry in list {
                let map = object(entry).ok_or("子のモデルのプロバイダーが不正です")?;
                let provider = map
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let choice = if is_retired(provider) {
                    // A retired choice can only stay as it was saved.
                    let saved = saved_model(entry);
                    self.models
                        .iter()
                        .find(|kept| saved.as_ref() == Some(kept))
                        .cloned()
                        .ok_or_else(|| retired_error(&[provider]))?
                } else {
                    child_model(provider, map)?
                };
                if picked.iter().any(|other| {
                    other.same_slot(
                        &choice.provider,
                        &choice.model,
                        choice.effort.as_deref(),
                        choice.tag.as_deref(),
                    )
                }) {
                    return Err("同じモデル・推論レベル・タグは複数選べません".into());
                }
                picked.push(choice);
            }
            next.models = picked;
        }
        if let Some(mode) = patch.get("toolMode") {
            next.tool_mode = mode
                .as_str()
                .filter(|mode| ["native", "ptc"].contains(mode))
                .ok_or("ツールモードが不正です")?
                .to_owned();
        }
        if let Some(value) = patch.get("personalizeMode") {
            next.personalize_mode = value
                .as_str()
                .filter(|mode| PERSONALIZE_MODES.contains(mode))
                .ok_or("パーソナライズの適用範囲が不正です")?
                .to_owned();
        }
        if let Some(value) = patch.get("leader") {
            let leader =
                object(value).ok_or("agentTeams.leader はオブジェクトで指定してください")?;
            if let Some(model) = leader.get("model") {
                next.leader.model = checked(model, is_claude_model, "リーダーのモデル")?;
            }
            if let Some(effort) = leader.get("effort") {
                next.leader.effort = checked(effort, is_effort, "リーダーの推論レベル")?;
            }
        }
        if let Some(value) = patch.get("leaderProvider") {
            let provider = value.as_str().unwrap_or_default();
            if is_retired(provider) {
                if provider != next.leader_provider {
                    return Err(retired_error(&[provider]));
                }
            } else if !TEAM_PROVIDERS.contains(&provider) {
                return Err("リーダーのプロバイダーが不正です".into());
            }
            next.leader_provider = provider.to_owned();
        }
        if let Some(value) = patch.get("gptLeader") {
            let leader =
                object(value).ok_or("agentTeams.gptLeader はオブジェクトで指定してください")?;
            if let Some(model) = leader.get("model") {
                next.gpt_leader.model = checked(model, is_plain_model, "GPT のリーダーのモデル")?;
            }
            if let Some(effort) = leader.get("effort") {
                next.gpt_leader.effort = checked(effort, is_effort, "GPT のリーダーの推論レベル")?;
            }
        }
        if let Some(value) = patch.get("rpiLeader") {
            next.rpi_leader = match value {
                Value::Null => None,
                _ => Some(self.rpi_leader_choice(value)?),
            };
        }
        if RPI_LEADERS.contains(&next.leader_provider.as_str())
            && next.rpi_leader.as_ref().map(|leader| &leader.provider)
                != Some(&next.leader_provider)
        {
            return Err("リーダーのプロバイダーとモデルが一致しません".into());
        }
        for (key, switch) in [
            ("leaderBypass", &mut next.leader_bypass),
            ("batchReports", &mut next.batch_reports),
            ("leanChildren", &mut next.lean_children),
        ] {
            if let Some(value) = patch.get(key) {
                *switch = value
                    .as_bool()
                    .ok_or_else(|| format!("agentTeams.{key} は boolean で指定してください"))?;
            }
        }
        if let Some(value) = patch.get("retiredProviders") {
            // The list may only shrink.
            let keep: Option<Vec<&str>> = value.as_array().map(|list| {
                list.iter()
                    .map(|v| v.as_str().unwrap_or_default())
                    .collect()
            });
            let keep = keep
                .filter(|keep| {
                    keep.iter()
                        .all(|name| next.retired_providers.iter().any(|r| r == name))
                })
                .ok_or("廃止したプロバイダーの設定は消すことだけできます")?;
            let mut kept: Vec<String> = Vec::new();
            for name in keep {
                if !kept.iter().any(|k| k == name) {
                    kept.push(name.to_owned());
                }
            }
            next.retired_providers = kept;
        }
        if let Some(value) = patch.get("maxChildren") {
            next.max_children = value
                .as_u64()
                .and_then(|count| u32::try_from(count).ok())
                .filter(|count| (1..=MAX_CHILDREN_LIMIT).contains(count))
                .ok_or_else(|| format!("子の上限は 1〜{MAX_CHILDREN_LIMIT} で指定してください"))?;
        }
        Ok(next)
    }

    fn rpi_leader_choice(&self, value: &Value) -> Result<TeamModel, String> {
        let map = object(value).ok_or("リーダーのプロバイダーが不正です")?;
        let provider = map
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if is_retired(provider) {
            let entry = saved_model(value);
            return match (&self.rpi_leader, entry) {
                (Some(kept), Some(entry)) if *kept == entry => Ok(entry),
                _ => Err(retired_error(&[provider])),
            };
        }
        if !RPI_LEADERS.contains(&provider) {
            return Err("リーダーのプロバイダーが不正です".into());
        }
        let model = checked(
            map.get("model").unwrap_or(&Value::Null),
            |model| model_ok(provider, model),
            "リーダーのモデル",
        )?
        .ok_or("リーダーのモデルを選んでください")?;
        let effort = checked(
            map.get("effort").unwrap_or(&Value::Null),
            is_effort,
            "リーダーの推論レベル",
        )?;
        Ok(TeamModel {
            provider: provider.to_owned(),
            model,
            effort,
            tag: None,
            harness: None,
        })
    }

    /// Retired providers that children would still use.
    pub fn retired_in_use(&self) -> Vec<&str> {
        let mut used: Vec<&str> = self.retired_providers.iter().map(String::as_str).collect();
        for entry in &self.models {
            if is_retired(&entry.provider) && !used.contains(&entry.provider.as_str()) {
                used.push(&entry.provider);
            }
        }
        used
    }

    /// Whether a team can start: no retired provider for its children, and
    /// something for the leader to hand work to. Work is never moved to another
    /// provider instead.
    pub fn check_children(&self) -> Result<(), String> {
        let retired = self.retired_in_use();
        if !retired.is_empty() {
            return Err(retired_error(&retired));
        }
        if self.models.is_empty() {
            return Err("子に使うモデルを少なくとも一つ選んでください".into());
        }
        Ok(())
    }
}

/// `null`, or a string that passes `ok`.
fn checked(value: &Value, ok: impl Fn(&str) -> bool, name: &str) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if ok(text) => Ok(Some(text.clone())),
        _ => Err(format!("{name} の値が不正です")),
    }
}

fn child_model(provider: &str, entry: &Map<String, Value>) -> Result<TeamModel, String> {
    if !TEAM_PROVIDERS.contains(&provider) && provider != CUSTOM_PROVIDER {
        return Err("子のモデルのプロバイダーが不正です".into());
    }
    let model = checked(
        entry.get("model").unwrap_or(&Value::Null),
        |model| model_ok(provider, model),
        "子のモデル",
    )?
    .ok_or("子のモデルを選んでください")?;
    let effort = checked(
        entry.get("effort").unwrap_or(&Value::Null),
        is_effort,
        "子の推論レベル",
    )?;
    let tag = role_text(entry.get("tag"), TEAM_TAG_MAX, true)
        .map_err(|()| format!("タグは {TEAM_TAG_MAX} 文字まで、1 行で指定してください"))?;
    let harness = role_text(entry.get("harness"), TEAM_ROLE_HARNESS_MAX, false).map_err(|()| {
        format!("タグのハーネスは {TEAM_ROLE_HARNESS_MAX} 文字までで指定してください")
    })?;
    Ok(TeamModel {
        provider: provider.to_owned(),
        model,
        effort,
        tag,
        harness,
    })
}

/// An optional role field: absent, `null` or blank is none; longer than `max` (or, for a
/// tag, more than one line) is refused rather than cut.
fn role_text(value: Option<&Value>, max: usize, one_line: bool) -> Result<Option<String>, ()> {
    let text = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) => text.trim(),
        Some(_) => return Err(()),
    };
    if text.is_empty() {
        return Ok(None);
    }
    let bad = |c: char| c.is_control() && (one_line || !matches!(c, '\n' | '\t' | '\r'));
    if text.encode_utf16().count() > max || text.chars().any(bad) {
        return Err(());
    }
    Ok(Some(text.to_owned()))
}
