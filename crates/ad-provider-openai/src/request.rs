//! Builds the Responses request body.
//!
//! The shape is what the old app put on the wire: pi-ai's `openai-responses`
//! conversion followed by `server/siwc-request.js`. The body is built from
//! known fields only, so nothing a catalog or a caller carries along (such as
//! pi-ai's `allowedFallbackModels` → `fallbacks`, which would let the service
//! answer with another model) can reach the request.

use std::collections::HashSet;

use ad_core::{
    AssistantMessage, ContentBlock, Context, Message, ModelRef, StopReason, StreamOptions, ToolSpec,
};
use serde_json::{Value, json};

use crate::state::{API, ProviderState, TimingItem, is_deadline_item, is_timing_item};

/// The namespace ChatGPT requires around local tools.
pub const TOOL_NAMESPACE: &str = "agent_desk";
const TOOL_NAMESPACE_DESCRIPTION: &str = "Agent Planet local tools";
/// The efforts ChatGPT models take, lowest first.
const CHATGPT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// `ModelRef.reasoning` value that turns on persistent reasoning (an API-key
/// beta of one model; see [`PERSISTENT_MODEL`]). It is not an effort level.
pub const PERSISTENT: &str = "persistent";
/// The only model persistent reasoning is sent for. The catalog names it too, so
/// both use this constant.
pub const PERSISTENT_MODEL: &str = "gpt-6.3-astra";
/// The only deadline the service accepts.
const PERSISTENT_DEADLINE: &str = "24h";
/// The service rejects a smaller `max_output_tokens`.
const MIN_OUTPUT_TOKENS: u64 = 16;
const MAX_CACHE_KEY_CHARS: usize = 64;
const NO_VISION_USER: &str = "(image omitted: model does not support images)";
const NO_VISION_TOOL: &str = "(tool image omitted: model does not support images)";
const NO_RESULT: &str = "No result provided";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// An OpenAI API key, billed per token.
    ApiKey,
    /// The ChatGPT subscription (official Sign in with ChatGPT).
    ChatGpt,
}

