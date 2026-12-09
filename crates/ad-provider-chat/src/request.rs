//! Builds the Chat Completions request body.
//!
//! The history rules follow pi-ai (`openai-completions.js`,
//! `transform-messages.js`), which the previous app used for these endpoints:
//! failed turns are not replayed, every tool call gets exactly one result, and
//! another model's reasoning is replayed as ordinary text.
//!
//! Only the standard fields below and what [`Compat`] asks for are sent. In
//! particular nothing about the user, the machine, the session log or installed
//! plugins goes to any endpoint.

use std::collections::BTreeSet;

use ad_core::{
    AssistantMessage, ContentBlock, Context, Message, ModelRef, StopReason, StreamOptions, ToolResultMessage,
};
use anyhow::bail;
use serde_json::{Map, Value, json};

use crate::config::{Compat, MaxTokensField, ReasoningReplay, ThinkingParam};
use crate::raw_calls::trailing_calls;

/// `AssistantMessage::provider_state` key naming the field reasoning came in.
pub(crate) const REASONING_FIELD_KEY: &str = "reasoning_field";
pub(crate) const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

const USER_IMAGE_OMITTED: &str = "(image omitted: model does not support images)";
const TOOL_IMAGE_OMITTED: &str = "(tool image omitted: model does not support images)";
const NO_TOOL_RESULT: &str = "No result provided";

/// Fields of `StreamOptions::extra` that are ignored: extras tune a request,
/// they do not pick another model or replace the conversation.
const PROTECTED_FIELDS: [&str; 3] = ["model", "messages", "stream"];

/// What `ModelRef::reasoning` asks for.
#[derive(Debug, PartialEq)]
enum Reasoning<'a> {
    /// Nothing chosen: send no reasoning parameter and keep the server default.
    Default,
    Off,
    Level(&'a str),
}

fn requested(model: &ModelRef) -> Reasoning<'_> {
    match model.reasoning.as_deref() {
        None | Some("") => Reasoning::Default,
        Some("off") => Reasoning::Off,
        Some(level) => Reasoning::Level(level),
    }
}

