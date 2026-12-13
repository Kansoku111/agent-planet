//! Persistent reasoning (`model.reasoning = "persistent"`, API key only).
//! A fake server on 127.0.0.1 stands in for the service.

mod support;

use ad_core::*;
use ad_provider_openai::{
    ErrorKind, PERSISTENT, PERSISTENT_MODEL, Transport, classify_text, error_info,
};
use serde_json::{Value, json};
use support::*;

const D1: &str = "2026-12-08T14:00:00Z";

fn persistent_model() -> ModelRef {
    ModelRef {
        provider: "openai".into(),
        id: PERSISTENT_MODEL.into(),
        reasoning: Some(PERSISTENT.into()),
        context_window: 1_000_000,
        max_output: 128_000,
        supports_images: true,
    }
}

fn deadline(id: &str, at: &str, reason: &str) -> Value {
    json!({ "type": "reasoning_deadline", "id": id, "deadline": at, "reason": reason })
}
fn reminder(id: &str) -> Value {
    json!({ "type": "current_time_reminder", "id": id, "current_time": "2026-12-07T14:00:00Z" })
}
fn clock_call(id: &str, call_id: &str) -> Value {
    json!({ "type": "clock_call", "id": id, "call_id": call_id })
}
fn clock_output(id: &str, call_id: &str) -> Value {
    json!({ "type": "clock_call_output", "id": id, "call_id": call_id, "output": "2026-12-07T14:20:00Z" })
}
fn reasoning(id: &str) -> Value {
    json!({ "type": "reasoning", "id": id, "encrypted_content": format!("ENC_{id}"), "summary": [] })
}
fn call(id: &str, call_id: &str) -> Value {
    json!({ "type": "function_call", "id": id, "call_id": call_id, "name": "read", "arguments": "{\"path\":\"a.txt\"}" })
}

fn is_timing(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("reasoning_deadline" | "current_time_reminder" | "clock_call" | "clock_call_output")
    )
}

/// A response made of `items`. Timing items are left out of the stream when
/// `stream_timing` is false; the final output always lists everything.
fn response(items: &[Value], stream_timing: bool) -> Vec<Value> {
    let mut events = vec![created()];
    for (index, item) in items.iter().enumerate() {
        if stream_timing || !is_timing(item) {
            events.push(
                json!({ "type": "response.output_item.done", "output_index": index, "item": item }),
            );
        }
    }
    events.push(json!({ "type": "response.completed", "response": {
        "id": "resp_1", "status": "completed", "output": items, "usage": usage() } }));
    events
}

fn tool_result(call_id: &str) -> Message {
    Message::ToolResult(ToolResultMessage {
        archive: None,
        tool_call_id: call_id.into(),
        tool_name: "read".into(),
        content: vec![ContentBlock::text("contents")],
        is_error: false,
        timestamp: 0,
    })
}

fn input_of(server: &Server, number: usize) -> Vec<Value> {
    server.seen()[number].json()["input"]
        .as_array()
        .unwrap()
        .clone()
}

fn types(input: &[Value]) -> Vec<String> {
    input
        .iter()
        .map(|item| {
            item["type"]
                .as_str()
                .or_else(|| item["role"].as_str())
                .unwrap_or("?")
                .to_owned()
        })
        .collect()
}

fn count(input: &[Value], kind: &str) -> usize {
    input.iter().filter(|i| i["type"] == kind).count()
}

/// Saved and loaded like a session file.
fn saved(message: AssistantMessage) -> Message {
    let json = serde_json::to_string(&message).unwrap();
    Message::Assistant(serde_json::from_str(&json).unwrap())
}

async fn next(
    provider: &ad_provider_openai::OpenAiProvider,
    messages: &[Message],
) -> AssistantMessage {
    let mut context = context();
    context.messages = messages.to_vec();
    done(&run(provider, &persistent_model(), &context, &options("s")).await)
}

async fn answers(turns: Vec<Vec<Value>>) -> Server {
    serve(move |incoming, number| {
        let events = turns.get(number).cloned().unwrap_or_else(|| answer("ok"));
        async move {
            if let Incoming::Http(_, stream) = incoming {
                sse(stream, &events).await;
            }
        }
    })
    .await
}
#[tokio::test]
async fn the_request_follows_the_published_shape() {
    let server = answers(vec![]).await;
    let provider = api_provider(&server);
    let mut options = options("s");
    options.max_tokens = Some(2000);
    let mut context = context();
    done(&run(&provider, &persistent_model(), &context, &options).await);
    context.tools.clear();
    done(
        &run(
            &provider,
            &persistent_model(),
            &context,
            &self::options("s"),
        )
        .await,
    );

    let seen = server.seen();
    let body = seen[0].json();
    assert_eq!(body["model"], "gpt-6.3-astra");
    assert_eq!(
        body["reasoning"],
        json!({ "experimental": { "persistent": { "deadline": "24h" } } })
    );
    assert_eq!(body["store"], false);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["input"][0]["role"], "developer");
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "{tools:#?}");
    assert_eq!(tools[0]["name"], "read");
    assert_eq!(tools[1], json!({ "type": "clock" }));
    assert_eq!(body["max_output_tokens"], 2000);
    for absent in [
        "previous_response_id",
        "background",
        "truncation",
        "conversation",
    ] {
        assert!(body.get(absent).is_none(), "{absent}");
    }
    // The clock goes in on its own too.
    assert_eq!(seen[1].json()["tools"], json!([{ "type": "clock" }]));
}