/// The effort to send to a ChatGPT model. With the model's supported list
/// (`extra.reasoning_efforts`) an unsupported level becomes the highest
/// supported one below it, as before. Without the list a known level is sent as
/// chosen rather than lowered on a guess. `off`, `none`, `minimal`, unknown
/// and unset become the lowest level, never an unsupported `none`.
pub(crate) fn chatgpt_effort(effort: Option<&str>, supported: &[String]) -> String {
    let rank = |level: &str| CHATGPT_EFFORTS.iter().position(|known| *known == level);
    let mut supported: Vec<&str> = supported
        .iter()
        .map(String::as_str)
        .filter(|l| rank(l).is_some())
        .collect();
    supported.sort_by_key(|level| rank(level));
    supported.dedup();
    let requested = effort.and_then(rank);
    if supported.is_empty() {
        return CHATGPT_EFFORTS[requested.unwrap_or(0)].to_owned();
    }
    let chosen = requested.and_then(|requested| {
        supported
            .iter()
            .rev()
            .find(|level| rank(level).is_some_and(|r| r <= requested))
    });
    chosen.copied().unwrap_or(supported[0]).to_owned()
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn cache_key(session_id: &str) -> String {
    session_id.chars().take(MAX_CACHE_KEY_CHARS).collect()
}

/// Whether the request asks for persistent reasoning. That is only valid for
/// the API-key route and the one model that has it; anything else is refused
/// rather than sent with a different effort.
fn is_persistent(route: Route, model: &ModelRef) -> anyhow::Result<bool> {
    if model.reasoning.as_deref() != Some(PERSISTENT) {
        return Ok(false);
    }
    anyhow::ensure!(
        route == Route::ApiKey,
        "この ChatGPT 接続では持続モード（persistent）を使えません。GP で対応モデルを選んでください。"
    );
    anyhow::ensure!(
        model.id == PERSISTENT_MODEL,
        "{} は持続モード（persistent）に対応していません。対象は {PERSISTENT_MODEL} です。",
        model.id
    );
    Ok(true)
}

/// The request body. `options.extra` may carry `reasoning_efforts` (the levels
/// the model supports), `reasoning_summary` and `tool_choice`; other keys are
/// ignored.
pub(crate) fn build_body(
    route: Route,
    model: &ModelRef,
    context: &Context,
    options: &StreamOptions,
) -> anyhow::Result<Value> {
    let persistent = is_persistent(route, model)?;
    // Every ChatGPT model reasons. With an API key, no effort means the model
    // may not reason at all, and would reject the reasoning fields. Persistent
    // reasoning is set up without any effort.
    let effort = match route {
        _ if persistent => None,
        Route::ChatGpt => Some(chatgpt_effort(
            model.reasoning.as_deref(),
            &string_list(&options.extra["reasoning_efforts"]),
        )),
        Route::ApiKey => model
            .reasoning
            .as_deref()
            .map(|e| if e == "off" { "none" } else { e }.to_owned()),
    };
    let instruction_role = if effort.is_some() || persistent {
        "developer"
    } else {
        "system"
    };

    let mut input = Vec::new();
    if !context.system_prompt.is_empty() {
        input.push(json!({ "role": instruction_role, "content": context.system_prompt }));
    }
    push_messages(&mut input, model, &context.messages, persistent);

    let mut body = json!({
        "model": model.id,
        "input": input,
        "stream": true,
        "store": false,
    });
    if let Some(session) = options.session_id.as_deref().filter(|s| !s.is_empty()) {
        body["prompt_cache_key"] = json!(cache_key(session));
    }
    let mut tool_list = tools(route, &context.tools);
    // The hosted clock is how the model reads the deadline; it needs no result.
    if persistent {
        tool_list.push(json!({ "type": "clock" }));
    }
    if !tool_list.is_empty() {
        body["tools"] = Value::Array(tool_list);
    }
    if let Some(choice) = options.extra.get("tool_choice").filter(|v| !v.is_null()) {
        body["tool_choice"] = choice.clone();
    }
    if persistent {
        let mut reasoning =
            json!({ "experimental": { "persistent": { "deadline": PERSISTENT_DEADLINE } } });
        // The guide does not mention summaries, so one is only asked for when
        // the caller does.
        if let Some(summary) = options.extra["reasoning_summary"]
            .as_str()
            .filter(|s| *s != "none")
        {
            reasoning["summary"] = json!(summary);
        }
        body["reasoning"] = reasoning;
        // With `store: false` this is the only way reasoning can be sent back.
        body["include"] = json!(["reasoning.encrypted_content"]);
    } else if let Some(effort) = effort {
        let mut reasoning = json!({ "effort": effort });
        if effort != "none" {
            let requested = options.extra["reasoning_summary"].as_str();
            // The old app asked for a summary whenever a level was chosen.
            let summary = requested.or_else(|| model.reasoning.is_some().then_some("auto"));
            if let Some(summary) = summary.filter(|s| *s != "none") {
                reasoning["summary"] = json!(summary);
            }
            // With `store: false` this is the only way reasoning can be sent
            // back on the next request.
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        body["reasoning"] = reasoning;
    }
    // ChatGPT rejects these two (siwc-request.js, SIWC_UNSUPPORTED_FIELDS).
    if route == Route::ApiKey {
        if let Some(max) = options.max_tokens {
            body["max_output_tokens"] = json!(max.max(MIN_OUTPUT_TOKENS));
        }
        if let Some(temperature) = options.temperature {
            body["temperature"] = json!(temperature);
        }
    }
    Ok(body)
}

fn tools(route: Route, specs: &[ToolSpec]) -> Vec<Value> {
    if specs.is_empty() {
        return Vec::new();
    }
    let functions: Vec<Value> = specs
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                // Left out, the service may make optional arguments required,
                // and a model then fills in ones that ask for more access.
                "strict": false,
            })
        })
        .collect();
    match route {
        Route::ApiKey => functions,
        Route::ChatGpt => vec![json!({
            "type": "namespace",
            "name": TOOL_NAMESPACE,
            "description": TOOL_NAMESPACE_DESCRIPTION,
            "tools": functions,
        })],
    }
}

