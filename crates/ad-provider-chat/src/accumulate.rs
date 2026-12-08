//! Turns Chat Completions chunks into [`StreamEvent`]s and the final message.
//!
//! Endpoints differ in where they put things, so every known place is read
//! rather than configured: usage (`usage`, `choices[0].usage`; cache hits under
//! three names), reasoning (three field names), and tool calls split by
//! `index`, by `id`, or by neither.

use std::sync::atomic::{AtomicU64, Ordering};

use ad_core::{ContentBlock, StreamEvent, Usage, now_ms};
use serde_json::{Map, Value, json};

use crate::error::CONTEXT_OVERFLOW_MARKER;
use crate::failure::Failure;
use crate::raw_calls::trailing_calls;
use crate::request::{REASONING_FIELD_KEY, REASONING_FIELDS};

#[derive(Default)]
struct ToolState {
    stream_index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
    /// Content block index, once `ToolCallStart` has been sent.
    block: Option<usize>,
}

#[derive(Default)]
pub(crate) struct Accumulator {
    pub content: Vec<ContentBlock>,
    pub usage: Usage,
    text: Option<usize>,
    thinking: Option<usize>,
    tools: Vec<ToolState>,
    finish_reason: Option<String>,
    reasoning_field: Option<&'static str>,
    response_model: Option<String>,
    has_usage: bool,
}

/// How a complete reply ended.
#[derive(Debug, PartialEq)]
pub(crate) enum Ending {
    Stop,
    Length,
    ToolUse,
}

impl Accumulator {
    /// Whether the caller has received part of the reply; from then on the
    /// request cannot be retried without duplicating it.
    pub fn has_output(&self) -> bool {
        !self.content.is_empty()
    }

    pub fn has_finish_reason(&self) -> bool {
        self.finish_reason.is_some()
    }

