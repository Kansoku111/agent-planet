//! Folds the agent's events into the running turn's items, as the old app's transcript did
//! with ACP updates (server/transcript.js).

use std::collections::HashMap;

use ad_core::{AssistantMessage, ContentBlock, ModelRef, StopReason, ToolOutput, Usage};
use serde_json::{Map, Value, json};

use super::model::{
    ContextUsage, Decision, Item, TextItem, ToolItem, ToolStatus, Turn, TurnStatus, now_ms,
};

/// Tool output beyond this is cut in the middle (the old app's limit).
const MAX_OUTPUT_CHARS: usize = 24_000;

pub fn tool_kind(name: &str) -> &'static str {
    match name {
        "read" | "ls" => "read",
        "write" | "edit" => "edit",
        "glob" | "grep" => "search",
        "pwsh" | "bash" => "execute",
        _ => "other",
    }
}

/// The text of a tool result as the UI shows it. Images are only named: the model got them.
pub fn output_text(output: &ToolOutput) -> String {
    let text = output
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Image { .. } => Some("（画像）"),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    shorten(text)
}

fn shorten(text: String) -> String {
    let count = text.chars().count();
    if count <= MAX_OUTPUT_CHARS {
        return text;
    }
    let half = MAX_OUTPUT_CHARS / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    format!(
        "{head}\n… ({} 文字省略) …\n{tail}",
        count - MAX_OUTPUT_CHARS
    )
}

/// What the turn's model requests used (`TurnUsage` in web/src/types.ts). No price table is
/// ported yet, so the cost is unknown.
#[derive(Default)]
struct Totals {
    requests: u64,
    usage: Usage,
    models: Vec<String>,
    /// Stopped by the user before the response ended.
    interrupted: u64,
    /// A request reported no usage, so the totals are a lower bound.
    incomplete: bool,
}

#[derive(Default)]
pub struct Recorder {
    /// Content block index of the response being received → item ID.
    blocks: HashMap<usize, String>,
    /// Call ID → item ID, for calls that started and have not ended.
    open: HashMap<String, String>,
    /// One notice for the retries of a request, updated in place.
    retry_notice: Option<String>,
    totals: Totals,
    /// Context used by the last successful request.
    pub context: Option<ContextUsage>,
}

fn item_by_id<'a>(turn: &'a mut Turn, id: &str) -> Option<&'a mut Item> {
    turn.items.iter_mut().rev().find(|item| match item {
        Item::Agent(text) | Item::Thought(text) => text.id == id,
        Item::Tool(tool) => tool.id == id,
        Item::Notice(notice) => notice.id == id,
        Item::Steer(steer) => steer.id == id,
        Item::Other(_) => false,
    })
}

fn text_item(id: String, text: String, thought: bool) -> Item {
    let item = TextItem {
        id,
        text,
        extra: Map::new(),
    };
    if thought {
        Item::Thought(item)
    } else {
        Item::Agent(item)
    }
}

impl Recorder {
    pub fn message_start(&mut self) {
        self.blocks.clear();
    }

    pub fn delta(&mut self, turn: &mut Turn, index: usize, delta: &str, thought: bool) {
        if let Some(id) = self.blocks.get(&index)
            && let Some(Item::Agent(item) | Item::Thought(item)) = item_by_id(turn, id)
        {
            item.text.push_str(delta);
            return;
        }
        let id = format!("msg-{}", uuid::Uuid::new_v4());
        self.blocks.insert(index, id.clone());
        turn.items.push(text_item(id, delta.to_string(), thought));
    }

