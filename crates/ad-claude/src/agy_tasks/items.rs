//! What `agy acp` reports during a turn (`session/update`), folded into the turn's items in the
//! shape the windows show (`TurnItem` in web/src/types.ts).
//!
//! AGY names its tools its own way (`view_file`, `run_command`, `write_file`); the views know
//! the app's names, so a call is named after ACP's `kind` and its input gets the app's field
//! names beside AGY's own.

use serde_json::{Map, Value, json};
use uuid::Uuid;

/// Applies one `session/update`; whether the items changed.
pub fn apply(items: &mut Vec<Value>, update: &Value, now: i64) -> bool {
    match update["sessionUpdate"].as_str().unwrap_or("") {
        "agent_message_chunk" => append_text(items, "agent", &update["content"]),
        "agent_thought_chunk" => append_text(items, "thought", &update["content"]),
        "tool_call" | "tool_call_update" => {
            upsert_tool(items, update, now);
            true
        }
        "plan" => {
            let entries = update["entries"].clone();
            match items.iter_mut().find(|item| item["type"] == "plan") {
                Some(plan) => plan["entries"] = entries,
                None => items.push(json!({ "type": "plan", "id": "plan", "entries": entries })),
            }
            true
        }
        _ => false,
    }
}

fn append_text(items: &mut Vec<Value>, kind: &str, content: &Value) -> bool {
    let Some(text) = content["text"].as_str().filter(|text| !text.is_empty()) else {
        return false;
    };
    if let Some(last) = items.last_mut()
        && last["type"] == kind
        && let Some(existing) = last["text"].as_str()
    {
        last["text"] = format!("{existing}{text}").into();
        return true;
    }
    items.push(json!({ "type": kind, "id": Uuid::new_v4().to_string(), "text": text }));
    true
}

/// A tool call as the views show it: `ToolItem`. A later update only names what changed.
pub fn upsert_tool(items: &mut Vec<Value>, call: &Value, now: i64) -> usize {
    let id = call["toolCallId"].as_str().unwrap_or_default().to_string();
    let at = match items
        .iter()
        .position(|item| item["type"] == "tool" && item["id"] == id.as_str())
    {
        Some(at) => at,
        None => {
            items.push(json!({
                "type": "tool", "id": id, "name": "tool", "kind": "other",
                "status": "pending", "input": {}, "output": "", "startedAt": now,
                "endedAt": null, "agy": {},
            }));
            items.len() - 1
        }
    };
    let item = &mut items[at];
    // What AGY said so far, kept apart from the shape the views get.
    let mut raw = item["agy"].as_object().cloned().unwrap_or_default();
    for key in [
        "name",
        "title",
        "kind",
        "rawInput",
        "locations",
        "content",
        "rawOutput",
    ] {
        if let Some(value) = call.get(key).filter(|value| !value.is_null()) {
            raw.insert(key.into(), value.clone());
        }
    }
    let status = match call["status"].as_str() {
        Some(status @ ("pending" | "in_progress" | "completed" | "failed")) => Some(status),
        _ => None,
    };
    if let Some(status) = status {
        // A call that waits for the user's answer stays pending until it is given.
        if item.get("permission").is_none() || status != "in_progress" {
            item["status"] = status.into();
        }
        if matches!(status, "completed" | "failed") && item["endedAt"].is_null() {
            item["endedAt"] = now.into();
        }
    }
    let (name, input) = shape(&raw);
    item["name"] = name.into();
    item["kind"] = raw.get("kind").cloned().unwrap_or_else(|| "other".into());
    item["input"] = input;
    item["output"] = output(&raw).into();
    item["agy"] = Value::Object(raw);
    at
}

/// The first of AGY's field names that is there.
fn first<'a>(input: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| input.get(*key).filter(|value| !value.is_null()))
}

