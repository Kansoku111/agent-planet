//! The fake's `-p --input-format stream-json` mode. A message's first word
//! picks what happens: `fail`, `crash`, `hang`, `tool`, `deny`,
//! `no-message-usage`, `steer` (waits for a second message), `ignore-steer`,
//! `background <ms>` (`0`: it never ends), `background-quiet <ms>` (it ends
//! without a turn of Claude Code's own), `watch` (a Monitor that only
//! `stop_task` ends); anything else is answered with an echo.

use std::io::{BufRead, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Flags, new_id};

fn send(event: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

struct Run {
    session: String,
    model: String,
    messages: u32,
}

impl Run {
    fn init(&self) {
        send(
            json!({ "type": "system", "subtype": "init", "session_id": self.session,
            "model": self.model }),
        );
    }

    fn assistant(&mut self, content: Value, usage: bool) {
        self.messages += 1;
        let mut message = json!({ "id": format!("msg_{}", new_id()), "role": "assistant",
            "model": self.model, "content": content });
        if usage {
            message["usage"] = json!({ "input_tokens": 100, "output_tokens": 20 });
        }
        send(
            json!({ "type": "assistant", "message": message, "parent_tool_use_id": null,
            "uuid": new_id() }),
        );
    }

    fn say(&mut self, text: &str) {
        self.assistant(json!([{ "type": "text", "text": text }]), true);
    }

    fn result(&self, text: &str, extra: Value) {
        let mut result = json!({ "type": "result", "subtype": "success", "is_error": false,
            "result": text, "stop_reason": "end_turn", "num_turns": 1,
            "usage": { "input_tokens": 100, "output_tokens": 20 }, "total_cost_usd": 0.01 });
        if let (Some(fields), Value::Object(extra)) = (result.as_object_mut(), extra) {
            fields.extend(extra);
        }
        send(result);
    }

    fn background(&self, tasks: Value) {
        send(json!({ "type": "system", "subtype": "background_tasks_changed", "tasks": tasks }));
    }

    /// A reply that arrives over a little more than a second. `then_tool` ends it with a
    /// call, whose arguments are not text.
    fn stream(&mut self, then_tool: bool) {
        let part = |event: Value| {
            send(json!({ "type": "stream_event", "parent_tool_use_id": null, "event": event }));
        };
        let delta = |text: String| {
            part(json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "text_delta", "text": text } }));
        };
        part(
            json!({ "type": "message_start", "message": { "id": "msg_stream", "model": self.model,
            "usage": { "input_tokens": 100, "output_tokens": 1 } } }),
        );
        delta("a".into());
        for _ in 0..2 {
            thread::sleep(Duration::from_millis(600));
            delta("x".repeat(200));
        }
        // Long enough for a rate to be shown while the reply is still coming.
        thread::sleep(Duration::from_millis(700));
        if then_tool {
            part(json!({ "type": "content_block_start", "index": 1,
                "content_block": { "type": "tool_use", "id": "toolu_2", "name": "Bash" } }));
            thread::sleep(Duration::from_millis(100));
        }
        part(json!({ "type": "message_stop" }));
        self.say("streamed");
        self.result("streamed", json!({}));
    }

    /// A reply with what a real stream carries besides it.
    fn echo(&mut self, text: &str) {
        send(
            json!({ "type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "message_start", "message": { "id": "msg_stream", "model": self.model,
            "usage": { "input_tokens": 100, "output_tokens": 1 } } } }),
        );
        send(
            json!({ "type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "message_delta", "usage": { "output_tokens": 20 } } }),
        );
        send(
            json!({ "type": "rate_limit_event", "rate_limit_info": { "unifiedWindows": {
            "five_hour": { "utilization": 0.25, "resetsAt": 1_900_000_000 } } } }),
        );
        let reply = format!("echo: {text}");
        send(
            json!({ "type": "assistant", "parent_tool_use_id": null, "message": {
            "id": "msg_stream", "role": "assistant", "model": self.model,
            "content": [{ "type": "text", "text": reply }],
            "usage": { "input_tokens": 100, "output_tokens": 1 } } }),
        );
        self.result(&reply, json!({}));
    }
}

/// A message from stdin: its text, and the uuid to give back when taken.
fn receive(inputs: &Receiver<Value>, wait: Duration) -> Result<Value, RecvTimeoutError> {
    inputs.recv_timeout(wait)
}

fn replay(message: &Value) {
    if message["uuid"].is_string() {
        let mut replayed = message.clone();
        replayed["isReplay"] = json!(true);
        send(replayed);
    }
}