    pub fn apply(&mut self, chunk: &Value, out: &mut Vec<StreamEvent>) -> Result<(), Failure> {
        if let Some(error) = chunk.get("error").filter(|e| !e.is_null()) {
            return Err(Failure::in_stream(error));
        }
        if self.response_model.is_none() {
            self.response_model = chunk.get("model").and_then(Value::as_str).map(str::to_owned);
        }
        let usage = chunk.get("usage").filter(|u| u.is_object());
        if let Some(usage) = usage {
            self.read_usage(usage);
        }
        let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else {
            return Ok(());
        };
        if usage.is_none() {
            // Moonshot reports usage inside the choice.
            if let Some(usage) = choice.get("usage").filter(|u| u.is_object()) {
                self.read_usage(usage);
            }
        }
        if let Some(delta) = choice.get("delta") {
            // Reasoning first: a chunk carrying both ends thinking and starts the reply.
            self.read_reasoning(delta, out);
            self.read_text(delta, out);
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    self.read_tool_call(call, out);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
            && !reason.is_empty()
        {
            self.finish_reason = Some(reason.to_owned());
        }
        Ok(())
    }

    fn read_usage(&mut self, usage: &Value) {
        let number = |value: Option<&Value>| value.and_then(Value::as_u64);
        let prompt = number(usage.get("prompt_tokens")).unwrap_or(0);
        let completion = number(usage.get("completion_tokens")).unwrap_or(0);
        // Some servers attach an all-zero usage object to every chunk.
        if self.has_usage && prompt == 0 && completion == 0 {
            return;
        }
        self.has_usage = prompt > 0 || completion > 0;
        let details = usage.get("prompt_tokens_details");
        // OpenAI, DeepSeek and Kimi name cache hits differently.
        let cache_read = number(details.and_then(|d| d.get("cached_tokens")))
            .or_else(|| number(usage.get("prompt_cache_hit_tokens")))
            .or_else(|| number(usage.get("cached_tokens")))
            .unwrap_or(0);
        let cache_write = number(details.and_then(|d| d.get("cache_write_tokens"))).unwrap_or(0);
        let reasoning = number(
            usage
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens")),
        )
        .or_else(|| number(usage.get("reasoning_tokens")))
        .unwrap_or(0);
        self.usage = Usage {
            input: prompt.saturating_sub(cache_read).saturating_sub(cache_write),
            // Already includes the reasoning tokens.
            output: completion,
            cache_read,
            cache_write,
            reasoning,
        };
    }

    fn read_reasoning(&mut self, delta: &Value, out: &mut Vec<StreamEvent>) {
        // The first non-empty field only: some servers fill two with the same text.
        let Some((field, text)) = REASONING_FIELDS.iter().find_map(|field| {
            let text = delta.get(*field).and_then(Value::as_str).filter(|t| !t.is_empty())?;
            Some((*field, text))
        }) else {
            return;
        };
        self.reasoning_field.get_or_insert(field);
        let index = match self.thinking {
            Some(index) => index,
            None => {
                self.content.push(ContentBlock::Thinking {
                    text: String::new(),
                    signature: None,
                });
                *self.thinking.insert(self.content.len() - 1)
            }
        };
        if let ContentBlock::Thinking { text: thinking, .. } = &mut self.content[index] {
            thinking.push_str(text);
        }
        out.push(StreamEvent::ThinkingDelta {
            index,
            delta: text.to_owned(),
        });
    }

    fn read_text(&mut self, delta: &Value, out: &mut Vec<StreamEvent>) {
        let text = match delta.get("content") {
            Some(Value::String(text)) => text.clone(),
            // A few servers send content as a list of parts.
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            _ => return,
        };
        if text.is_empty() {
            return;
        }
        let index = match self.text {
            Some(index) => index,
            None => {
                self.content.push(ContentBlock::text(""));
                *self.text.insert(self.content.len() - 1)
            }
        };
        if let ContentBlock::Text { text: total } = &mut self.content[index] {
            total.push_str(&text);
        }
        out.push(StreamEvent::TextDelta { index, delta: text });
    }

    /// Finds the call a fragment belongs to, or adds one.
    fn tool_slot(&mut self, stream_index: Option<u64>, id: &str, name: &str) -> usize {
        let by_id = || {
            (!id.is_empty())
                .then(|| self.tools.iter().rposition(|t| t.id == id))
                .flatten()
        };
        let found = match stream_index {
            // A call known only without an index may get one later. A call
            // with another index is never the same call, even with the same id.
            Some(index) => self
                .tools
                .iter()
                .rposition(|t| t.stream_index == Some(index))
                .or_else(|| {
                    self.tools.iter().rposition(|t| {
                        t.stream_index.is_none()
                            && ((id.is_empty() && name.is_empty()) || (!id.is_empty() && t.id == id))
                    })
                }),
            None if !id.is_empty() => by_id(),
            None => self.tools.len().checked_sub(1),
        };
        if let Some(at) = found {
            let tool = &self.tools[at];
            // Some servers number every parallel call 0 (or not at all): a new
            // id together with a name starts another call.
            let other_id = !id.is_empty() && !tool.id.is_empty() && tool.id != id;
            let other_name = stream_index.is_none() && id.is_empty() && !tool.name.is_empty() && tool.name != name;
            if name.is_empty() || !(other_id || other_name) {
                return at;
            }
        }
        self.tools.push(ToolState {
            stream_index,
            ..ToolState::default()
        });
        self.tools.len() - 1
    }

    fn read_tool_call(&mut self, call: &Value, out: &mut Vec<StreamEvent>) {
        let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
        let function = call.get("function");
        let name = function
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let fragment = match function.and_then(|f| f.get("arguments")) {
            Some(Value::String(text)) => text.clone(),
            None | Some(Value::Null) => String::new(),
            // Some local servers send the arguments as an object.
            Some(value) => value.to_string(),
        };
        let stream_index = call.get("index").and_then(Value::as_u64);
        let at = self.tool_slot(stream_index, id, name);
        let tool = &mut self.tools[at];
        if tool.stream_index.is_none() {
            tool.stream_index = stream_index;
        }
        // An id made up at the start stays: the caller has already seen it.
        if tool.id.is_empty() && tool.block.is_none() {
            tool.id = id.to_owned();
        }
        if tool.name.is_empty() {
            tool.name = name.to_owned();
        }
        tool.arguments.push_str(&fragment);
        match tool.block {
            Some(index) => {
                if !fragment.is_empty() {
                    out.push(StreamEvent::ToolCallDelta { index, delta: fragment });
                }
            }
            // The start event needs the name, and waits for the id as long as
            // no arguments have arrived.
            None if !tool.name.is_empty() && (!tool.id.is_empty() || !tool.arguments.is_empty()) => {
                self.start_tool(at, out);
            }
            None => {}
        }
    }

    fn start_tool(&mut self, at: usize, out: &mut Vec<StreamEvent>) {
        let used = |id: &str| {
            self.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolCall { id: other, .. } if other == id))
        };
        let id = match self.tools[at].id.as_str() {
            "" => new_call_id(),
            id if used(id) => new_call_id(),
            id => id.to_owned(),
        };
        let index = self.content.len();
        let tool = &mut self.tools[at];
        tool.block = Some(index);
        self.content.push(ContentBlock::ToolCall {
            id: id.clone(),
            name: tool.name.clone(),
            arguments: Value::Object(Map::new()),
        });
        out.push(StreamEvent::ToolCallStart {
            index,
            id,
            name: tool.name.clone(),
        });
        if !tool.arguments.is_empty() {
            out.push(StreamEvent::ToolCallDelta {
                index,
                delta: tool.arguments.clone(),
            });
        }
    }

    /// Fills in the parsed arguments. Also used for a reply that failed
    /// part-way, so what arrived is kept.
    pub fn parse_arguments(&mut self) {
        for tool in &self.tools {
            if let Some(ContentBlock::ToolCall { arguments, .. }) =
                tool.block.and_then(|index| self.content.get_mut(index))
            {
                *arguments = parse_arguments(&tool.arguments);
            }
        }
    }

    /// Judges a stream that has ended and closes the open tool calls.
    pub fn complete(
        &mut self,
        require_finish_reason: bool,
        saw_done: bool,
        context_window: u64,
        out: &mut Vec<StreamEvent>,
    ) -> Result<Ending, Failure> {
        // Calls whose id never came; one without a name cannot be run.
        for at in 0..self.tools.len() {
            if self.tools[at].block.is_none() && !self.tools[at].name.is_empty() {
                self.start_tool(at, out);
            }
        }
        if self.tools.is_empty() {
            self.recover_text_calls(out);
        }
        let has_calls = self.content.iter().any(|b| matches!(b, ContentBlock::ToolCall { .. }));
        let stopped = if has_calls { Ending::ToolUse } else { Ending::Stop };
        let ending = match self.finish_reason.as_deref() {
            // Some servers say "stop" after tool calls.
            Some("stop" | "end" | "eos" | "tool_calls" | "tool_use" | "function_call") => stopped,
            Some("length" | "max_tokens") => Ending::Length,
            Some("insufficient_system_resource") => {
                return Err(Failure::transient(
                    "server error: finish_reason: insufficient_system_resource",
                ));
            }
            Some("network_error") => return Err(Failure::transient("finish_reason: network_error")),
            Some(reason) => return Err(Failure::fatal(format!("finish_reason: {reason}"))),
            None if !require_finish_reason && (saw_done || self.has_output()) => stopped,
            None => return Err(Failure::transient("stream ended without finish_reason")),
        };
        if ending == Ending::Stop && !self.has_output() {
            return Err(Failure::transient("the model returned an empty response"));
        }
        // Some servers cut an oversized prompt to fit and leave no room to reply.
        let prompt = self.usage.input + self.usage.cache_read;
        if ending == Ending::Length
            && self.has_usage
            && self.usage.output == 0
            && context_window > 0
            && prompt >= context_window - context_window / 100
        {
            return Err(Failure::fatal(format!(
                "{CONTEXT_OVERFLOW_MARKER}: the prompt filled the context window and left no room for a reply"
            )));
        }
        self.parse_arguments();
        let mut open: Vec<usize> = self.tools.iter().filter_map(|t| t.block).collect();
        open.sort_unstable();
        out.extend(open.into_iter().map(|index| StreamEvent::ToolCallEnd { index }));
        Ok(ending)
    }

    /// Adds the calls the reply's text ends in when the server left them as
    /// text (see [`crate::raw_calls`]). The text stays as streamed; the next
    /// request sends them as calls only.
    fn recover_text_calls(&mut self, out: &mut Vec<StreamEvent>) {
        let Some(ContentBlock::Text { text }) = self.text.and_then(|index| self.content.get(index)) else {
            return;
        };
        let Some((_, calls)) = trailing_calls(text) else {
            return;
        };
        for (name, arguments) in calls {
            let index = self.content.len();
            let id = new_call_id();
            out.push(StreamEvent::ToolCallStart {
                index,
                id: id.clone(),
                name: name.clone(),
            });
            out.push(StreamEvent::ToolCallDelta {
                index,
                delta: arguments.to_string(),
            });
            out.push(StreamEvent::ToolCallEnd { index });
            self.content.push(ContentBlock::ToolCall { id, name, arguments });
        }
    }

    /// State kept on the message for the next request.
    pub fn provider_state(&self, requested_model: &str) -> Option<Value> {
        let mut state = Map::new();
        if let Some(field) = self.reasoning_field {
            state.insert(REASONING_FIELD_KEY.into(), json!(field));
        }
        // Keeps a record when the server answers as a different model.
        if let Some(model) = self
            .response_model
            .as_deref()
            .filter(|m| !m.is_empty() && *m != requested_model)
        {
            state.insert("response_model".into(), json!(model));
        }
        (!state.is_empty()).then_some(Value::Object(state))
    }
}

