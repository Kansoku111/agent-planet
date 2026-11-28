//! Builds the Messages API request body.
//!
//! The same history must serialize to the same bytes on every request: the
//! prompt cache is a prefix match, and newer models also drop thinking blocks
//! whose preceding history changed.

use ad_core::{
    AssistantMessage, ContentBlock, Context, Message, ModelRef, StopReason, StreamOptions, ToolResultMessage, ToolSpec,
};
use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::{AnthropicConfig, CacheRetention};
use crate::models::{ThinkingStyle, model_caps};

/// A [`ContentBlock::Thinking`] whose signature starts with this carries the
/// payload of a `redacted_thinking` block. Real signatures are base64, which has
/// no `:`.
pub const REDACTED_SIGNATURE_PREFIX: &str = "redacted:";

const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const MID_CONVERSATION_EFFORT_BETA: &str = "mid-conversation-output-config-2026-07-01";
const BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";

const USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const TOOL_IMAGE_PLACEHOLDER: &str = "(tool image omitted: model does not support images)";

const DEFAULT_MAX_OUTPUT: u64 = 8192;
const MIN_THINKING_BUDGET: u64 = 1024;
/// Left for the answer when thinking shares `max_tokens` with it.
const MIN_ANSWER_TOKENS: u64 = 1024;
const CONTEXT_SAFETY_TOKENS: u64 = 4096;

pub(crate) struct RequestPlan {
    pub body: Value,
    pub betas: Vec<&'static str>,
    /// Effort of this request, recorded on the reply so that later requests
    /// replay it. Set only where effort travels per message.
    pub effort: Option<String>,
}

/// The keys of [`StreamOptions::extra`] this provider reads. Others are ignored.
#[derive(Default, Deserialize)]
struct Extra {
    cache_retention: Option<CacheRetention>,
    /// Overrides what the model id implies, for compatible endpoints.
    thinking_style: Option<ThinkingStyle>,
    thinking_budget: Option<u64>,
    /// `summarized` (default) or `omitted`.
    thinking_display: Option<String>,
    /// `"auto"`, `"none"`, or the API's `tool_choice` object.
    tool_choice: Option<Value>,
}