const FOREVER: Duration = Duration::from_secs(600);

pub(super) fn run(flags: Flags) -> i32 {
    let (lines, inputs) = channel();
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && lines.send(message).is_err()
            {
                break;
            }
        }
    });
    let mut run = Run {
        session: flags.session.clone(),
        model: flags.model.clone().unwrap_or("claude-fake".into()),
        messages: 0,
    };
    // Ends when stdin closes.
    while let Ok(message) = inputs.recv() {
        let text = text_of(&message["message"]["content"]);
        let mut words = text.split_whitespace();
        let first = words.next().unwrap_or("");
        let number = words.next().and_then(|word| word.parse::<u64>().ok());
        run.init();
        replay(&message);
        match first {
            "fail" => {
                run.result(
                    "boom",
                    json!({ "subtype": "error_during_execution", "is_error": true }),
                );
                return 1;
            }
            "crash" => {
                eprintln!("fake crash");
                return 3;
            }
            "stream" => run.stream(false),
            "stream-tool" => run.stream(true),
            "hang" => {
                thread::sleep(FOREVER);
            }
            "tool" => {
                run.assistant(
                    json!([{ "type": "thinking", "thinking": "look first" },
                        { "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "ls" } }]),
                    true,
                );
                send(
                    json!({ "type": "user", "message": { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": [
                        { "type": "text", "text": "a.txt" } ] } ] } }),
                );
                run.say("one file");
                run.result("one file", json!({}));
            }
            "deny" => {
                run.say("not allowed");
                run.result(
                    "not allowed",
                    json!({ "permission_denials": [{ "tool_name": "Bash", "tool_input": { "command": "rm" } }] }),
                );
            }
            "no-message-usage" => {
                run.assistant(json!([{ "type": "text", "text": "quiet" }]), false);
                run.result("quiet", json!({}));
            }
            "steer" => {
                if let Ok(steer) = receive(&inputs, Duration::from_secs(20)) {
                    let added = text_of(&steer["message"]["content"]);
                    replay(&steer);
                    let reply = format!("got: {added}");
                    run.say(&reply);
                    run.result(&reply, json!({}));
                }
            }
            "ignore-steer" => {
                thread::sleep(Duration::from_millis(number.unwrap_or(300)));
                run.say("done without it");
                run.result("done without it", json!({}));
                // The message stays unread, and the program stays until its
                // input closes.
                while receive(&inputs, FOREVER).is_ok() {}
                return 0;
            }
            "background" | "background-quiet" => {
                run.background(json!([{ "task_id": "b1", "description": "npm test" }]));
                run.say("started");
                run.result("started", json!({}));
                let wait = match number {
                    Some(0) | None => FOREVER,
                    Some(ms) => Duration::from_millis(ms),
                };
                loop {
                    match receive(&inputs, wait) {
                        // A closed input ends the wait, as the real one does.
                        Err(RecvTimeoutError::Disconnected) => return 0,
                        // A message added while it waits is a turn of its own.
                        Ok(line) if line["type"] == "user" => {
                            run.init();
                            replay(&line);
                            let reply = format!("got: {}", text_of(&line["message"]["content"]));
                            run.say(&reply);
                            run.result(&reply, json!({}));
                        }
                        // Asked to stop the command.
                        Ok(_) => {
                            run.background(json!([]));
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            run.background(json!([]));
                            if first == "background" {
                                run.init();
                                run.say("finished");
                                run.result("finished", json!({}));
                            }
                            break;
                        }
                    }
                }
            }
            "watch" => {
                run.assistant(
                    json!([{ "type": "tool_use", "id": "toolu_w", "name": "Monitor",
                        "input": { "command": "tail -F log" } }]),
                    true,
                );
                send(
                    json!({ "type": "system", "subtype": "task_started", "task_id": "w1",
                    "tool_use_id": "toolu_w" }),
                );
                run.background(json!([{ "task_id": "w1", "task_type": "local_bash",
                    "description": "log watch" }]));
                run.say("report");
                run.result("report", json!({}));
                // As the real one: a watch outlives the input.
                loop {
                    match receive(&inputs, FOREVER) {
                        Ok(line) if line["request"]["task_id"] == "w1" => break,
                        Ok(_) => {}
                        Err(_) => thread::sleep(FOREVER),
                    }
                }
                run.background(json!([]));
            }
            _ => run.echo(&text),
        }
    }
    0
}