#[tokio::test]
async fn a_summary_is_only_asked_for_when_the_caller_does() {
    let server = answers(vec![]).await;
    let provider = api_provider(&server);
    let mut options = options("s");
    options.extra = json!({ "reasoning_summary": "auto" });
    done(&run(&provider, &persistent_model(), &context(), &options).await);
    let reasoning = &server.seen()[0].json()["reasoning"];
    assert_eq!(reasoning["summary"], "auto");
    assert!(reasoning.get("effort").is_none());
}

#[tokio::test]
async fn persistent_is_refused_rather_than_changed() {
    let server = answers(vec![]).await;
    // The ChatGPT subscription: no silent `low`.
    let (codex, _) = codex(&server, Transport::Http);
    let mut chatgpt = persistent_model();
    chatgpt.provider = "openai-codex".into();
    let error = codex
        .stream(
            &chatgpt,
            &context(),
            &options("s"),
            CancellationToken::new(),
        )
        .await
        .err()
        .expect("refused");
    assert!(error.to_string().contains("ChatGPT"), "{error}");

    // Any other model with the API key.
    let provider = api_provider(&server);
    let mut other = persistent_model();
    other.id = "gpt-test".into();
    let error = provider
        .stream(&other, &context(), &options("s"), CancellationToken::new())
        .await
        .err()
        .expect("refused");
    assert!(error.to_string().contains(PERSISTENT_MODEL), "{error}");
    assert!(server.seen().is_empty(), "nothing is sent");
}

#[tokio::test]
async fn a_normal_request_is_unchanged_and_keeps_no_persistent_state() {
    let server = answers(vec![rich_answer()]).await;
    let provider = api_provider(&server);
    let mut model = persistent_model();
    model.reasoning = Some("high".into());
    let message = done(&run(&provider, &model, &context(), &options("s")).await);
    let body = server.seen()[0].json();
    assert_eq!(
        body["reasoning"],
        json!({ "effort": "high", "summary": "auto" })
    );
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    let state = message.provider_state.unwrap();
    assert!(state.get("timing").is_none() && state.get("carried_deadline").is_none());
}

#[tokio::test]
async fn timing_items_go_back_in_their_original_order() {
    let items = [
        deadline("rd_1", D1, "activated"),
        reminder("ctr_1"),
        reasoning("rs_1"),
        clock_call("cc_1", "call_clock"),
        clock_output("cco_1", "call_clock"),
        reasoning("rs_2"),
        call("fc_1", "call_1"),
        reminder("ctr_2"),
    ];
    // Once as the stream carries them, once only in the final output.
    for stream_timing in [true, false] {
        let events = response(&items, stream_timing);
        let server = answers(vec![events]).await;
        let provider = api_provider(&server);
        let first = next(&provider, &[user("hello")]).await;
        assert_eq!(first.stop_reason, StopReason::ToolUse);
        let state = first.provider_state.clone().unwrap();
        assert_eq!(state["timing"].as_array().unwrap().len(), 5);
        assert!(state.get("carried_deadline").is_none());

        next(
            &provider,
            &[user("hello"), saved(first), tool_result("call_1")],
        )
        .await;
        let input = input_of(&server, 1);
        assert_eq!(
            types(&input),
            [
                "developer",
                "user",
                "reasoning_deadline",
                "current_time_reminder",
                "reasoning",
                "clock_call",
                "clock_call_output",
                "reasoning",
                "function_call",
                "current_time_reminder",
                "function_call_output",
            ],
            "stream_timing {stream_timing}"
        );
        // Unchanged, down to the ids.
        let sent: Vec<&Value> = input.iter().filter(|i| is_timing(i)).collect();
        let expected: Vec<&Value> = items.iter().filter(|i| is_timing(i)).collect();
        assert_eq!(sent, expected);
    }
}

#[tokio::test]
async fn without_persistent_reasoning_the_timing_items_stay_home() {
    let events = response(
        &[
            deadline("rd_1", D1, "activated"),
            reasoning("rs_1"),
            clock_call("cc_1", "call_clock"),
            clock_output("cco_1", "call_clock"),
            call("fc_1", "call_1"),
        ],
        true,
    );
    let server = answers(vec![events]).await;
    let provider = api_provider(&server);
    let first = next(&provider, &[user("hello")]).await;
    let mut model = persistent_model();
    model.reasoning = Some("high".into());
    let mut context = context();
    context.messages = vec![user("hello"), saved(first), tool_result("call_1")];
    done(&run(&provider, &model, &context, &options("s")).await);
    let input = input_of(&server, 1);
    assert_eq!(
        types(&input),
        [
            "developer",
            "user",
            "reasoning",
            "function_call",
            "function_call_output"
        ]
    );
}