pub(crate) fn build(
    config: &AnthropicConfig,
    model: &ModelRef,
    context: &Context,
    options: &StreamOptions,
) -> Result<RequestPlan> {
    let extra = match &options.extra {
        Value::Null => Extra::default(),
        value => Extra::deserialize(value).context("invalid Anthropic options in `extra`")?,
    };
    let caps = model_caps(&model.id);
    let style = extra.thinking_style.unwrap_or(caps.thinking);
    let first_party = config.is_first_party();
    let cache_control = match extra.cache_retention.unwrap_or(config.cache_retention) {
        CacheRetention::None => None,
        CacheRetention::Short => Some(json!({"type": "ephemeral"})),
        CacheRetention::Long => Some(json!({"type": "ephemeral", "ttl": "1h"})),
    };

    let Converted { mut messages, efforts } = convert_messages(config, model, &context.messages);
    if messages.is_empty() {
        bail!("there is no message to send");
    }
    // The breakpoint on the newest user turn lets the next request read the
    // whole conversation from the cache.
    if let (Some(cache_control), Some(last)) = (&cache_control, messages.last_mut())
        && last["role"] == "user"
        && let Some(block) = last["content"].as_array_mut().and_then(|blocks| blocks.last_mut())
    {
        block["cache_control"] = cache_control.clone();
    }

    let used_tokens = estimate_context(context);
    let mut max_tokens = clamp_to_context(
        requested_max_tokens(model, options.max_tokens),
        model.context_window,
        used_tokens,
    );
    let (level, asked_off) = reasoning_level(model.reasoning.as_deref());
    let display = extra.thinking_display.as_deref().unwrap_or("summarized");
    let per_message_effort = first_party && caps.mid_conversation_effort && style == ThinkingStyle::Adaptive;

    let mut betas = Vec::new();
    let mut thinking = None;
    let mut output_effort = None;
    let mut recorded_effort = None;
    let mut thinking_on = false;

    if per_message_effort {
        // These models always think. The top-level effort stays fixed and the
        // real one travels in `system` messages, so changing it keeps the cache.
        let unspecified = if asked_off { "low" } else { "high" };
        let active = level.as_deref().map_or(unspecified, effort_name).to_string();
        thinking = Some(json!({
            "type": "adaptive",
            "display": display,
            "block_binding": {"prefix_mismatch_behavior": "drop_block"},
        }));
        output_effort = Some("high".to_string());
        betas.extend([MID_CONVERSATION_EFFORT_BETA, BINDING_CONTROLS_BETA]);
        messages = with_effort_messages(messages, efforts, &active);
        recorded_effort = Some(active);
        thinking_on = true;
    } else if let Some(level) = level.as_deref() {
        match style {
            ThinkingStyle::Adaptive => {
                let mut config = json!({"type": "adaptive", "display": display});
                if first_party && caps.binding_controls {
                    config["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
                    betas.push(BINDING_CONTROLS_BETA);
                }
                thinking = Some(config);
                output_effort = Some(effort_name(level).to_string());
                thinking_on = true;
            }
            ThinkingStyle::Budget => {
                let wanted = match extra.thinking_budget {
                    Some(budget) => budget,
                    None => default_budget(level)?,
                };
                // The budget comes on top of the requested output, as far as
                // the model and the context allow.
                let mut total = max_tokens.saturating_add(wanted);
                if model.max_output > 0 {
                    total = total.min(model.max_output);
                }
                let total = clamp_to_context(total, model.context_window, used_tokens);
                let budget = wanted.min(total.saturating_sub(MIN_ANSWER_TOKENS));
                if budget >= MIN_THINKING_BUDGET {
                    max_tokens = total;
                    thinking = Some(json!({
                        "type": "enabled",
                        "budget_tokens": budget,
                        "display": display,
                    }));
                    betas.push(INTERLEAVED_THINKING_BETA);
                    thinking_on = true;
                } else {
                    tracing::warn!(max_tokens = total, "no room for a thinking budget; thinking is off");
                }
            }
        }
    } else if caps.known && caps.can_disable {
        thinking = Some(json!({"type": "disabled"}));
    } else if asked_off && caps.known && style == ThinkingStyle::Adaptive {
        // Thinking cannot be turned off here, so "off" means as little as the
        // model allows rather than its (costlier) default.
        output_effort = Some("low".to_string());
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(model.id));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), json!(true));
    body.insert("messages".into(), Value::Array(messages));
    if !context.system_prompt.trim().is_empty() {
        let mut block = json!({"type": "text", "text": context.system_prompt});
        if let Some(cache_control) = &cache_control {
            block["cache_control"] = cache_control.clone();
        }
        body.insert("system".into(), json!([block]));
    }
    if !context.tools.is_empty() {
        let tools = convert_tools(&context.tools, first_party, cache_control.as_ref());
        body.insert("tools".into(), Value::Array(tools));
        match extra.tool_choice {
            Some(Value::String(kind)) => {
                body.insert("tool_choice".into(), json!({"type": kind}));
            }
            Some(choice @ Value::Object(_)) => {
                body.insert("tool_choice".into(), choice);
            }
            Some(other) => bail!("invalid tool_choice: {other}"),
            None => {}
        }
    }
    if let Some(thinking) = thinking {
        body.insert("thinking".into(), thinking);
    }
    if let Some(effort) = output_effort {
        body.insert("output_config".into(), json!({"effort": effort}));
    }
    if let Some(temperature) = options.temperature
        && !thinking_on
        && caps.supports_temperature
    {
        // Widening an f32 as is would send 0.2 as 0.20000000298023224.
        let rounded = (f64::from(temperature) * 10_000.0).round() / 10_000.0;
        body.insert("temperature".into(), json!(rounded));
    }

    Ok(RequestPlan {
        body: Value::Object(body),
        betas,
        effort: recorded_effort,
    })
}

/// Removes every thinking block from the history of a built request. Returns
/// false when there was none, so the caller does not resend the same body.
pub(crate) fn strip_thinking(body: &mut Value) -> bool {
    let Some(messages) = body["messages"].as_array_mut() else {
        return false;
    };
    let mut removed = false;
    messages.retain_mut(|message| {
        if message["role"] != "assistant" {
            return true;
        }
        let Some(blocks) = message["content"].as_array_mut() else {
            return true;
        };
        let before = blocks.len();
        blocks.retain(|b| b["type"] != "thinking" && b["type"] != "redacted_thinking");
        removed |= blocks.len() != before;
        !blocks.is_empty()
    });
    removed
}

