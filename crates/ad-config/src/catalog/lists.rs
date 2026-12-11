//! Model lists read from the services, cached in the data folder under the old
//! app's file names. A failed or inconsistent read keeps the last good list.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ad_provider_chat::local::is_model_id;
use ad_provider_openai::{CodexModel, CodexProvider};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Api;
use super::builtin::{self, Definition, EFFORT_ORDER};
use crate::fsio::{self, Access};
use crate::pricing::{CostTable, Rates, Tier};

pub(crate) const CHATGPT_FILE: &str = "siwc-models.json";
pub(crate) const OPENCODE_FILE: &str = "opencode-go-models.json";
pub(crate) const OPENCODE_DEFINITIONS_FILE: &str = "opencode-go-definitions.json";
pub(crate) const COMMAND_CODE_FILE: &str = "command-code-models.json";
pub(crate) const OPENAI_PRICES_FILE: &str = "openai-registry-prices.json";

const OPENCODE_MODELS_URL: &str = "https://opencode.ai/inference/go/v1/models";
const REGISTRY_URL: &str = "https://models.opencode.ai/api.json";
const COMMAND_CODE_MODELS_URL: &str = "https://api.commandcode.ai/provider/v1/models";

const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_REGISTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_COMMAND_CODE_MODELS: usize = 2000;
const MAX_CONTEXT: u64 = 100_000_000;

/// Where the lists are read. Only the official addresses, or a fake server on
/// this machine for tests: an API key goes nowhere else.
#[derive(Clone, Debug)]
pub struct Endpoints {
    opencode_models: String,
    registry: String,
    command_code_models: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            opencode_models: OPENCODE_MODELS_URL.into(),
            registry: REGISTRY_URL.into(),
            command_code_models: COMMAND_CODE_MODELS_URL.into(),
        }
    }
}

