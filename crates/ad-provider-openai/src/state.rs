//! What this provider keeps in `AssistantMessage::provider_state` so that a
//! later request can send the turn back the way the service produced it.
//! Reasoning items live in the thinking blocks' `signature` (the whole item as
//! JSON); this holds the rest.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const API: &str = "openai-responses";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct ProviderState {
    pub api: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// "websocket" or "http": which transport carried the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// One entry per text block, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub texts: Vec<TextMeta>,
    /// By tool call id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_calls: BTreeMap<String, ToolCallMeta>,
    /// Persistent reasoning's timing items, in the order the service sent them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timing: Vec<TimingItem>,
    /// The `reasoning_deadline` item of the request's input when this response
    /// brought no new one: the deadline it ran under. History cut short
    /// (compaction) loses the item that came with an earlier response; this
    /// puts it back, so the deadline is not read as a fresh 24 hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_deadline: Option<Value>,
}

/// The output items persistent reasoning adds besides reasoning, text and
/// calls. They only mean something while the request still turns persistent
/// reasoning on, and they are sent back unchanged.
pub(crate) const TIMING_TYPES: [&str; 4] = [
    "reasoning_deadline",
    "current_time_reminder",
    "clock_call",
    "clock_call_output",
];

pub(crate) fn is_deadline_item(item: &Value) -> bool {
    item["type"] == "reasoning_deadline"
}

pub(crate) fn is_timing_item(item: &Value) -> bool {
    item["type"]
        .as_str()
        .is_some_and(|kind| TIMING_TYPES.contains(&kind))
}

/// One timing item and its place among the message's content blocks.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct TimingItem {
    /// How many content blocks came before it in the response's output.
    pub before: usize,
    pub item: Value,
}

/// The timing items of a finished response's `output`. Only reasoning, message
/// and function-call items become content blocks, so those are what `before`
/// counts.
pub(crate) fn timing_from_output(output: &Value) -> Vec<TimingItem> {
    let mut blocks = 0;
    let mut timing = Vec::new();
    for item in output.as_array().into_iter().flatten() {
        if is_timing_item(item) {
            timing.push(TimingItem {
                before: blocks,
                item: item.clone(),
            });
        } else if matches!(
            item["type"].as_str(),
            Some("reasoning" | "message" | "function_call")
        ) {
            blocks += 1;
        }
    }
    timing
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct TextMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct ToolCallMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The arguments exactly as received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

impl ProviderState {
    pub fn read(value: &Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }
}