// ---------------------------------------------------------------- messages

struct Converted {
    messages: Vec<Value>,
    /// Position in `messages` and effort of each earlier reply that recorded one.
    efforts: Vec<(usize, String)>,
}

/// Keeps every `tool_use` answered by a `tool_result` in the next user message,
/// which the API requires, whatever shape the history is in.
#[derive(Default)]
struct ToolRound {
    unanswered: Vec<String>,
    results: Vec<Value>,
}

impl ToolRound {
    fn close(&mut self, messages: &mut Vec<Value>) {
        for id in self.unanswered.drain(..) {
            self.results.push(json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": "No result provided",
                "is_error": true,
            }));
        }
        if !self.results.is_empty() {
            let results = std::mem::take(&mut self.results);
            messages.push(json!({"role": "user", "content": results}));
        }
    }
}

fn convert_messages(config: &AnthropicConfig, model: &ModelRef, history: &[Message]) -> Converted {
    let mut messages = Vec::new();
    let mut efforts = Vec::new();
    let mut round = ToolRound::default();
    for message in history {
        match message {
            Message::ToolResult(result) => {
                let id = tool_id(&result.tool_call_id);
                match round.unanswered.iter().position(|open| *open == id) {
                    Some(at) => {
                        round.unanswered.remove(at);
                        round.results.push(tool_result(&id, result, model.supports_images));
                    }
                    // Its call is not sent, for example because that reply was cut off.
                    None => tracing::debug!(tool = %result.tool_name, "dropping a tool result without a call"),
                }
            }
            Message::User(user) => {
                round.close(&mut messages);
                let blocks = input_blocks(&user.content, model.supports_images, USER_IMAGE_PLACEHOLDER);
                if !blocks.is_empty() {
                    messages.push(json!({"role": "user", "content": blocks}));
                }
            }
            Message::Assistant(reply) => {
                round.close(&mut messages);
                // Incomplete replies are not replayed: half a tool call or an
                // unsigned thinking block would make the API reject the request.
                if matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
                    continue;
                }
                let blocks = reply_blocks(config, model, reply);
                if blocks.is_empty() {
                    continue;
                }
                round.unanswered = blocks
                    .iter()
                    .filter(|block| block["type"] == "tool_use")
                    .filter_map(|block| block["id"].as_str().map(str::to_string))
                    .collect();
                if let Some(effort) = effort_of(reply, model) {
                    efforts.push((messages.len(), effort));
                }
                messages.push(json!({"role": "assistant", "content": blocks}));
            }
        }
    }
    round.close(&mut messages);
    Converted { messages, efforts }
}

/// Content of a user message or tool result. Empty text blocks are rejected by
/// the API, so they are left out.
fn input_blocks(content: &[ContentBlock], supports_images: bool, placeholder: &str) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                blocks.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Image { media_type, data } if supports_images => {
                blocks.push(json!({
                    "type": "image",
                    "source": {"type": "base64", "media_type": media_type, "data": data},
                }));
            }
            // Several images in a row get one placeholder.
            ContentBlock::Image { .. } if blocks.last().is_none_or(|b| b["text"] != placeholder) => {
                blocks.push(json!({"type": "text", "text": placeholder}));
            }
            _ => {}
        }
    }
    blocks
}

fn tool_result(id: &str, result: &ToolResultMessage, supports_images: bool) -> Value {
    let mut blocks = input_blocks(&result.content, supports_images, TOOL_IMAGE_PLACEHOLDER);
    let content = if blocks.iter().any(|b| b["type"] == "image") {
        if blocks.iter().all(|b| b["type"] != "text") {
            blocks.insert(0, json!({"type": "text", "text": "(see attached image)"}));
        }
        Value::Array(blocks)
    } else {
        let text: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
        // An error result must not be empty.
        if text.is_empty() {
            json!("(no output)")
        } else {
            json!(text.join("\n"))
        }
    };
    json!({"type": "tool_result", "tool_use_id": id, "content": content, "is_error": result.is_error})
}

