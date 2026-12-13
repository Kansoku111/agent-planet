//! Turns Responses stream events into `ad-core` stream events and the final
//! message (pi-ai's `processResponsesStream`, plus the old app's SIWC checks).

use std::collections::{BTreeMap, HashMap};

use ad_core::{AssistantMessage, ContentBlock, ModelRef, StopReason, StreamEvent, Usage};
use serde_json::{Value, json};

use crate::error::{DEADLINE_EXCEEDED, ErrorKind, ProviderError};
use crate::request::Route;
use crate::state::{
    API, ProviderState, TextMeta, TimingItem, ToolCallMeta, is_deadline_item, is_timing_item,
    timing_from_output,
};

/// An output item that is still being received.
enum Slot {
    Reasoning {
        index: usize,
    },
    Text {
        index: usize,
    },
    Tool {
        index: usize,
        call_id: String,
        arguments: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Flow {
    More,
    /// The response ended successfully.
    Done,
}

/// The state of one response. A retried request starts with a new one.
pub(crate) struct Processor {
    route: Route,
    provider: String,
    model: String,
    content: Vec<ContentBlock>,
    slots: HashMap<u64, Slot>,
    /// Reasoning item id to block, to fill in late encrypted content.
    reasoning: HashMap<String, usize>,
    /// Text block index to its item metadata.
    texts: BTreeMap<usize, TextMeta>,
    tool_calls: BTreeMap<String, ToolCallMeta>,
    timing: Vec<TimingItem>,
    /// The last deadline the request already carried.
    prior_deadline: Option<Value>,
    usage: Usage,
    response_id: Option<String>,
    transport: Option<&'static str>,
    stop: Option<StopReason>,
}

pub(crate) fn label(route: Route) -> &'static str {
    match route {
        Route::ChatGpt => "SIWC",
        Route::ApiKey => "OpenAI",
    }
}

/// Parses finished arguments. Raw control characters inside strings (which the
/// model sometimes writes) are repaired; anything else that does not parse is
/// handed on as a string, so the tool reports it to the model instead of
/// running with guessed or empty arguments.
fn parse_arguments(text: &str) -> Value {
    if text.trim().is_empty() {
        return json!({});
    }
    if let Ok(value) = serde_json::from_str(text) {
        return value;
    }
    let mut repaired = String::with_capacity(text.len());
    let (mut quoted, mut escaped) = (false, false);
    for c in text.chars() {
        if quoted && !escaped && c < ' ' {
            match c {
                '\n' => repaired.push_str("\\n"),
                '\r' => repaired.push_str("\\r"),
                '\t' => repaired.push_str("\\t"),
                other => repaired.push_str(&format!("\\u{:04x}", other as u32)),
            }
            continue;
        }
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        }
        repaired.push(c);
    }
    serde_json::from_str(&repaired).unwrap_or_else(|_| Value::String(text.to_owned()))
}

fn joined(parts: &Value) -> String {
    let texts: Vec<&str> = parts
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["text"].as_str())
        .collect();
    texts.join("\n\n")
}

impl Processor {
    pub fn new(route: Route, model: &ModelRef) -> Self {
        Processor {
            route,
            provider: model.provider.clone(),
            model: model.id.clone(),
            content: Vec::new(),
            slots: HashMap::new(),
            reasoning: HashMap::new(),
            texts: BTreeMap::new(),
            tool_calls: BTreeMap::new(),
            timing: Vec::new(),
            prior_deadline: None,
            usage: Usage::default(),
            response_id: None,
            transport: None,
            stop: None,
        }
    }

    pub fn with_prior_deadline(mut self, deadline: Option<Value>) -> Self {
        self.prior_deadline = deadline;
        self
    }

    pub fn set_transport(&mut self, transport: &'static str) {
        self.transport = Some(transport);
    }

