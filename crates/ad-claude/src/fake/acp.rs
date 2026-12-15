//! The fake's `agy acp`: an ACP server over stdio that answers each prompt by its first word.
//! `ask` asks for a command's permission, `team` calls a tool of the server `agent-team`,
//! `slow` waits to be cancelled, `hang` never ends, `exit` ends the process, `said` repeats the
//! system prompt it was given, `quota` fails with agy's words for a used quota in the error's
//! `data` (how a real agy says it is not known); anything else is echoed. A session ID starting with `gone` is
//! unknown, one starting with `stale` can be loaded but not resumed. With [`SLOW_START_ENV`] set,
//! `initialize` is never answered. Each request is logged with
//! [`super::LOG_ENV`] as `{"acp": method, "params": ...}`.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use super::new_id;

/// Leaves `initialize` unanswered: an agy that takes long to start.
pub const SLOW_START_ENV: &str = "FAKE_AGY_SLOW_START";

fn send(message: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

fn update(session: &str, update: Value) {
    send(json!({ "jsonrpc": "2.0", "method": "session/update",
        "params": { "sessionId": session, "update": update } }));
}

fn log(method: &str, params: &Value) {
    super::log_line(json!({ "acp": method, "params": params }));
}

pub fn run() -> i32 {
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines().map_while(Result::ok);
    let mut system = String::new();
    while let Some(line) = lines.next() {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (Some(method), id) = (message["method"].as_str(), message["id"].clone()) else {
            continue;
        };
        let params = message["params"].clone();
        log(method, &params);
        let reply = |result: Value| send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        match method {
            "initialize" if std::env::var_os(SLOW_START_ENV).is_some() => {}
            "initialize" => reply(json!({ "protocolVersion": 1, "agentCapabilities": {
                "loadSession": true, "sessionCapabilities": { "resume": {} } } })),
            "session/new" | "session/resume" | "session/load" => {
                let saved = params["sessionId"].as_str().unwrap_or("");
                if saved.starts_with("gone")
                    || (method == "session/resume" && saved.starts_with("stale"))
                {
                    send(
                        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32002, "message": "no such session" } }),
                    );
                    continue;
                }
                if let Some(text) =
                    params["_meta"]["antigravity"]["systemPrompt"]["append"].as_str()
                {
                    system = text.to_string();
                }
                let session = params["sessionId"]
                    .as_str()
                    .map_or_else(new_id, str::to_string);
                let mut result = json!({ "sessionId": session });
                if let Ok(model) = std::env::var("FAKE_AGY_DEFAULT_MODEL") {
                    result["configOptions"] = json!([{ "id": "model", "category": "model", "type": "select", "currentValue": model }]);
                }
                reply(result);
            }
            "session/set_model" | "session/set_mode" => reply(json!({})),
            "session/prompt" => {
                let session = params["sessionId"].as_str().unwrap_or("").to_string();
                let text: Vec<&str> = params["prompt"]
                    .as_array()
                    .map(|blocks| {
                        blocks
                            .iter()
                            .filter_map(|block| block["text"].as_str())
                            .collect()
                    })
                    .unwrap_or_default();
                let text = text.join("\n");
                let first = if text.starts_with("[Agent Desk: 引き継ぎ /") {
                    "ask"
                } else if text.ends_with("fake-cancel") {
                    "cancelled"
                } else if text.ends_with("fake-refuse-prompt") {
                    "quota"
                } else {
                    text.split_whitespace().next().unwrap_or("")
                };
                let (answer, reason) = match first {
                    "cancelled" => (format!("echo: {text}"), "cancelled"),
                    "exit" => return 3,
                    "quota" => {
                        send(
                            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32603,
                            "message": "Internal error",
                            "data": { "details": "You've reached your quota limit. Resets 3h." } } }),
                        );
                        continue;
                    }
                    "hang" => {
                        for _ in lines.by_ref() {}
                        return 0;
                    }
                    "slow" => {
                        let cancelled = lines.by_ref().any(|line| line.contains("session/cancel"));
                        if !cancelled {
                            return 0;
                        }
                        ("stopped".to_string(), "cancelled")
                    }
                    "ask" | "team" => {
                        let (name, kind) = if first == "ask" {
                            ("run_command", "execute")
                        } else {
                            ("mcp_agent-team_list_children", "other")
                        };
                        let call = json!({ "toolCallId": "call-1", "name": name, "kind": kind,
                            "status": "pending", "rawInput": { "CommandLine": "rm x" } });
                        let mut started = call.clone();
                        started["sessionUpdate"] = "tool_call".into();
                        update(&session, started);
                        send(
                            json!({ "jsonrpc": "2.0", "id": "perm-1", "method": "session/request_permission",
                            "params": { "sessionId": session, "toolCall": call, "options": [
                                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                                { "optionId": "deny", "name": "Deny", "kind": "reject_once" }] } }),
                        );
                        let mut outcome = Value::Null;
                        for line in lines.by_ref() {
                            let Ok(answer) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            if answer["id"] == "perm-1" {
                                outcome = answer["result"]["outcome"].clone();
                                break;
                            }
                        }
                        let allowed = outcome["optionId"] == "allow";
                        update(
                            &session,
                            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call-1",
                            "status": if allowed { "completed" } else { "failed" } }),
                        );
                        let said = if allowed {
                            "allowed"
                        } else if outcome["outcome"] == "cancelled" {
                            "cancelled"
                        } else {
                            "rejected"
                        };
                        (said.to_string(), "end_turn")
                    }
                    "said" => (system.clone(), "end_turn"),
                    _ => (format!("echo: {text}"), "end_turn"),
                };
                let (head, tail) = answer.split_at(answer.floor_char_boundary(answer.len() / 2));
                for chunk in [head, tail] {
                    update(
                        &session,
                        json!({ "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": chunk } }),
                    );
                }
                update(
                    &session,
                    json!({ "sessionUpdate": "usage_update", "used": 120, "size": 1000 }),
                );
                let mut result = json!({ "stopReason": reason });
                if !text.contains("fake-no-usage") {
                    result["usage"] = json!({ "inputTokens": 100, "outputTokens": 20,
                        "cachedReadTokens": 50, "thoughtTokens": 5, "totalTokens": 120 });
                }
                reply(result);
            }
            _ if !id.is_null() => send(
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "unknown" } }),
            ),
            _ => {}
        }
    }
    0
}