impl Endpoints {
    /// `http://127.0.0.1:<port>` serving `/opencode/models`, `/registry` and
    /// `/command-code/models`.
    pub fn loopback(base: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            base.starts_with("http://127.0.0.1:"),
            "only a server on this machine"
        );
        let base = base.trim_end_matches('/');
        Ok(Endpoints {
            opencode_models: format!("{base}/opencode/models"),
            registry: format!("{base}/registry"),
            command_code_models: format!("{base}/command-code/models"),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ListError {
    /// The message never includes the response body or a key.
    #[error("{service} のモデル一覧を取得できませんでした（{reason}）")]
    Fetch {
        service: &'static str,
        reason: String,
    },
    #[error("{0} のモデル一覧を保存できませんでした: {1}")]
    Save(&'static str, std::io::Error),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChatGptList {
    /// `client_id:subject`: another account's list is not used.
    pub identity: String,
    pub models: Vec<CodexModel>,
    pub fetched_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenCodeServed {
    pub ids: Vec<String>,
    pub fetched_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenCodeDefinitions {
    /// Models the service offers that the bundled data lacks.
    pub models: Vec<Definition>,
    pub checked_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Endpoint {
    Chat,
    Messages,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandCodeModel {
    pub id: String,
    pub name: String,
    pub context_window: u64,
    pub endpoint: Endpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandCodeList {
    pub models: Vec<CommandCodeModel>,
    #[serde(default)]
    pub skipped: u32,
    pub checked_at: i64,
}

/// OpenAI's rates for listed models the bundled data has no price for, as OpenCode's public
/// registry gives them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenAiPrices {
    pub models: BTreeMap<String, CostTable>,
    /// The ids looked up at `checked_at`, found or not.
    #[serde(default)]
    pub checked: BTreeSet<String>,
    pub checked_at: i64,
}

#[derive(Default)]
pub(crate) struct Lists {
    pub chatgpt: Option<ChatGptList>,
    pub opencode: Option<OpenCodeServed>,
    pub opencode_definitions: OpenCodeDefinitions,
    pub command_code: Option<CommandCodeList>,
    pub command_code_failed: bool,
    pub openai_prices: OpenAiPrices,
}

/// A damaged cache is only a cache: it is ignored and rewritten by the next read.
fn load<T: DeserializeOwned>(home: &Path, name: &str) -> Option<T> {
    let bytes = fsio::read_optional(&home.join(name)).ok()??;
    serde_json::from_slice(fsio::without_bom(&bytes)).ok()
}

impl Lists {
    pub fn load(home: &Path) -> Lists {
        Lists {
            chatgpt: load(home, CHATGPT_FILE),
            opencode: load(home, OPENCODE_FILE),
            opencode_definitions: load(home, OPENCODE_DEFINITIONS_FILE).unwrap_or_default(),
            command_code: load(home, COMMAND_CODE_FILE),
            command_code_failed: false,
            openai_prices: load(home, OPENAI_PRICES_FILE).unwrap_or_default(),
        }
    }
}

pub(crate) fn save<T: Serialize>(
    home: &Path,
    name: &str,
    service: &'static str,
    value: &T,
) -> Result<(), ListError> {
    let path: PathBuf = home.join(name);
    fsio::write_json_atomic(&path, value, Access::Inherited)
        .map_err(|e| ListError::Save(service, e))
}

pub(crate) fn http_client(loopback: bool) -> reqwest::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        // A redirect could carry the key to another host.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .user_agent(concat!("agent-planet/", env!("CARGO_PKG_VERSION")));
    if loopback {
        builder = builder.no_proxy();
    }
    builder.build()
}

async fn get_json(
    client: &reqwest::Client,
    service: &'static str,
    url: &str,
    key: Option<&str>,
    max_bytes: usize,
) -> Result<Value, ListError> {
    let fail = |reason: String| ListError::Fetch { service, reason };
    let mut request = client.get(url);
    if let Some(key) = key {
        let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| fail("キーに送れない文字があります".into()))?;
        value.set_sensitive(true);
        request = request.header(reqwest::header::AUTHORIZATION, value);
    }
    let mut response = request
        .send()
        .await
        .map_err(|e| fail(e.without_url().to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(fail(format!("HTTP {}", status.as_u16())));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| fail(e.without_url().to_string()))?
    {
        body.extend_from_slice(&chunk);
        if body.len() > max_bytes {
            return Err(fail("応答が大きすぎます".into()));
        }
    }
    serde_json::from_slice(&body).map_err(|_| fail("JSON ではない応答です".into()))
}

/// The ChatGPT account's own models. `identity` names the signed-in account.
pub(crate) async fn fetch_chatgpt(
    codex: &CodexProvider,
    identity: &str,
) -> Result<ChatGptList, ListError> {
    let models = codex
        .list_models()
        .await
        .map_err(|error| ListError::Fetch {
            service: "ChatGPT",
            reason: error.to_string(),
        })?;
    if models.is_empty() {
        return Err(ListError::Fetch {
            service: "ChatGPT",
            reason: "モデルがありません".into(),
        });
    }
    Ok(ChatGptList {
        identity: identity.to_owned(),
        models,
        fetched_at: ad_core::now_ms(),
    })
}

/// The ids OpenCode Go serves now; `None` for an unreadable or empty list.
fn parse_served(body: &Value) -> Option<Vec<String>> {
    let data = body.get("data")?.as_array()?;
    let mut ids = BTreeSet::new();
    for entry in data {
        let id = entry.get("id")?.as_str().filter(|id| plain_id(id))?;
        ids.insert(id.to_owned());
    }
    (!ids.is_empty()).then(|| ids.into_iter().collect())
}

/// The old app's `isModelId` for registry ids.
fn plain_id(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Definitions for served ids the bundled data lacks, from OpenCode's public
/// model registry. Only the fields below are read: nothing in the registry can
/// name a new server, and its entries must use one of the known routes.
pub(crate) fn registry_definitions(body: &Value, ids: &[String]) -> Vec<Definition> {
    let provider = &body["opencode-go"];
    if provider["id"] != "opencode-go" {
        return Vec::new();
    }
    ids.iter()
        .filter(|id| builtin::definition("opencode-go", id).is_none())
        .filter_map(|id| registry_definition(provider, id))
        .collect()
}

fn registry_definition(provider: &Value, id: &str) -> Option<Definition> {
    let model = &provider["models"][id];
    let positive = |value: &Value| value.as_u64().filter(|n| *n > 0 && *n <= MAX_CONTEXT);
    let price = |value: &Value| value.as_f64().filter(|n| n.is_finite() && *n >= 0.0);
    let modalities = |key: &str, wanted: &str| {
        model["modalities"][key]
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v == wanted))
    };
    let name = model["name"]
        .as_str()
        .filter(|n| !n.trim().is_empty() && n.chars().count() <= 200)?;
    let context = positive(&model["limit"]["context"])?;
    let output = positive(&model["limit"]["output"]).filter(|output| *output <= context)?;
    let reasoning = model["reasoning"].as_bool()?;
    if model["id"] != id
        || model
            .get("type")
            .is_some_and(|kind| !kind.is_null() && kind != "chat")
        || model["status"] == "deprecated"
        || model["tool_call"] != true
        || !modalities("input", "text")
        || !modalities("output", "text")
    {
        return None;
    }
    let cost = &model["cost"];
    let optional_price = |value: &Value| {
        if value.is_null() {
            Some(0.0)
        } else {
            price(value)
        }
    };
    let cost = CostTable {
        base: Rates {
            input: Some(price(&cost["input"])?),
            output: Some(price(&cost["output"])?),
            cache_read: Some(optional_price(&cost["cache_read"])?),
            cache_write: Some(optional_price(&cost["cache_write"])?),
            cache_write_1h: None,
        },
        tiers: Vec::new(),
    };
    let pick = |key: &str| {
        let own = &model["provider"][key];
        if own.is_null() { &provider[key] } else { own }
    };
    // SDK and endpoint must both match a known route. Google's is not spoken here.
    let api = match (pick("npm").as_str()?, pick("api").as_str()?) {
        ("@ai-sdk/openai-compatible", "https://opencode.ai/inference/go/openai/v1") => Api::Chat,
        ("@ai-sdk/openai", "https://opencode.ai/inference/go/openai/v1") => Api::Responses,
        ("@ai-sdk/anthropic", "https://opencode.ai/inference/go/anthropic/v1") => Api::Messages,
        _ => return None,
    };
    let mut map: BTreeMap<String, Option<String>> = EFFORT_ORDER
        .iter()
        .map(|level| ((*level).to_owned(), None))
        .collect();
    let mut any = false;
    let options = &model["reasoning_options"];
    if !options.is_null() && !options.is_array() {
        return None;
    }
    for option in options.as_array().into_iter().flatten() {
        if option["type"] != "effort" {
            continue;
        }
        for wire in option["values"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let level = if wire == "none" { "off" } else { wire };
            if let Some(slot) = map.get_mut(level) {
                *slot = Some(wire.to_owned());
                any = true;
            }
        }
    }
    Some(Definition {
        id: id.to_owned(),
        name: name.to_owned(),
        api,
        reasoning,
        // No effort choices means no map, as in the bundled data.
        thinking_level_map: any.then_some(map),
        images: modalities("input", "image"),
        context_window: context,
        max_tokens: output,
        cost,
        allow_empty_signature: false,
    })
}

/// OpenCode's public registry. Nothing is sent to it but the request itself.
pub(crate) async fn fetch_registry(
    client: &reqwest::Client,
    endpoints: &Endpoints,
) -> Result<Value, ListError> {
    get_json(
        client,
        "OpenCode",
        &endpoints.registry,
        None,
        MAX_REGISTRY_BYTES,
    )
    .await
}

/// Rates that may stand beside the text rates without changing what a text turn costs.
const RATE_KEYS: [&str; 6] = [
    "input",
    "output",
    "cache_read",
    "cache_write",
    "input_audio",
    "output_audio",
];

/// The price of exactly this id under the registry's `openai` provider: OpenAI's own rates,
/// never a reseller's. A rate it lacks stays unknown rather than free, and a pricing rule it
/// does not know makes no price at all, since the base rates alone could undercharge
/// (a long prompt costs twice as much per input token).
pub(crate) fn registry_openai_price(registry: &Value, id: &str) -> Option<CostTable> {
    let provider = &registry["openai"];
    if provider["id"] != "openai" || !plain_id(id) {
        return None;
    }
    let model = &provider["models"][id];
    if model["id"] != id {
        return None;
    }
    let cost = model["cost"].as_object()?;
    let tiers = match cost.get("tiers") {
        // `context_over_200k` repeats a tier; without `tiers` its threshold is unclear.
        None if cost.contains_key("context_over_200k") => return None,
        None => Vec::new(),
        Some(list) => {
            let mut tiers: Vec<Tier> = Vec::new();
            for entry in list.as_array()? {
                let entry = entry.as_object()?;
                let tier = entry.get("tier")?.as_object()?;
                if tier.len() != 2 || tier.get("type").and_then(Value::as_str) != Some("context") {
                    return None;
                }
                let above = tier
                    .get("size")?
                    .as_u64()
                    .filter(|n| *n > 0 && *n <= MAX_CONTEXT)?;
                if tiers.iter().any(|known| known.input_tokens_above == above) {
                    return None;
                }
                tiers.push(Tier {
                    input_tokens_above: above,
                    rates: registry_rates(entry, &["tier"])?,
                });
            }
            tiers
        }
    };
    Some(CostTable {
        base: registry_rates(cost, &["tiers", "context_over_200k"])?,
        tiers,
    })
}

fn registry_rates(cost: &serde_json::Map<String, Value>, other: &[&str]) -> Option<Rates> {
    if cost
        .keys()
        .any(|key| !RATE_KEYS.contains(&key.as_str()) && !other.contains(&key.as_str()))
    {
        return None;
    }
    // Outer None: not a usable number. Inner None: not given.
    let rate = |key: &str| match cost.get(key) {
        None => Some(None),
        Some(value) => value
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(Some),
    };
    Some(Rates {
        input: Some(rate("input")??),
        output: Some(rate("output")??),
        cache_read: rate("cache_read")?,
        cache_write: rate("cache_write")?,
        cache_write_1h: None,
    })
}

/// Reads OpenCode Go's served ids, and definitions of the new ones. Returns the
/// new list and definitions; fails when none of the ids is usable.
pub(crate) async fn fetch_opencode(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    key: &str,
    previous: &OpenCodeDefinitions,
) -> Result<(OpenCodeServed, OpenCodeDefinitions), ListError> {
    let service = "OpenCode Go";
    let body = get_json(
        client,
        service,
        &endpoints.opencode_models,
        Some(key),
        MAX_LIST_BYTES,
    )
    .await?;
    let ids = parse_served(&body).ok_or(ListError::Fetch {
        service,
        reason: "一覧の形式が違います".into(),
    })?;
    let unknown: Vec<String> = ids
        .iter()
        .filter(|id| builtin::definition("opencode-go", id).is_none())
        .cloned()
        .collect();
    let mut definitions = previous.clone();
    definitions.models.retain(|m| ids.contains(&m.id));
    if !unknown.is_empty() {
        // The registry is public: the key is never sent to it. Its failure keeps
        // the definitions already known.
        match fetch_registry(client, endpoints).await {
            Ok(registry) => {
                for model in registry_definitions(&registry, &unknown) {
                    definitions.models.retain(|known| known.id != model.id);
                    definitions.models.push(model);
                }
                definitions.checked_at = ad_core::now_ms();
            }
            Err(error) => tracing::warn!("{error}"),
        }
    }
    let usable = |id: &String| {
        builtin::definition("opencode-go", id).is_some()
            || definitions.models.iter().any(|m| &m.id == id)
    };
    if !ids.iter().any(usable) {
        return Err(ListError::Fetch {
            service,
            reason: "使えるモデルが一覧にありません".into(),
        });
    }
    let served = OpenCodeServed {
        ids,
        fetched_at: ad_core::now_ms(),
    };
    Ok((served, definitions))
}

fn within(value: &Value, context: u64) -> Option<u64> {
    value.as_u64().filter(|n| *n > 0 && *n <= context)
}

fn parse_command_code(body: &Value) -> Option<(Vec<CommandCodeModel>, u32)> {
    let data = body["data"]
        .as_array()
        .filter(|data| !data.is_empty() && data.len() <= MAX_COMMAND_CODE_MODELS)?;
    let mut models: Vec<CommandCodeModel> = Vec::new();
    let mut skipped = 0;
    for entry in data {
        let model = (|| {
            let endpoints = entry["supported_endpoints"].as_array()?;
            let has = |path: &str| endpoints.iter().any(|e| e == path);
            let endpoint = if has("/chat/completions") {
                Endpoint::Chat
            } else if has("/messages") {
                Endpoint::Messages
            } else {
                return None;
            };
            let id = entry["id"].as_str().filter(|id| is_model_id(id))?;
            let name = entry["name"]
                .as_str()
                .filter(|n| !n.trim().is_empty() && n.chars().count() <= 200)?;
            let context = entry["context_length"]
                .as_u64()
                .filter(|n| *n > 0 && *n <= MAX_CONTEXT)?;
            let max_tokens = ["max_output_tokens", "maxOutputTokens", "max_tokens"]
                .iter()
                .find_map(|key| within(&entry[*key], context));
            Some(CommandCodeModel {
                id: id.to_owned(),
                name: name.to_owned(),
                context_window: context,
                endpoint,
                max_tokens,
            })
        })();
        match model {
            Some(model) if !models.iter().any(|m| m.id == model.id) => models.push(model),
            _ => skipped += 1,
        }
    }
    (!models.is_empty()).then_some((models, skipped))
}

/// The public registry's output limit for exactly this model id.
fn registry_output_limit(registry: &Value, model: &CommandCodeModel) -> Option<u64> {
    let provider = &registry["commandcode"];
    if provider["id"] != "commandcode"
        || provider["api"] != "https://api.commandcode.ai/provider/v1"
    {
        return None;
    }
    let entry = &provider["models"][&model.id];
    let context = entry["limit"]["context"].as_u64().filter(|n| *n > 0)?;
    (entry["id"] == model.id.as_str())
        .then(|| within(&entry["limit"]["output"], context.min(model.context_window)))?
}

/// Command Code's public list, and the registry read with it. The user's key is never sent to
/// either.
pub(crate) async fn fetch_command_code(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    previous: Option<&CommandCodeList>,
) -> Result<(CommandCodeList, Option<Value>), ListError> {
    let service = "Command Code";
    let body = get_json(
        client,
        service,
        &endpoints.command_code_models,
        None,
        MAX_LIST_BYTES,
    )
    .await?;
    let (mut models, skipped) = parse_command_code(&body).ok_or(ListError::Fetch {
        service,
        reason: "一覧の形式が違うか、対応モデルがありません".into(),
    })?;
    let registry = fetch_registry(client, endpoints).await.ok();
    for model in &mut models {
        let known = || {
            previous?
                .models
                .iter()
                .find(|m| m.id == model.id && m.endpoint == model.endpoint)?
                .max_tokens
                .filter(|n| *n <= model.context_window)
        };
        model.max_tokens = model
            .max_tokens
            .or_else(|| {
                registry
                    .as_ref()
                    .and_then(|r| registry_output_limit(r, model))
            })
            .or_else(known);
    }
    let list = CommandCodeList {
        models,
        skipped,
        checked_at: ad_core::now_ms(),
    };
    Ok((list, registry))
}
