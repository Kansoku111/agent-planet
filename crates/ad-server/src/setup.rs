//! What a task turn runs on. In the app this is the data folder's settings and models
//! ([`crate::backend::Backend`], over ad-config); tests put a scripted model here.

use std::sync::Arc;

use ad_config::pricing::Pricing;
use ad_config::settings::{CustomModel, FallbackRoute, LocalLlmSettings};
use ad_core::{ModelRef, Provider};
use ad_mcp::McpServerConfig;
use serde_json::Value;

use crate::tasks::subagents::SubagentSettings;

/// What one task turn runs on.
#[derive(Clone)]
pub struct Selection {
    pub provider: Arc<dyn Provider>,
    pub model: ModelRef,
    /// For the turn's usage line; None when the model has no known price.
    pub price: Option<Price>,
}

#[derive(Clone, Debug)]
pub struct Price {
    pub pricing: Pricing,
    /// Billed per token to the user's key. Otherwise the price is only the API equivalent of a
    /// subscription's use.
    pub metered: bool,
}

pub trait Setup: Send + Sync + 'static {
    /// The `catalog` of the hello frame (`Catalog` in web/src/types.ts).
    fn catalog(&self) -> Value;

    /// The provider and model of a task's saved choice (`["provider","id"]`) and effort.
    /// An unknown choice is an error: a task is never moved to another model.
    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection>;

    /// The MCP servers every task gets. An error is shown in the turn.
    fn mcp_servers(&self) -> anyhow::Result<Vec<McpServerConfig>> {
        Ok(Vec::new())
    }

    /// The standing instructions of 設定 → パーソナライズ for this app's own agent; empty when
    /// there are none. Read every turn.
    fn custom_instructions(&self) -> String {
        String::new()
    }

    /// The custom model a value `custom:<id>` names (設定 → カスタムモデル). `select` takes
    /// such a value as its orchestrator; a turn on one also gets its worker.
    fn custom_model(&self, _value: &str) -> Option<CustomModel> {
        None
    }

    /// Settings for the user's own local OpenAI-compatible server (設定 → ローカル LLM).
    /// Scripted test setups leave this `None` so dummy `"local-llm"` models keep full tools
    /// unless a test explicitly tests local LLM policies.
    fn local_llm(&self) -> Option<LocalLlmSettings> {
        None
    }

    /// Whether ordinary tasks may start subagents, and where they run. Read at every use.
    fn subagents(&self) -> SubagentSettings {
        SubagentSettings::default()
    }

    /// 設定「利用上限の切り替え先」, in the user's order. Empty: a task a usage limit stops
    /// stays stopped.
    fn fallback_routes(&self) -> Vec<FallbackRoute> {
        Vec::new()
    }

    /// Whether the picker offers this model.
    fn offers(&self, model: &str) -> bool {
        self.catalog()["models"].as_array().is_some_and(|models| {
            models
                .iter()
                .any(|entry| entry["value"] == model && entry["retired"] != true)
        })
    }

    /// The `web_search` tool, while it can search (crate::web_search). Read every turn.
    fn web_search(&self) -> Option<Arc<dyn ad_core::Tool>> {
        None
    }

    /// A task is gone: what is kept for its model session can go.
    fn close_session(&self, _session_id: &str) {}

    /// The app is stopping.
    fn shutdown(&self) {}
}
