//! A local or self-hosted server (Ollama, LM Studio, vLLM, llama.cpp): its URL
//! and the models it lists.

use std::time::Duration;

use anyhow::{anyhow, bail};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A window the server of a modest machine likely has, when it names none.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 32_768;
/// Leaves room for the reply in [`DEFAULT_CONTEXT_WINDOW`].
pub const DEFAULT_MAX_OUTPUT: u64 = 8_192;
// Reasoning and the final answer share this budget. Cap the inferred reserve
// so a large window still leaves room for conversation history.
const MAX_INFERRED_OUTPUT: u64 = 32_768;
const MAX_MODELS: usize = 100;
const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(8);

/// A listed model. Field names match the previous app's saved settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LocalModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Reply limit the server names, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Only llama.cpp is known to accept this non-standard request option.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timings_per_token: bool,
}

impl LocalModel {
    pub fn context_window_or_default(&self) -> u64 {
        self.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW)
    }

    /// `ModelRef::max_output` for this model.
    pub fn max_output(&self) -> u64 {
        match (self.max_tokens, self.context_window) {
            (Some(max), _) => {
                // Keeps room for the conversation when the listed limit is large.
                let context = self.context_window_or_default();
                max.min(1.max(context / 4).max(context.saturating_sub(131_072)))
            }
            (None, Some(context)) => (context / 4).clamp(1024, MAX_INFERRED_OUTPUT),
            (None, None) => DEFAULT_MAX_OUTPUT,
        }
    }
}