pub(crate) fn build_body(
    provider_id: &str,
    compat: &Compat,
    model: &ModelRef,
    context: &Context,
    options: &StreamOptions,
) -> anyhow::Result<Value> {
    let mut body = Map::new();
    body.insert("model".into(), json!(model.id));
    body.insert(
        "messages".into(),
        Value::Array(convert_messages(provider_id, compat, model, context)),
    );
    body.insert("stream".into(), json!(true));
    if compat.stream_usage {
        body.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    if compat.store_false {
        body.insert("store".into(), json!(false));
    }
    let max_tokens_field = match compat.max_tokens_field {
        MaxTokensField::MaxTokens => Some("max_tokens"),
        MaxTokensField::MaxCompletionTokens => Some("max_completion_tokens"),
        MaxTokensField::Omit => None,
    };
    if let Some(temperature) = options.temperature {
        // f32 → shortest decimal, so 0.2 is not sent as 0.20000000298023224.
        let value: f64 = temperature.to_string().parse().unwrap_or(f64::from(temperature));
        body.insert("temperature".into(), json!(value));
    }
    if !context.tools.is_empty() {
        let tools = context
            .tools
            .iter()
            .map(|tool| {
                let parameters = if tool.parameters.is_null() {
                    json!({ "type": "object", "properties": {} })
                } else {
                    tool.parameters.clone()
                };
                json!({
                    "type": "function",
                    "function": { "name": tool.name, "description": tool.description, "parameters": parameters },
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    } else if compat.empty_tools_with_history && has_tool_history(&context.messages) {
        body.insert("tools".into(), json!([]));
    }
    if let (Some(field), Some(max)) = (max_tokens_field, reply_budget(model, &body, options)) {
        body.insert(field.into(), json!(max));
    }
    apply_reasoning(&mut body, compat, model)?;
    if compat.prompt_cache_key
        && let Some(session) = &options.session_id
    {
        let key: String = session.chars().take(64).collect();
        body.insert("prompt_cache_key".into(), json!(key));
    }
    match &options.extra {
        Value::Null => {}
        Value::Object(extra) => {
            for (key, value) in extra {
                if !PROTECTED_FIELDS.contains(&key.as_str()) {
                    body.insert(key.clone(), value.clone());
                }
            }
        }
        _ => bail!("StreamOptions::extra はオブジェクトで指定してください"),
    }
    Ok(Value::Object(body))
}

fn apply_reasoning(body: &mut Map<String, Value>, compat: &Compat, model: &ModelRef) -> anyhow::Result<()> {
    // A model configured to send nothing ignores the choice.
    if compat.thinking == ThinkingParam::None && !compat.reasoning_effort {
        return Ok(());
    }
    let (enabled, key) = match requested(model) {
        Reasoning::Default => return Ok(()),
        Reasoning::Off => (false, "off"),
        Reasoning::Level(level) => (true, level),
    };
    let mapped = compat.effort_map.get(key);
    if matches!(mapped, Some(None)) {
        bail!("モデル {} は推論レベル「{key}」に対応していません", model.id);
    }
    let wire = mapped.and_then(|value| value.clone());
    match compat.thinking {
        ThinkingParam::None => {}
        ThinkingParam::Deepseek => {
            body.insert(
                "thinking".into(),
                json!({ "type": if enabled { "enabled" } else { "disabled" } }),
            );
        }
        ThinkingParam::Qwen => {
            body.insert("enable_thinking".into(), json!(enabled));
        }
        ThinkingParam::QwenChatTemplate => {
            body.insert(
                "chat_template_kwargs".into(),
                json!({ "enable_thinking": enabled, "preserve_thinking": true }),
            );
        }
    }
    if compat.reasoning_effort {
        let effort = if enabled {
            Some(wire.unwrap_or_else(|| key.to_owned()))
        } else if compat.thinking == ThinkingParam::None {
            // Without an on/off parameter, "off" needs a wire value to say it.
            wire
        } else {
            None
        };
        if let Some(effort) = effort {
            body.insert("reasoning_effort".into(), json!(effort));
        }
    }
    Ok(())
}

// ------------------------------------------------------------ reply budget

const CONTEXT_SAFETY_TOKENS: u64 = 4096;
/// pi-ai lets the budget shrink to 1 token; a reply that short is useless and
/// hides the overflow. With this floor a full context makes the server report
/// the overflow, which compaction can act on.
const MIN_REPLY_TOKENS: u64 = 1024;
const IMAGE_TOKENS: u64 = 1200;

/// The requested reply budget, lowered when it would not fit beside the
/// conversation (some servers reject `prompt + max_tokens > context`).
fn reply_budget(model: &ModelRef, body: &Map<String, Value>, options: &StreamOptions) -> Option<u64> {
    let wanted = options.max_tokens.unwrap_or(model.max_output);
    if wanted == 0 {
        return None;
    }
    if model.context_window == 0 {
        return Some(wanted);
    }
    let available = model
        .context_window
        .saturating_sub(estimate_tokens(body) + CONTEXT_SAFETY_TOKENS);
    Some(wanted.min(available.max(MIN_REPLY_TOKENS)))
}

/// A rough size of the prompt as it is sent: 4 ASCII characters or 1 other
/// character per token (Japanese text is far denser than the usual chars/4).
/// It reads the request's messages and tools, not the history: past thinking
/// that is cut or left out of the request does not count. Counted from the
/// history, a local model's thinking, of which 400 characters were sent, made
/// the budget shrink to 2,500 tokens 11 requests before compaction
/// (2026-12-09). Past usage is not used: after compaction it describes a
/// longer history.
fn estimate_tokens(body: &Map<String, Value>) -> u64 {
    #[derive(Default)]
    struct Count {
        ascii: u64,
        other: u64,
        images: u64,
    }
    impl Count {
        fn value(&mut self, value: &Value) {
            match value {
                Value::String(text) => {
                    for c in text.chars() {
                        if c.is_ascii() { self.ascii += 1 } else { self.other += 1 }
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| self.value(item)),
                Value::Object(map) if map.get("type").and_then(Value::as_str) == Some("image_url") => {
                    self.images += 1;
                }
                Value::Object(map) => map.values().for_each(|item| self.value(item)),
                _ => {}
            }
        }
    }
    let mut count = Count::default();
    for key in ["messages", "tools"] {
        if let Some(value) = body.get(key) {
            count.value(value);
        }
    }
    count.ascii.div_ceil(4) + count.other + count.images * IMAGE_TOKENS
}

// ---------------------------------------------------------------- messages

fn has_tool_history(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::ToolResult(_) => true,
        Message::Assistant(m) => m.content.iter().any(|b| matches!(b, ContentBlock::ToolCall { .. })),
        Message::User(_) => false,
    })
}

/// One history entry after pairing tool calls with results.
enum Turn<'a> {
    User(&'a [ContentBlock]),
    Assistant(&'a AssistantMessage),
    /// Consecutive results, each with the id as it is sent.
    Results(Vec<(String, &'a str, &'a [ContentBlock])>),
}

static MISSING_RESULT: std::sync::LazyLock<Vec<ContentBlock>> =
    std::sync::LazyLock::new(|| vec![ContentBlock::text(NO_TOOL_RESULT)]);

/// Calls of the current assistant turn that still need a result, as
/// (original id, id as sent, tool name).
#[derive(Default)]
struct OpenCalls<'a>(Vec<(&'a str, String, &'a str)>);

impl<'a> OpenCalls<'a> {
    fn close(&mut self, turns: &mut Vec<Turn<'a>>) {
        for (_, sent, name) in std::mem::take(&mut self.0) {
            push_result(turns, (sent, name, MISSING_RESULT.as_slice()));
        }
    }
}

fn push_result<'a>(turns: &mut Vec<Turn<'a>>, result: (String, &'a str, &'a [ContentBlock])) {
    match turns.last_mut() {
        Some(Turn::Results(results)) => results.push(result),
        _ => turns.push(Turn::Results(vec![result])),
    }
}

fn pair_tool_calls<'a>(provider_id: &str, model: &ModelRef, messages: &'a [Message]) -> Vec<Turn<'a>> {
    let mut turns = Vec::new();
    let mut open = OpenCalls::default();
    for message in messages {
        match message {
            Message::User(m) => {
                open.close(&mut turns);
                turns.push(Turn::User(&m.content));
            }
            Message::Assistant(m) => {
                open.close(&mut turns);
                // A failed or aborted turn is incomplete; replaying it makes
                // servers reject the request.
                if matches!(m.stop_reason, StopReason::Error | StopReason::Aborted) {
                    continue;
                }
                let same = is_same_model(provider_id, model, m);
                for block in &m.content {
                    if let ContentBlock::ToolCall { id, name, .. } = block {
                        open.0.push((id.as_str(), sent_call_id(id, same), name.as_str()));
                    }
                }
                turns.push(Turn::Assistant(m));
            }
            Message::ToolResult(ToolResultMessage {
                tool_call_id,
                tool_name,
                content,
                ..
            }) => {
                // A result without a pending call (its turn was dropped, or it
                // is a duplicate) would make the request invalid.
                if let Some(at) = open.0.iter().position(|(id, _, _)| id == tool_call_id) {
                    let (_, sent, _) = open.0.remove(at);
                    push_result(&mut turns, (sent, tool_name.as_str(), content.as_slice()));
                }
            }
        }
    }
    open.close(&mut turns);
    turns
}

fn is_same_model(provider_id: &str, model: &ModelRef, message: &AssistantMessage) -> bool {
    message.provider == provider_id && message.model == model.id
}

/// Ids from other APIs can be unusable here: the Responses API joins two ids
/// with `|`, hundreds of characters long.
fn sent_call_id(id: &str, same_model: bool) -> String {
    if same_model || !id.contains('|') {
        return id.to_owned();
    }
    let clean: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    if clean.len() <= 40 {
        return clean;
    }
    // FNV-1a keeps two long ids with a shared prefix apart.
    let hash = id
        .bytes()
        .fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    format!("{}_{hash:08x}", &clean[..31])
}

fn convert_messages(provider_id: &str, compat: &Compat, model: &ModelRef, context: &Context) -> Vec<Value> {
    let images = model.supports_images && compat.images;
    let mut out = Vec::new();
    if !context.system_prompt.is_empty() {
        let reasoning = matches!(requested(model), Reasoning::Level(_));
        let role = if compat.developer_role && reasoning {
            "developer"
        } else {
            "system"
        };
        out.push(json!({ "role": role, "content": context.system_prompt }));
    }
    let mut after_tool_result = false;
    let mut replayed = BTreeSet::new();
    for turn in pair_tool_calls(provider_id, model, &context.messages) {
        match turn {
            Turn::User(content) => {
                let Some(content) = user_content(content, images) else {
                    continue;
                };
                if compat.assistant_after_tool_result && after_tool_result {
                    out.push(bridge_message());
                }
                out.push(json!({ "role": "user", "content": content }));
                after_tool_result = false;
            }
            Turn::Assistant(message) => {
                if let Some(message) = assistant_message(provider_id, compat, model, message, &mut replayed) {
                    out.push(message);
                    after_tool_result = false;
                }
            }
            Turn::Results(results) => {
                let mut attached = Vec::new();
                let mut seen = BTreeSet::new();
                for (call_id, name, content) in results {
                    if !seen.insert(call_id.clone()) {
                        continue;
                    }
                    let mut text = Vec::new();
                    let mut omitted = false;
                    let mut has_image = false;
                    for block in content {
                        match block {
                            ContentBlock::Text { text: part } => text.push(part.as_str()),
                            ContentBlock::Image { media_type, data } if images => {
                                has_image = true;
                                attached.push(image_part(media_type, data));
                            }
                            ContentBlock::Image { .. } if !omitted => {
                                omitted = true;
                                text.push(TOOL_IMAGE_OMITTED);
                            }
                            _ => {}
                        }
                    }
                    let mut text = text.join("\n");
                    if text.is_empty() {
                        text = if has_image {
                            "(see attached image)"
                        } else {
                            "(no tool output)"
                        }
                        .into();
                    }
                    let mut entry = json!({ "role": "tool", "tool_call_id": call_id, "content": text });
                    if compat.tool_result_name && !name.is_empty() {
                        entry["name"] = json!(name);
                    }
                    out.push(entry);
                }
                after_tool_result = true;
                // `tool` messages cannot hold images, so they follow in a user message.
                if !attached.is_empty() {
                    if compat.assistant_after_tool_result {
                        out.push(bridge_message());
                    }
                    let mut parts = vec![json!({ "type": "text", "text": "Attached image(s) from tool result:" })];
                    parts.append(&mut attached);
                    out.push(json!({ "role": "user", "content": parts }));
                    after_tool_result = false;
                }
            }
        }
    }
    out
}

fn bridge_message() -> Value {
    json!({ "role": "assistant", "content": "I have processed the tool results." })
}

fn image_part(media_type: &str, data: &str) -> Value {
    json!({ "type": "image_url", "image_url": { "url": format!("data:{media_type};base64,{data}") } })
}

/// A plain string unless images are attached: several self-hosted servers only
/// accept string content.
fn user_content(blocks: &[ContentBlock], images: bool) -> Option<Value> {
    let sends_image = images && blocks.iter().any(|b| matches!(b, ContentBlock::Image { .. }));
    let mut parts: Vec<Value> = Vec::new();
    let mut texts: Vec<&str> = Vec::new();
    let mut previous_omitted = false;
    for block in blocks {
        let text = match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                previous_omitted = false;
                text.as_str()
            }
            ContentBlock::Image { media_type, data } if images => {
                parts.push(image_part(media_type, data));
                continue;
            }
            ContentBlock::Image { .. } if !previous_omitted => {
                previous_omitted = true;
                USER_IMAGE_OMITTED
            }
            _ => continue,
        };
        texts.push(text);
        parts.push(json!({ "type": "text", "text": text }));
    }
    if sends_image {
        Some(Value::Array(parts))
    } else if texts.is_empty() {
        None
    } else {
        Some(Value::String(texts.join("\n")))
    }
}

