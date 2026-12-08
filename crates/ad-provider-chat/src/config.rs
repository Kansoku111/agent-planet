//! Everything that differs between OpenAI-compatible endpoints is data here, so
//! another endpoint needs settings rather than code.
//!
//! [`ChatConfig`] is serializable and holds no secrets: the API key is passed
//! separately as an [`ApiKey`], so saving a configuration can never persist it.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Which request field carries the reply budget.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    #[default]
    MaxTokens,
    MaxCompletionTokens,
    /// Send no limit and let the server decide.
    Omit,
}

/// The parameter that switches thinking on and off. The effort level is a
/// separate switch ([`Compat::reasoning_effort`]) because endpoints combine
/// them differently.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingParam {
    /// No on/off parameter.
    #[default]
    None,
    /// `thinking: {"type": "enabled" | "disabled"}` (DeepSeek).
    Deepseek,
    /// `enable_thinking: bool` (Qwen).
    Qwen,
    /// `chat_template_kwargs: {"enable_thinking": bool, "preserve_thinking": true}`.
    QwenChatTemplate,
}

/// How earlier reasoning of the same model is sent back.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningReplay {
    /// In the field it arrived in (`reasoning_content`, `reasoning`, `reasoning_text`).
    #[default]
    SameField,
    /// Always as `reasoning_content`, whatever field it arrived in.
    ReasoningContent,
    Never,
}

/// Wire dialect of one model.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Compat {
    pub max_tokens_field: MaxTokensField,
    pub thinking: ThinkingParam,
    /// Whether `reasoning_effort` is sent.
    pub reasoning_effort: bool,
    /// Effort level → value on the wire. A level mapped to `null` is one the
    /// model does not offer: asking for it is an error rather than a silent
    /// change of level (the previous app rejected it too). A level that is not
    /// listed is sent as is. The `"off"` entry is the `reasoning_effort` value
    /// that disables reasoning, for endpoints without a [`ThinkingParam`].
    pub effort_map: BTreeMap<String, Option<String>>,
    pub reasoning_replay: ReasoningReplay,
    /// Replay only the last this many characters of each earlier reasoning text (`None`: all of it).
    /// A local 35B model shown its own earlier plans of 20k+ characters wrote another one before
    /// almost every call, reaching its thinking budget again and again; shown their last 400
    /// characters it thought about 150 tokens a call, as without PTC (2026-12-08). The kept part
    /// starts at a sentence (else a word) with no mark of the cut, and a thought already sent
    /// earlier in the same request is left out. Both depend only on the messages before, so a
    /// growing conversation keeps its prefix for the server's cache.
    pub reasoning_replay_chars: Option<usize>,
    /// DeepSeek rejects a thinking-mode history whose assistant messages lack
    /// `reasoning_content`; an empty one is added where none is known.
    pub require_reasoning_content: bool,
    /// Ask for usage with `stream_options.include_usage`.
    pub stream_usage: bool,
    /// Send `store: false` (OpenAI itself; other servers may reject the field).
    pub store_false: bool,
    /// Send the system prompt with the `developer` role while reasoning.
    pub developer_role: bool,
    /// Tool results carry `name` as well as `tool_call_id`.
    pub tool_result_name: bool,
    /// Some servers refuse a user message directly after a tool result.
    pub assistant_after_tool_result: bool,
    /// Send `tools: []` when the history has tool calls but no tool is offered
    /// (some proxies require the field).
    pub empty_tools_with_history: bool,
    /// A stream that ends without `finish_reason` was cut off. Turn off only for
    /// a server that never sends one.
    pub require_finish_reason: bool,
    /// Send the session id as `prompt_cache_key`.
    pub prompt_cache_key: bool,
    /// Whether the endpoint takes image parts. Images are sent only when this
    /// and `ModelRef::supports_images` are both true.
    pub images: bool,
}

impl Default for Compat {
    /// The plain dialect that self-hosted servers speak.
    fn default() -> Self {
        Compat {
            max_tokens_field: MaxTokensField::MaxTokens,
            thinking: ThinkingParam::None,
            reasoning_effort: false,
            effort_map: BTreeMap::new(),
            reasoning_replay: ReasoningReplay::SameField,
            reasoning_replay_chars: None,
            require_reasoning_content: false,
            stream_usage: true,
            store_false: false,
            developer_role: false,
            tool_result_name: false,
            assistant_after_tool_result: false,
            empty_tools_with_history: true,
            require_finish_reason: true,
            prompt_cache_key: false,
            images: true,
        }
    }
}