/// The app's name for a call and its input with the app's field names added.
fn shape(raw: &Map<String, Value>) -> (String, Value) {
    let mut input = raw
        .get("rawInput")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let location = raw
        .get("locations")
        .and_then(|locations| locations[0]["path"].as_str())
        .map(Value::from);
    let path = first(
        &input,
        &[
            "Path",
            "AbsolutePath",
            "TargetFile",
            "FilePath",
            "DirectoryPath",
            "SearchPath",
            "path",
        ],
    )
    .cloned()
    .or(location);
    if let Some(path) = path {
        input.entry("path").or_insert(path);
    }
    let agy_name = raw
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| raw.get("title").and_then(Value::as_str))
        .unwrap_or("tool")
        .to_string();
    let diff = raw
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.iter().find(|entry| entry["type"] == "diff"))
        .cloned();
    let name = match raw.get("kind").and_then(Value::as_str).unwrap_or("") {
        "execute" => {
            if let Some(command) = first(&input, &["CommandLine", "Command", "command"]).cloned() {
                input.insert("command".into(), command);
            }
            "shell".to_string()
        }
        "edit" => match diff {
            Some(diff) if diff["oldText"].as_str().is_some_and(|old| !old.is_empty()) => {
                input.insert("old_string".into(), diff["oldText"].clone());
                input.insert("new_string".into(), diff["newText"].clone());
                "edit".to_string()
            }
            Some(diff) => {
                input.insert("content".into(), diff["newText"].clone());
                "write".to_string()
            }
            None => match first(&input, &["Content", "CodeContent"]).cloned() {
                Some(content) => {
                    input.insert("content".into(), content);
                    "write".to_string()
                }
                None => "edit".to_string(),
            },
        },
        "read" => "read".to_string(),
        "search" => {
            if let Some(pattern) =
                first(&input, &["Query", "Pattern", "SearchPattern", "query"]).cloned()
            {
                input.insert("pattern".into(), pattern);
            }
            "grep".to_string()
        }
        "fetch" => {
            if let Some(url) = first(&input, &["Url", "URL", "url"]).cloned() {
                input.insert("url".into(), url);
            }
            "web_fetch".to_string()
        }
        _ => agy_name,
    };
    (name, Value::Object(input))
}

fn output(raw: &Map<String, Value>) -> String {
    let content: Vec<&str> = raw
        .get("content")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| entry["type"] == "content")
                .filter_map(|entry| entry["content"]["text"].as_str())
                .collect()
        })
        .unwrap_or_default();
    if !content.is_empty() {
        return content.join("\n\n");
    }
    match raw.get("rawOutput") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Object(object)) if object.is_empty() => String::new(),
        Some(other) => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

/// Marks a call as waiting for the user (`session/request_permission`).
pub fn ask(items: &mut Vec<Value>, call: &Value, request_id: &str, options: &Value, now: i64) {
    let at = upsert_tool(items, call, now);
    let item = &mut items[at];
    item["status"] = "pending".into();
    item["permission"] = json!({ "requestId": request_id, "options": options });
}

/// The user answered, or nobody will: `decision` is `allowed`, `rejected` or `cancelled`.
pub fn answered(items: &mut [Value], request_id: &str, decision: &str) -> bool {
    let Some(item) = items
        .iter_mut()
        .find(|item| item["permission"]["requestId"] == request_id)
    else {
        return false;
    };
    if let Some(object) = item.as_object_mut() {
        object.remove("permission");
    }
    item["decision"] = decision.into();
    if decision != "allowed" {
        item["status"] = "failed".into();
    } else if item["status"] == "pending" {
        item["status"] = "in_progress".into();
    }
    true
}

/// The kind of the option a request offered under this ID.
pub fn option_kind(items: &[Value], request_id: &str, option_id: &str) -> Option<String> {
    let item = items
        .iter()
        .find(|item| item["permission"]["requestId"] == request_id)?;
    let options = item["permission"]["options"].as_array()?;
    let option = options
        .iter()
        .find(|option| option["optionId"] == option_id)?;
    option["kind"].as_str().map(str::to_string)
}

/// Every question still open in a turn, when it ends without answers.
pub fn cancel_all(items: &mut [Value]) {
    let open: Vec<String> = items
        .iter()
        .filter_map(|item| item["permission"]["requestId"].as_str().map(str::to_string))
        .collect();
    for id in open {
        answered(items, &id, "cancelled");
    }
    for item in items.iter_mut() {
        if item["type"] == "tool"
            && matches!(item["status"].as_str(), Some("pending" | "in_progress"))
        {
            item["status"] = "failed".into();
        }
    }
}

