//! What `agy --output-format stream-json` prints, folded into the turn: `init`, then
//! `step_update`s (the reply as text deltas, each tool call as it starts and ends), then one
//! `result`. The result's usage counts the whole conversation, so a turn's usage is the sum of
//! its own finished steps (replies and checkpoints alike). The model's public API price is
//! an equivalent only, never a bill for the Antigravity plan.
//!
//! The conversation counts as started only once AGY took the prompt (its first step): a run that
//! ends before sends its instructions again in a new conversation rather than resume one that
//! never had them.

use std::time::Instant;

use serde_json::{Map, Value, json};

use super::{Effects, Run};
use crate::headless::events::clip;
use crate::transcript::{Item, ToolStatus};
use crate::usage::{Pricer, Score, Tokens, TurnUsage, agy_score};

/// The longest tool output kept for the view.
const OUTPUT_KEEP: usize = 8000;

impl Run {
    pub(super) fn on_agy_event(
        &mut self,
        event: &Value,
        pricer: &dyn Pricer,
        now_ms: i64,
        now: Instant,
    ) -> Effects {
        let mut effects = Effects::default();
        match event["event"].as_str() {
            Some("init") => {
                self.agy_model = event["init"]["model"].as_str().map(str::to_string);
                self.agy_conversation = event["conversation_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                self.answered = false;
                self.clear_waits();
            }
            Some("step_update") => {
                // Without a conversation of its own there is nothing to resume.
                if !self.agy_started && self.agy_conversation.is_some() {
                    self.agy_started = true;
                    effects.started = true;
                    effects.conversation.clone_from(&self.agy_conversation);
                    effects.model_in_use.clone_from(&self.agy_model);
                }
                effects.turn_changed =
                    self.on_agy_step(&event["step_update"], pricer, now_ms, now, &mut effects);
            }
            Some("result") => {
                self.speed.pause(false);
                let result = &event["result"];
                let failed = result["status"] != "SUCCESS";
                let said = if failed {
                    &result["error"]
                } else {
                    &result["response"]
                };
                // In the shape the report reads.
                let said = said.as_str().unwrap_or("");
                self.keep_reply(said);
                self.result = Some(json!({ "is_error": failed, "result": said }));
                effects.close_input = self.answered(now);
            }
            _ => {}
        }
        effects
    }

    fn on_agy_step(
        &mut self,
        step: &Value,
        pricer: &dyn Pricer,
        now_ms: i64,
        now: Instant,
        effects: &mut Effects,
    ) -> bool {
        let index = step["step_index"].as_i64().unwrap_or(-1);
        let id = format!("step-{index}");
        let state = step["state"].as_str().unwrap_or("");
        let ended = state != "ACTIVE";
        let counted =
            state == "DONE" && self.count_agy_usage(index, &step["usage"], pricer, now_ms);
        counted
            | match step["step_type"].as_str() {
                Some("agent_response") => {
                    let mut changed = false;
                    let thought = step["thinking_delta"].as_str();
                    let text = step["text_delta"].as_str();
                    if thought.is_some_and(|delta| !delta.is_empty())
                        || text.is_some_and(|delta| !delta.is_empty())
                    {
                        // The reply's first delta ends the wait; later ones are generation.
                        self.timing.output(now);
                    }
                    if let Some(delta) = thought {
                        changed |= self.append_agy(&format!("{id}-thought"), delta, true, now);
                    }
                    if let Some(delta) = text {
                        changed |= self.append_agy(&id, delta, false, now);
                    }
                    if ended {
                        self.speed.pause(false);
                        // AGY measures the step itself; its seconds win over arrival times.
                        let measured = step["duration_seconds"]
                            .as_f64()
                            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                            .map(|seconds| (seconds * 1000.0).round() as u64);
                        match measured {
                            Some(ms) => self.timing.end_reply_measured(ms, now),
                            None => self.timing.end_reply(now),
                        }
                    }
                    changed
                }
                Some("tool") => {
                    let info = &step["tool_info"];
                    let known =
                        self.turn.items.iter().any(
                            |item| matches!(item, Item::Tool { id: found, .. } if *found == id),
                        );
                    if !known {
                        let name = step["tool_name"].as_str().or_else(|| info["name"].as_str());
                        self.turn.items.push(Item::Tool {
                            id: id.clone(),
                            name: name.unwrap_or("tool").to_string(),
                            kind: "other",
                            status: ToolStatus::InProgress,
                            input: info["parameters"]
                                .as_object()
                                .cloned()
                                .unwrap_or_else(Map::new),
                            output: None,
                            started_at: now_ms,
                            ended_at: None,
                        });
                        // A tool call's arguments are not shown, so they leave no speed.
                        self.speed.pause(true);
                        self.timing.tool_start(&id, now);
                    }
                    if ended {
                        let failed = state != "DONE";
                        let name = step["tool_name"].as_str().or_else(|| info["name"].as_str());
                        if !failed
                            && self.agy_read_only
                            && self.agy_breach.is_none()
                            && !name.is_some_and(|name| crate::agy::READ_TOOLS.contains(&name))
                        {
                            self.agy_breach = Some(name.unwrap_or("?").to_string());
                            effects.stop = true;
                        }
                        let said = match failed {
                            true => text_of(&info["error"]["message"]),
                            false => text_of(&info["output"]),
                        };
                        for item in &mut self.turn.items {
                            if let Item::Tool {
                                id: found,
                                status,
                                output,
                                ended_at,
                                ..
                            } = item
                                && *found == id
                            {
                                *status = if failed {
                                    ToolStatus::Failed
                                } else {
                                    ToolStatus::Completed
                                };
                                *output = said.as_deref().map(|said| clip(said, OUTPUT_KEEP));
                                *ended_at = Some(now_ms);
                            }
                        }
                        // The tool step's own seconds win; otherwise its received span is used.
                        let measured = step["duration_seconds"]
                            .as_f64()
                            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                            .map(|seconds| (seconds * 1000.0).round() as u64);
                        self.timing.tool_done(&id, now, measured);
                    }
                    true
                }
                _ => false,
            }
    }

    /// Adds a delta to the step's text or thought; one that is only blank space starts none.
    fn append_agy(&mut self, id: &str, delta: &str, thought: bool, now: Instant) -> bool {
        if delta.is_empty() {
            return false;
        }
        if !self.stopping {
            self.speed.push(now, delta);
        }
        for item in &mut self.turn.items {
            match item {
                Item::Agent {
                    id: found, text, ..
                }
                | Item::Thought { id: found, text }
                    if found == id =>
                {
                    text.push_str(delta);
                    return true;
                }
                _ => {}
            }
        }
        if delta.trim().is_empty() {
            return false;
        }
        let (id, text) = (id.to_string(), delta.to_string());
        self.turn.items.push(if thought {
            Item::Thought { id, text }
        } else {
            Item::Agent {
                id,
                text,
                claude_login_required: false,
            }
        });
        true
    }

    fn count_agy_usage(
        &mut self,
        index: i64,
        usage: &Value,
        pricer: &dyn Pricer,
        at_ms: i64,
    ) -> bool {
        if !usage.is_object() || !self.agy_counted.insert(index) {
            return false;
        }
        let number = |name: &str| {
            usage[name]
                .as_u64()
                .filter(|count| *count <= i64::MAX as u64)
        };
        let count = |name| number(name).unwrap_or(0);
        // AGY stream-json reports uncached input and output that already includes thinking.
        let tokens = Tokens {
            input: count("input_tokens"),
            output: count("output_tokens"),
            cache_read: count("cache_read_tokens"),
            cache_write: count("cache_creation_input_tokens"),
            ..Tokens::default()
        };
        let score = if number("input_tokens").is_some() && number("output_tokens").is_some() {
            agy_score(pricer, self.agy_model.as_deref(), at_ms, tokens, false)
        } else {
            Score::UNKNOWN
        };
        let step = TurnUsage {
            requests: 1,
            input: tokens.input as i64,
            output: tokens.output as i64,
            cache_read: tokens.cache_read as i64,
            cache_write: tokens.cache_write as i64,
            reasoning: count("thinking_tokens") as i64,
            cost: None,
            models: self
                .agy_model
                .iter()
                .map(|model| format!("agy/{model}"))
                .collect(),
            score,
        };
        self.turn
            .usage
            .get_or_insert_with(TurnUsage::default)
            .add(&step);
        self.timing.requests += 1;
        true
    }
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::headless::Cli;
    use crate::headless::run::{Ended, Waits};
    use crate::transcript::{Prompt, Turn, TurnStatus};
    use crate::usage::NoPrices;

    fn run() -> Run {
        let turn = Turn {
            id: "turn".into(),
            started_at: 1,
            ended_at: None,
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            user: Prompt {
                text: "読んで".into(),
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
        };
        Run::new(turn, Waits::default(), Cli::Agy)
    }

    fn end_time() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn feed(run: &mut Run, lines: &str) -> Vec<Effects> {
        feed_with_prices(run, lines, &NoPrices)
    }

    fn feed_with_prices(run: &mut Run, lines: &str, pricer: &dyn Pricer) -> Vec<Effects> {
        let start = Instant::now();
        lines
            .lines()
            .enumerate()
            .map(|(at, line)| {
                let event: Value = serde_json::from_str(line).unwrap();
                let now = start + Duration::from_millis(at as u64 * 100);
                run.on_event(&event, pricer, 10 + at as i64, now)
            })
            .collect()
    }

    /// Recorded from agy 1.5.20 (paths shortened).
    const READ_A_FILE: &str = r#"{"event":"init","conversation_id":"c-1","init":{"model":"gemini-4-neon-low","cwd":"C:\\w","tools":["view_file"],"permission_mode":"always-proceed"}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":0,"state":"DONE","step_type":"user_input"}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":1,"state":"DONE","step_type":"agent_response","duration_seconds":5.1,"usage":{"input_tokens":9387,"output_tokens":272,"thinking_tokens":182,"cache_read_tokens":0,"total_tokens":9659}}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"C:\\w\\note.txt"}}}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file","duration_seconds":0.37,"tool_info":{"name":"read_file","parameters":{"Path":"C:\\w\\note.txt"},"output":"1 lines, 17 bytes"}}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"hello from"}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":" probe"}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"\n","duration_seconds":2.6,"usage":{"input_tokens":2424,"output_tokens":26,"thinking_tokens":22,"cache_read_tokens":7330,"total_tokens":2450}}}
{"event":"result","result":{"conversation_id":"c-1","status":"SUCCESS","response":"hello from probe\n","duration_seconds":7.9,"num_turns":1,"usage":{"input_tokens":11811,"output_tokens":298,"thinking_tokens":204,"cache_read_tokens":7330,"total_tokens":12109}}}"#;

    #[test]
    fn a_turn_shows_the_reply_and_the_tool_and_counts_its_own_steps() {
        let mut run = run();
        let effects = feed(&mut run, READ_A_FILE);
        // Started once AGY took the prompt, not at its start.
        assert!(!effects[0].started);
        assert!(effects[1].started);
        assert!(!effects[2].started);
        assert_eq!(effects[1].conversation.as_deref(), Some("c-1"));
        assert_eq!(
            effects[1].model_in_use.as_deref(),
            Some("gemini-4-neon-low")
        );
        assert!(effects.last().unwrap().close_input);
        let (turn, report) = run.finish(
            Ended::Exited {
                code: Some(0),
                stderr: String::new(),
            },
            Score::default(),
            99,
            end_time(),
        );
        assert_eq!(report.status, TurnStatus::Done);
        assert_eq!(report.text, "hello from probe\n");
        let items = serde_json::to_value(&turn.items).unwrap();
        assert_eq!(items[0]["type"], "tool");
        assert_eq!(items[0]["name"], "read_file");
        assert_eq!(items[0]["status"], "completed");
        assert_eq!(items[0]["output"], "1 lines, 17 bytes");
        assert_eq!(
            items[1],
            json!({ "type": "agent", "id": "step-3", "text": "hello from probe\n" })
        );
        let usage = turn.usage.unwrap();
        assert_eq!((usage.requests, usage.input, usage.output), (2, 11811, 298));
        assert_eq!((usage.cache_read, usage.reasoning), (7330, 204));
        assert_eq!(usage.models, ["agy/gemini-4-neon-low"]);
        assert_eq!(
            usage.score,
            Score {
                points: 0.0,
                priced: 0,
                unpriced: 2
            }
        );
        // The tool step's duration_seconds wins, the reply steps' durations are summed,
        // and TTFT is arrival time since the tool ended (the first response had no delta).
        assert_eq!(
            turn.timing.unwrap(),
            ad_core::TurnTiming {
                ttft_ms: 100,
                generation_ms: 7700,
                tools_ms: 370,
                retry_ms: 0,
                requests: 2,
                retries: 0,
            }
        );
    }

    #[test]
    fn a_recorded_turn_uses_the_api_price_of_its_own_steps_only() {
        use crate::usage::{Rates, USD_PER_POINT};
        struct Price;
        impl Pricer for Price {
            fn rates(&self, _: &str) -> Option<Rates> {
                None
            }
            fn agy_rates(&self, model: &str, _: i64) -> Option<Rates> {
                (model == "gemini-4-neon-low").then(|| Rates {
                    input: Some(3.0),
                    cache_read: Some(0.15),
                    output: Some(15.0),
                    ..Rates::default()
                })
            }
        }
        let mut runner = run();
        feed_with_prices(&mut runner, READ_A_FILE, &Price);
        let usage = runner.turn.usage.unwrap();
        let usd = (11_811.0 * 3.0 + 298.0 * 15.0 + 7330.0 * 0.15) / 1_000_000.0;
        assert!((usage.score.points * USD_PER_POINT - usd).abs() < 1e-9);
        assert_eq!(usage.score.priced, 2);
        assert_eq!(usage.score.unpriced, 0);
        assert_eq!(usage.cost, None);
    }

    #[test]
    fn a_failed_run_and_a_denied_tool_say_why() {
        let mut run = run();
        feed(
            &mut run,
            r#"{"event":"step_update","step_update":{"step_index":4,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"echo hi"}}}}
{"event":"step_update","step_update":{"step_index":4,"state":"ERROR","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"echo hi"},"error":{"type":"TOOL_ERROR","message":"permission check failed"}}}}
{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection","num_turns":0,"finished_reason":"error"}}"#,
        );
        let (turn, report) = run.finish(
            Ended::Exited {
                code: Some(1),
                stderr: String::new(),
            },
            Score::default(),
            99,
            end_time(),
        );
        assert_eq!(report.status, TurnStatus::Error);
        assert_eq!(report.error.as_deref(), Some("invalid model selection"));
        let items = serde_json::to_value(&turn.items).unwrap();
        assert_eq!(items[0]["status"], "failed");
        assert_eq!(items[0]["output"], "permission check failed");
    }

    /// AGY's documentation's checkpoint, which has usage of its own.
    const CHECKPOINT: &str = r#"{"event":"step_update","step_update":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","step_index":4,"state":"DONE","step_type":"checkpoint","duration_seconds":0.53,"usage":{"input_tokens":116,"output_tokens":7,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":123}}}"#;

    #[test]
    fn a_checkpoint_counts_and_a_success_needs_a_clean_exit() {
        let mut run = run();
        let lines = format!(
            "{}\n{CHECKPOINT}\n{}",
            r#"{"event":"init","conversation_id":"c-2","init":{"model":"m"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"done"}}"#
        );
        feed(&mut run, &lines);
        let (turn, report) = run.finish(
            Ended::Exited {
                code: Some(3),
                stderr: "crashed".into(),
            },
            Score::default(),
            99,
            end_time(),
        );
        let usage = turn.usage.unwrap();
        assert_eq!((usage.requests, usage.input, usage.output), (1, 116, 7));
        assert_eq!(report.status, TurnStatus::Error, "{report:?}");
        let error = report.error.unwrap();
        assert!(error.contains("終了コード 3"), "{error}");
    }

    #[test]
    fn a_conversation_without_an_id_is_not_resumed() {
        let mut run = run();
        let effects = feed(
            &mut run,
            r#"{"event":"init","conversation_id":"","init":{}}
{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#,
        );
        assert!(effects.iter().all(|effects| !effects.started));
    }

    #[test]
    fn a_read_only_run_stops_at_a_tool_that_is_not_a_read() {
        let mut run = run();
        run.agy_read_only = true;
        let effects = feed(
            &mut run,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"view_file","tool_info":{"output":"ok"}}}
{"event":"step_update","step_update":{"step_index":2,"state":"ERROR","step_type":"tool","tool_name":"write_to_file","tool_info":{"error":{"message":"denied"}}}}
{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"tool","tool_name":"write_to_file","tool_info":{"output":"written"}}}"#,
        );
        assert_eq!(
            effects.iter().map(|e| e.stop).collect::<Vec<_>>(),
            [false, false, true]
        );
        let (_, report) = run.finish(
            Ended::Exited {
                code: None,
                stderr: String::new(),
            },
            Score::default(),
            99,
            end_time(),
        );
        assert_eq!(report.status, TurnStatus::Error);
        assert!(report.error.unwrap().contains("write_to_file"));
    }

    #[test]
    fn nothing_is_steered_into_a_running_turn() {
        let mut run = run();
        assert_eq!(run.steer("もうひとつ"), None);
        let (_, report) = run.finish(
            Ended::NotStarted("no agy".into()),
            Score::default(),
            99,
            end_time(),
        );
        assert_eq!(
            report.error.as_deref(),
            Some("Antigravity を起動できませんでした: no agy")
        );
    }
}
