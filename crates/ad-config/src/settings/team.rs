//! Settings of the agent teams (設定 → エージェントチーム): who leads, and which
//! model each provider's "low" and "mid" tier means, or a list of chosen child
//! models. The rules and messages are the old app's `server/team-config.js`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const MAX_CHILDREN_LIMIT: u32 = 24;
pub const MAX_TEAM_MODELS: usize = 24;

/// Team providers by their settings key. `gpt`, `claudeApi`, `deepseek` and the
/// others run this app's own agent; `claude` runs Claude Code, `codex` the
/// Codex CLI, `agy` Antigravity's CLI. Antigravity's terms let it be started as a
/// harness but not serve another agent loop as a model, so it is a child only, never a
/// leader.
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

/// Providers removed from the app. Saved choices of them are kept as they are,
/// so that their work is never moved to another provider or billing route.
pub const RETIRED_PROVIDERS: [(&str, &str); 1] = [("openscale", "OpenScale")];

/// Leaders other than GPT and Claude keep their model in `dshLeader`.
const DSH_LEADERS: [&str; 7] = [
    "codex",
    "claudeApi",
    "deepseek",
    "opencodeGo",
    "commandCode",
    "commandCodeClaude",
    "local",
];

const TIERS: [&str; 2] = ["low", "mid"];
const MODES: [&str; 2] = ["tiers", "free"];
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
        // A local server's ids may carry a tag or a path (qwen3:8b).
        "local" | "commandCode" | "commandCodeClaude" => {
            ad_provider_chat::local::is_model_id(model)
        }
        _ => is_plain_model(model),
    }
}

