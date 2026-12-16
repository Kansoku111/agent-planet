//! Folds the agent's events into the running turn's items, as the old app's transcript did
//! with ACP updates (server/transcript.js).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use ad_core::{AssistantMessage, ContentBlock, ModelRef, StopReason, ToolOutput, Usage};
use serde_json::{Map, Value, json};

use super::model::{
    ContextUsage, Decision, Item, TextItem, ToolItem, ToolStatus, Turn, TurnStatus, now_ms,
};
use crate::ops::usage::{Response, Usage as UsageSums};
use crate::setup::Price;

/// Tool output beyond this is cut in the middle (the old app's limit).
const MAX_OUTPUT_CHARS: usize = 24_000;

pub fn tool_kind(name: &str) -> &'static str {
    match name {
        "read" | "ls" => "read",
        "write" | "edit" => "edit",
        "glob" | "grep" | crate::web_search::TOOL_NAME => "search",
        // `sh` is a command of a PTC cell, `js` the cell itself.
        "pwsh" | "bash" | "sh" | "js" => "execute",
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

/// The pictures of a tool result as attachment files, in their order.
fn save_pictures(dir: &std::path::Path, output: &ToolOutput) -> Vec<String> {
    output
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image { media_type, data } => crate::attachments::save_tool_picture(
                dir, media_type, data,
            )
            .unwrap_or_else(|error| {
                tracing::warn!("cannot keep a tool's picture: {error:#}");
                None
            }),
            _ => None,
        })
        .collect()
}

fn shorten(text: String) -> String {
    clip(text, MAX_OUTPUT_CHARS)
}

/// `text` with its middle left out when longer than `max` characters.
pub fn clip(text: String, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text;
    }
    let half = max / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    format!("{head}\n… ({} 文字省略) …\n{tail}", count - 2 * half)
}

/// The API-equivalent score's unit (web/shared/usage-score.js).
const USD_PER_POINT: f64 = 0.002;

/// What the turn's model requests used (`TurnUsage` in web/src/types.ts).
#[derive(Default)]
struct Totals {
    requests: u64,
    usage: Usage,
    models: Vec<String>,
    /// Stopped by the user before the response ended.
    interrupted: u64,
    /// A request reported no usage, so the totals are a lower bound.
    incomplete: bool,
    /// The bill of the requests on a per-token route; None when there is none.
    cost: Option<f64>,
    /// The API-equivalent price of the priced requests, and how many were not priced.
    points: f64,
    priced: u64,
    unpriced: u64,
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
    /// The turn's model and its price.
    price: Option<(ModelRef, Price)>,
    /// Context used by the last successful request.
    pub context: Option<ContextUsage>,
    /// Where every response is added to the app's totals (設定 → 使用量).
    sums: Option<Arc<UsageSums>>,
    /// The attachments, where the pictures tools return are kept for the task view. Only a
    /// task's own turns have it: deleting the task deletes them with its transcript, while a
    /// subagent's items live in a record of their own and are trimmed.
    pictures: Option<PathBuf>,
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
    pub fn counting(sums: Option<Arc<UsageSums>>, pictures: Option<PathBuf>) -> Recorder {
        Recorder {
            sums,
            pictures,
            ..Recorder::default()
        }
    }