/// A tool call id as the service accepts it, and the item id that a pi-style
/// `call_id|item_id` (imported history) carries.
fn split_call_id(id: &str) -> (String, Option<&str>) {
    let (call, item) = match id.split_once('|') {
        Some((call, item)) => (call, Some(item)),
        None => (id, None),
    };
    let mut clean: String = call
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.len() > 64 {
        clean = format!("{}_{:016x}", &clean[..47], fnv1a(call));
    }
    (clean, item)
}

/// A stable short name for an id that is too long (not security relevant).
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn image_part(media_type: &str, data: &str) -> Value {
    json!({ "type": "input_image", "detail": "auto", "image_url": format!("data:{media_type};base64,{data}") })
}

fn user_content(model: &ModelRef, content: &[ContentBlock]) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut omitted = false;
    for block in content {
        match block {
            ContentBlock::Text { text } => {
                parts.push(json!({ "type": "input_text", "text": text }))
            }
            ContentBlock::Image { media_type, data } if model.supports_images => {
                parts.push(image_part(media_type, data));
            }
            // One note for a run of images.
            ContentBlock::Image { .. } => {
                if !omitted {
                    parts.push(json!({ "type": "input_text", "text": NO_VISION_USER }));
                }
                omitted = true;
                continue;
            }
            ContentBlock::Thinking { .. } | ContentBlock::ToolCall { .. } => {}
        }
        omitted = false;
    }
    parts
}

fn tool_output(model: &ModelRef, content: &[ContentBlock]) -> Value {
    let mut texts: Vec<&str> = Vec::new();
    let mut images = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text { text } => texts.push(text),
            ContentBlock::Image { media_type, data } if model.supports_images => {
                images.push(image_part(media_type, data));
            }
            ContentBlock::Image { .. } => {
                if texts.last() != Some(&NO_VISION_TOOL) {
                    texts.push(NO_VISION_TOOL);
                }
            }
            ContentBlock::Thinking { .. } | ContentBlock::ToolCall { .. } => {}
        }
    }
    let text = texts.join("\n");
    if images.is_empty() {
        return json!(if text.is_empty() {
            "(no tool output)"
        } else {
            text.as_str()
        });
    }
    if !text.is_empty() {
        images.insert(0, json!({ "type": "input_text", "text": text }));
    }
    Value::Array(images)
}

/// Calls of the last assistant message that still wait for a result.
#[derive(Default)]
struct OpenCalls(Vec<String>);

impl OpenCalls {
    /// The service rejects a call without a result, so an interrupted one gets
    /// a placeholder.
    fn close(&mut self, input: &mut Vec<Value>) {
        for call_id in self.0.drain(..) {
            input.push(
                json!({ "type": "function_call_output", "call_id": call_id, "output": NO_RESULT }),
            );
        }
    }
}

