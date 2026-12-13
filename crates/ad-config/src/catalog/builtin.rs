//! The model data bundled with the app (data/, see NOTICE.md), and the rules
//! that turn it into reasoning levels.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use super::Api;
use crate::pricing::CostTable;

/// One model as pi-ai (and OpenCode's registry) describe it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Definition {
    pub id: String,
    pub name: String,
    pub api: Api,
    pub reasoning: bool,
    /// Level → wire value; `null` marks a level the model does not offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub images: bool,
    pub context_window: u64,
    pub max_tokens: u64,
    #[serde(default)]
    pub cost: CostTable,
    /// The Messages route accepts thinking blocks without a signature.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_empty_signature: bool,
}

#[derive(Deserialize)]
struct ModelsFile {
    providers: BTreeMap<String, Vec<Definition>>,
}

// Keep official additions separate so regenerating the pi-ai catalog does not drop them.
static OPENAI_PUBLISHED: LazyLock<Vec<Definition>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../data/openai-models.json"))
        .expect("the published OpenAI model data is valid")
});

static MODELS: LazyLock<ModelsFile> = LazyLock::new(|| {
    let mut models: ModelsFile = serde_json::from_str(include_str!("../../data/models.json"))
        .expect("the bundled model data is valid");
    let openai = models.providers.entry("openai".into()).or_default();
    openai.retain(|model| published_openai_model(&model.id).is_none());
    openai.extend(OPENAI_PUBLISHED.iter().cloned());
    models
});

pub(crate) fn published_openai_model(id: &str) -> Option<&'static Definition> {
    OPENAI_PUBLISHED.iter().find(|model| model.id == id)
}

pub(crate) fn definitions(provider: &str) -> &'static [Definition] {
    MODELS.providers.get(provider).map_or(&[], Vec::as_slice)
}

pub(crate) fn definition(provider: &str, id: &str) -> Option<&'static Definition> {
    definitions(provider).iter().find(|model| model.id == id)
}

/// Whether to offer an OpenAI API model in the picker, not just keep it for saved tasks.
pub(crate) fn is_current_gpt(id: &str) -> bool {
    published_openai_model(id).is_some()
        || definition("openai-codex", id).is_some()
        || matches!(id, "gpt-5.5" | "gpt-5.4" | "gpt-5.4-mini")
}

/// Every level, lightest first.
pub(crate) const EFFORT_ORDER: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// pi-ai's `getSupportedThinkingLevels`.
pub(crate) fn supported_levels(model: &Definition) -> Vec<String> {
    if !model.reasoning {
        return vec!["off".into()];
    }
    EFFORT_ORDER
        .iter()
        .filter(|level| {
            match model
                .thinking_level_map
                .as_ref()
                .and_then(|map| map.get(**level))
            {
                Some(None) => false,
                Some(Some(_)) => true,
                // xhigh and max only exist where a model names them.
                None => !matches!(**level, "xhigh" | "max"),
            }
        })
        .map(|level| (*level).to_owned())
        .collect()
}

/// The old app's `reasoningEffortsFor` (the ChatGPT and Claude routes): low to
/// xhigh unless refused, `max` only when named.
pub(crate) fn low_to_max_efforts(model: &Definition) -> Vec<String> {
    if !model.reasoning {
        return Vec::new();
    }
    let map = model.thinking_level_map.as_ref();
    let efforts: Vec<String> = ["low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .filter(|level| match map.and_then(|map| map.get(*level)) {
            Some(wire) => wire.is_some(),
            None => *level != "max",
        })
        .map(str::to_owned)
        .collect();
    if !efforts.is_empty() {
        return efforts;
    }
    supported_levels(model)
        .into_iter()
        .filter(|level| level != "off")
        .collect()
}