fn reply_blocks(config: &AnthropicConfig, model: &ModelRef, reply: &AssistantMessage) -> Vec<Value> {
    // Signatures only mean something to the model that wrote them.
    let same_model = reply.provider == model.provider && reply.model == model.id;
    let mut blocks = Vec::new();
    for block in &reply.content {
        match block {
            ContentBlock::Text { text } => {
                if !text.trim().is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::Thinking { text, signature } => {
                let signature = signature.as_deref().filter(|s| !s.trim().is_empty());
                let has_text = !text.trim().is_empty();
                if let Some(data) = signature.and_then(|s| s.strip_prefix(REDACTED_SIGNATURE_PREFIX)) {
                    if same_model {
                        blocks.push(json!({"type": "redacted_thinking", "data": data}));
                    }
                } else if same_model && let Some(signature) = signature {
                    // The text may be empty (display "omitted"); the block stays.
                    blocks.push(json!({"type": "thinking", "thinking": text, "signature": signature}));
                } else if same_model && has_text && config.allow_empty_signature {
                    blocks.push(json!({"type": "thinking", "thinking": text, "signature": ""}));
                } else if has_text {
                    blocks.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::ToolCall { id, name, arguments } => {
                let input = match arguments {
                    Value::Object(_) => arguments.clone(),
                    Value::Null => json!({}),
                    // Unreadable arguments that another provider kept as text.
                    Value::String(raw) => json!({"INVALID_JSON": raw}),
                    other => json!({"INVALID_JSON": other.to_string()}),
                };
                blocks.push(json!({"type": "tool_use", "id": tool_id(id), "name": name, "input": input}));
            }
            ContentBlock::Image { .. } => {}
        }
    }
    blocks
}

fn effort_of(reply: &AssistantMessage, model: &ModelRef) -> Option<String> {
    if reply.provider != model.provider {
        return None;
    }
    let effort = reply.provider_state.as_ref()?["effort"].as_str()?;
    ["low", "medium", "high", "xhigh", "max"]
        .contains(&effort)
        .then(|| effort.to_string())
}

fn with_effort_messages(messages: Vec<Value>, efforts: Vec<(usize, String)>, active: &str) -> Vec<Value> {
    let effort_message = |effort: &str| json!({"role": "system", "content": [], "output_config": {"effort": effort}});
    let mut recorded = efforts.into_iter().peekable();
    let mut result = Vec::new();
    for (index, message) in messages.into_iter().enumerate() {
        if let Some((_, effort)) = recorded.next_if(|(at, _)| *at == index) {
            result.push(effort_message(&effort));
        }
        result.push(message);
    }
    result.push(effort_message(active));
    result
}

/// Ids written by other providers can be long or contain characters this API
/// rejects.
fn tool_id(id: &str) -> String {
    let clean: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !clean.is_empty() && clean.len() <= 64 {
        return clean;
    }
    // FNV-1a rather than the standard hasher: the result has to be the same in
    // every build, or the prompt cache breaks after an update.
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    });
    format!("{}_{hash:016x}", &clean[..clean.len().min(47)])
}

// ---------------------------------------------------------------- tools

fn convert_tools(tools: &[ToolSpec], first_party: bool, cache_control: Option<&Value>) -> Vec<Value> {
    let mut converted: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let mut value = json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": input_schema(&tool.parameters),
            });
            // Without it the API holds back each argument until it is complete,
            // so writing a large file looks like a stall.
            if first_party {
                value["eager_input_streaming"] = json!(true);
            }
            value
        })
        .collect();
    if let (Some(cache_control), Some(last)) = (cache_control, converted.last_mut()) {
        last["cache_control"] = cache_control.clone();
    }
    converted
}

fn input_schema(parameters: &Value) -> Value {
    let mut schema = parameters.as_object().cloned().unwrap_or_default();
    // The API rejects these at the top level, and some MCP servers send them.
    for combinator in ["oneOf", "anyOf", "allOf"] {
        schema.remove(combinator);
    }
    schema.insert("type".into(), json!("object"));
    if !schema.get("properties").is_some_and(Value::is_object) {
        schema.insert("properties".into(), json!({}));
    }
    Value::Object(schema)
}

// ---------------------------------------------------------------- limits

/// The requested effort, and whether thinking was explicitly turned off (as
/// opposed to nothing being said).
fn reasoning_level(reasoning: Option<&str>) -> (Option<String>, bool) {
    let level = reasoning.unwrap_or_default().trim().to_ascii_lowercase();
    match level.as_str() {
        "" => (None, false),
        "off" | "none" | "disabled" => (None, true),
        _ => (Some(level), false),
    }
}

