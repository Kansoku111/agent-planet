//! The models the signed-in ChatGPT account offers (`server/siwc-models.js`).
//! Only capability metadata is read: instructions the catalog may carry are
//! ignored.

use std::time::Duration;

use ad_core::ModelRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{ErrorKind, ProviderError};
use crate::provider::{CHATGPT_PROVIDER_ID, CodexProvider};

const DEFAULT_CONTEXT_WINDOW: u64 = 272_000;
const MAX_OUTPUT: u64 = 32_768;
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const DEFAULT_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CodexModel {
    pub id: String,
    pub name: String,
    pub context_window: u64,
    /// The largest window the account may choose.
    pub max_context_window: u64,
    pub max_output: u64,
    pub supports_images: bool,
    /// Lowest first. Pass to a request as `extra.reasoning_efforts`.
    pub reasoning_efforts: Vec<String>,
    /// Shown in pickers. Hidden models still work.
    pub listed: bool,
}

impl CodexModel {
    pub fn model_ref(&self, reasoning: Option<String>) -> ModelRef {
        ModelRef {
            provider: CHATGPT_PROVIDER_ID.to_owned(),
            id: self.id.clone(),
            reasoning,
            context_window: self.context_window,
            max_output: self.max_output,
            supports_images: self.supports_images,
        }
    }

    fn parse(model: &Value) -> Option<Self> {
        let id = model["slug"].as_str().filter(|s| !s.is_empty())?.to_owned();
        let size = |key: &str| model[key].as_u64().filter(|n| *n > 0);
        let context_window = size("context_window").unwrap_or(DEFAULT_CONTEXT_WINDOW);
        let offered: Vec<&str> = model["supported_reasoning_levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|level| level["effort"].as_str())
            .collect();
        let mut efforts: Vec<String> = EFFORTS
            .iter()
            .filter(|e| offered.contains(e))
            .map(|e| (*e).to_owned())
            .collect();
        if efforts.is_empty() {
            efforts = DEFAULT_EFFORTS.map(String::from).to_vec();
        }
        Some(CodexModel {
            name: model["display_name"].as_str().unwrap_or(&id).to_owned(),
            context_window,
            max_context_window: context_window.max(size("max_context_window").unwrap_or(0)),
            max_output: MAX_OUTPUT,
            supports_images: model["input_modalities"]
                .as_array()
                .is_none_or(|kinds| kinds.iter().any(|k| k == "image")),
            reasoning_efforts: efforts,
            listed: model["visibility"] == "list",
            id,
        })
    }
}

impl CodexProvider {
    /// The account's model list, best first.
    pub async fn list_models(&self) -> Result<Vec<CodexModel>, ProviderError> {
        let (http, base_url, auth) = self.chatgpt();
        let auth =
            auth.ok_or_else(|| ProviderError::new(ErrorKind::Auth, "not a ChatGPT provider"))?;
        let credential = auth
            .credential()
            .await
            .map_err(|error| error.to_provider_error())?;
        let network = |error: reqwest::Error| {
            ProviderError::new(
                ErrorKind::Transport,
                format!("ChatGPT models network error: {}", error.without_url()),
            )
        };
        let response = http
            .get(format!("{base_url}/models"))
            .bearer_auth(credential.access_token.as_deref().unwrap_or_default())
            .header("accept", "application/json")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(network)?;
        let status = response.status();
        let text = response.text().await.map_err(network)?;
        if !status.is_success() {
            return Err(ProviderError::from_http(
                "ChatGPT models",
                status.as_u16(),
                &text,
            ));
        }
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let models = body["models"].as_array().ok_or_else(|| {
            ProviderError::new(
                ErrorKind::Other,
                "ChatGPT model catalog did not contain models[]",
            )
        })?;
        Ok(models.iter().filter_map(CodexModel::parse).collect())
    }
}