/// The end of an earlier reasoning text, where its conclusion is: at most `keep` characters,
/// starting where a sentence or line starts, else where a word starts.
///
/// No mark shows the cut. Shown tails that began "…" mid-sentence, a local 35B model wrote
/// 30–95% of its own thoughts the same way, as bare fragments, and in the runs that got stuck
/// repeated one fragment a few hundred times (2026-12-08).
fn replayed_reasoning(text: &str, keep: Option<usize>) -> String {
    let Some(keep) = keep.filter(|keep| text.chars().count() > *keep) else {
        return text.to_owned();
    };
    let start = text
        .char_indices()
        .rev()
        .nth(keep.saturating_sub(1))
        .map_or(0, |(i, _)| i);
    let at = sentence_start(text, start)
        .or_else(|| word_start(text, start))
        .unwrap_or(start);
    text[at..].to_owned()
}

/// `from` when a word starts there, else the start of the next word, if any.
fn word_start(text: &str, from: usize) -> Option<usize> {
    if text[..from].chars().next_back().is_some_and(char::is_whitespace) {
        return Some(from);
    }
    let space = from + text[from..].find(char::is_whitespace)?;
    let start = text.len() - text[space..].trim_start().len();
    (start < text.len()).then_some(start)
}

/// The first place at or after `from` where a sentence or a line starts, if any text follows.
fn sentence_start(text: &str, from: usize) -> Option<usize> {
    let before = text[..from].chars().next_back().map_or(0, char::len_utf8);
    let mut chars = text[from - before..].char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|(_, n)| *n);
        let ends = match c {
            '\n' | '。' | '！' | '？' => true,
            '.' | '!' | '?' => next.is_some_and(char::is_whitespace),
            _ => false,
        };
        if !ends {
            continue;
        }
        let rest = &text[from - before + at + c.len_utf8()..];
        let start = text.len() - rest.trim_start().len();
        if start >= from && start < text.len() {
            return Some(start);
        }
    }
    None
}