/// Reasoning levels are the catalog's (or `claude --effort`'s) words.
fn is_effort(text: &str) -> bool {
    !text.is_empty() && text.len() <= 16 && text.bytes().all(|b| b.is_ascii_lowercase())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamTier {
    pub enabled: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamProviderConfig {
    pub enabled: bool,
    pub low: TeamTier,
    pub mid: TeamTier,
}

impl TeamProviderConfig {
    pub fn tier(&self, tier: &str) -> Option<&TeamTier> {
        match tier {
            "low" => Some(&self.low),
            "mid" => Some(&self.mid),
            _ => None,
        }
    }

    fn tier_mut(&mut self, tier: &str) -> &mut TeamTier {
        if tier == "low" {
            &mut self.low
        } else {
            &mut self.mid
        }
    }
}

/// A leader's model and reasoning level (`None`: the default).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaderChoice {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// One directly chosen model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamModel {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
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
    /// `tiers` or `free`, for new teams.
    pub default_model_mode: String,
    pub model_mode: String,
    pub free_models: Vec<TeamModel>,
    pub leader: LeaderChoice,
    pub gpt_leader: LeaderChoice,
    pub dsh_leader: Option<TeamModel>,
    pub leader_fallback: String,
    pub fallback_effort: String,
    pub leader_bypass: bool,
    pub gpt: TeamProviderConfig,
    pub codex: TeamProviderConfig,
    pub claude: TeamProviderConfig,
    pub claude_api: TeamProviderConfig,
    pub deepseek: TeamProviderConfig,
    pub opencode_go: TeamProviderConfig,
    pub command_code: TeamProviderConfig,
    pub command_code_claude: TeamProviderConfig,
    pub local: TeamProviderConfig,
    /// Older saves lack it (off).
    #[serde(default = "off_provider")]
    pub agy: TeamProviderConfig,
    pub max_children: u32,
    /// Retired providers that the saved settings still turn on.
    pub retired_providers: Vec<String>,
    pub batch_reports: bool,
    pub lean_children: bool,
}

fn off_provider() -> TeamProviderConfig {
    provider_defaults((None, None), (None, None))
}

fn provider_defaults(
    low: (Option<&str>, Option<&str>),
    mid: (Option<&str>, Option<&str>),
) -> TeamProviderConfig {
    let tier = |(model, effort): (Option<&str>, Option<&str>)| TeamTier {
        enabled: true,
        model: model.map(str::to_owned),
        effort: effort.map(str::to_owned),
    };
    TeamProviderConfig {
        enabled: false,
        low: tier(low),
        mid: tier(mid),
    }
}

impl Default for TeamSettings {
    /// Every provider starts off, so that nothing runs, bills or signs in
    /// without a choice.
    fn default() -> Self {
        let unset = || provider_defaults((None, None), (None, None));
        let gpt = || provider_defaults((None, Some("medium")), (None, Some("high")));
        TeamSettings {
            leader_provider: "claude".into(),
            tool_mode: "native".into(),
            personalize_mode: "all".into(),
            default_model_mode: "tiers".into(),
            model_mode: "tiers".into(),
            free_models: Vec::new(),
            leader: LeaderChoice {
                model: Some("opus".into()),
                effort: None,
            },
            gpt_leader: LeaderChoice {
                model: None,
                effort: Some("high".into()),
            },
            dsh_leader: None,
            leader_fallback: String::new(),
            fallback_effort: String::new(),
            leader_bypass: true,
            gpt: gpt(),
            codex: gpt(),
            claude: provider_defaults((Some("haiku"), None), (Some("sonnet"), None)),
            claude_api: unset(),
            deepseek: unset(),
            opencode_go: unset(),
            command_code: unset(),
            command_code_claude: unset(),
            local: unset(),
            agy: unset(),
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

fn saved_model(value: &Value) -> Option<TeamModel> {
    Some(TeamModel {
        provider: value["provider"].as_str()?.to_owned(),
        model: value["model"].as_str()?.to_owned(),
        effort: value["effort"].as_str().map(str::to_owned),
    })
}

impl TeamSettings {
    pub fn provider(&self, key: &str) -> Option<&TeamProviderConfig> {
        Some(match key {
            "gpt" => &self.gpt,
            "codex" => &self.codex,
            "claude" => &self.claude,
            "claudeApi" => &self.claude_api,
            "deepseek" => &self.deepseek,
            "opencodeGo" => &self.opencode_go,
            "commandCode" => &self.command_code,
            "commandCodeClaude" => &self.command_code_claude,
            "local" => &self.local,
            "agy" => &self.agy,
            _ => return None,
        })
    }

    fn provider_mut(&mut self, key: &str) -> Option<&mut TeamProviderConfig> {
        Some(match key {
            "gpt" => &mut self.gpt,
            "codex" => &mut self.codex,
            "claude" => &mut self.claude,
            "claudeApi" => &mut self.claude_api,
            "deepseek" => &mut self.deepseek,
            "opencodeGo" => &mut self.opencode_go,
            "commandCode" => &mut self.command_code,
            "commandCodeClaude" => &mut self.command_code_claude,
            "local" => &mut self.local,
            "agy" => &mut self.agy,
            _ => return None,
        })
    }

    /// Saved team settings with every field present (older saves lack some).
    /// Used for stored teams as well as for the settings.
    pub fn from_saved(saved: &Value) -> TeamSettings {
        let mut next = TeamSettings::default();
        let empty = Map::new();
        let value = object(saved).unwrap_or(&empty);
        let text = |key: &str| value.get(key).and_then(Value::as_str);
        // A retired leader is kept: resetting it would move the team to another billing route.
        if let Some(leader) = text("leaderProvider")
            && leader != "agy"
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
        if let Some(mode) = text("defaultModelMode").filter(|mode| MODES.contains(mode)) {
            next.default_model_mode = mode.to_owned();
        }
        if let Some(mode) = text("modelMode").filter(|mode| MODES.contains(mode)) {
            next.model_mode = mode.to_owned();
        }
        next.free_models = value
            .get("freeModels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(saved_model)
            .collect();
        for (key, leader) in [
            ("leader", &mut next.leader),
            ("gptLeader", &mut next.gpt_leader),
        ] {
            if let Some(saved) = value.get(key).and_then(object) {
                leader.model = saved_text(saved, "model", &leader.model);
                leader.effort = saved_text(saved, "effort", &leader.effort);
            }
        }
        next.dsh_leader = value.get("dshLeader").and_then(saved_model);
        next.leader_fallback = text("leaderFallback").unwrap_or_default().to_owned();
        next.fallback_effort = text("fallbackEffort").unwrap_or_default().to_owned();
        let flag =
            |key: &str, fallback: bool| value.get(key).and_then(Value::as_bool).unwrap_or(fallback);
        next.leader_bypass = flag("leaderBypass", next.leader_bypass);
        next.batch_reports = flag("batchReports", next.batch_reports);
        next.lean_children = flag("leanChildren", next.lean_children);
        for key in TEAM_PROVIDERS {
            let Some(saved) = value.get(key).and_then(object) else {
                continue;
            };
            let Some(config) = next.provider_mut(key) else {
                continue;
            };
            if let Some(enabled) = saved.get("enabled").and_then(Value::as_bool) {
                config.enabled = enabled;
            }
            for tier in TIERS {
                let Some(saved) = saved.get(tier).and_then(object) else {
                    continue;
                };
                let tier = config.tier_mut(tier);
                if let Some(enabled) = saved.get("enabled").and_then(Value::as_bool) {
                    tier.enabled = enabled;
                }
                tier.model = saved_text(saved, "model", &tier.model);
                tier.effort = saved_text(saved, "effort", &tier.effort);
            }
        }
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
    /// Every provider may be off here; a team checks [`Self::check_children`]
    /// before it runs.
    pub fn merged(&self, patch: &Value) -> Result<TeamSettings, String> {
        let patch = object(patch).ok_or("agentTeams はオブジェクトで指定してください")?;
        let mut next = self.clone();
        for key in ["defaultModelMode", "modelMode"] {
            let Some(value) = patch.get(key) else {
                continue;
            };
            let mode = value
                .as_str()
                .filter(|mode| MODES.contains(mode))
                .ok_or("モデルの選び方は低中モードか自由モードで指定してください")?;
            if key == "modelMode" {
                next.model_mode = mode.to_owned();
            } else {
                next.default_model_mode = mode.to_owned();
            }
        }
        if let Some(value) = patch.get("freeModels") {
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
                    self.free_models
                        .iter()
                        .find(|kept| saved.as_ref() == Some(kept))
                        .cloned()
                        .ok_or_else(|| retired_error(&[provider]))?
                } else {
                    free_model(provider, map)?
                };
                if picked.contains(&choice) {
                    return Err("同じモデルと推論レベルは複数選べません".into());
                }
                picked.push(choice);
            }
            next.free_models = picked;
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
        for (key, max) in [("leaderFallback", 1000), ("fallbackEffort", 100)] {
            let Some(value) = patch.get(key) else {
                continue;
            };
            let text = value
                .as_str()
                .filter(|text| text.encode_utf16().count() <= max)
                .ok_or("フォールバック設定が不正です")?;
            if key == "leaderFallback" {
                next.leader_fallback = crate::model_value::current_model_value(text);
            } else {
                next.fallback_effort = text.to_owned();
            }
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
            } else if provider == "agy" {
                return Err("Antigravity はリーダーにできません".into());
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
        if let Some(value) = patch.get("dshLeader") {
            next.dsh_leader = match value {
                Value::Null => None,
                _ => Some(self.dsh_leader_choice(value)?),
            };
        }
        if DSH_LEADERS.contains(&next.leader_provider.as_str())
            && next.dsh_leader.as_ref().map(|leader| &leader.provider)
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
        for (key, _) in RETIRED_PROVIDERS {
            // Clients from before the removal may still send the block as off.
            if patch.get(key).is_some_and(|block| block["enabled"] == true) {
                return Err(retired_error(&[key]));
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
        for key in TEAM_PROVIDERS {
            let Some(part) = patch.get(key) else { continue };
            let part = object(part)
                .ok_or_else(|| format!("agentTeams.{key} はオブジェクトで指定してください"))?;
            let Some(config) = next.provider_mut(key) else {
                continue;
            };
            merge_provider(key, config, part)?;
        }
        if let Some(value) = patch.get("maxChildren") {
            next.max_children = value
                .as_u64()
                .and_then(|count| u32::try_from(count).ok())
                .filter(|count| (1..=MAX_CHILDREN_LIMIT).contains(count))
                .ok_or_else(|| format!("子の上限は 1〜{MAX_CHILDREN_LIMIT} で指定してください"))?;
        }
        for key in TEAM_PROVIDERS {
            if next
                .provider(key)
                .is_some_and(|config| config.enabled && !config.low.enabled && !config.mid.enabled)
            {
                return Err(format!(
                    "{} の低枠と中枠の少なくとも一方はオンにしてください",
                    provider_name(key)
                ));
            }
        }
        Ok(next)
    }

    fn dsh_leader_choice(&self, value: &Value) -> Result<TeamModel, String> {
        let map = object(value).ok_or("リーダーのプロバイダーが不正です")?;
        let provider = map
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if is_retired(provider) {
            let entry = saved_model(value);
            return match (&self.dsh_leader, entry) {
                (Some(kept), Some(entry)) if *kept == entry => Ok(entry),
                _ => Err(retired_error(&[provider])),
            };
        }
        if !DSH_LEADERS.contains(&provider) {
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
        })
    }

    /// Retired providers that children would still use.
    pub fn retired_in_use(&self) -> Vec<&str> {
        let mut used: Vec<&str> = self.retired_providers.iter().map(String::as_str).collect();
        if self.model_mode == "free" {
            for entry in &self.free_models {
                if is_retired(&entry.provider) && !used.contains(&entry.provider.as_str()) {
                    used.push(&entry.provider);
                }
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
        if self.model_mode == "free" {
            return if self.free_models.is_empty() {
                Err("子に使うモデルを少なくとも一つ選んでください".into())
            } else {
                Ok(())
            };
        }
        if !TEAM_PROVIDERS
            .iter()
            .any(|key| self.provider(key).is_some_and(|p| p.enabled))
        {
            let names: Vec<&str> = TEAM_PROVIDERS
                .iter()
                .map(|key| provider_name(key))
                .collect();
            return Err(format!(
                "子に使う {} の少なくとも一つをオンにしてください",
                names.join("・")
            ));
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

fn free_model(provider: &str, entry: &Map<String, Value>) -> Result<TeamModel, String> {
    if !TEAM_PROVIDERS.contains(&provider) {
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
    Ok(TeamModel {
        provider: provider.to_owned(),
        model,
        effort,
    })
}

fn merge_provider(
    key: &str,
    config: &mut TeamProviderConfig,
    part: &Map<String, Value>,
) -> Result<(), String> {
    if let Some(enabled) = part.get("enabled") {
        config.enabled = enabled
            .as_bool()
            .ok_or_else(|| format!("agentTeams.{key}.enabled は boolean で指定してください"))?;
    }
    for tier in TIERS {
        let Some(value) = part.get(tier) else {
            continue;
        };
        let value = object(value)
            .ok_or_else(|| format!("agentTeams.{key}.{tier} はオブジェクトで指定してください"))?;
        let label = format!(
            "{} の{}枠",
            provider_name(key),
            if tier == "low" { "低" } else { "中" }
        );
        let target = config.tier_mut(tier);
        if let Some(enabled) = value.get("enabled") {
            target.enabled = enabled
                .as_bool()
                .ok_or_else(|| format!("{label}のオン・オフは boolean で指定してください"))?;
        }
        if let Some(model) = value.get("model") {
            target.model = checked(
                model,
                |model| model_ok(key, model),
                &format!("{label}のモデル"),
            )?;
        }
        if let Some(effort) = value.get("effort") {
            target.effort = checked(effort, is_effort, &format!("{label}の推論レベル"))?;
        }
    }
    Ok(())
}