fn push_messages(input: &mut Vec<Value>, model: &ModelRef, messages: &[Message], persistent: bool) {
    let mut open = OpenCalls::default();
    let mut known_calls = HashSet::new();
    let mut needs_deadline = persistent;
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::User(user) => {
                open.close(input);
                let content = user_content(model, &user.content);
                if !content.is_empty() {
                    input.push(json!({ "role": "user", "content": content }));
                }
            }
            Message::Assistant(assistant) => {
                open.close(input);
                // An unfinished turn (reasoning without what follows it, half a
                // tool call) is rejected on replay; the model starts over.
                if matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                ) {
                    continue;
                }
                let own = own_state(model, assistant);
                // Compaction may have removed the response that set the deadline. Restore
                // it once before the first retained response, not once per tool call.
                if needs_deadline && let Some(state) = &own {
                    if state.timing.iter().any(|t| is_deadline_item(&t.item)) {
                        needs_deadline = false;
                    } else if let Some(item) = &state.carried_deadline {
                        input.push(item.clone());
                        needs_deadline = false;
                    }
                }
                for call_id in push_assistant(input, model, assistant, index, persistent, own) {
                    known_calls.insert(call_id.clone());
                    open.0.push(call_id);
                }
            }
            Message::ToolResult(result) => {
                let (call_id, _) = split_call_id(&result.tool_call_id);
                // A result whose call is not in the history (dropped with a
                // failed turn, or cut by compaction) would fail every request.
                if !known_calls.contains(&call_id) {
                    tracing::warn!(tool = %result.tool_name, "dropping a tool result without its call");
                    continue;
                }
                open.0.retain(|id| *id != call_id);
                let output = tool_output(model, &result.content);
                input.push(
                    json!({ "type": "function_call_output", "call_id": call_id, "output": output }),
                );
            }
        }
    }
    open.close(input);
}

/// What a message's provider state says, when it is this route's and this
/// model's own: item ids and encrypted reasoning only mean something to them.
fn own_state(model: &ModelRef, message: &AssistantMessage) -> Option<ProviderState> {
    let same_model = message.provider == model.provider && message.model == model.id;
    let mut state = message
        .provider_state
        .as_ref()
        .filter(|_| same_model)
        .and_then(ProviderState::read)
        .filter(|state| state.api == API)?;
    // The state is saved data that is sent to the service as it is, so only
    // the item types this provider writes may come out of it.
    state.timing.retain(|t| is_timing_item(&t.item));
    state.carried_deadline = state.carried_deadline.filter(is_deadline_item);
    Some(state)
}

/// The last `reasoning_deadline` item of a request's input.
pub(crate) fn last_deadline(input: &Value) -> Option<Value> {
    input
        .as_array()?
        .iter()
        .rev()
        .find(|item| is_deadline_item(item))
        .cloned()
}

/// A stored reasoning item that can be sent back without the service having
/// stored it.
fn replayable_reasoning(signature: &str) -> Option<Value> {
    let item: Value = serde_json::from_str(signature).ok()?;
    let usable = item["type"] == "reasoning"
        && item["encrypted_content"]
            .as_str()
            .is_some_and(|c| !c.is_empty());
    usable.then_some(item)
}

