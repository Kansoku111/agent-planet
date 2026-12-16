//! Time breakdown of a GP turn (`TurnTiming` in ad-core). Times are unix milliseconds from the
//! app-server's item envelopes (`startedAtMs` / `completedAtMs`) when present and from our
//! receipt clock otherwise. Only milestones are timed (first output, item completion, retry,
//! approval request and answer); deltas never read the clock.

use std::collections::HashMap;

use ad_core::TurnTiming;
use serde_json::Value;

/// A measured span `[start, end]` in milliseconds.
type Span = (i64, i64);

/// Output items are the model's streamed text and thinking.
fn is_output(kind: &str) -> bool {
    matches!(kind, "agentMessage" | "reasoning")
}

/// Tool items whose execution time belongs in `toolsMs`. Compaction and unknown items are not
/// tools for this measurement.
fn is_tool(kind: &str) -> bool {
    matches!(
        kind,
        "commandExecution"
            | "fileChange"
            | "mcpToolCall"
            | "dynamicToolCall"
            | "webSearch"
            | "imageView"
    )
}

fn envelope_ms(params: &Value, item: &Value, key: &str) -> Option<i64> {
    params[key].as_i64().or_else(|| item[key].as_i64())
}

#[derive(Clone, Debug, Default)]
pub struct Timing {
    /// When Codex took the turn (`turn/started` or the answer to `turn/start`).
    start: Option<i64>,
    /// Waiting for the next model output began at this time.
    waiting_since: Option<i64>,
    /// A response is streaming output until its items finish, a tool starts, or usage arrives.
    outputting: bool,
    /// A retry wait began at this time (kept across repeated `willRetry` notices).
    retry_since: Option<i64>,
    output_items: HashMap<String, i64>,
    tool_items: HashMap<String, i64>,
    generation: Vec<Span>,
    tools: Vec<Span>,
    approvals: Vec<Span>,
    ttft_ms: i64,
    retry_ms: i64,
    retries: u32,
}

impl Timing {
    /// The turn started; only the first signal counts.
    pub fn start(&mut self, at: i64) {
        if self.start.is_none() {
            self.start = Some(at);
            self.waiting_since = Some(at);
        }
    }

    /// The model produced its first output for this response at `at`.
    fn begin_output(&mut self, at: i64) {
        if let Some(since) = self.retry_since.take() {
            self.retry_ms += (at - since).max(0);
        } else if let Some(since) = self.waiting_since.take() {
            self.ttft_ms += (at - since).max(0);
        }
        self.outputting = true;
    }

