//! What `claude -p --output-format stream-json` writes, folded into the turn the thread view
//! shows (the old claude-runner.js `applyEvent` and claude-limits.js).

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::transcript::{Item, ToolStatus, Turn};

/// The longest tool output kept for the view.
const OUTPUT_KEEP: usize = 8000;

/// The first `max` characters, with a mark when something was cut.
pub(super) fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// A tool result's content (a string or content blocks) as text.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| match block["type"].as_str() {
                Some("text") => block["text"].as_str().unwrap_or("").to_string(),
                Some("image") => "[画像]".to_string(),
                _ => block.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn blocks(event: &Value) -> &[Value] {
    event["message"]["content"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// Adds an assistant message's text, thoughts and tool calls, and the results of its tools.
/// True when the turn changed.
pub fn apply_event(turn: &mut Turn, event: &Value, now: i64) -> bool {
    let mut changed = false;
    match event["type"].as_str() {
        Some("assistant") => {
            let message = event["message"]["id"]
                .as_str()
                .or_else(|| event["uuid"].as_str())
                .unwrap_or("message");
            for (index, block) in blocks(event).iter().enumerate() {
                let id = format!("{message}-{index}");
                let said = |name: &str| {
                    block[name]
                        .as_str()
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_string)
                };
                let item = match block["type"].as_str() {
                    Some("text") => said("text").map(|text| Item::Agent {
                        id,
                        text,
                        claude_login_required: false,
                    }),
                    Some("thinking") => said("thinking").map(|text| Item::Thought { id, text }),
                    Some("tool_use") => Some(Item::Tool {
                        id: block["id"].as_str().unwrap_or("").to_string(),
                        name: block["name"].as_str().unwrap_or("").to_string(),
                        kind: "other",
                        status: ToolStatus::InProgress,
                        input: block["input"].as_object().cloned().unwrap_or_else(Map::new),
                        output: None,
                        started_at: now,
                        ended_at: None,
                    }),
                    _ => None,
                };
                if let Some(item) = item {
                    turn.items.push(item);
                    changed = true;
                }
            }
        }
        Some("user") => {
            for block in blocks(event) {
                if block["type"] != "tool_result" {
                    continue;
                }
                let wanted = block["tool_use_id"].as_str().unwrap_or("");
                for item in &mut turn.items {
                    if let Item::Tool {
                        id,
                        status,
                        output,
                        ended_at,
                        ..
                    } = item
                        && id == wanted
                    {
                        *output = Some(clip(&result_text(&block["content"]), OUTPUT_KEEP));
                        *status = if block["is_error"] == true {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Completed
                        };
                        *ended_at = Some(now);
                        changed = true;
                        break;
                    }
                }
            }
        }
        _ => {}
    }
    changed
}

/// The token counts reported with a turn's result. The cost is Claude Code's own estimate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultUsage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

pub(super) fn result_usage(result: &Value) -> Option<ResultUsage> {
    let usage = result["usage"].as_object()?;
    let count = |name: &str| usage.get(name).and_then(Value::as_i64).unwrap_or(0);
    Some(ResultUsage {
        input: count("input_tokens"),
        output: count("output_tokens"),
        cache_read: count("cache_read_input_tokens"),
        cache_write: count("cache_creation_input_tokens"),
        cost_usd: result["total_cost_usd"].as_f64(),
    })
}

/// The subscription's limit windows (`ClaudeLimits` in web/src/types.ts), from a
/// `rate_limit_event`'s `rate_limit_info`. None when it carries no usage (older Claude Code
/// sends only a status and a reset time). `utilization` is a fraction of the limit.
pub(super) fn rate_limits(info: &Value, now: i64) -> Option<Value> {
    const WINDOWS: [(&str, &str, u64); 2] = [
        ("five_hour", "5時間", 5 * 3600),
        ("seven_day", "週間", 7 * 86400),
    ];
    let windows: Vec<Value> = WINDOWS
        .iter()
        .filter_map(|(key, label, seconds)| {
            let entry = &info["unifiedWindows"][*key];
            let used = entry["utilization"].as_f64()?;
            // Unix seconds, or milliseconds if that is what came.
            let reset = entry["resetsAt"]
                .as_f64()
                .filter(|at| *at > 0.0)
                .map(|at| if at < 1e12 { at * 1000.0 } else { at } as i64);
            Some(json!({ "label": label, "seconds": seconds,
                "usedPercent": (used * 100.0).clamp(0.0, 100.0), "resetAt": reset }))
        })
        .collect();
    (!windows.is_empty()).then(|| json!({ "status": "ok", "windows": windows, "fetchedAt": now }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Prompt, TurnStatus};

    fn turn() -> Turn {
        Turn {
            id: "t".into(),
            started_at: 0,
            ended_at: None,
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            user: Prompt {
                text: String::new(),
                images: Vec::new(),
                notification: false,
            },
            items: Vec::new(),
            usage: None,
            total_score: None,
            background: Vec::new(),
            output_speed: None,
            timing: None,
            rev: 0,
        }
    }

    #[test]
    fn empty_text_is_left_out_and_long_tool_output_is_cut() {
        let mut turn = turn();
        let blank = json!({ "type": "assistant", "message": { "id": "m",
            "content": [{ "type": "text", "text": "  " }, { "type": "thinking", "thinking": "" }] } });
        assert!(!apply_event(&mut turn, &blank, 1));
        let call = json!({ "type": "assistant", "message": { "id": "m", "content": [
            { "type": "thinking", "thinking": "考える" },
            { "type": "tool_use", "id": "t", "name": "Read", "input": { "file_path": "a" } }] } });
        assert!(apply_event(&mut turn, &call, 1));
        let answered = json!({ "type": "user", "message": { "content": [{ "type": "tool_result",
            "tool_use_id": "t", "content": "x".repeat(9000), "is_error": true }] } });
        assert!(apply_event(&mut turn, &answered, 2));
        let unknown = json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "other", "content": "y" }] } });
        assert!(!apply_event(&mut turn, &unknown, 2));
        let items = serde_json::to_value(&turn.items).unwrap();
        assert_eq!(
            items[0],
            json!({ "type": "thought", "id": "m-0", "text": "考える" })
        );
        assert_eq!(items[1]["status"], "failed");
        assert_eq!(items[1]["endedAt"], 2);
        assert_eq!(
            items[1]["output"].as_str().unwrap().chars().count(),
            OUTPUT_KEEP + 1
        );
    }

    #[test]
    fn limit_windows_come_from_what_the_event_reports() {
        let info = json!({ "unifiedWindows": {
            "seven_day": { "utilization": 1.4, "resetsAt": 1_900_000_000_000_i64 },
            "five_hour": { "utilization": 0.25, "resetsAt": 1_900_000_000 } } });
        let limits = rate_limits(&info, 7).unwrap();
        assert_eq!(limits["fetchedAt"], 7);
        assert_eq!(
            limits["windows"],
            json!([
                { "label": "5時間", "seconds": 18000, "usedPercent": 25.0, "resetAt": 1_900_000_000_000_i64 },
                { "label": "週間", "seconds": 604800, "usedPercent": 100.0, "resetAt": 1_900_000_000_000_i64 },
            ])
        );
        assert_eq!(rate_limits(&json!({ "status": "allowed" }), 7), None);
    }
}