/// The level to use when `wanted` is asked for (the old UI's `nearestEffort`):
/// itself when offered; otherwise the deepest lighter level, else the lightest
/// heavier one. `None`: the model has no such choice.
pub fn nearest_effort(wanted: &str, offered: &[String]) -> Option<String> {
    // Persistent is opt-in, never the next level above a fixed effort.
    if wanted == ad_provider_openai::PERSISTENT && offered.iter().any(|level| level == wanted) {
        return Some(wanted.to_owned());
    }
    let rank = |level: &str| EFFORT_ORDER.iter().position(|known| *known == level);
    let mut known: Vec<(usize, &String)> =
        offered.iter().filter_map(|l| Some((rank(l)?, l))).collect();
    if known.is_empty() {
        return offered.iter().find(|level| *level == wanted).cloned();
    }
    known.sort_by_key(|(rank, _)| *rank);
    let target = rank(wanted).or_else(|| rank("medium"))?;
    known
        .iter()
        .rfind(|(rank, _)| *rank <= target)
        .or_else(|| known.first())
        .map(|(_, level)| (*level).clone())
}

#[derive(Deserialize)]
struct Listing<T> {
    models: BTreeMap<String, T>,
}

fn listing<T: for<'de> Deserialize<'de>>(text: &str) -> BTreeMap<String, T> {
    serde_json::from_str::<Listing<T>>(text)
        .expect("the bundled Command Code table is valid")
        .models
}

static COMMAND_CODE_EFFORTS: LazyLock<BTreeMap<String, Vec<String>>> =
    LazyLock::new(|| listing(include_str!("../../data/command-code-efforts.json")));
static COMMAND_CODE_OUTPUT: LazyLock<BTreeMap<String, u64>> =
    LazyLock::new(|| listing(include_str!("../../data/command-code-output-limits.json")));
static COMMAND_CODE_PRICING: LazyLock<BTreeMap<String, CostTable>> =
    LazyLock::new(|| listing(include_str!("../../data/command-code-pricing.json")));

/// Command Code's list names no levels; these come from its CLI's table. Models
/// without an entry have none.
pub(crate) fn command_code_efforts(id: &str, messages: bool) -> Vec<String> {
    let mut levels = COMMAND_CODE_EFFORTS.get(id).cloned().unwrap_or_default();
    // The CLI lists xhigh for Sonnet 4.6; the Messages API does not take it.
    if messages && id == "claude-sonnet-4-6" {
        levels.retain(|level| level != "xhigh");
    }
    levels
}

pub(crate) fn command_code_output_limit(id: &str) -> Option<u64> {
    COMMAND_CODE_OUTPUT.get(id).copied()
}

pub(crate) fn command_code_pricing(provider: &str, id: &str) -> Option<&'static CostTable> {
    COMMAND_CODE_PRICING.get(&format!("{provider}/{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(levels: &[&str]) -> Vec<String> {
        levels.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn nearest_effort_matches_the_old_picker() {
        let levels = offered(&["low", "medium", "high"]);
        let pick = |wanted: &str| nearest_effort(wanted, &levels);
        assert_eq!(pick("high").as_deref(), Some("high"));
        assert_eq!(pick("max").as_deref(), Some("high"));
        assert_eq!(pick("off").as_deref(), Some("low"));
        assert_eq!(pick("weird").as_deref(), Some("medium"));
        assert_eq!(nearest_effort("high", &[]), None);
        assert_eq!(nearest_effort("a", &offered(&["a"])).as_deref(), Some("a"));
    }

    #[test]
    fn bundled_data_loads() {
        for provider in ["anthropic", "openai", "openai-codex", "opencode-go"] {
            assert!(!definitions(provider).is_empty(), "{provider}");
        }
        let haiku = definition("anthropic", "claude-haiku-4-5").unwrap();
        assert_eq!(
            low_to_max_efforts(haiku),
            ["low", "medium", "high", "xhigh"]
        );
        let fable = definition("anthropic", "claude-fable-5-2").unwrap();
        assert_eq!(
            low_to_max_efforts(fable),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            command_code_efforts("deepseek/deepseek-v4-pro", false),
            ["high", "max"]
        );
        assert!(command_code_efforts("unknown/model", false).is_empty());
        assert!(command_code_pricing("command-code", "deepseek/deepseek-v4-pro").is_some());
    }
}
