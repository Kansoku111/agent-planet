//! Turns the events of one reply into [`StreamEvent`]s and the final message.

use std::collections::HashMap;

use ad_core::{AssistantMessage, ContentBlock, ModelRef, StopReason, StreamEvent, Usage};
use serde_json::{Map, Value, json};

use crate::error::{
    CONTEXT_OVERFLOW_PREFIX, ErrorKind, MALFORMED_PREFIX, ProviderError, REFUSAL_PREFIX, RETRY_HINT,
    STREAM_ENDED_MESSAGE,
};
use crate::request::REDACTED_SIGNATURE_PREFIX;
use crate::sse::SseEvent;

/// Shown in place of thinking the API returns encrypted.
const REDACTED_TEXT: &str = "[Reasoning redacted]";

#[derive(Default)]
struct ToolArguments {
    /// The `input_json_delta` fragments, which may split anywhere.
    text: String,
    /// `None` until the block is closed.
    parsed: Option<Result<(), &'static str>>,
}

pub(crate) struct Assembler {
    message: AssistantMessage,
    /// Position in `message.content` of each open block, by the API's index.
    /// Blocks of kinds this provider does not use have no entry.
    open: HashMap<u64, usize>,
    /// By position in `message.content`.
    tools: HashMap<usize, ToolArguments>,
    state: Map<String, Value>,
    stop_reason: Option<String>,
    stop_details: Value,
    started: bool,
    stopped: bool,
    emitted: bool,
}