/// Per-model differences from the endpoint's [`Compat`]; unset fields keep it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CompatOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<MaxTokensField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<bool>,
    /// Replaces the whole map.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_map: Option<BTreeMap<String, Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<ReasoningReplay>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_replay_chars: Option<Option<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_reasoning_content: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_usage: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_false: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub developer_role: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result_name: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistant_after_tool_result: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_tools_with_history: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_finish_reason: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
}

impl CompatOverride {
    pub fn apply(&self, base: &Compat) -> Compat {
        let mut compat = base.clone();
        macro_rules! take {
            ($($field:ident),*) => {$(
                if let Some(value) = &self.$field {
                    compat.$field = value.clone();
                }
            )*};
        }
        take!(
            max_tokens_field,
            thinking,
            reasoning_effort,
            effort_map,
            reasoning_replay,
            reasoning_replay_chars,
            require_reasoning_content,
            stream_usage,
            store_false,
            developer_role,
            tool_result_name,
            assistant_after_tool_result,
            empty_tools_with_history,
            require_finish_reason,
            prompt_cache_key,
            images
        );
        compat
    }
}

/// Automatic retries of one request. A request is only retried while nothing of
/// the reply has reached the caller, so output is never duplicated.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
    /// 0.1 spreads each delay by ±10%.
    pub jitter: f64,
    /// A server that asks (`retry-after`) for a longer wait than this ends the
    /// request with an error instead of a long silent sleep.
    pub max_server_delay_ms: u64,
    /// Retry only a failure that says how long to wait (`retry-after` or
    /// `retry-after-ms`); every other one is the caller's. For a caller with its
    /// own retry loop, so that the two counts do not multiply.
    pub require_retry_after: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 5,
            initial_delay_ms: 500,
            max_delay_ms: 10_000,
            jitter: 0.1,
            max_server_delay_ms: 60_000,
            require_retry_after: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Timeouts {
    pub connect_ms: u64,
    /// Longest silence while waiting for the response or for more of it. Any
    /// received byte counts, including the `: keep-alive` comments DeepSeek
    /// sends while a request is queued.
    pub idle_ms: u64,
    /// Shorter limit once `finish_reason` has arrived and only usage and
    /// `[DONE]` are left; the reply counts as complete when it passes.
    pub finish_grace_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            connect_ms: 30_000,
            idle_ms: 300_000,
            finish_grace_ms: 10_000,
        }
    }
}

/// One endpoint: where requests go and how to speak to it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ChatConfig {
    /// `ModelRef::provider` of the models served here.
    pub id: String,
    /// Shown at the start of error messages.
    pub name: String,
    /// Root the `/chat/completions` path is appended to.
    pub base_url: String,
    /// Fail before sending when no key is available.
    pub api_key_required: bool,
    /// Extra request headers. Not for secrets (this struct gets saved).
    pub headers: BTreeMap<String, String>,
    /// Headers that carry `StreamOptions::session_id` (sticky routing).
    pub session_headers: Vec<String>,
    pub compat: Compat,
    /// Differences per model id.
    pub models: BTreeMap<String, CompatOverride>,
    pub retry: RetryPolicy,
    pub timeouts: Timeouts,
}

impl ChatConfig {
    /// The dialect used for one model.
    pub fn compat_for(&self, model_id: &str) -> Compat {
        match self.models.get(model_id) {
            Some(over) => over.apply(&self.compat),
            None => self.compat.clone(),
        }
    }
}

/// Where the API key comes from. It is asked for on every request, so a key
/// saved while the app runs is used by the next request.
#[derive(Clone, Default)]
pub struct ApiKey(Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>);

impl ApiKey {
    pub fn none() -> Self {
        ApiKey(None)
    }

    pub fn fixed(key: impl Into<String>) -> Self {
        let key = key.into();
        ApiKey::resolver(move || Some(key.clone()))
    }

    pub fn resolver(f: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        ApiKey(Some(Arc::new(f)))
    }

    /// The key without surrounding whitespace; `None` when there is none.
    pub(crate) fn get(&self) -> Option<String> {
        let key = self.0.as_ref()?()?;
        let key = key.trim();
        (!key.is_empty()).then(|| key.to_owned())
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "ApiKey(<hidden>)"
        } else {
            "ApiKey(none)"
        })
    }
}