    /// Handles one event, appending what the consumer should see to `out`.
    pub fn handle(
        &mut self,
        event: &Value,
        out: &mut Vec<StreamEvent>,
    ) -> Result<Flow, ProviderError> {
        let kind = event["type"].as_str().unwrap_or_default();
        let output_index = event["output_index"].as_u64().unwrap_or(0);
        let delta = event["delta"].as_str().unwrap_or_default();
        match kind {
            "response.created" => {
                self.response_id = event["response"]["id"].as_str().map(str::to_owned);
            }
            "response.output_item.added" => {
                self.open_slot(output_index, &event["item"], out)?;
            }
            // A new summary part: separate it from the previous one.
            "response.reasoning_summary_part.added" => {
                if let Some(Slot::Reasoning { index }) = self.slots.get(&output_index) {
                    let index = *index;
                    if matches!(&self.content[index], ContentBlock::Thinking { text, .. } if !text.is_empty())
                    {
                        self.append_text(index, "\n\n", out);
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(Slot::Reasoning { index }) = self.slots.get(&output_index) {
                    self.append_text(*index, delta, out);
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(Slot::Text { index }) = self.slots.get(&output_index) {
                    self.append_text(*index, delta, out);
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(Slot::Tool {
                    index, arguments, ..
                }) = self.slots.get_mut(&output_index)
                {
                    arguments.push_str(delta);
                    if !delta.is_empty() {
                        out.push(StreamEvent::ToolCallDelta {
                            index: *index,
                            delta: delta.to_owned(),
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                if let (
                    Some(Slot::Tool {
                        index, arguments, ..
                    }),
                    Some(complete),
                ) = (
                    self.slots.get_mut(&output_index),
                    event["arguments"].as_str(),
                ) {
                    if let Some(rest) = complete
                        .strip_prefix(arguments.as_str())
                        .filter(|r| !r.is_empty())
                    {
                        out.push(StreamEvent::ToolCallDelta {
                            index: *index,
                            delta: rest.to_owned(),
                        });
                    }
                    *arguments = complete.to_owned();
                }
            }
            "response.output_item.done" => {
                self.close_slot(output_index, &event["item"], out)?;
            }
            "response.completed" | "response.incomplete" => {
                self.finish_response(kind, &event["response"])?;
                return Ok(Flow::Done);
            }
            "response.failed" => {
                let response = &event["response"];
                self.read_usage(&response["usage"]);
                let error = &response["error"];
                if error.is_object() {
                    let message = error["message"].as_str().unwrap_or("no message");
                    let code = error["code"].as_str().unwrap_or("unknown");
                    return Err(ProviderError::from_service("", None, Some(code), message));
                }
                let reason = response["incomplete_details"]["reason"]
                    .as_str()
                    .unwrap_or("no error details");
                return Err(ProviderError::new(
                    ErrorKind::Other,
                    format!("{} response failed: {reason}", label(self.route)),
                ));
            }
            "error" => return Err(self.stream_error(event)),
            _ => {}
        }
        Ok(Flow::More)
    }

    /// ChatGPT may send events before it refuses a request, with the HTTP
    /// status inside the event; keeping it stops a permanent 4xx from being
    /// retried as an interruption.
    fn stream_error(&self, event: &Value) -> ProviderError {
        let error = if event["error"].is_object() {
            &event["error"]
        } else {
            event
        };
        let status = event["status"]
            .as_u64()
            .filter(|s| (400..=599).contains(s))
            .map(|s| s as u16);
        let code = error["code"].as_str().unwrap_or("unknown");
        let message = error["message"].as_str().unwrap_or("provider error");
        let prefix = format!("{} stream error", label(self.route));
        ProviderError::from_service(&prefix, status, Some(code), message)
    }

    fn append_text(&mut self, index: usize, delta: &str, out: &mut Vec<StreamEvent>) {
        if delta.is_empty() {
            return;
        }
        match &mut self.content[index] {
            ContentBlock::Thinking { text, .. } => {
                text.push_str(delta);
                out.push(StreamEvent::ThinkingDelta {
                    index,
                    delta: delta.to_owned(),
                });
            }
            ContentBlock::Text { text } => {
                text.push_str(delta);
                out.push(StreamEvent::TextDelta {
                    index,
                    delta: delta.to_owned(),
                });
            }
            _ => {}
        }
    }

    /// Replaces a block's streamed text with the finished item's, first sending
    /// whatever the deltas had not delivered.
    fn finish_text(&mut self, index: usize, complete: String, out: &mut Vec<StreamEvent>) {
        let current = match &self.content[index] {
            ContentBlock::Thinking { text, .. } | ContentBlock::Text { text } => text.as_str(),
            _ => return,
        };
        if let Some(rest) = complete.strip_prefix(current).map(str::to_owned) {
            self.append_text(index, &rest, out);
        } else if let ContentBlock::Thinking { text, .. } | ContentBlock::Text { text } =
            &mut self.content[index]
        {
            *text = complete;
        }
    }

    fn open_slot(
        &mut self,
        output_index: u64,
        item: &Value,
        out: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        let index = self.content.len();
        let slot = match item["type"].as_str() {
            Some("reasoning") => {
                self.content.push(ContentBlock::Thinking {
                    text: String::new(),
                    signature: None,
                });
                Slot::Reasoning { index }
            }
            Some("message") => {
                self.content.push(ContentBlock::text(""));
                self.texts.insert(index, TextMeta::default());
                Slot::Text { index }
            }
            Some("function_call") => {
                let call_id = item["call_id"].as_str().unwrap_or_default().to_owned();
                let name = item["name"].as_str().unwrap_or_default().to_owned();
                if call_id.is_empty() || name.is_empty() {
                    return Err(ProviderError::new(
                        ErrorKind::Other,
                        format!(
                            "{} sent a tool call without an id or a name",
                            label(self.route)
                        ),
                    ));
                }
                self.content.push(ContentBlock::ToolCall {
                    id: call_id.clone(),
                    name: name.clone(),
                    arguments: Value::Null,
                });
                out.push(StreamEvent::ToolCallStart {
                    index,
                    id: call_id.clone(),
                    name,
                });
                let arguments = item["arguments"].as_str().unwrap_or_default().to_owned();
                if !arguments.is_empty() {
                    out.push(StreamEvent::ToolCallDelta {
                        index,
                        delta: arguments.clone(),
                    });
                }
                Slot::Tool {
                    index,
                    call_id,
                    arguments,
                }
            }
            // Item types this app never asks for (hosted tools, custom tools).
            _ => return Ok(()),
        };
        self.slots.insert(output_index, slot);
        Ok(())
    }

    fn close_slot(
        &mut self,
        output_index: u64,
        item: &Value,
        out: &mut Vec<StreamEvent>,
    ) -> Result<(), ProviderError> {
        if is_timing_item(item) {
            let known = item["id"]
                .as_str()
                .is_some_and(|id| self.timing.iter().any(|t| t.item["id"] == id));
            if !known {
                self.timing.push(TimingItem {
                    before: self.content.len(),
                    item: item.clone(),
                });
            }
            return Ok(());
        }
        if !self.slots.contains_key(&output_index) {
            let mut opened = item.clone();
            // The arguments are delivered below, as one final delta.
            if opened["type"] == "function_call" {
                opened["arguments"] = json!("");
            }
            self.open_slot(output_index, &opened, out)?;
        }
        let Some(slot) = self.slots.remove(&output_index) else {
            return Ok(());
        };
        match slot {
            Slot::Reasoning { index } => {
                let finished = Some(joined(&item["summary"])).filter(|s| !s.is_empty());
                if let Some(text) =
                    finished.or_else(|| Some(joined(&item["content"])).filter(|s| !s.is_empty()))
                {
                    self.finish_text(index, text, out);
                }
                if let ContentBlock::Thinking { signature, .. } = &mut self.content[index] {
                    *signature = Some(item.to_string());
                }
                if let Some(id) = item["id"].as_str() {
                    self.reasoning.insert(id.to_owned(), index);
                }
            }
            Slot::Text { index } => {
                if let Some(parts) = item["content"].as_array() {
                    let text: String = parts
                        .iter()
                        .filter_map(|p| p["text"].as_str().or_else(|| p["refusal"].as_str()))
                        .collect();
                    self.finish_text(index, text, out);
                }
                let meta = TextMeta {
                    id: item["id"].as_str().map(str::to_owned),
                    phase: item["phase"].as_str().map(str::to_owned),
                };
                self.texts.insert(index, meta);
            }
            Slot::Tool {
                index,
                call_id,
                arguments,
            } => {
                let complete = item["arguments"]
                    .as_str()
                    .filter(|a| !a.is_empty())
                    .map(str::to_owned);
                if let Some(rest) = complete
                    .as_deref()
                    .and_then(|c| c.strip_prefix(arguments.as_str()))
                    .filter(|r| !r.is_empty())
                {
                    out.push(StreamEvent::ToolCallDelta {
                        index,
                        delta: rest.to_owned(),
                    });
                }
                let raw = complete.unwrap_or(arguments);
                if let ContentBlock::ToolCall { arguments, .. } = &mut self.content[index] {
                    *arguments = parse_arguments(&raw);
                }
                self.tool_calls.insert(
                    call_id,
                    ToolCallMeta {
                        item_id: item["id"].as_str().map(str::to_owned),
                        namespace: item["namespace"].as_str().map(str::to_owned),
                        arguments: Some(raw),
                    },
                );
                out.push(StreamEvent::ToolCallEnd { index });
            }
        }
        Ok(())
    }

    fn read_usage(&mut self, usage: &Value) {
        if !usage.is_object() {
            return;
        }
        let number = |value: &Value| value.as_u64().unwrap_or(0);
        let cached = number(&usage["input_tokens_details"]["cached_tokens"]);
        let written = number(&usage["input_tokens_details"]["cache_write_tokens"]);
        self.usage = Usage {
            // The service counts cached and cache-write tokens inside the input.
            input: number(&usage["input_tokens"]).saturating_sub(cached + written),
            // Includes the reasoning tokens.
            output: number(&usage["output_tokens"]),
            cache_read: cached,
            cache_write: written,
            reasoning: number(&usage["output_tokens_details"]["reasoning_tokens"]),
        };
    }

    fn finish_response(&mut self, kind: &str, response: &Value) -> Result<(), ProviderError> {
        if let Some(id) = response["id"].as_str() {
            self.response_id = Some(id.to_owned());
        }
        self.read_usage(&response["usage"]);
        // The final output lists every item in order, so it settles where the
        // timing items belong, also when the stream did not carry them.
        let timing = timing_from_output(&response["output"]);
        if !timing.is_empty() {
            self.timing = timing;
        }
        // Some backends put the encrypted reasoning only in the final output.
        for item in response["output"].as_array().into_iter().flatten() {
            let (Some(id), Some(encrypted)) =
                (item["id"].as_str(), item["encrypted_content"].as_str())
            else {
                continue;
            };
            let Some(&index) = self.reasoning.get(id) else {
                continue;
            };
            if let ContentBlock::Thinking {
                signature: Some(signature),
                ..
            } = &mut self.content[index]
                && let Ok(mut stored) = serde_json::from_str::<Value>(signature)
                && !stored["encrypted_content"].is_string()
            {
                stored["encrypted_content"] = json!(encrypted);
                *signature = stored.to_string();
            }
        }
        let reason = response["incomplete_details"]["reason"].as_str();
        if reason == Some(DEADLINE_EXCEEDED) {
            return Err(ProviderError::deadline_exceeded());
        }
        let incomplete = kind == "response.incomplete" || response["status"] == "incomplete";
        let failed = matches!(response["status"].as_str(), Some("failed" | "cancelled"));
        if self.route == Route::ChatGpt && (incomplete || failed) {
            // ChatGPT has no output cap of ours to run into: anything but a
            // completed response is a failure.
            let detail = reason.map(|r| format!(": {r}")).unwrap_or_default();
            return Err(ProviderError::new(
                ErrorKind::Other,
                format!("SIWC stream did not complete (response.incomplete){detail}"),
            ));
        }
        if failed || (incomplete && reason != Some("max_output_tokens")) {
            let reason = reason.unwrap_or("without a provider reason");
            return Err(ProviderError::new(
                ErrorKind::Other,
                format!("OpenAI response incomplete: {reason}"),
            ));
        }
        if !self.slots.is_empty() && !incomplete {
            // An item that never finished has no complete arguments.
            if self
                .slots
                .values()
                .any(|slot| matches!(slot, Slot::Tool { .. }))
            {
                return Err(ProviderError::new(
                    ErrorKind::Transport,
                    format!(
                        "{} stream was interrupted: a tool call never finished",
                        label(self.route)
                    ),
                ));
            }
        }
        let calls = self
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolCall { .. }));
        let stop = if incomplete {
            StopReason::Length
        } else if calls {
            StopReason::ToolUse
        } else {
            StopReason::Stop
        };
        if stop == StopReason::Stop && self.content.is_empty() {
            return Err(ProviderError::new(
                ErrorKind::EmptyResponse,
                format!(
                    "model \"{}\" returned an empty response (completed with no content)",
                    self.model
                ),
            ));
        }
        self.stop = Some(stop);
        Ok(())
    }

    /// The failure for a stream that closed without a final event.
    pub fn interrupted(&self) -> ProviderError {
        let message = match self.route {
            Route::ChatGpt => "SIWC stream did not complete (interrupted)",
            Route::ApiKey => "OpenAI Responses stream ended before a terminal response event",
        };
        ProviderError::new(ErrorKind::Transport, message)
    }

    fn state(&self) -> ProviderState {
        ProviderState {
            api: API.to_owned(),
            response_id: self.response_id.clone(),
            transport: self.transport.map(str::to_owned),
            texts: self.texts.values().cloned().collect(),
            tool_calls: self.tool_calls.clone(),
            timing: self.timing.clone(),
            // "If there is no new item, the previous deadline still applies."
            carried_deadline: self
                .prior_deadline
                .clone()
                .filter(|_| !self.timing.iter().any(|t| is_deadline_item(&t.item))),
        }
    }

    fn message(
        &self,
        content: Vec<ContentBlock>,
        stop_reason: StopReason,
        error: Option<String>,
        state: Value,
    ) -> AssistantMessage {
        AssistantMessage {
            content,
            provider: self.provider.clone(),
            model: self.model.clone(),
            usage: self.usage.clone(),
            stop_reason,
            error,
            provider_state: Some(state),
            timestamp: ad_core::now_ms(),
        }
    }

    /// The blocks so far. A tool call that never finished gets whatever
    /// parses, else `{}`.
    fn blocks(&self) -> Vec<ContentBlock> {
        let mut content = self.content.clone();
        for slot in self.slots.values() {
            if let Slot::Tool {
                index, arguments, ..
            } = slot
                && let ContentBlock::ToolCall {
                    arguments: target, ..
                } = &mut content[*index]
            {
                *target = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
            }
        }
        content
    }

    /// The message of a response that ended successfully. With stop reason
    /// `Length` a tool call may be unfinished.
    pub fn completed(&self) -> AssistantMessage {
        let state = serde_json::to_value(self.state()).unwrap_or(Value::Null);
        self.message(
            self.blocks(),
            self.stop.unwrap_or(StopReason::Stop),
            None,
            state,
        )
    }

    /// What arrived before a failure or a cancellation. Such a message must not
    /// run tools.
    pub fn failed(&self, stop_reason: StopReason, error: &ProviderError) -> AssistantMessage {
        let content = self.blocks();
        let mut state = serde_json::to_value(self.state()).unwrap_or(Value::Null);
        state["error"] = serde_json::to_value(error.info()).unwrap_or(Value::Null);
        self.message(content, stop_reason, Some(error.message.clone()), state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_repaired_or_kept_as_text_never_guessed() {
        assert_eq!(parse_arguments(""), json!({}));
        assert_eq!(parse_arguments("{\"a\":\"x\ny\"}"), json!({ "a": "x\ny" }));
        assert_eq!(parse_arguments("{\"a\":"), Value::String("{\"a\":".into()));
    }
}
