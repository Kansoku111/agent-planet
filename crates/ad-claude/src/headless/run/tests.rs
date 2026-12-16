use std::sync::Mutex;

use super::*;
use crate::transcript::Prompt;
use crate::usage::{NoPrices, Rates, USD_PER_POINT};

/// Prices that can change while a run is going on.
struct Prices(Mutex<Rates>);

impl Pricer for Prices {
    fn rates(&self, model: &str) -> Option<Rates> {
        (model == "test-model").then(|| self.0.lock().unwrap().clone())
    }
}

fn rates() -> Rates {
    Rates {
        input: Some(2.0),
        output: Some(10.0),
        cache_read: Some(0.1),
        cache_write: Some(2.5),
        ..Rates::default()
    }
}

struct Fed {
    run: Run,
    start: Instant,
}

impl Fed {
    fn new() -> Fed {
        let turn = Turn {
            id: "turn".into(),
            started_at: 1,
            ended_at: None,
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            user: Prompt {
                text: "調べて".into(),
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
        let waits = Waits {
            steer_grace: Duration::from_secs(15),
            background: Duration::from_secs(120 * 60),
            watch: Duration::from_secs(5 * 60),
            wake_grace: Duration::from_secs(30),
        };
        Fed {
            run: Run::new(turn, waits, Cli::Claude),
            start: Instant::now(),
        }
    }

    /// Feeds an event `seconds` after the start.
    fn at(&mut self, seconds: u64, event: Value) -> Effects {
        let now = self.start + Duration::from_secs(seconds);
        self.run.on_event(&event, &NoPrices, 10, now)
    }

    fn event(&mut self, event: Value) -> Effects {
        self.at(0, event)
    }

    /// Whether the input closes when `seconds` have passed.
    fn passed(&mut self, seconds: u64) -> bool {
        self.run.on_time(self.start + Duration::from_secs(seconds))
    }

    fn end(self, ended: Ended) -> (Turn, Report) {
        let end = self.start + Duration::from_secs(3600);
        self.run.finish(ended, Score::default(), 20, end)
    }

    fn exit(self, code: i32) -> (Turn, Report) {
        self.end(Ended::Exited {
            code: Some(code),
            stderr: String::new(),
        })
    }
}

fn said(id: &str, text: &str) -> Value {
    json!({ "type": "assistant", "message": { "id": id,
        "content": [{ "type": "text", "text": text }] } })
}

fn result(text: &str) -> Value {
    json!({ "type": "result", "subtype": "success", "is_error": false, "result": text,
        "stop_reason": "end_turn" })
}

fn denied(text: &str, tool: &str) -> Value {
    let mut event = result(text);
    event["permission_denials"] = json!([{ "tool_name": tool, "tool_input": {} }]);
    event
}

fn init() -> Value {
    json!({ "type": "system", "subtype": "init", "model": "claude-haiku" })
}

fn background(tasks: &[(&str, &str)]) -> Value {
    let tasks: Vec<Value> = tasks
        .iter()
        .map(|(id, what)| json!({ "task_id": id, "task_type": "local_bash", "description": what }))
        .collect();
    json!({ "type": "system", "subtype": "background_tasks_changed", "tasks": tasks })
}

fn replay(line: &str) -> Value {
    let mut sent: Value = serde_json::from_str(line).unwrap();
    sent["isReplay"] = true.into();
    sent
}

fn kinds(turn: &Turn) -> Vec<String> {
    serde_json::to_value(&turn.items)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn the_reply_is_the_result_and_the_input_closes_with_nothing_left() {
    let mut fed = Fed::new();
    assert_eq!(
        fed.event(init()).model_in_use.as_deref(),
        Some("claude-haiku")
    );
    fed.event(said("m1", "作りました"));
    assert!(fed.event(denied("作りました", "Write")).close_input);
    assert!(fed.run.steer("もう遅い").is_none());
    let (turn, report) = fed.exit(0);
    assert_eq!(turn.status, TurnStatus::Done);
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(turn.ended_at, Some(20));
    assert_eq!(report.text, "作りました");
    assert_eq!(report.denials[0]["tool_name"], "Write");
    // No usage was reported: unknown, never free.
    assert_eq!(turn.total_score, Some(Score::UNKNOWN));
}

#[test]
fn a_result_without_reply_usage_takes_its_own_totals() {
    let mut fed = Fed::new();
    let mut event = result("ok");
    event["total_cost_usd"] = 0.02.into();
    event["num_turns"] = 3.into();
    event["modelUsage"] = json!({ "claude-x": {} });
    event["usage"] = json!({ "input_tokens": 10, "output_tokens": 5,
        "cache_read_input_tokens": 100, "cache_creation_input_tokens": 7 });
    fed.event(event);
    let (turn, report) = fed.exit(0);
    assert_eq!(
        serde_json::to_value(report.usage.unwrap()).unwrap(),
        json!({ "input": 10, "output": 5, "cacheRead": 100, "cacheWrite": 7, "costUsd": 0.02 })
    );
    let usage = turn.usage.unwrap();
    assert_eq!((usage.requests, usage.output), (3, 5));
    assert_eq!(usage.models, ["anthropic/claude-x"]);
    assert!((usage.score.points - 0.02 / USD_PER_POINT).abs() < 1e-9);
}

#[test]
fn stream_usage_settles_each_reply_once_with_its_first_price() {
    let mut fed = Fed::new();
    let prices = Prices(Mutex::new(rates()));
    let message = json!({ "id": "m1", "model": "test-model",
        "content": [{ "type": "text", "text": "answer" }],
        "usage": { "input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 1000,
            "cache_creation_input_tokens": 100, "speed": "fast",
            "cache_creation": { "ephemeral_1h_input_tokens": 100 } } });
    let assistant = json!({ "type": "assistant", "message": message });
    let part = |event: Value| json!({ "type": "stream_event", "event": event });
    let nested = |mut event: Value| {
        event["parent_tool_use_id"] = "nested-tool".into();
        event
    };
    let delta = |output: Value| {
        part(json!({ "type": "message_delta", "usage": { "output_tokens": output } }))
    };
    let feed = |fed: &mut Fed, event: Value| {
        fed.run.on_event(&event, &prices, 10, fed.start);
    };
    let start = json!({ "type": "message_start", "message": message });
    feed(&mut fed, part(start.clone()));
    feed(&mut fed, assistant.clone());
    let mut inner = message.clone();
    inner["id"] = "nested".into();
    feed(
        &mut fed,
        nested(part(json!({ "type": "message_start", "message": inner }))),
    );
    feed(&mut fed, nested(delta(900_000.into())));
    feed(
        &mut fed,
        nested(json!({ "type": "assistant", "message": inner })),
    );
    feed(&mut fed, nested(part(json!({ "type": "message_stop" }))));
    // A later price does not change a reply already scored.
    prices.0.lock().unwrap().output = Some(100.0);
    for output in [600, 1000, 1000] {
        feed(&mut fed, delta(output.into()));
    }
    feed(&mut fed, part(json!({ "type": "message_stop" })));
    feed(&mut fed, assistant.clone());
    feed(&mut fed, assistant.clone());
    let usage = fed.run.turn.usage.clone().unwrap();
    assert_eq!((usage.requests, usage.output), (1, 1000));
    assert!((usage.score.points * USD_PER_POINT - 0.02104).abs() < 1e-12);

    // The next reply is scored with the new price.
    let second = json!({ "id": "m2", "model": "test-model",
        "usage": { "input_tokens": 20, "output_tokens": 1 } });
    feed(
        &mut fed,
        part(json!({ "type": "message_start", "message": second })),
    );
    feed(&mut fed, assistant);
    feed(&mut fed, delta(100.into()));
    // Not counts: kept out.
    for wrong in [json!(-1), json!(1.5), json!("9000"), Value::Null] {
        feed(&mut fed, delta(wrong));
    }
    // A start without an ID ends the link to m2.
    feed(
        &mut fed,
        part(json!({ "type": "message_start", "message": {} })),
    );
    feed(&mut fed, delta(999_999.into()));
    let usage = fed.run.turn.usage.clone().unwrap();
    assert_eq!((usage.requests, usage.input, usage.output), (2, 30, 1100));
    assert_eq!((usage.cache_read, usage.cache_write), (1000, 100));
    assert_eq!(usage.score.unpriced, 0);
    assert!((usage.score.points * USD_PER_POINT - 0.03108).abs() < 1e-12);
}

#[test]
fn calls_whose_replies_are_elsewhere_leave_the_total_incomplete() {
    let mut fed = Fed::new();
    let prices = Prices(Mutex::new(rates()));
    let call = json!({ "type": "assistant", "message": { "id": "m1", "model": "test-model",
        "content": [{ "type": "tool_use", "id": "a", "name": "Agent", "input": {} },
            { "type": "tool_use", "id": "b", "name": "mcp__x__subagent_gpt", "input": {} },
            { "type": "tool_use", "id": "c", "name": "Bash", "input": {} }],
        "usage": { "input_tokens": 1, "output_tokens": 1 } } });
    for _ in 0..2 {
        fed.run.on_event(&call, &prices, 10, fed.start);
    }
    let (turn, _) = fed.end(Ended::Stopped);
    assert_eq!(turn.usage.unwrap().score.unpriced, 2);
    assert_eq!(turn.status, TurnStatus::Cancelled);
    // The calls never ended.
    assert!(turn.items.iter().all(|item| matches!(
        item,
        Item::Tool {
            status: ToolStatus::Failed,
            ..
        }
    )));
}

#[test]
fn an_added_message_shows_once_taken() {
    let mut fed = Fed::new();
    assert!(fed.run.steer("  ").is_none());
    let line = fed.run.steer("ついでに音量も").unwrap();
    assert!(line.ends_with('\n'));
    // Another message given back is not it.
    let other = json!({ "type": "user", "isReplay": true, "uuid": "someone-else",
        "message": { "content": "調べて" } });
    assert!(!fed.event(other).turn_changed);
    assert!(fed.event(replay(&line)).turn_changed);
    assert!(!fed.event(replay(&line)).turn_changed);
    assert!(fed.event(result("done")).close_input);
    let (turn, _) = fed.exit(0);
    assert_eq!(kinds(&turn), ["steer"]);
}

#[test]
fn an_untaken_message_keeps_the_input_open_for_the_turn_it_starts() {
    let mut fed = Fed::new();
    let line = fed.run.steer("英語で").unwrap();
    fed.event(said("m1", "はい"));
    assert!(!fed.event(denied("はい", "Bash")).close_input);
    // Claude Code starts a turn of its own for it: the wait is over.
    fed.at(1, init());
    assert!(!fed.passed(60));
    fed.event(replay(&line));
    fed.event(said("m2", "Yes"));
    assert!(fed.event(denied("Yes", "Write")).close_input);
    let (turn, report) = fed.exit(0);
    assert_eq!(kinds(&turn), ["agent", "steer", "agent"]);
    // What was answered before the message is not replaced by the answer to it.
    assert_eq!(report.text, "はい\n\nYes");
    let tools: Vec<&str> = report
        .denials
        .iter()
        .map(|denial| denial["tool_name"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["Bash", "Write"]);
}

#[test]
fn a_message_never_taken_is_said_in_the_turn() {
    let mut fed = Fed::new();
    fed.run.steer(&"長".repeat(300)).unwrap();
    assert!(!fed.event(result("done")).close_input);
    assert!(!fed.passed(14));
    assert!(fed.passed(15));
    assert!(!fed.passed(16), "it closes once");
    let (turn, _) = fed.exit(0);
    let Some(Item::Notice { level, text, .. }) = turn.items.last() else {
        panic!("{:?}", turn.items);
    };
    assert_eq!(*level, "warning");
    assert!(text.ends_with(&format!("届きませんでした: {}…", "長".repeat(200))));
}

#[test]
fn work_in_the_background_is_waited_for_and_its_own_turn_is_the_reply() {
    let mut fed = Fed::new();
    fed.event(background(&[("b1", "wide 60 runs")]));
    fed.event(said("m1", "waiting"));
    assert!(!fed.event(result("waiting")).close_input);
    assert!(!fed.passed(60 * 60));
    // A message still reaches it while it waits.
    assert!(fed.run.steer("もう一つ").is_some());
    fed.at(3600, background(&[]));
    fed.at(3601, init());
    assert!(!fed.passed(3700));
    fed.at(3700, called("m2", "t2", "Read"));
    fed.at(3700, said("m3", "集計しました"));
    fed.at(3700, denied("集計しました", "Write"));
    let (_, report) = fed.exit(0);
    assert_eq!(report.text, "集計しました");
    assert_eq!(report.denials.len(), 1);
}

#[test]
fn background_work_that_ends_without_a_turn_ends_the_run_shortly_after() {
    let mut fed = Fed::new();
    fed.event(background(&[("b1", "build")]));
    fed.event(result("started the build"));
    fed.at(10, background(&[]));
    assert!(!fed.passed(39));
    assert!(fed.passed(40));
    let (_, report) = fed.exit(0);
    assert_eq!(report.text, "started the build");
}

#[test]
fn background_work_that_outlasts_the_wait_is_named_in_the_report() {
    let mut fed = Fed::new();
    fed.event(background(&[("b1", "npx vite"), ("b2", "")]));
    fed.event(result("server is up"));
    assert!(!fed.passed(120 * 60 - 1));
    assert!(fed.passed(120 * 60));
    let (_, report) = fed.exit(0);
    assert_eq!(
        report.text,
        "server is up\n\n（バックグラウンドの作業が 120 分たっても終わらなかったため、待つのをやめました。止まった作業: npx vite、名前なし）"
    );
}

fn called(id: &str, call: &str, tool: &str) -> Value {
    json!({ "type": "assistant", "message": { "id": id,
        "content": [{ "type": "tool_use", "id": call, "name": tool, "input": {} }] } })
}

fn task_started(task: &str, call: &str) -> Value {
    json!({ "type": "system", "subtype": "task_started", "task_id": task, "tool_use_id": call })
}

#[test]
fn a_watch_alone_is_waited_for_shortly_and_then_stopped() {
    let mut fed = Fed::new();
    fed.event(called("m1", "t1", "Monitor"));
    fed.event(background(&[("w1", "log watch")]));
    fed.event(task_started("w1", "t1"));
    assert!(!fed.event(result("報告")).close_input);
    assert!(!fed.passed(299));
    assert!(fed.run.take_stops().is_empty());
    assert!(fed.passed(300));
    let stops = fed.run.take_stops();
    let stop: Value = serde_json::from_str(&stops[0]).unwrap();
    assert_eq!(
        stop["request"],
        json!({ "subtype": "stop_task", "task_id": "w1" })
    );
    let (_, report) = fed.exit(0);
    assert_eq!(
        report.text,
        "報告\n\n（バックグラウンドの作業が 5 分たっても終わらなかったため、待つのをやめました。止まった作業: log watch）"
    );
}

#[test]
fn a_command_beside_a_watch_keeps_the_long_wait_until_it_ends() {
    let mut fed = Fed::new();
    fed.event(called("m1", "t1", "Monitor"));
    fed.event(task_started("w1", "t1"));
    fed.event(background(&[("w1", "watch"), ("b1", "build")]));
    fed.event(result("started"));
    assert!(!fed.passed(60 * 60));
    // The command ends and no turn follows: only the watch is left.
    fed.at(3600, background(&[("w1", "watch")]));
    assert!(!fed.passed(3600 + 299));
    assert!(fed.passed(3600 + 300));
}

#[test]
fn a_turn_that_only_answers_a_notice_does_not_replace_the_report() {
    let mut fed = Fed::new();
    fed.event(called("m1", "t1", "Bash"));
    fed.event(background(&[("b1", "server")]));
    fed.event(result("報告"));
    fed.at(10, init());
    fed.at(10, called("m2", "t2", "TaskStop"));
    fed.at(10, result("監視が期限切れです"));
    let (_, report) = fed.exit(0);
    assert_eq!(report.text, "報告\n\n監視が期限切れです");
}

#[test]
fn a_message_after_the_answer_adds_to_the_report() {
    let mut fed = Fed::new();
    fed.event(background(&[("b1", "bench")]));
    fed.event(result("報告"));
    let line = fed.run.steer("どのファイル？").unwrap();
    fed.at(10, init());
    fed.at(10, replay(&line));
    fed.at(10, called("m2", "t2", "Read"));
    fed.at(10, result("log.txt です"));
    // Work that the background then wakes it for replaces neither, only its own like.
    for (seconds, text) in [(20, "集計 1 回目"), (30, "集計 2 回目")] {
        fed.at(seconds, init());
        fed.at(seconds, called("m3", "t3", "Read"));
        fed.at(seconds, result(text));
    }
    let (_, report) = fed.exit(0);
    assert_eq!(report.text, "報告\n\nlog.txt です\n\n集計 2 回目");
}

#[test]
fn a_stop_or_the_apps_end_after_the_answer_keeps_it() {
    for ended in [Ended::Stopped, Ended::Closing] {
        let mut fed = Fed::new();
        fed.event(background(&[("b1", "bench")]));
        fed.event(result("報告"));
        let (turn, report) = fed.end(ended);
        assert_eq!(turn.status, TurnStatus::Done);
        assert!(turn.background.is_empty());
        assert_eq!(
            report.text,
            "報告\n\n（終わっていないバックグラウンドの作業は止めました: bench）"
        );
    }
    // A turn of its own under way is work cut short.
    let mut fed = Fed::new();
    fed.event(background(&[("b1", "bench")]));
    fed.event(result("報告"));
    fed.at(10, init());
    assert_eq!(fed.end(Ended::Stopped).1.status, TurnStatus::Cancelled);
}

#[test]
fn the_turn_says_what_it_waits_for_once_it_has_answered() {
    let mut fed = Fed::new();
    assert!(!fed.event(background(&[("b1", "bench")])).waiting_changed);
    assert!(fed.event(result("報告")).waiting_changed);
    let shown = serde_json::to_value(&fed.run.turn).unwrap();
    assert_eq!(
        shown["background"],
        json!([{ "label": "bench", "since": 10 }])
    );
    // A turn of its own: it works again.
    assert!(fed.event(init()).waiting_changed);
    assert!(fed.run.turn.background.is_empty());
}

#[test]
fn failures_say_what_went_wrong() {
    let mut fed = Fed::new();
    fed.event(
        json!({ "type": "result", "subtype": "error_max_turns", "is_error": true,
        "result": "", "permission_denials": [{ "tool_name": "Bash" }] }),
    );
    let (turn, report) = fed.exit(1);
    assert_eq!(report.error.as_deref(), Some("error_max_turns"));
    assert_eq!(turn.error.unwrap().message, "error_max_turns");
    assert_eq!(report.denials.len(), 1);

    let (_, report) = Fed::new().end(Ended::Exited {
        code: Some(2),
        stderr: "not logged in\n".into(),
    });
    assert_eq!(
        report.error.as_deref(),
        Some("Claude Code が終了しました（終了コード 2）\nnot logged in")
    );

    // An answer before a later turn that crashed is not how the run ended.
    let mut fed = Fed::new();
    fed.event(said("m1", "first"));
    fed.event(result("first"));
    fed.event(init());
    let (turn, report) = fed.exit(1);
    assert_eq!(turn.status, TurnStatus::Error);
    assert_eq!(report.text, "first", "the last text still goes with it");

    let (_, report) = Fed::new().end(Ended::NotStarted("no such file".into()));
    assert_eq!(
        report.error.as_deref(),
        Some("Claude Code を起動できませんでした: no such file")
    );
    let (_, report) = Fed::new().end(Ended::Refused("確認してください".into()));
    assert_eq!(report.error.as_deref(), Some("確認してください"));
    let (turn, _) = Fed::new().end(Ended::Closing);
    assert_eq!(turn.error.unwrap().message, CUT_OFF);
}

#[test]
fn a_streamed_turn_times_its_replies_and_the_union_of_parallel_tools() {
    let mut fed = Fed::new();
    // Measure from the synthetic clock rather than the few microseconds since Fed::new.
    fed.run.timing = Timing::new(fed.start);
    let part = |event: Value| json!({ "type": "stream_event", "event": event });
    let delta = |text: &str| {
        part(json!({ "type": "content_block_delta", "index": 0,
            "delta": { "type": "text_delta", "text": text } }))
    };
    let message_start = |id: &str| {
        part(json!({ "type": "message_start", "message": { "id": id, "model": "claude" } }))
    };
    let stop = || part(json!({ "type": "message_stop" }));

    fed.at(0, message_start("m1"));
    fed.at(2, delta("a"));
    // A delta between the first and the end does not move either boundary.
    fed.at(4, delta("b"));
    fed.at(5, stop());
    // Two calls start together; the later one ends first.
    fed.at(
        6,
        json!({ "type": "assistant", "message": { "id": "m1", "content": [
            { "type": "tool_use", "id": "a", "name": "Bash", "input": {} },
            { "type": "tool_use", "id": "b", "name": "Read", "input": {} } ] } }),
    );
    let result_of = |id: &str| {
        json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": id, "content": "ok" } ] } })
    };
    fed.at(7, result_of("b"));
    fed.at(9, result_of("a"));
    fed.at(11, message_start("m2"));
    fed.at(12, delta("z"));
    fed.at(15, stop());
    fed.at(16, result("done"));
    let (turn, _) = fed.exit(0);
    // The second request waited from the last tool's end (9s) to its first delta (12s);
    // the first waited from the turn start (0s) to its first delta (2s).
    // Generation: 2s..5s and 12s..15s. Tools: 6s..9s (b's 6s..7s is inside).
    assert_eq!(
        turn.timing.unwrap(),
        ad_core::TurnTiming {
            ttft_ms: 5_000,
            generation_ms: 6_000,
            tools_ms: 3_000,
            retry_ms: 0,
            requests: 2,
            retries: 0,
        }
    );

    // A turn that measured nothing carries no timing.
    let mut fed = Fed::new();
    fed.event(result("done"));
    let (turn, _) = fed.exit(0);
    assert!(turn.timing.is_none());
}
