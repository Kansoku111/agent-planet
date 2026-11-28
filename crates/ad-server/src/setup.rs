//! Models, their providers and the MCP servers.
//!
//! TEMPORARY: `ad-config` (settings, credentials, model lists and provider assembly) is to
//! replace this module. Until then the only real source is one OpenAI-compatible server named
//! in the environment. Nothing else is ever substituted: with nothing set there are no models,
//! and a task whose saved model is unknown fails instead of moving to another one.

use std::sync::Arc;

use ad_core::{ModelRef, Provider};
use ad_mcp::McpServerConfig;
use ad_provider_chat::{ApiKey, ChatProvider, presets};
use anyhow::{Context as _, bail};
use serde_json::{Value, json};

pub const BASE_URL_ENV: &str = "AGENT_DESK_PI_OPENAI_BASE_URL";
pub const MODELS_ENV: &str = "AGENT_DESK_PI_OPENAI_MODELS";
/// Sent as a bearer token when set. Commands the model runs never see it: the sandbox drops
/// variables whose names contain `KEY`.
pub const API_KEY_ENV: &str = "AGENT_DESK_PI_OPENAI_API_KEY";
pub const CONTEXT_ENV: &str = "AGENT_DESK_PI_OPENAI_CONTEXT_WINDOW";
pub const REASONING_ENV: &str = "AGENT_DESK_PI_OPENAI_REASONING";
pub const IMAGES_ENV: &str = "AGENT_DESK_PI_OPENAI_IMAGES";
/// A file holding `{"mcpServers": {...}}`.
pub const MCP_CONFIG_ENV: &str = "AGENT_DESK_PI_MCP_CONFIG";

const LOCAL_PROVIDER: &str = "local-llm";

/// What one task turn runs on.
pub struct Selection {
    pub provider: Arc<dyn Provider>,
    pub model: ModelRef,
}

pub trait Setup: Send + Sync + 'static {
    /// The `catalog` of the hello frame (`Catalog` in web/src/types.ts).
    fn catalog(&self) -> Value;

    /// Marks what is connected in the hello frame's `accounts`.
    fn describe_accounts(&self, _accounts: &mut Value) {}

    /// The provider and model of a task's saved choice (`["provider","id"]`) and effort.
    /// An unknown choice is an error: a task is never moved to another model.
    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection>;

    fn mcp_servers(&self) -> Vec<McpServerConfig> {
        Vec::new()
    }
}

/// A catalog with no models, with the provider names the UI shows.
pub fn empty_catalog() -> Value {
    json!({
        "providers": {
            "openai-codex": "ChatGPT",
            "anthropic": "Claude",
            "deepseek-official": "DeepSeek",
            "opencode-go": "OpenCode Go",
            "command-code": "Command Code",
            "command-code-claude": "Command Code（Claude）",
            "local-llm": "ローカル LLM",
        },
        "models": [],
        "effortsByModel": {},
        "fallbackEfforts": efforts(),
    })
}

fn efforts() -> Value {
    json!([
        { "value": "low", "name": "Low" },
        { "value": "medium", "name": "Medium" },
        { "value": "high", "name": "High" },
    ])
}

/// The model value the UI stores: `JSON.stringify([provider, id])`.
pub fn model_value(provider: &str, id: &str) -> String {
    json!([provider, id]).to_string()
}

pub fn parse_model_value(value: &str) -> Option<(String, String)> {
    let parts: Vec<String> = serde_json::from_str(value).ok()?;
    match <[String; 2]>::try_from(parts) {
        Ok([provider, id]) => Some((provider, id)),
        Err(_) => None,
    }
}

/// No models at all.
pub struct NoSetup;

impl Setup for NoSetup {
    fn catalog(&self) -> Value {
        empty_catalog()
    }

    fn select(&self, _model: &str, _effort: &str) -> anyhow::Result<Selection> {
        bail!("このモデルは利用できません。モデルの接続先が設定されていません。")
    }
}

struct LocalServer {
    provider: Arc<dyn Provider>,
    models: Vec<String>,
    context_window: u64,
    reasoning: bool,
    images: bool,
}

/// The setup read from the environment.
#[derive(Default)]
pub struct EnvSetup {
    local: Option<LocalServer>,
    mcp: Vec<McpServerConfig>,
}