    /// One item notification, with the receipt time already read by the caller.
    pub fn observe(&mut self, method: &str, params: &Value, received: i64) {
        match method {
            "item/started" | "item/completed" => {
                let item = &params["item"];
                let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                    return;
                };
                let kind = item["type"].as_str().unwrap_or("");
                let started = envelope_ms(params, item, "startedAtMs");
                let completed = envelope_ms(params, item, "completedAtMs");
                if method == "item/started" {
                    self.item_started(kind, id, started.unwrap_or(received));
                } else {
                    self.item_completed(kind, id, completed.unwrap_or(received), started);
                }
            }
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta" => {
                let Some(id) = params["itemId"].as_str().filter(|id| !id.is_empty()) else {
                    return;
                };
                self.output_delta(id, received);
            }
            _ => {}
        }
    }

    fn item_started(&mut self, kind: &str, id: &str, at: i64) {
        if is_output(kind) {
            if self.waiting_since.is_some() || self.retry_since.is_some() {
                self.begin_output(at);
            }
            self.outputting = true;
            self.output_items
                .entry(id.to_string())
                .and_modify(|start| *start = (*start).min(at))
                .or_insert(at);
        } else if is_tool(kind) {
            // A tool call is also a model output: it can be the first output of a response,
            // and its execution starts now.
            if self.waiting_since.is_some() || self.retry_since.is_some() {
                self.begin_output(at);
            }
            self.outputting = false;
            self.tool_items
                .entry(id.to_string())
                .and_modify(|start| *start = (*start).min(at))
                .or_insert(at);
        }
    }

    fn item_completed(&mut self, kind: &str, id: &str, at: i64, started: Option<i64>) {
        if is_output(kind) {
            let start = self.output_items.remove(id).or(started).unwrap_or(at);
            if at > start {
                self.generation.push((start, at));
            }
        } else if is_tool(kind) {
            let opened = self.tool_items.remove(id);
            let start = opened.or(started).unwrap_or(at);
            if at > start {
                self.tools.push((start, at));
            }
            // The next model request waits from the last parallel tool's completion.
            if self.tool_items.is_empty() && (opened.is_some() || self.outputting) {
                self.outputting = false;
                self.waiting_since = Some(at);
            }
        }
    }

    /// A delta arrived. Only the first output of a response reads the clock; deltas for items
    /// already streaming cost nothing.
    fn output_delta(&mut self, id: &str, at: i64) {
        if self.output_items.contains_key(id) || self.outputting {
            return;
        }
        if self.waiting_since.is_some() || self.retry_since.is_some() {
            self.begin_output(at);
            self.output_items.insert(id.to_string(), at);
        }
    }

    /// A `thread/tokenUsage/updated` notice: the response's stream is over. Time is read
    /// only when this actually moves us to waiting for the next request.
    pub fn response_done(&mut self, now: impl FnOnce() -> i64) {
        if self.outputting && self.tool_items.is_empty() && self.retry_since.is_none() {
            let at = now();
            self.outputting = false;
            self.waiting_since = Some(at);
        }
    }

    /// An `error` notification with `willRetry: true`: the wait since the last boundary is
    /// retry time (failed attempt, backoff and the next attempt until its first output).
    pub fn retry(&mut self, at: i64) {
        self.retries += 1;
        if self.retry_since.is_none() {
            self.retry_since = Some(self.waiting_since.take().unwrap_or(at));
        }
        self.outputting = false;
    }

    /// A user approval or answer waited from `since` to `until`; it is not tool time.
    pub fn approval(&mut self, since: i64, until: i64) {
        if until > since {
            self.approvals.push((since, until));
        }
    }

    /// The turn ended at `ended`; `responses` is how many model responses were counted
    /// (the same value as the turn's `usage.requests`).
    pub fn snapshot(&mut self, ended: i64, responses: u32) -> TurnTiming {
        for (_, start) in std::mem::take(&mut self.output_items) {
            if ended > start {
                self.generation.push((start, ended));
            }
        }
        for (_, start) in std::mem::take(&mut self.tool_items) {
            if ended > start {
                self.tools.push((start, ended));
            }
        }
        if let Some(since) = self.retry_since.take() {
            self.retry_ms += (ended - since).max(0);
        }
        let tools = subtract(
            union(std::mem::take(&mut self.tools)),
            union(std::mem::take(&mut self.approvals)),
        );
        TurnTiming {
            ttft_ms: self.ttft_ms.max(0) as u64,
            generation_ms: measure(union(std::mem::take(&mut self.generation))),
            tools_ms: tools,
            retry_ms: self.retry_ms.max(0) as u64,
            requests: responses.saturating_add(self.retries),
            retries: self.retries,
        }
    }
}