    /// The finished response replaces what was streamed, and its usage is counted.
    pub fn message_end(&mut self, turn: &mut Turn, message: &AssistantMessage, model: &ModelRef) {
        self.retry_notice = None;
        for (index, block) in message.content.iter().enumerate() {
            let (text, thought) = match block {
                ContentBlock::Text { text } => (text.as_str(), false),
                ContentBlock::Thinking { text, .. } => (text.as_str(), true),
                _ => continue,
            };
            match self.blocks.get(&index) {
                Some(id) => {
                    if let Some(Item::Agent(item) | Item::Thought(item)) = item_by_id(turn, id) {
                        item.text = text.to_string();
                    }
                }
                None if !text.is_empty() => {
                    let id = format!("msg-{}", uuid::Uuid::new_v4());
                    self.blocks.insert(index, id.clone());
                    turn.items.push(text_item(id, text.to_string(), thought));
                }
                None => {}
            }
        }
        let empty: Vec<String> = self.blocks.values().cloned().collect();
        turn.items.retain(|item| match item {
            Item::Agent(text) | Item::Thought(text) => {
                !(text.text.trim().is_empty() && empty.contains(&text.id))
            }
            _ => true,
        });
        self.blocks.clear();
        if message.stop_reason == StopReason::Aborted {
            self.totals.interrupted += 1;
        }
        self.count(&message.usage, &message.provider, &message.model);
        if !matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
            let usage = &message.usage;
            let used = usage.input + usage.cache_read + usage.cache_write + usage.output;
            if used > 0 && model.context_window > 0 {
                self.context = Some(ContextUsage {
                    used,
                    size: model.context_window,
                });
            }
        }
        turn.usage = Some(self.usage_value());
    }

    /// Usage of a request that is not a response of this turn (a retried one, a summary).
    pub fn extra_usage(&mut self, turn: &mut Turn, usage: &Usage, provider: &str, model: &str) {
        self.count(usage, provider, model);
        turn.usage = Some(self.usage_value());
    }

    fn count(&mut self, usage: &Usage, provider: &str, model: &str) {
        let total = &mut self.totals;
        total.requests += 1;
        total.incomplete |= usage.input + usage.output + usage.cache_read + usage.cache_write == 0;
        total.usage.input += usage.input;
        total.usage.output += usage.output;
        total.usage.cache_read += usage.cache_read;
        total.usage.cache_write += usage.cache_write;
        total.usage.reasoning += usage.reasoning;
        let name = format!("{provider}/{model}");
        if !total.models.contains(&name) {
            total.models.push(name);
        }
    }

    fn usage_value(&self) -> Value {
        let usage = &self.totals.usage;
        let mut value = json!({
            "requests": self.totals.requests,
            "requestsExact": true,
            "input": usage.input,
            "output": usage.output,
            "cacheRead": usage.cache_read,
            "cacheWrite": usage.cache_write,
            "reasoning": usage.reasoning,
            "cost": null,
            "models": self.totals.models,
        });
        if self.totals.interrupted > 0 {
            value["interruptedRequests"] = self.totals.interrupted.into();
        }
        if self.totals.incomplete {
            value["usageIncomplete"] = true.into();
        }
        value
    }

    /// The failed response is thrown away, so what it streamed goes too.
    pub fn retrying(&mut self, turn: &mut Turn, text: String) {
        let partial: Vec<String> = self.blocks.drain().map(|(_, id)| id).collect();
        turn.items.retain(|item| match item {
            Item::Agent(text) | Item::Thought(text) => !partial.contains(&text.id),
            _ => true,
        });
        if let Some(id) = &self.retry_notice
            && let Some(Item::Notice(notice)) = item_by_id(turn, id)
        {
            notice.text = text;
            return;
        }
        let notice = Item::notice("info", text);
        if let Item::Notice(item) = &notice {
            self.retry_notice = Some(item.id.clone());
        }
        turn.items.push(notice);
    }

    pub fn tool_start(&mut self, turn: &mut Turn, call_id: &str, name: &str, arguments: &Value) {
        // Some servers reuse call IDs (`call_0`) in later responses; each call gets its item.
        let mut id = call_id.to_string();
        let mut next = 1;
        while turn
            .items
            .iter()
            .any(|item| matches!(item, Item::Tool(tool) if tool.id == id))
        {
            next += 1;
            id = format!("{call_id}#{next}");
        }
        self.open.insert(call_id.to_string(), id.clone());
        turn.items.push(Item::Tool(Box::new(ToolItem {
            id,
            name: name.to_string(),
            kind: tool_kind(name).into(),
            status: ToolStatus::InProgress,
            input: Some(arguments.clone()),
            output: None,
            started_at: Some(now_ms()),
            ended_at: None,
            permission: None,
            decision: None,
            extra: Map::new(),
        })));
    }

    /// The item of a call that is running.
    pub fn open_call<'a>(&self, turn: &'a mut Turn, call_id: &str) -> Option<&'a mut ToolItem> {
        match item_by_id(turn, self.open.get(call_id)?) {
            Some(Item::Tool(tool)) => Some(tool),
            _ => None,
        }
    }

    pub fn tool_update(&mut self, turn: &mut Turn, call_id: &str, partial: &ToolOutput) {
        if let Some(tool) = self.open_call(turn, call_id) {
            tool.output = Some(output_text(partial));
        }
    }

    pub fn tool_end(&mut self, turn: &mut Turn, call_id: &str, result: &ToolOutput) {
        if let Some(tool) = self.open_call(turn, call_id) {
            tool.status = if result.is_error {
                ToolStatus::Failed
            } else {
                ToolStatus::Completed
            };
            // Still waiting: the run was stopped before anyone answered.
            if tool.permission.take().is_some() {
                tool.decision = Some(Decision::Cancelled);
            }
            tool.output = Some(output_text(result));
            tool.ended_at = Some(now_ms());
        }
        self.open.remove(call_id);
    }

    /// Closes whatever the turn left open.
    pub fn finish(&mut self, turn: &mut Turn, status: TurnStatus) {
        let now = now_ms();
        for item in &mut turn.items {
            if let Item::Tool(tool) = item {
                if matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress) {
                    tool.status = if status == TurnStatus::Done {
                        ToolStatus::Completed
                    } else {
                        ToolStatus::Failed
                    };
                    tool.ended_at = Some(now);
                }
                if tool.permission.take().is_some() {
                    tool.decision = Some(Decision::Cancelled);
                }
            }
        }
        self.blocks.clear();
        self.open.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn() -> Turn {
        serde_json::from_value(json!({
            "id": "t", "startedAt": 1, "status": "running", "user": { "text": "hi" },
        }))
        .unwrap()
    }

    #[test]
    fn a_retried_response_leaves_only_one_notice() {
        let (mut turn, mut recorder) = (turn(), Recorder::default());
        for attempt in 1..=2 {
            recorder.message_start();
            recorder.delta(&mut turn, 0, "partial", false);
            recorder.retrying(&mut turn, format!("retry {attempt}"));
        }
        assert_eq!(turn.items.len(), 1);
        assert!(matches!(&turn.items[0], Item::Notice(n) if n.text == "retry 2"));
    }

    #[test]
    fn reused_call_ids_get_their_own_items() {
        let (mut turn, mut recorder) = (turn(), Recorder::default());
        for command in ["one", "two"] {
            recorder.tool_start(&mut turn, "call_0", "pwsh", &json!({ "command": command }));
            recorder.tool_end(&mut turn, "call_0", &ToolOutput::text(command));
        }
        let outputs: Vec<_> = turn
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Tool(tool) => Some((tool.id.as_str(), tool.output.as_deref())),
                _ => None,
            })
            .collect();
        assert_eq!(
            outputs,
            [("call_0", Some("one")), ("call_0#2", Some("two"))]
        );
    }

    #[test]
    fn long_output_is_cut_in_the_middle() {
        let long = "あ".repeat(MAX_OUTPUT_CHARS + 10);
        let text = output_text(&ToolOutput::text(long));
        assert!(text.contains("(10 文字省略)"));
        assert!(text.chars().count() < MAX_OUTPUT_CHARS + 40);
    }
}
