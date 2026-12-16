//! Codex app-server item notifications folded into a turn's items, in the shape the windows
//! show (`TurnItem` in web/src/types.ts). The old app's codex-events.js.

use serde_json::{Value, json};

/// JavaScript's rendering of a value the UI shows as text.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

fn lines(value: &Value) -> String {
    value
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

/// The UI summarizes edits from old and new text, not from a unified diff.
fn patch_input(changes: &Value) -> Value {
    let list = changes.as_array().cloned().unwrap_or_default();
    let first = list.first().cloned().unwrap_or_else(|| json!({}));
    let (mut before, mut after) = (Vec::new(), Vec::new());
    for line in first["diff"].as_str().unwrap_or("").split('\n') {
        if ["--- ", "+++ ", "@@", "diff ", "\\"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            continue;
        }
        if let Some(rest) = line.strip_prefix('-') {
            before.push(rest);
        } else if let Some(rest) = line.strip_prefix('+') {
            after.push(rest);
        } else if let Some(rest) = line.strip_prefix(' ') {
            before.push(rest);
            after.push(rest);
        }
    }
    json!({
        "path": field_or(&first, "path", json!("")),
        "old_string": before.join("\n"),
        "new_string": after.join("\n"),
        "changes": list,
    })
}

/// `value[key] ?? fallback`.
fn field_or(value: &Value, key: &str, fallback: Value) -> Value {
    match value.get(key) {
        Some(Value::Null) | None => fallback,
        Some(found) => found.clone(),
    }
}

/// JavaScript truthiness of an item field.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64() != Some(0.0),
        _ => true,
    }
}