/// A line of Agent Planet's own in the turn.
pub fn notice(text: &str) -> Value {
    json!({ "type": "notice", "id": Uuid::new_v4().to_string(), "level": "warning", "text": text })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_join_into_one_message() {
        let mut items = Vec::new();
        let chunk = |text: &str| json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } });
        assert!(apply(&mut items, &chunk("Hello, "), 1));
        assert!(apply(&mut items, &chunk("world"), 2));
        apply(
            &mut items,
            &json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "hmm" } }),
            3,
        );
        assert!(apply(&mut items, &chunk("!"), 4));
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["text"], "Hello, world");
        assert_eq!(items[1]["type"], "thought");
        assert!(!apply(
            &mut items,
            &json!({ "sessionUpdate": "available_commands_update" }),
            5
        ));
    }

    #[test]
    fn agys_tools_get_the_apps_names() {
        let mut items = Vec::new();
        apply(
            &mut items,
            &json!({ "sessionUpdate": "tool_call", "toolCallId": "a", "name": "write_file",
            "kind": "edit", "status": "in_progress", "rawInput": { "Path": "C:/w/note.txt", "Content": "x" } }),
            1,
        );
        apply(
            &mut items,
            &json!({ "sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "completed",
            "content": [{ "type": "diff", "path": "/C:/w/note.txt", "newText": "x" }] }),
            2,
        );
        assert_eq!(items[0]["name"], "write");
        assert_eq!(items[0]["input"]["path"], "C:/w/note.txt");
        assert_eq!(items[0]["input"]["content"], "x");
        assert_eq!(items[0]["status"], "completed");
        assert_eq!(items[0]["endedAt"], 2);
        apply(
            &mut items,
            &json!({ "sessionUpdate": "tool_call", "toolCallId": "b", "name": "run_command",
            "kind": "execute", "status": "completed", "rawInput": { "CommandLine": "cargo test" },
            "content": [{ "type": "content", "content": { "type": "text", "text": "ok" } }] }),
            3,
        );
        assert_eq!(items[1]["name"], "shell");
        assert_eq!(items[1]["input"]["command"], "cargo test");
        assert_eq!(items[1]["output"], "ok");
        apply(
            &mut items,
            &json!({ "sessionUpdate": "tool_call", "toolCallId": "c", "name": "mcp_probe_echo",
            "kind": "other", "status": "completed", "rawOutput": "echoed" }),
            4,
        );
        assert_eq!(items[2]["name"], "mcp_probe_echo");
        assert_eq!(items[2]["output"], "echoed");
    }

    #[test]
    fn a_question_waits_for_its_answer() {
        let mut items = Vec::new();
        let call = json!({ "toolCallId": "a", "name": "run_command", "kind": "execute", "status": "pending",
            "rawInput": { "CommandLine": "rm x" } });
        let options = json!([{ "optionId": "allow", "name": "Allow", "kind": "allow_once" },
            { "optionId": "deny", "name": "Deny", "kind": "reject_once" }]);
        ask(&mut items, &call, "r1", &options, 1);
        assert_eq!(items[0]["permission"]["requestId"], "r1");
        // AGY reports the call running before the answer: it still waits.
        apply(
            &mut items,
            &json!({ "sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "in_progress" }),
            2,
        );
        assert_eq!(items[0]["status"], "pending");
        assert_eq!(
            option_kind(&items, "r1", "deny").as_deref(),
            Some("reject_once")
        );
        assert!(answered(&mut items, "r1", "rejected"));
        assert!(items[0].get("permission").is_none());
        assert_eq!(items[0]["decision"], "rejected");
        assert_eq!(items[0]["status"], "failed");
        assert!(!answered(&mut items, "r1", "allowed"));
    }

    #[test]
    fn an_ended_turn_leaves_nothing_waiting() {
        let mut items = Vec::new();
        ask(
            &mut items,
            &json!({ "toolCallId": "a", "kind": "execute" }),
            "r1",
            &json!([]),
            1,
        );
        apply(
            &mut items,
            &json!({ "sessionUpdate": "tool_call", "toolCallId": "b", "kind": "read", "status": "in_progress" }),
            1,
        );
        cancel_all(&mut items);
        assert_eq!(items[0]["decision"], "cancelled");
        assert_eq!(items[1]["status"], "failed");
    }
}