fn assistant_message(
    provider_id: &str,
    compat: &Compat,
    model: &ModelRef,
    message: &AssistantMessage,
    replayed: &mut BTreeSet<String>,
) -> Option<Value> {
    let same = is_same_model(provider_id, model, message);
    let mut text = String::new();
    let mut reasoning: Vec<&str> = Vec::new();
    let mut calls = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text: part } if !part.trim().is_empty() => text.push_str(part),
            ContentBlock::Thinking { text: part, .. } if !part.trim().is_empty() => {
                if same {
                    reasoning.push(part);
                } else {
                    text.push_str(part);
                }
            }
            ContentBlock::ToolCall { id, name, arguments } => {
                // Unparsable arguments are kept as a string in the history, but
                // servers that parse them would reject every later request.
                let arguments = if arguments.is_object() {
                    arguments.to_string()
                } else {
                    "{}".to_owned()
                };
                calls.push(json!({
                    "id": sent_call_id(id, same),
                    "type": "function",
                    "function": { "name": name, "arguments": arguments },
                }));
            }
            _ => {}
        }
    }
    // Calls recovered from the reply's text go back as calls only.
    if !calls.is_empty()
        && let Some((prose, _)) = trailing_calls(&text)
    {
        text = prose.trim_end().to_owned();
    }
    let mut out = Map::new();
    out.insert("role".into(), json!("assistant"));
    let has_text = !text.is_empty();
    let content = if has_text {
        json!(text)
    } else if compat.assistant_after_tool_result {
        json!("")
    } else {
        Value::Null
    };
    out.insert("content".into(), content);
    if !reasoning.is_empty() {
        let stored = message
            .provider_state
            .as_ref()
            .and_then(|state| state.get(REASONING_FIELD_KEY))
            .and_then(Value::as_str)
            .and_then(|name| REASONING_FIELDS.iter().find(|field| **field == name).copied());
        // DeepSeek reads only `reasoning_content`, also for history whose
        // field was not recorded.
        // A budget of 0 characters sends no past thinking. Sent none, a local 35B model thought
        // a sixth as much and ran a document task in 4-6 minutes instead of 13-20, at the same
        // score; with the last 100 or 400 characters sent it thought as long as with all of it
        // (2026-12-10).
        let field = match compat.reasoning_replay {
            _ if compat.reasoning_replay_chars == Some(0) => None,
            ReasoningReplay::Never => None,
            _ if compat.require_reasoning_content => Some("reasoning_content"),
            ReasoningReplay::SameField => stored,
            ReasoningReplay::ReasoningContent => Some("reasoning_content"),
        };
        if let Some(field) = field {
            let shown = replayed_reasoning(&reasoning.join("\n"), compat.reasoning_replay_chars);
            // With tails cut, a thought already shown in this request is left out: a local
            // model shown one fragment call after call took it as its own next thought and
            // repeated it a few hundred times (2026-12-08).
            let repeat = compat.reasoning_replay_chars.is_some() && !replayed.insert(shown.clone());
            if !repeat {
                out.insert(field.into(), json!(shown));
            }
        }
    }
    if compat.require_reasoning_content && !out.contains_key("reasoning_content") {
        out.insert("reasoning_content".into(), json!(""));
    }
    // Servers refuse an assistant message with neither content nor tool calls.
    if !has_text && calls.is_empty() {
        return None;
    }
    if !calls.is_empty() {
        out.insert("tool_calls".into(), Value::Array(calls));
    }
    Some(Value::Object(out))
}