impl EnvSetup {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let set = |name: &str| env(name).filter(|value| !value.trim().is_empty());
        let flag = |name: &str| set(name).is_some_and(|value| value.trim() == "1");
        let mut this = EnvSetup::default();
        if let Some(path) = set(MCP_CONFIG_ENV) {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("{MCP_CONFIG_ENV}: cannot read {path}"))?;
            let value: Value = serde_json::from_str(&text)
                .with_context(|| format!("{MCP_CONFIG_ENV}: {path} is not JSON"))?;
            this.mcp = ad_mcp::parse_mcp_servers(&value)?;
        }
        let Some(url) = set(BASE_URL_ENV) else {
            return Ok(this);
        };
        let models: Vec<String> = set(MODELS_ENV)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect();
        if models.is_empty() {
            bail!("{BASE_URL_ENV} には {MODELS_ENV}（モデル ID のカンマ区切り）も必要です");
        }
        let context_window = match set(CONTEXT_ENV) {
            Some(text) => text
                .trim()
                .parse()
                .with_context(|| format!("{CONTEXT_ENV}: not a number: {text}"))?,
            None => 0,
        };
        let reasoning = flag(REASONING_ENV);
        let images = flag(IMAGES_ENV);
        let mut config = presets::local_llm(url);
        for id in &models {
            let mut model = if reasoning {
                presets::reasoning_effort_model()
            } else {
                Default::default()
            };
            if images {
                model.images = Some(true);
            }
            config.models.insert(id.clone(), model);
        }
        let key = match set(API_KEY_ENV) {
            Some(key) => ApiKey::fixed(key),
            None => ApiKey::none(),
        };
        this.local = Some(LocalServer {
            // One instance for the app's lifetime, so connections are reused.
            provider: Arc::new(ChatProvider::new(config, key)?),
            models,
            context_window,
            reasoning,
            images,
        });
        Ok(this)
    }
}

impl Setup for EnvSetup {
    fn catalog(&self) -> Value {
        let mut catalog = empty_catalog();
        let Some(local) = &self.local else {
            return catalog;
        };
        let mut models = Vec::new();
        let mut by_model = serde_json::Map::new();
        for id in &local.models {
            let value = model_value(LOCAL_PROVIDER, id);
            models.push(json!({
                "value": value, "provider": LOCAL_PROVIDER, "id": id, "name": id, "description": null,
            }));
            let levels = if local.reasoning {
                efforts()
            } else {
                json!([])
            };
            by_model.insert(value, levels);
        }
        catalog["models"] = models.into();
        catalog["effortsByModel"] = by_model.into();
        catalog
    }

    fn describe_accounts(&self, accounts: &mut Value) {
        if self.local.is_some() {
            accounts["localLlm"] = json!({ "configured": true, "keyed": false, "masked": null });
        }
    }

    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection> {
        let unknown =
            || anyhow::anyhow!("このモデルは利用できません: {model}。別のモデルを選んでください。");
        let (provider, id) = parse_model_value(model).ok_or_else(unknown)?;
        let local = self
            .local
            .as_ref()
            .filter(|local| provider == LOCAL_PROVIDER && local.models.contains(&id))
            .ok_or_else(unknown)?;
        let reasoning = (local.reasoning && !effort.is_empty()).then(|| effort.to_string());
        Ok(Selection {
            provider: local.provider.clone(),
            model: ModelRef {
                provider: LOCAL_PROVIDER.into(),
                id,
                reasoning,
                context_window: local.context_window,
                max_output: 0,
                supports_images: local.images,
            },
        })
    }

    fn mcp_servers(&self) -> Vec<McpServerConfig> {
        self.mcp.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn nothing_is_connected_without_a_server() {
        let setup = EnvSetup::from_env(&env(&[])).unwrap();
        assert_eq!(setup.catalog()["models"], json!([]));
        assert!(setup.select(r#"["local-llm","x"]"#, "").is_err());
        assert!(EnvSetup::from_env(&env(&[(BASE_URL_ENV, "http://127.0.0.1:1/v1")])).is_err());
    }

    #[test]
    fn only_the_listed_models_can_be_selected() {
        let setup = EnvSetup::from_env(&env(&[
            (BASE_URL_ENV, "http://127.0.0.1:1/v1"),
            (MODELS_ENV, "a, b:8b"),
            (REASONING_ENV, "1"),
        ]))
        .unwrap();
        let catalog = setup.catalog();
        assert_eq!(catalog["models"][1]["value"], r#"["local-llm","b:8b"]"#);
        let selection = setup.select(r#"["local-llm","b:8b"]"#, "low").unwrap();
        assert_eq!(selection.model.id, "b:8b");
        assert_eq!(selection.model.reasoning.as_deref(), Some("low"));
        assert!(setup.select(r#"["local-llm","c"]"#, "").is_err());
        assert!(setup.select(r#"["openai-codex","a"]"#, "").is_err());
        let mut accounts = json!({ "localLlm": { "configured": false } });
        setup.describe_accounts(&mut accounts);
        assert_eq!(accounts["localLlm"]["configured"], true);
    }
}