/// Unique across turns: results are matched to calls by id over the whole history.
fn new_call_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("call_{:x}_{:x}", now_ms(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Parses the collected argument text. Text that stays unreadable is returned
/// as a string, so the tool rejects the call; guessing at truncated JSON could
/// run a tool with half its input (a `write` with half a file).
fn parse_arguments(text: &str) -> Value {
    if text.trim().is_empty() {
        return Value::Object(Map::new());
    }
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&escape_in_strings(text)))
        .unwrap_or_else(|_| Value::String(text.to_owned()))
}

/// Repairs the two mistakes models commonly make inside JSON strings: raw
/// control characters and backslashes that start no escape (Windows paths).
fn escape_in_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if !in_string {
            in_string = c == '"';
            out.push(c);
            continue;
        }
        match c {
            '"' => {
                in_string = false;
                out.push(c);
            }
            '\\' => {
                let mut ahead = chars.clone();
                let valid = match ahead.next() {
                    Some('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') => true,
                    Some('u') => (0..4).all(|_| ahead.next().is_some_and(|c| c.is_ascii_hexdigit())),
                    _ => false,
                };
                if valid {
                    out.push(c);
                    out.extend(chars.next());
                } else {
                    out.push_str("\\\\");
                }
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_repairs_arguments() {
        assert_eq!(parse_arguments(""), json!({}));
        assert_eq!(parse_arguments(r#"{"a":1}"#), json!({ "a": 1 }));
        assert_eq!(parse_arguments("{\"a\":\"x\ny\"}"), json!({ "a": "x\ny" }));
        assert_eq!(
            parse_arguments(r#"{"p":"C:\Work\dir"}"#),
            json!({ "p": "C:\\Work\\dir" })
        );
        // Truncated text is never completed.
        assert_eq!(parse_arguments(r#"{"content":"half"#), json!(r#"{"content":"half"#));
    }
}