impl Assembler {
    pub fn new(model: &ModelRef, effort: Option<String>) -> Self {
        let mut state = Map::new();
        if let Some(effort) = effort {
            state.insert("effort".into(), json!(effort));
        }
        Assembler {
            message: AssistantMessage {
                content: Vec::new(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error: None,
                provider_state: None,
                timestamp: ad_core::now_ms(),
            },
            open: HashMap::new(),
            tools: HashMap::new(),
            state,
            stop_reason: None,
            stop_details: Value::Null,
            started: false,
            stopped: false,
            emitted: false,
        }
    }

    pub fn set_request_id(&mut self, id: &str) {
        self.state.insert("request_id".into(), json!(id));
    }

    /// Whether the caller has received part of the reply, after which the
    /// request can no longer be repeated unnoticed.
    pub fn has_emitted(&self) -> bool {
        self.emitted
    }

    /// `message_stop` arrived; the rest of the body does not matter.
    pub fn is_complete(&self) -> bool {
        self.stopped
    }

    pub fn handle(&mut self, event: &SseEvent, out: &mut Vec<StreamEvent>) -> Result<(), ProviderError> {
        if event.data.is_empty() || event.data == "[DONE]" {
            return Ok(());
        }
        let data: Value = serde_json::from_str(&event.data).map_err(|error| {
            tracing::warn!(event = %event.event, %error, "unreadable stream event");
            ProviderError::new(
                ErrorKind::MalformedResponse,
                format!("{MALFORMED_PREFIX}could not parse a stream event{RETRY_HINT}"),
            )
        })?;
        let index = data["index"].as_u64().unwrap_or_default();
        let before = out.len();
        match data["type"].as_str().unwrap_or(&event.event) {
            "message_start" => {
                self.started = true;
                let message = &data["message"];
                if let Some(id) = message["id"].as_str() {
                    self.state.insert("response_id".into(), json!(id));
                }
                if let Some(model) = message["model"].as_str().filter(|m| *m != self.message.model) {
                    self.state.insert("response_model".into(), json!(model));
                }
                self.update_usage(&message["usage"]);
            }
            "content_block_start" => self.start_block(index, &data["content_block"], out)?,
            "content_block_delta" => self.delta(index, &data["delta"], out),
            "content_block_stop" => self.stop_block(index, out),
            "message_delta" => {
                if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_string());
                    self.stop_details = data["delta"]["stop_details"].clone();
                }
                self.update_usage(&data["usage"]);
            }
            "message_stop" => self.stopped = true,
            "error" => return Err(ProviderError::from_event(&data)),
            // `ping` and event types added later.
            _ => {}
        }
        self.emitted |= out.len() > before;
        Ok(())
    }

    /// Counts that are absent or null keep their earlier value: `message_delta`
    /// repeats only some of them.
    fn update_usage(&mut self, usage: &Value) {
        let target = &mut self.message.usage;
        let fields = [
            (&mut target.input, &usage["input_tokens"]),
            (&mut target.output, &usage["output_tokens"]),
            (&mut target.cache_read, &usage["cache_read_input_tokens"]),
            (&mut target.cache_write, &usage["cache_creation_input_tokens"]),
            // A part of `output`, not an addition to it.
            (
                &mut target.reasoning,
                &usage["output_tokens_details"]["thinking_tokens"],
            ),
        ];
        for (field, value) in fields {
            if let Some(count) = value.as_u64() {
                *field = count;
            }
        }
    }

    fn start_block(&mut self, api_index: u64, block: &Value, out: &mut Vec<StreamEvent>) -> Result<(), ProviderError> {
        let index = self.message.content.len();
        let string = |key: &str| block[key].as_str().unwrap_or_default().to_string();
        let content = match block["type"].as_str().unwrap_or_default() {
            "text" => {
                let text = string("text");
                if !text.is_empty() {
                    out.push(StreamEvent::TextDelta {
                        index,
                        delta: text.clone(),
                    });
                }
                ContentBlock::Text { text }
            }
            "thinking" => {
                let text = string("thinking");
                if !text.is_empty() {
                    out.push(StreamEvent::ThinkingDelta {
                        index,
                        delta: text.clone(),
                    });
                }
                let signature = Some(string("signature")).filter(|s| !s.is_empty());
                ContentBlock::Thinking { text, signature }
            }
            "redacted_thinking" => {
                out.push(StreamEvent::ThinkingDelta {
                    index,
                    delta: REDACTED_TEXT.into(),
                });
                ContentBlock::Thinking {
                    text: REDACTED_TEXT.into(),
                    signature: Some(format!("{REDACTED_SIGNATURE_PREFIX}{}", string("data"))),
                }
            }
            "tool_use" => {
                let (id, name) = (string("id"), string("name"));
                out.push(StreamEvent::ToolCallStart {
                    index,
                    id: id.clone(),
                    name: name.clone(),
                });
                self.tools.insert(index, ToolArguments::default());
                // Compatible endpoints may send the whole input here.
                let arguments = match &block["input"] {
                    input @ Value::Object(_) => input.clone(),
                    _ => json!({}),
                };
                ContentBlock::ToolCall { id, name, arguments }
            }
            // This provider never asks for a fallback. A reply from another
            // model would be billed differently without the user knowing.
            "fallback" => {
                return Err(ProviderError::new(
                    ErrorKind::Other,
                    "the API switched to a fallback model, which is not allowed",
                ));
            }
            other => {
                tracing::warn!(kind = other, "ignoring an unknown content block");
                return Ok(());
            }
        };
        self.message.content.push(content);
        self.open.insert(api_index, index);
        Ok(())
    }

    fn delta(&mut self, api_index: u64, delta: &Value, out: &mut Vec<StreamEvent>) {
        let Some(&index) = self.open.get(&api_index) else {
            return;
        };
        let field = |key: &str| delta[key].as_str().filter(|s| !s.is_empty());
        match (
            delta["type"].as_str().unwrap_or_default(),
            &mut self.message.content[index],
        ) {
            ("text_delta", ContentBlock::Text { text }) => {
                if let Some(piece) = field("text") {
                    text.push_str(piece);
                    out.push(StreamEvent::TextDelta {
                        index,
                        delta: piece.into(),
                    });
                }
            }
            ("thinking_delta", ContentBlock::Thinking { text, .. }) => {
                if let Some(piece) = field("thinking") {
                    text.push_str(piece);
                    out.push(StreamEvent::ThinkingDelta {
                        index,
                        delta: piece.into(),
                    });
                }
            }
            ("signature_delta", ContentBlock::Thinking { signature, .. }) => {
                if let Some(piece) = field("signature") {
                    signature.get_or_insert_default().push_str(piece);
                }
            }
            ("input_json_delta", ContentBlock::ToolCall { .. }) => {
                if let (Some(piece), Some(tool)) = (field("partial_json"), self.tools.get_mut(&index)) {
                    tool.text.push_str(piece);
                    out.push(StreamEvent::ToolCallDelta {
                        index,
                        delta: piece.into(),
                    });
                }
            }
            _ => {}
        }
    }

    fn stop_block(&mut self, api_index: u64, out: &mut Vec<StreamEvent>) {
        let Some(index) = self.open.remove(&api_index) else {
            return;
        };
        let (Some(tool), ContentBlock::ToolCall { arguments, .. }) =
            (self.tools.get_mut(&index), &mut self.message.content[index])
        else {
            return;
        };
        // Parsed strictly: a lenient parser would turn cut off arguments into a
        // plausible but wrong call.
        tool.parsed = Some(if tool.text.trim().is_empty() {
            Ok(())
        } else {
            match serde_json::from_str::<Value>(&tool.text) {
                Ok(value @ Value::Object(_)) => {
                    *arguments = value;
                    Ok(())
                }
                Ok(_) => Err("not a JSON object"),
                Err(error) => {
                    tracing::warn!(%error, "unreadable tool arguments");
                    Err("not valid JSON")
                }
            }
        });
        out.push(StreamEvent::ToolCallEnd { index });
    }

    /// The final message of a reply that ran to its end.
    pub fn finish(&mut self) -> Result<AssistantMessage, ProviderError> {
        let ended =
            |detail: &str| ProviderError::new(ErrorKind::StreamEnded, format!("{STREAM_ENDED_MESSAGE} {detail}"));
        if !self.stopped {
            return Err(ended(if self.started {
                "before message_stop"
            } else {
                "without message_start"
            }));
        }
        let Some(reason) = self.stop_reason.as_deref() else {
            return Err(ended("without a stop reason"));
        };
        let mut note = None;
        let stop_reason = match reason {
            "end_turn" | "stop_sequence" | "pause_turn" => StopReason::Stop,
            "max_tokens" => StopReason::Length,
            "tool_use" => StopReason::ToolUse,
            // The window filled up while the model was writing. With something
            // to show it is a cut off reply; the note tells the caller why.
            "model_context_window_exceeded" => {
                let answered = self.message.content.iter().any(|block| match block {
                    ContentBlock::Text { text } => !text.is_empty(),
                    ContentBlock::ToolCall { .. } => true,
                    _ => false,
                });
                if !answered {
                    return Err(ProviderError::new(ErrorKind::ContextOverflow, reason));
                }
                note = Some(format!("{CONTEXT_OVERFLOW_PREFIX}{reason}"));
                StopReason::Length
            }
            "refusal" | "sensitive" => {
                let explanation = self.stop_details["explanation"]
                    .as_str()
                    .unwrap_or("The model refused to complete the request");
                let category = match self.stop_details["category"].as_str() {
                    Some(category) => format!("[{category}] "),
                    None => String::new(),
                };
                return Err(ProviderError::new(
                    ErrorKind::Refusal,
                    format!("{REFUSAL_PREFIX}{category}{explanation}"),
                ));
            }
            other => {
                return Err(ProviderError::new(
                    ErrorKind::Other,
                    format!("Unhandled stop reason: {other}"),
                ));
            }
        };

        let mut unusable: Vec<(usize, &str)> = self
            .tools
            .iter()
            .filter_map(|(index, tool)| match tool.parsed {
                Some(Ok(())) => None,
                Some(Err(reason)) => Some((*index, reason)),
                None => Some((*index, "never completed")),
            })
            .collect();
        unusable.sort_unstable_by_key(|(index, _)| *index);
        if let Some((index, why)) = unusable.first()
            && stop_reason != StopReason::Length
        {
            let name = match &self.message.content[*index] {
                ContentBlock::ToolCall { name, .. } => name.as_str(),
                _ => "?",
            };
            return Err(ProviderError::new(
                ErrorKind::MalformedResponse,
                format!("{MALFORMED_PREFIX}invalid arguments for tool `{name}` ({why}){RETRY_HINT}"),
            ));
        }

        let mut message = self.snapshot(stop_reason, note);
        // A call cut off by the output limit must not run. From the back, so
        // that earlier positions stay valid.
        for (index, _) in unusable.iter().rev() {
            message.content.remove(*index);
        }
        Ok(message)
    }

    /// What arrived so far, for a failed or aborted reply.
    pub fn snapshot(&self, stop_reason: StopReason, error: Option<String>) -> AssistantMessage {
        let mut message = self.message.clone();
        message.stop_reason = stop_reason;
        message.error = error;
        message.provider_state = (!self.state.is_empty()).then(|| Value::Object(self.state.clone()));
        message
    }
}