    pub fn set_price(&mut self, model: &ModelRef, price: Option<Price>) {
        self.price = price.map(|price| (model.clone(), price));
    }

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
        let interrupted = message.stop_reason == StopReason::Aborted;
        if interrupted {
            self.totals.interrupted += 1;
        }
        self.count(
            &message.usage,
            &message.provider,
            &message.model,
            message.timestamp,
            interrupted,
        );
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
        self.count(usage, provider, model, ad_core::now_ms(), false);
        turn.usage = Some(self.usage_value());
    }

    /// A request of a subagent, at the subagent's price: the turn that waits for it pays for
    /// it too.
    pub fn delegated_usage(
        &mut self,
        turn: &mut Turn,
        usage: &Usage,
        provider: &str,
        model: &str,
        price: Option<&Price>,
    ) {
        let at = ad_core::now_ms();
        self.tally(usage, provider, model, at, price.cloned(), false);
        turn.usage = Some(self.usage_value());
    }

    fn count(&mut self, usage: &Usage, provider: &str, model: &str, at: i64, interrupted: bool) {
        let price = self
            .price
            .as_ref()
            .filter(|(of, _)| of.provider == provider && of.id == model)
            .map(|(_, price)| price.clone());
        self.tally(usage, provider, model, at, price, interrupted);
    }

    fn tally(
        &mut self,
        usage: &Usage,
        provider: &str,
        model: &str,
        at: i64,
        price: Option<Price>,
        interrupted: bool,
    ) {
        let reported = usage.input + usage.output + usage.cache_read + usage.cache_write > 0;
        // A request without usage is unknown, not free.
        let priced = price.filter(|_| reported).and_then(|price| {
            let usd = price.pricing.cost_usd(usage, Some(at))?;
            Some((usd, price.metered))
        });
        if let Some(sums) = &self.sums {
            sums.record(&Response {
                provider: provider.to_string(),
                model: model.to_string(),
                usage: usage.clone(),
                at,
                interrupted,
                cost: priced.filter(|(_, metered)| *metered).map(|(usd, _)| usd),
            });
        }
        let total = &mut self.totals;
        match priced {
            Some((usd, metered)) => {
                total.points += usd / USD_PER_POINT;
                total.priced += 1;
                if metered {
                    *total.cost.get_or_insert(0.0) += usd;
                }
            }
            None => total.unpriced += 1,
        }
        total.requests += 1;
        total.incomplete |= !reported;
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
            "cost": self.totals.cost,
            "score": {
                "points": self.totals.points,
                "priced": self.totals.priced,
                "unpriced": self.totals.unpriced,
            },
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

    /// Adds one agent turn's time breakdown to the conversation turn.
    pub fn turn_timing(&mut self, turn: &mut Turn, timing: &ad_core::TurnTiming) {
        let total = turn.timing.get_or_insert_with(ad_core::TurnTiming::default);
        total.ttft_ms += timing.ttft_ms;
        total.generation_ms += timing.generation_ms;
        total.tools_ms += timing.tools_ms;
        total.retry_ms += timing.retry_ms;
        total.requests += timing.requests;
        total.retries += timing.retries;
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
            // What a `js` cell changed (crates/ad-ptc), for its +N −M and diffs, and how often it
            // called each helper, for its count and 「セッションのデータ」.
            if let Some(details) = result.details.as_ref() {
                for key in ["changes", "ops"] {
                    if let Some(value) = details.get(key) {
                        tool.extra.insert(key.into(), value.clone());
                    }
                }
            }
            // Written under the turn's lock: a screenshot is a few hundred KB, and the item must
            // name its files in the same change that ends it.
            if let Some(dir) = &self.pictures {
                let files = save_pictures(dir, result);
                if !files.is_empty() {
                    tool.extra.insert("images".into(), json!(files));
                }
            }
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
    fn timing_of_each_request_adds_up_on_the_turn() {
        let (mut turn, mut recorder) = (turn(), Recorder::default());
        let first = ad_core::TurnTiming {
            ttft_ms: 20,
            generation_ms: 100,
            tools_ms: 0,
            retry_ms: 5,
            requests: 1,
            retries: 1,
        };
        let second = ad_core::TurnTiming {
            ttft_ms: 30,
            generation_ms: 200,
            tools_ms: 400,
            retry_ms: 0,
            requests: 2,
            retries: 0,
        };
        recorder.turn_timing(&mut turn, &first);
        recorder.turn_timing(&mut turn, &second);
        let timing = turn.timing.unwrap();
        assert_eq!(timing.ttft_ms, 50);
        assert_eq!(timing.generation_ms, 300);
        assert_eq!(timing.tools_ms, 400);
        assert_eq!(timing.retry_ms, 5);
        assert_eq!(timing.requests, 3);
        assert_eq!(timing.retries, 1);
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
    fn the_changes_of_a_js_cell_go_on_its_item() {
        let (mut turn, mut recorder) = (turn(), Recorder::default());
        let changes = json!([{ "path": "F:/w/a.txt", "diff": "@@ -1 +1 @@\n-a\n+b", "added": 1, "removed": 1 }]);
        for (call, details) in [("c1", Some(json!({ "changes": changes }))), ("c2", None)] {
            recorder.tool_start(&mut turn, call, "js", &json!({ "code": "1" }));
            let mut output = ToolOutput::text("done");
            output.details = details;
            recorder.tool_end(&mut turn, call, &output);
        }
        let items = serde_json::to_value(&turn.items).unwrap();
        assert_eq!(items[0]["changes"], changes);
        assert!(items[1].get("changes").is_none(), "{items}");
    }

    #[test]
    fn pictures_of_a_result_are_kept_for_the_view() {
        let dir = std::env::temp_dir().join(format!("ad-tool-pictures-{}", uuid::Uuid::new_v4()));
        let mut turn = turn();
        let mut recorder = Recorder::counting(None, Some(dir.clone()));
        let png = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"png");
        let mut output = ToolOutput::text("Took a screenshot.");
        for media_type in ["image/png", "image/tiff"] {
            output.content.push(ContentBlock::Image {
                media_type: media_type.into(),
                data: png.clone(),
            });
        }
        recorder.tool_start(&mut turn, "c1", "mcp__chrome__take_screenshot", &json!({}));
        recorder.tool_end(&mut turn, "c1", &output);
        let items = serde_json::to_value(&turn.items).unwrap();
        let files = items[0]["images"].as_array().unwrap();
        assert_eq!(files.len(), 1, "{items}");
        let file = files[0].as_str().unwrap();
        assert!(crate::attachments::is_image_file(file) && file.ends_with(".png"));
        assert_eq!(std::fs::read(dir.join(file)).unwrap(), b"png");
        assert_eq!(items[0]["output"], "Took a screenshot.\n（画像）\n（画像）");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_priced_model_counts_its_bill_and_equivalent_and_not_missing_usage() {
        let model = ModelRef {
            provider: "deepseek".into(),
            id: "m".into(),
            reasoning: None,
            context_window: 0,
            max_output: 0,
            supports_images: false,
        };
        let rates = ad_config::pricing::Rates {
            input: Some(2.0),
            output: Some(10.0),
            ..Default::default()
        };
        let price = Price {
            pricing: ad_config::pricing::Pricing::PerToken(ad_config::pricing::CostTable {
                base: rates,
                tiers: Vec::new(),
            }),
            metered: true,
        };
        let (mut turn, mut recorder) = (turn(), Recorder::default());
        recorder.set_price(&model, Some(price));
        let usage = Usage {
            input: 1_000_000,
            output: 100_000,
            ..Usage::default()
        };
        recorder.extra_usage(&mut turn, &usage, "deepseek", "m");
        recorder.extra_usage(&mut turn, &Usage::default(), "deepseek", "m");
        recorder.extra_usage(&mut turn, &usage, "deepseek", "other");
        let value = turn.usage.unwrap();
        assert_eq!(value["cost"], 3.0);
        assert_eq!(
            value["score"],
            json!({ "points": 1500.0, "priced": 1, "unpriced": 2 })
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