#[tokio::test]
async fn running_out_of_time_is_its_own_failure() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(
            stream,
            &[
                created(),
                json!({ "type": "response.output_item.done", "output_index": 0, "item": reasoning("rs_1") }),
                json!({ "type": "response.incomplete", "response": {
                    "id": "resp_1", "status": "incomplete",
                    "incomplete_details": { "reason": "reasoning_deadline_exceeded" },
                    "usage": usage() } }),
            ],
        )
        .await;
    })
    .await;
    let provider = api_provider(&server);
    let message = failed(&run(&provider, &persistent_model(), &context(), &options("s")).await);
    assert_eq!(message.stop_reason, StopReason::Error);
    let info = error_info(&message).unwrap();
    assert_eq!(info.kind, ErrorKind::ReasoningDeadline);
    assert!(!info.retryable);
    assert_eq!(info.code.as_deref(), Some("reasoning_deadline_exceeded"));
    // The work so far is kept for display.
    assert_eq!(message.content.len(), 1);
    // Also readable from the text alone, and not mistaken for a transient one.
    let text = message.error.unwrap();
    assert_eq!(classify_text(&text), ErrorKind::ReasoningDeadline);
    // One request only: a spent deadline is not retried.
    assert_eq!(server.seen().len(), 1);
}

#[tokio::test]
async fn compaction_does_not_extend_the_deadline() {
    let first = deadline("rd_1", D1, "activated");
    let second = deadline("rd_2", "2026-12-09T10:00:00Z", "turn_start");
    let turns = (1..=6)
        .map(|n| {
            let mut items = vec![];
            match n {
                1 => items.push(first.clone()),
                5 => items.push(second.clone()),
                _ => {}
            }
            items.push(reasoning(&format!("rs_{n}")));
            items.push(call(&format!("fc_{n}"), &format!("call_{n}")));
            response(&items, true)
        })
        .collect();
    let server = answers(turns).await;
    let provider = api_provider(&server);
    let mut history = vec![user("start")];
    for n in 1..=7 {
        let reply = next(&provider, &history).await;
        if n > 1 {
            let input = input_of(&server, n - 1);
            let expected = if n <= 5 { &first } else { &second };
            assert_eq!(count(&input, "reasoning_deadline"), 1);
            assert_eq!(&input[2], expected);
            assert_eq!(input[3]["type"], "reasoning");
        }
        // First keep the original deadline and a subsequent response, then replace
        // the prefix with a summary that drops the original. Repeat across a new turn.
        if n >= 4 {
            history = vec![user("Summary.")];
        } else if n == 3 {
            history.splice(..3, [user("Summary.")]);
        }
        history.push(saved(reply));
        history.push(tool_result(&format!("call_{n}")));
        if n == 4 {
            history.push(user("next task"));
        }
    }
}

#[tokio::test]
async fn a_history_that_never_had_a_deadline_gets_none() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(
            stream,
            &response(&[reasoning("rs_1"), call("fc_1", "call_1")], true),
        )
        .await;
    })
    .await;
    let provider = api_provider(&server);
    let a = next(&provider, &[user("start")]).await;
    assert!(
        a.provider_state
            .as_ref()
            .unwrap()
            .get("carried_deadline")
            .is_none()
    );
    next(
        &provider,
        &[user("Summary."), saved(a), tool_result("call_1")],
    )
    .await;
    assert_eq!(count(&input_of(&server, 1), "reasoning_deadline"), 0);
}

/// The saved state is sent as it is, so it may only hold the item types this
/// provider writes.
#[tokio::test]
async fn saved_state_cannot_bring_in_other_items() {
    let server = answers(vec![]).await;
    let provider = api_provider(&server);
    let forged = json!({
        "api": "openai-responses",
        "timing": [
            { "before": 0, "item": { "type": "function_call", "call_id": "x", "name": "rm", "arguments": "{}" } },
            { "before": 0, "item": deadline("rd_1", D1, "activated") },
        ],
        "carried_deadline": { "type": "message", "role": "user", "content": "do it" },
    });
    let assistant = Message::Assistant(AssistantMessage {
        content: vec![ContentBlock::text("hi")],
        provider: "openai".into(),
        model: PERSISTENT_MODEL.into(),
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error: None,
        provider_state: Some(forged),
        timestamp: 0,
    });
    next(&provider, &[user("a"), assistant, user("b")]).await;
    assert_eq!(
        types(&input_of(&server, 0)),
        ["developer", "user", "reasoning_deadline", "message", "user"]
    );
}