/// Appends one assistant message and returns the ids of its tool calls.
fn push_assistant(
    input: &mut Vec<Value>,
    model: &ModelRef,
    message: &AssistantMessage,
    index: usize,
    persistent: bool,
    own: Option<ProviderState>,
) -> Vec<String> {
    // Item ids and encrypted reasoning only mean something to the route and
    // model that produced them.
    let same_model = message.provider == model.provider && message.model == model.id;
    // The service pairs a call's item id with the reasoning item before it, so
    // when a reasoning item cannot be sent the call ids go without item ids.
    let lost_reasoning = message.content.iter().any(|block| {
        matches!(block, ContentBlock::Thinking { signature, .. }
            if signature.as_deref().and_then(replayable_reasoning).is_none())
    });
    // Timing items only go back while persistent reasoning is on: without the
    // clock tool and the setting, the service has no place for them.
    let mut timing: &[TimingItem] = match &own {
        Some(state) if persistent => &state.timing,
        _ => &[],
    };
    let mut calls = Vec::new();
    let mut text_number = 0;
    for (position, block) in message.content.iter().enumerate() {
        // Each item goes back right before the block it preceded.
        while let Some((first, rest)) = timing.split_first()
            && first.before <= position
        {
            input.push(first.item.clone());
            timing = rest;
        }
        match block {
            ContentBlock::Thinking { text, signature } => {
                if same_model {
                    input.extend(signature.as_deref().and_then(replayable_reasoning));
                } else if !text.trim().is_empty() {
                    // Another model's reasoning is kept as plain text.
                    let id = format!("msg_ad_{index}_r{}", input.len());
                    input.push(assistant_text(&id, text, None));
                }
            }
            ContentBlock::Text { text } => {
                let saved = own.as_ref().and_then(|s| s.texts.get(text_number));
                let id = saved
                    .and_then(|meta| meta.id.clone())
                    .filter(|id| !id.is_empty() && id.len() <= 64)
                    .unwrap_or_else(|| format!("msg_ad_{index}_{text_number}"));
                text_number += 1;
                input.push(assistant_text(
                    &id,
                    text,
                    saved.and_then(|meta| meta.phase.as_deref()),
                ));
            }
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => {
                let (call_id, _) = split_call_id(id);
                let saved = own.as_ref().and_then(|s| s.tool_calls.get(id));
                // The service's own spelling keeps the prompt prefix identical,
                // as long as the arguments still mean the same.
                let raw = saved
                    .and_then(|meta| meta.arguments.as_deref())
                    .filter(|raw| {
                        serde_json::from_str::<Value>(raw).is_ok_and(|v| v == *arguments)
                    });
                let arguments = match (raw, arguments) {
                    (Some(raw), _) => raw.to_owned(),
                    // Arguments that never parsed are kept as the model wrote them.
                    (None, Value::String(text)) => text.clone(),
                    (None, value) => value.to_string(),
                };
                let mut call = json!({ "type": "function_call", "call_id": call_id, "name": name, "arguments": arguments });
                if let Some(meta) = saved {
                    if let Some(item_id) = meta
                        .item_id
                        .as_deref()
                        .filter(|i| i.starts_with("fc_") && !lost_reasoning)
                    {
                        call["id"] = json!(item_id);
                    }
                    if let Some(namespace) = &meta.namespace {
                        call["namespace"] = json!(namespace);
                    }
                }
                input.push(call);
                calls.push(call_id);
            }
            ContentBlock::Image { .. } => {}
        }
    }
    input.extend(timing.iter().map(|t| t.item.clone()));
    calls
}

fn assistant_text(id: &str, text: &str, phase: Option<&str>) -> Value {
    let mut item = json!({
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": text, "annotations": [] }],
        "status": "completed",
        "id": id,
    });
    if let Some(phase) = phase {
        item["phase"] = json!(phase);
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_follows_the_supported_list() {
        let all: Vec<String> = ["low", "medium", "high", "xhigh"]
            .map(String::from)
            .to_vec();
        assert_eq!(chatgpt_effort(Some("max"), &all), "xhigh");
        assert_eq!(chatgpt_effort(Some("high"), &all), "high");
        assert_eq!(chatgpt_effort(Some("minimal"), &all), "low");
        assert_eq!(chatgpt_effort(None, &all), "low");
        let narrow: Vec<String> = ["medium", "high"].map(String::from).to_vec();
        assert_eq!(chatgpt_effort(Some("low"), &narrow), "medium");
        // Without the list the chosen level is not lowered on a guess.
        assert_eq!(chatgpt_effort(Some("max"), &[]), "max");
        assert_eq!(chatgpt_effort(Some("none"), &[]), "low");
    }

    #[test]
    fn long_and_foreign_call_ids_are_made_valid_and_stay_distinct() {
        assert_eq!(
            split_call_id("call_abc|fc_1"),
            ("call_abc".to_owned(), Some("fc_1"))
        );
        assert_eq!(split_call_id("a.b:c").0, "a_b_c");
        let a = split_call_id(&format!("{}a", "x".repeat(80))).0;
        let b = split_call_id(&format!("{}b", "x".repeat(80))).0;
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