/// The API has no `minimal`. Other names are sent as given, so that an effort
/// the model lacks is reported by the API instead of silently changed.
fn effort_name(level: &str) -> &str {
    if level == "minimal" { "low" } else { level }
}

fn default_budget(level: &str) -> Result<u64> {
    Ok(match level {
        "minimal" => 1024,
        "low" => 2048,
        "medium" => 8192,
        "high" | "xhigh" | "max" => 16_384,
        other => bail!("unknown reasoning level for a thinking budget: {other}"),
    })
}

fn requested_max_tokens(model: &ModelRef, requested: Option<u64>) -> u64 {
    match (requested, model.max_output) {
        (Some(requested), 0) => requested,
        (Some(requested), cap) => requested.min(cap),
        (None, 0) => DEFAULT_MAX_OUTPUT,
        (None, cap) => cap,
    }
}

/// Older models reject input plus `max_tokens` above the context window. The
/// floor keeps a too high estimate from cutting the reply to nothing: a real
/// overflow comes back as an error the caller can act on.
fn clamp_to_context(max_tokens: u64, context_window: u64, used: u64) -> u64 {
    if context_window == 0 {
        return max_tokens;
    }
    let room = context_window
        .saturating_sub(used.saturating_add(CONTEXT_SAFETY_TOKENS))
        .max(MIN_ANSWER_TOKENS);
    max_tokens.min(room)
}

/// Four ASCII characters or one other character (Japanese) to a token. It is
/// deliberately independent of reported usage, which describes an older and
/// larger history right after a compaction.
fn estimate_context(context: &Context) -> u64 {
    fn text(value: &str) -> u64 {
        let ascii = value.bytes().filter(u8::is_ascii).count() as u64;
        let other = value.chars().filter(|c| !c.is_ascii()).count() as u64;
        ascii.div_ceil(4) + other
    }
    fn blocks(content: &[ContentBlock]) -> u64 {
        content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text: value } | ContentBlock::Thinking { text: value, .. } => text(value),
                ContentBlock::Image { .. } => 1600,
                ContentBlock::ToolCall { name, arguments, .. } => text(name) + text(&arguments.to_string()),
            })
            .sum()
    }
    let tools: u64 = context
        .tools
        .iter()
        .map(|t| text(&t.name) + text(&t.description) + text(&t.parameters.to_string()))
        .sum();
    let messages: u64 = context
        .messages
        .iter()
        .map(|message| match message {
            Message::User(m) => blocks(&m.content),
            Message::Assistant(m) => blocks(&m.content),
            Message::ToolResult(m) => blocks(&m.content),
        })
        .sum();
    text(&context.system_prompt) + tools + messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_ids_are_valid_stable_and_distinct() {
        assert_eq!(tool_id("toolu_01AbC-x"), "toolu_01AbC-x");
        assert_eq!(tool_id("call_1|fc.2"), "call_1_fc_2");
        let first = tool_id(&format!("{}|a", "x".repeat(100)));
        let second = tool_id(&format!("{}|b", "x".repeat(100)));
        assert_eq!(first.len(), 64);
        assert_ne!(first, second);
        // Pinned: a different value would break the prompt cache across updates.
        assert_eq!(tool_id(""), "_cbf29ce484222325");
    }

    #[test]
    fn schema_is_an_object_without_top_level_combinators() {
        let schema = input_schema(&json!({"anyOf": [], "$defs": {"a": {}}, "required": ["x"]}));
        assert_eq!(
            schema,
            json!({"type": "object", "properties": {}, "$defs": {"a": {}}, "required": ["x"]})
        );
        assert_eq!(input_schema(&Value::Null), json!({"type": "object", "properties": {}}));
    }

    #[test]
    fn strip_thinking_reports_whether_anything_changed() {
        let mut body = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "q"}]},
            {"role": "assistant", "content": [{"type": "thinking"}, {"type": "text", "text": "a"}]},
            {"role": "assistant", "content": [{"type": "redacted_thinking"}]},
        ]});
        assert!(strip_thinking(&mut body));
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][1]["content"], json!([{"type": "text", "text": "a"}]));
        assert!(!strip_thinking(&mut body));
    }
}