fn normalize(
    item: &Value,
    completed: bool,
    previous: Option<&Value>,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    now: i64,
) -> Option<Value> {
    let id = item["id"].clone();
    let kind_of = item["type"].as_str().unwrap_or("");
    match kind_of {
        "agentMessage" => {
            return Some(json!({ "type": "agent", "id": id, "text": text(&item["text"]) }));
        }
        "reasoning" => {
            let mut summary = lines(&item["summary"]);
            if summary.is_empty() {
                summary = lines(&item["content"]);
            }
            return Some(json!({ "type": "thought", "id": id, "text": summary }));
        }
        _ => {}
    }
    let mut kind = "other";
    let mut input = json!({});
    let mut output = String::new();
    let name: String = match kind_of {
        "commandExecution" => {
            kind = "execute";
            input = json!({
                "command": field_or(item, "command", json!("")),
                "cwd": field_or(item, "cwd", json!("")),
                "exitCode": item["exitCode"],
            });
            output = text(&item["aggregatedOutput"]);
            "shell".into()
        }
        "fileChange" => {
            kind = "edit";
            input = patch_input(&item["changes"]);
            output = item["changes"]
                .as_array()
                .map(|changes| {
                    changes
                        .iter()
                        .map(|change| {
                            format!("{}\n{}", text(&change["path"]), text(&change["diff"]))
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n")
                })
                .unwrap_or_default();
            "edit".into()
        }
        "mcpToolCall" => {
            input = field_or(item, "arguments", json!({}));
            output = text(match &item["error"] {
                Value::Null => &item["result"],
                error => error,
            });
            format!("mcp__{}__{}", text(&item["server"]), text(&item["tool"]))
        }
        "dynamicToolCall" => {
            input = field_or(item, "arguments", json!({}));
            output = text(&item["contentItems"]);
            item["tool"].as_str().unwrap_or("tool").to_string()
        }
        "webSearch" => {
            kind = "search";
            input =
                json!({ "query": field_or(item, "query", json!("")), "action": item["action"] });
            output = text(&item["results"]);
            "web_search".into()
        }
        "imageView" => {
            kind = "read";
            input = json!({ "path": field_or(item, "path", json!("")) });
            "read_image".into()
        }
        "contextCompaction" => "contextCompaction".into(),
        "userMessage" | "" => return None,
        other => {
            output = text(item);
            other.to_string()
        }
    };
    let status_text = item["status"].as_str().unwrap_or("");
    let failed = status_text == "failed"
        || status_text == "declined"
        || item["success"] == Value::Bool(false)
        || truthy(&item["error"])
        || (kind_of == "commandExecution"
            && item["exitCode"].as_i64().is_some_and(|code| code != 0));
    let status = if failed {
        "failed"
    } else if completed {
        "completed"
    } else {
        "in_progress"
    };
    let earlier = |key: &str| previous.map(|previous| previous[key].clone());
    // The notification envelope carries Codex's lifecycle time in milliseconds; the item
    // itself and the receipt time are fallbacks.
    let started_at = started_at
        .map(Value::from)
        .or_else(|| Some(item["startedAtMs"].clone()).filter(|value| !value.is_null()));
    let completed_at = completed_at
        .map(Value::from)
        .or_else(|| Some(item["completedAtMs"].clone()).filter(|value| !value.is_null()));
    let started = [earlier("startedAt"), started_at]
        .into_iter()
        .flatten()
        .find(|value| !value.is_null())
        .unwrap_or_else(|| now.into());
    let ended = if completed {
        [earlier("endedAt"), completed_at]
            .into_iter()
            .flatten()
            .find(|value| !value.is_null())
            .unwrap_or_else(|| now.into())
    } else {
        Value::Null
    };
    Some(json!({
        "type": "tool", "id": id, "name": name, "kind": kind, "status": status,
        "input": input, "output": output, "startedAt": started, "endedAt": ended,
    }))
}

/// Applies one notification to a turn's items; whether it changed anything.
pub fn apply(items: &mut Vec<Value>, method: &str, params: &Value, now: i64) -> bool {
    let position = |items: &[Value], id: &str| {
        items
            .iter()
            .position(|entry| entry["id"].as_str() == Some(id))
    };
    if method == "item/started" || method == "item/completed" {
        let item = &params["item"];
        let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
            return false;
        };
        let at = position(items, id);
        let previous = at.map(|at| &items[at]);
        let started_at = params["startedAtMs"]
            .as_i64()
            .or_else(|| item["startedAtMs"].as_i64());
        let completed_at = params["completedAtMs"]
            .as_i64()
            .or_else(|| item["completedAtMs"].as_i64());
        let Some(next) = normalize(
            item,
            method == "item/completed",
            previous,
            started_at,
            completed_at,
            now,
        ) else {
            return false;
        };
        match at {
            Some(at) => items[at] = next,
            None => items.push(next),
        }
        return true;
    }
    let (kind, field) = match method {
        "item/agentMessage/delta" => ("agent", "text"),
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => ("thought", "text"),
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => ("tool", "output"),
        _ => return false,
    };
    let (Some(id), Some(delta)) = (
        params["itemId"].as_str().filter(|id| !id.is_empty()),
        params["delta"].as_str(),
    ) else {
        return false;
    };
    match position(items, id) {
        Some(at) => {
            let item = &mut items[at];
            if item["type"] != kind {
                return false;
            }
            // Appended in place: outputs grow by many small deltas.
            match item.get_mut(field) {
                Some(Value::String(existing)) => existing.push_str(delta),
                _ => item[field] = delta.into(),
            }
        }
        None => {
            let mut item = if kind == "tool" {
                let name = if method.starts_with("item/fileChange/") {
                    "edit"
                } else {
                    "shell"
                };
                json!({
                    "type": kind, "id": id, "name": name, "kind": "other",
                    "status": "in_progress", "input": {}, "output": "",
                    "startedAt": now, "endedAt": null,
                })
            } else {
                json!({ "type": kind, "id": id, "text": "" })
            };
            item[field] = delta.into();
            items.push(item);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_and_deltas_become_the_transcript() {
        let mut items = Vec::new();
        assert!(apply(
            &mut items,
            "item/agentMessage/delta",
            &json!({ "itemId": "a", "delta": "He" }),
            1
        ));
        assert!(apply(
            &mut items,
            "item/agentMessage/delta",
            &json!({ "itemId": "a", "delta": "llo" }),
            2
        ));
        assert_eq!(
            items[0],
            json!({ "type": "agent", "id": "a", "text": "Hello" })
        );
        // A delta of another kind for the same item is ignored.
        assert!(!apply(
            &mut items,
            "item/reasoning/textDelta",
            &json!({ "itemId": "a", "delta": "x" }),
            2
        ));

        apply(
            &mut items,
            "item/started",
            &json!({ "item": { "type": "commandExecution", "id": "c", "command": "ls", "cwd": "/w", "status": "inProgress" } }),
            10,
        );
        apply(
            &mut items,
            "item/commandExecution/outputDelta",
            &json!({ "itemId": "c", "delta": "out" }),
            11,
        );
        assert_eq!(items[1]["output"], "out");
        assert_eq!(items[1]["status"], "in_progress");
        assert_eq!(items[1]["endedAt"], Value::Null);
        apply(
            &mut items,
            "item/completed",
            &json!({ "item": { "type": "commandExecution", "id": "c", "command": "ls", "aggregatedOutput": "done", "exitCode": 2, "status": "completed" } }),
            20,
        );
        assert_eq!(
            items[1],
            json!({
                "type": "tool", "id": "c", "name": "shell", "kind": "execute", "status": "failed",
                "input": { "command": "ls", "cwd": "", "exitCode": 2 }, "output": "done",
                "startedAt": 10, "endedAt": 20,
            })
        );

        apply(
            &mut items,
            "item/completed",
            &json!({ "item": { "type": "fileChange", "id": "f", "status": "completed", "changes": [
                { "path": "a.txt", "kind": { "type": "update" }, "diff": "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n same" }
            ] } }),
            30,
        );
        assert_eq!(items[2]["input"]["old_string"], "old\nsame");
        assert_eq!(items[2]["input"]["new_string"], "new\nsame");
        assert_eq!(items[2]["input"]["path"], "a.txt");

        apply(
            &mut items,
            "item/completed",
            &json!({ "item": { "type": "mcpToolCall", "id": "m", "server": "s", "tool": "t", "arguments": { "q": 1 }, "result": { "ok": true }, "error": null, "status": "completed" } }),
            40,
        );
        assert_eq!(items[3]["name"], "mcp__s__t");
        assert_eq!(items[3]["status"], "completed");
        assert_eq!(items[3]["output"], "{\n  \"ok\": true\n}");

        assert!(!apply(
            &mut items,
            "item/completed",
            &json!({ "item": { "type": "userMessage", "id": "u" } }),
            50
        ));
        assert!(!apply(
            &mut items,
            "item/completed",
            &json!({ "item": {} }),
            50
        ));
        assert!(!apply(&mut items, "thread/started", &json!({}), 50));

        // Lifecycle times on the notification envelope win over the receipt time.
        apply(
            &mut items,
            "item/started",
            &json!({ "item": { "type": "commandExecution", "id": "e", "command": "x", "cwd": "", "status": "inProgress" }, "startedAtMs": 100 }),
            5,
        );
        apply(
            &mut items,
            "item/completed",
            &json!({ "item": { "type": "commandExecution", "id": "e", "command": "x", "cwd": "", "aggregatedOutput": "", "exitCode": 0, "status": "completed" }, "completedAtMs": 200 }),
            6,
        );
        let envelope = items.iter().find(|item| item["id"] == "e").unwrap();
        assert_eq!(envelope["startedAt"], 100);
        assert_eq!(envelope["endedAt"], 200);
    }
}