fn union(mut spans: Vec<Span>) -> Vec<Span> {
    spans.retain(|(start, end)| end > start);
    spans.sort_unstable();
    let mut merged: Vec<Span> = Vec::new();
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn measure(spans: Vec<Span>) -> u64 {
    spans
        .iter()
        .map(|(start, end)| (end - start).max(0) as u64)
        .sum()
}

/// The length of `base` outside the `holes` (both already unions).
fn subtract(base: Vec<Span>, holes: Vec<Span>) -> u64 {
    let mut total: i64 = 0;
    for (start, end) in base {
        let mut cursor = start;
        for &(hole_start, hole_end) in &holes {
            if hole_end <= cursor {
                continue;
            }
            if hole_start >= end {
                break;
            }
            if hole_start > cursor {
                total += hole_start.min(end) - cursor;
            }
            cursor = cursor.max(hole_end);
            if cursor >= end {
                break;
            }
        }
        if cursor < end {
            total += end - cursor;
        }
    }
    total.max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn started(kind: &str, id: &str, at: i64) -> Value {
        json!({ "item": { "type": kind, "id": id }, "startedAtMs": at })
    }

    fn completed(kind: &str, id: &str, at: i64) -> Value {
        json!({ "item": { "type": kind, "id": id }, "completedAtMs": at })
    }

    #[test]
    fn ttft_generation_and_parallel_tools_use_the_envelopes() {
        let mut timing = Timing::default();
        timing.start(1_000);
        // The item envelope carries the server's timestamps, not the receipt clock.
        timing.observe("item/started", &started("reasoning", "t", 1_050), 9_999);
        timing.observe("item/completed", &completed("reasoning", "t", 1_250), 9_999);
        timing.observe("item/started", &started("agentMessage", "a", 1_260), 9_999);
        timing.observe(
            "item/completed",
            &completed("agentMessage", "a", 1_360),
            9_999,
        );
        // Two parallel tools: the union is 500ms, not 600ms.
        timing.observe(
            "item/started",
            &started("commandExecution", "c1", 1_500),
            9_999,
        );
        timing.observe(
            "item/started",
            &started("commandExecution", "c2", 1_550),
            9_999,
        );
        timing.observe(
            "item/completed",
            &completed("commandExecution", "c1", 1_900),
            9_999,
        );
        timing.observe(
            "item/completed",
            &completed("commandExecution", "c2", 2_000),
            9_999,
        );
        let timing = timing.snapshot(2_100, 2);
        assert_eq!(timing.ttft_ms, 50);
        assert_eq!(timing.generation_ms, 300);
        assert_eq!(timing.tools_ms, 500);
        assert_eq!(timing.retry_ms, 0);
        assert_eq!((timing.requests, timing.retries), (2, 0));
    }

    #[test]
    fn approval_waits_are_cut_out_of_tool_time() {
        let mut timing = Timing::default();
        timing.start(1_000);
        timing.observe(
            "item/started",
            &started("commandExecution", "c", 1_100),
            1_100,
        );
        // Waiting for the user from 1_200 to 1_600 is not execution time.
        timing.approval(1_200, 1_600);
        timing.observe(
            "item/completed",
            &completed("commandExecution", "c", 1_900),
            1_900,
        );
        // An approval outside a tool never makes the total negative.
        timing.approval(500, 900);
        let timing = timing.snapshot(2_000, 1);
        assert_eq!(timing.tools_ms, 400);
        // The tool call was the first output of the turn.
        assert_eq!(timing.ttft_ms, 100);
    }

    #[test]
    fn tool_time_is_the_union_after_overlapping_approvals() {
        let mut timing = Timing::default();
        timing.start(0);
        timing.observe("item/started", &started("commandExecution", "a", 100), 100);
        timing.observe("item/started", &started("commandExecution", "b", 120), 120);
        timing.approval(150, 250);
        timing.approval(220, 300);
        timing.observe(
            "item/completed",
            &completed("commandExecution", "a", 400),
            400,
        );
        timing.observe(
            "item/completed",
            &completed("commandExecution", "b", 500),
            500,
        );
        let timing = timing.snapshot(600, 1);
        // [100,500] minus [150,300] = 250.
        assert_eq!(timing.tools_ms, 250);
    }

    #[test]
    fn retry_wait_is_kept_out_of_ttft_and_counted_as_a_request() {
        let mut timing = Timing::default();
        timing.start(1_000);
        timing.retry(1_050);
        // Each notice is a retry; a second one in the same wait does not restart the span.
        timing.retry(1_100);
        timing.observe("item/started", &started("agentMessage", "a", 1_300), 1_300);
        timing.observe(
            "item/completed",
            &completed("agentMessage", "a", 1_350),
            1_350,
        );
        let timing = timing.snapshot(1_400, 1);
        assert_eq!(timing.retry_ms, 300);
        assert_eq!(timing.ttft_ms, 0);
        assert_eq!(timing.generation_ms, 50);
        assert_eq!((timing.requests, timing.retries), (3, 2));
    }

    #[test]
    fn a_delta_before_item_started_still_marks_the_first_output() {
        let mut timing = Timing::default();
        timing.start(1_000);
        timing.observe(
            "item/agentMessage/delta",
            &json!({ "itemId": "a", "delta": "hi" }),
            1_080,
        );
        timing.observe("item/started", &started("agentMessage", "a", 1_075), 1_075);
        timing.observe(
            "item/completed",
            &completed("agentMessage", "a", 1_200),
            1_200,
        );
        let timing = timing.snapshot(1_300, 1);
        assert_eq!(timing.ttft_ms, 80);
        assert_eq!(timing.generation_ms, 125);
    }

    #[test]
    fn a_retry_left_open_at_turn_end_runs_until_the_end() {
        let mut timing = Timing::default();
        timing.start(1_000);
        timing.retry(1_010);
        let timing = timing.snapshot(1_120, 0);
        assert_eq!(timing.retry_ms, 120);
        assert_eq!((timing.requests, timing.retries), (1, 1));
    }
}