/// The base URL with no trailing slash, query or fragment.
pub fn normalize_base_url(text: &str) -> anyhow::Result<String> {
    let mut url = reqwest::Url::parse(text.trim())
        .map_err(|_| anyhow!("URL を入力してください（例: http://localhost:11434/v1）"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("URL は http:// か https:// で始めてください");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("URL に認証情報は含めないでください。キーは API キーの欄に入力します");
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// Local ids carry a tag or a path (`qwen3:8b`, `org/model.gguf`).
pub fn is_model_id(id: &str) -> bool {
    id.len() <= 200
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "._:/@+-".contains(c))
}

/// A raw id cannot start with `@`. Keep endpoint identity in history, never on the wire.
pub fn split_model(id: &str) -> (&str, &str) {
    id.strip_prefix('@')
        .and_then(|s| s.split_once(':'))
        .unwrap_or(("main", id))
}

pub fn is_local_choice(id: &str) -> bool {
    let (profile, raw) = split_model(id);
    is_model_id(raw) && (raw == id || (profile.len() == 32 && profile.bytes().all(|b| b.is_ascii_hexdigit())))
}

fn positive(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|n| *n > 0)
}

/// The models of a `GET /models` reply: a `data` array, or a `models` array or map.
pub fn parse_model_list(body: &Value) -> Vec<LocalModel> {
    let entries: Vec<(Option<&str>, &Value)> = match (body.get("data"), body.get("models")) {
        (Some(Value::Array(list)), _) | (_, Some(Value::Array(list))) => list.iter().map(|e| (None, e)).collect(),
        (_, Some(Value::Object(map))) => map.iter().map(|(id, e)| (Some(id.as_str()), e)).collect(),
        _ => Vec::new(),
    };
    let mut models: Vec<LocalModel> = Vec::new();
    for (key, entry) in entries {
        let id = key.or_else(|| entry.as_str()).or_else(|| {
            ["id", "model", "name"]
                .iter()
                .find_map(|field| entry.get(*field).and_then(Value::as_str))
        });
        let Some(id) = id.filter(|id| is_model_id(id)) else {
            continue;
        };
        if models.iter().any(|m| m.id == id) {
            continue;
        }
        // llama.cpp's meta.n_ctx is the window the server allocated (-c); it
        // comes before n_ctx_train, which can exceed what the server holds.
        let meta = entry.get("meta");
        let context_window = [
            "context_length",
            "max_model_len",
            "context_window",
            "max_context_length",
        ]
        .iter()
        .find_map(|field| positive(entry.get(*field)))
        .or_else(|| positive(meta.and_then(|m| m.get("n_ctx"))))
        .or_else(|| positive(meta.and_then(|m| m.get("n_ctx_train"))));
        let max_tokens = [
            entry.get("max_output_tokens"),
            entry.get("maxOutputTokens"),
            entry.get("max_completion_tokens"),
            entry.get("limit").and_then(|l| l.get("output")),
        ]
        .into_iter()
        .filter_map(positive)
        .find(|max| context_window.is_none_or(|context| *max <= context));
        models.push(LocalModel {
            id: id.to_owned(),
            context_window,
            max_tokens,
            timings_per_token: matches!(entry["owned_by"].as_str(), Some("llamacpp" | "llama.cpp")),
        });
        if models.len() >= MAX_MODELS {
            break;
        }
    }
    models
}

/// Asks the server which models it serves. The error text is for the settings screen.
pub async fn discover_models(base_url: &str, key: Option<&str>) -> anyhow::Result<Vec<LocalModel>> {
    let base = normalize_base_url(base_url)?;
    let url: reqwest::Url = format!("{base}/models").parse()?;
    let client = crate::transport::client_for(&url, DISCOVERY_TIMEOUT)?;
    let mut request = client.get(url).timeout(DISCOVERY_TIMEOUT);
    if let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) {
        let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| anyhow!("API キーに使えない文字が含まれています"))?;
        value.set_sensitive(true);
        request = request.header(AUTHORIZATION, value);
    }
    let mut response = request
        .send()
        .await
        .map_err(|_| anyhow!("{base} に接続できませんでした。サーバーが起動しているか確認してください"))?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        bail!("サーバーが認証を求めています。API キーを入力してください");
    }
    if !status.is_success() {
        bail!(
            "モデル一覧を取得できませんでした（HTTP {}）。URL が …/v1 で終わっているか確認してください",
            status.as_u16()
        );
    }
    let unreadable = || anyhow!("モデル一覧の応答を読めませんでした。OpenAI 互換の URL（…/v1）を指定してください");
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unreadable())? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_LIST_BYTES {
            return Err(unreadable());
        }
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
    let models = parse_model_list(&body);
    if models.is_empty() {
        bail!("サーバーにモデルがありません。先にモデルを読み込んでください（例: ollama pull qwen3）");
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn normalizes_base_urls() {
        assert_eq!(
            normalize_base_url(" http://localhost:11434/v1/// ").unwrap(),
            "http://localhost:11434/v1"
        );
        assert_eq!(normalize_base_url("https://host/v1?x=1#y").unwrap(), "https://host/v1");
        assert!(normalize_base_url("localhost:11434").is_err());
        assert!(normalize_base_url("http://user:pw@host/v1").is_err());
        assert!(normalize_base_url("").is_err());
    }

    #[test]
    fn reads_the_list_shapes_of_each_server() {
        let models = parse_model_list(&json!({ "data": [
            { "id": "qwen3:8b" },
            { "id": "vllm", "max_model_len": 65536, "max_output_tokens": 70000 },
            { "id": "llama.gguf", "owned_by": "llamacpp", "meta": { "n_ctx": 8192, "n_ctx_train": 131072 } },
            { "id": "qwen3:8b" },
            { "id": "has space" },
        ] }));
        assert_eq!(models.len(), 3);
        assert_eq!(models[1].context_window, Some(65536));
        assert_eq!(models[1].max_tokens, None, "a limit above the window is ignored");
        assert_eq!(models[2].context_window, Some(8192));
        assert!(models[2].timings_per_token);
        assert!(!models[0].timings_per_token);
        assert_eq!(parse_model_list(&json!({ "models": ["a", { "name": "b" }] })).len(), 2);
        assert_eq!(
            parse_model_list(&json!({ "models": { "org/m": { "context_length": 4096 } } }))[0].id,
            "org/m"
        );
        assert!(parse_model_list(&json!([])).is_empty());
    }

    #[test]
    fn infers_reply_budget_from_context_only_without_a_reported_limit() {
        let model = |context_window, max_tokens| LocalModel {
            id: "m".into(),
            context_window,
            max_tokens,
            timings_per_token: false,
        };
        assert_eq!(model(None, None).max_output(), 8192);
        assert_eq!(model(Some(2048), None).max_output(), 1024);
        assert_eq!(model(Some(16384), None).max_output(), 4096);
        assert_eq!(model(Some(32_768), None).max_output(), 8_192);
        assert_eq!(model(Some(65_536), None).max_output(), 16_384);
        assert_eq!(model(Some(131_072), None).max_output(), 32_768);
        assert_eq!(model(Some(1_000_000), None).max_output(), 32_768);
        assert_eq!(model(Some(262_144), Some(4096)).max_output(), 4096);
        assert_eq!(model(Some(32768), Some(30000)).max_output(), 8192);
        assert_eq!(model(Some(1_000_000), Some(384_000)).max_output(), 384_000);
    }
}
