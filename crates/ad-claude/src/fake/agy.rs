//! The fake's `agy --input-format stream-json --output-format stream-json`: each message on stdin
//! is a turn, answered with an echo in AGY's events; `fail` ends it in an error. It ends at the
//! end of its input, as agy does.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use super::new_id;

fn send(event: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

pub fn run(args: &[String]) -> i32 {
    let value = |name: &str| {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|at| args.get(at + 1))
            .cloned()
    };
    let conversation = value("--conversation").unwrap_or_else(new_id);
    let model = value("--model").unwrap_or_else(|| "gemini-test".into());
    send(json!({ "event": "init", "conversation_id": conversation,
        "init": { "model": model, "tools": ["view_file"], "permission_mode": "always-proceed" } }));
    let mut step = 0;
    let mut code = 0;
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let text = message["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let update = |step: i64, fields: Value| {
            let mut update = json!({ "conversation_id": conversation, "step_index": step });
            if let (Some(update), Value::Object(fields)) = (update.as_object_mut(), fields) {
                update.extend(fields);
            }
            send(json!({ "event": "step_update", "step_update": update }));
        };
        update(step, json!({ "state": "DONE", "step_type": "user_input" }));
        if text.starts_with("fail") {
            send(
                json!({ "event": "result", "result": { "conversation_id": conversation,
                "status": "ERROR", "response": "", "error": "fake failure", "num_turns": 0 } }),
            );
            code = 1;
            break;
        }
        let reply = format!("echo: {text}");
        update(
            step + 1,
            json!({ "state": "ACTIVE", "step_type": "agent_response", "text_delta": reply }),
        );
        update(
            step + 1,
            json!({ "state": "DONE", "step_type": "agent_response",
            "usage": { "input_tokens": 100, "output_tokens": 20, "thinking_tokens": 5, "cache_read_tokens": 0 } }),
        );
        send(
            json!({ "event": "result", "result": { "conversation_id": conversation,
            "status": "SUCCESS", "response": reply, "num_turns": 1 } }),
        );
        step += 2;
    }
    code
}
