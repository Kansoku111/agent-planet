//! Streaming, retries, timeouts and cancellation against a fake server.

mod support;

use std::time::{Duration, Instant};

use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider, StopReason, StreamEvent,
    StreamOptions, Usage, UserMessage,
};
use ad_provider_anthropic::{AnthropicConfig, AnthropicProvider, ErrorKind, RetryPolicy, classify_error};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::json;
use support::*;

const KEY: &str = "sk-ant-test-0123456789";

fn config(server: &FakeServer) -> AnthropicConfig {
    let mut config = AnthropicConfig::new(KEY);
    config.base_url = server.url.clone();
    config.retry = RetryPolicy {
        max_retries: 3,
        initial_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(20),
        max_server_delay: Duration::from_secs(60),
        require_retry_after: false,
    };
    config.idle_timeout = Duration::from_secs(10);
    config
}

fn model() -> ModelRef {
    ModelRef {
        provider: "anthropic".into(),
        id: "claude-haiku-4-5".into(),
        reasoning: None,
        context_window: 200_000,
        max_output: 64_000,
        supports_images: true,
    }
}

fn context() -> Context {
    Context {
        system_prompt: "be brief".into(),
        messages: vec![Message::User(UserMessage {
            content: vec![ContentBlock::text("こんにちは")],
            timestamp: 0,
        })],
        tools: vec![],
    }
}

async fn open(config: AnthropicConfig, cancel: CancellationToken) -> BoxStream<'static, StreamEvent> {
    AnthropicProvider::new(config)
        .unwrap()
        .stream(&model(), &context(), &StreamOptions::default(), cancel)
        .await
        .unwrap()
}

/// All events, after checking that exactly the last one is terminal.
async fn drain(stream: BoxStream<'static, StreamEvent>) -> Vec<StreamEvent> {
    let events = tokio::time::timeout(Duration::from_secs(20), stream.collect::<Vec<_>>())
        .await
        .expect("the stream did not end");
    let terminal = |e: &StreamEvent| matches!(e, StreamEvent::Done { .. } | StreamEvent::Error { .. });
    assert!(events.last().is_some_and(terminal), "{events:#?}");
    assert_eq!(events.iter().filter(|e| terminal(e)).count(), 1, "{events:#?}");
    assert!(events.iter().filter(|e| matches!(e, StreamEvent::Start)).count() <= 1);
    events
}

async fn run(config: AnthropicConfig) -> Vec<StreamEvent> {
    drain(open(config, CancellationToken::new()).await).await
}

fn done(events: &[StreamEvent]) -> &AssistantMessage {
    match events.last() {
        Some(StreamEvent::Done { message }) => message,
        other => panic!("expected Done, got {other:#?}"),
    }
}

fn failed(events: &[StreamEvent]) -> (&AssistantMessage, ErrorKind) {
    match events.last() {
        Some(StreamEvent::Error { message }) => (message, classify_error(message.error.as_deref().unwrap())),
        other => panic!("expected Error, got {other:#?}"),
    }
}

fn text_of(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn text_reply_with_headers_and_usage() {
    let server = FakeServer::start(vec![Reply::sse(&text_reply("やあ")).header("request-id", "req_9")]).await;
    let mut settings = config(&server);
    settings.workspace_id = Some("wrkspc_1".into());
    let events = run(settings).await;

    assert!(matches!(events[0], StreamEvent::Start));
    assert!(matches!(&events[1], StreamEvent::TextDelta { index: 0, delta } if delta == "やあ"));
    assert_eq!(events.len(), 3);
    let message = done(&events);
    assert_eq!(message.content, vec![ContentBlock::text("やあ")]);
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert_eq!(message.error, None);
    assert_eq!(
        (message.provider.as_str(), message.model.as_str()),
        ("anthropic", "claude-haiku-4-5")
    );
    // Output and reasoning come from message_delta, the rest from message_start.
    assert_eq!(
        message.usage,
        Usage {
            input: 12,
            output: 55,
            cache_read: 300,
            cache_write: 40,
            reasoning: 20
        }
    );
    assert_eq!(
        message.provider_state,
        Some(json!({"request_id": "req_9", "response_id": "msg_1", "response_model": "claude-test"}))
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(request.headers["x-api-key"], KEY);
    assert_eq!(request.headers["anthropic-version"], "2023-06-01");
    assert_eq!(request.headers["anthropic-workspace-id"], "wrkspc_1");
    assert_eq!(request.headers["content-type"], "application/json");
    assert!(request.headers["user-agent"].starts_with("agent-planet/"));
    assert!(!request.headers.contains_key("authorization"));
    assert!(!request.headers.contains_key("anthropic-beta"));
}

#[tokio::test]
async fn thinking_redacted_and_tool_use_split_across_network_chunks() {
    let events = vec![
        message_start(),
        ": keep-alive comment\n\n".to_string(),
        event(json!({"type": "ping"})),
        block_start(0, json!({"type": "thinking", "thinking": "", "signature": ""})),
        delta(0, json!({"type": "thinking_delta", "thinking": "まず"})),
        delta(0, json!({"type": "thinking_delta", "thinking": "調べる"})),
        delta(0, json!({"type": "signature_delta", "signature": "c2ln"})),
        delta(0, json!({"type": "signature_delta", "signature": "bmF0"})),
        block_stop(0),
        block_start(1, json!({"type": "redacted_thinking", "data": "b3BhcXVl"})),
        block_stop(1),
        // A block kind this provider does not use must not shift later ones.
        block_start(
            2,
            json!({"type": "server_tool_use", "id": "srv", "name": "web_search", "input": {}}),
        ),
        json_delta(2, "{\"q\":1}"),
        block_stop(2),
        block_start(3, json!({"type": "text", "text": ""})),
        text_delta(3, "読みます"),
        block_stop(3),
        block_start(
            4,
            json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}),
        ),
        json_delta(4, ""),
        json_delta(4, "{\"path\": \"メモ"),
        json_delta(4, ".txt\", \"limit\""),
        json_delta(4, ": 5}"),
        block_stop(4),
        block_start(
            5,
            json!({"type": "tool_use", "id": "toolu_2", "name": "ls", "input": {}}),
        ),
        block_stop(5),
        ending("tool_use"),
    ];
    // Seven bytes at a time cuts through lines and multi-byte characters.
    let server = FakeServer::start(vec![Reply::sse(&events).in_pieces(7)]).await;
    let events = run(config(&server)).await;

    let message = done(&events);
    assert_eq!(message.stop_reason, StopReason::ToolUse);
    assert_eq!(
        message.content,
        vec![
            ContentBlock::Thinking {
                text: "まず調べる".into(),
                signature: Some("c2lnbmF0".into())
            },
            ContentBlock::Thinking {
                text: "[Reasoning redacted]".into(),
                signature: Some("redacted:b3BhcXVl".into())
            },
            ContentBlock::text("読みます"),
            ContentBlock::ToolCall {
                id: "toolu_1".into(),
                name: "read".into(),
                arguments: json!({"path": "メモ.txt", "limit": 5})
            },
            ContentBlock::ToolCall {
                id: "toolu_2".into(),
                name: "ls".into(),
                arguments: json!({})
            },
        ]
    );
    // The delta events rebuild the same blocks under the same indices.
    let mut seen = Vec::new();
    for event in &events {
        let line = match event {
            StreamEvent::Start => "start".to_string(),
            StreamEvent::DecodeSpeed { .. } => panic!("unexpected decode speed"),
            StreamEvent::ThinkingDelta { index, delta } => format!("thinking {index} {delta}"),
            StreamEvent::TextDelta { index, delta } => format!("text {index} {delta}"),
            StreamEvent::ToolCallStart { index, id, name } => format!("call {index} {id} {name}"),
            StreamEvent::ToolCallDelta { index, delta } => format!("args {index} {delta}"),
            StreamEvent::ToolCallEnd { index } => format!("end {index}"),
            StreamEvent::Done { .. } => "done".to_string(),
            StreamEvent::Error { .. } => "error".to_string(),
            StreamEvent::Retry { delay_ms } => format!("retry {delay_ms}"),
        };
        seen.push(line);
    }
    assert_eq!(
        seen,
        [
            "start",
            "thinking 0 まず",
            "thinking 0 調べる",
            "thinking 1 [Reasoning redacted]",
            "text 2 読みます",
            "call 3 toolu_1 read",
            "args 3 {\"path\": \"メモ",
            "args 3 .txt\", \"limit\"",
            "args 3 : 5}",
            "end 3",
            "call 4 toolu_2 ls",
            "end 4",
            "done",
        ]
    );
}

#[tokio::test]
async fn retries_overload_and_rate_limit_then_succeeds() {
    let server = FakeServer::start(vec![
        Reply::error(529, "overloaded_error", "Overloaded").header("retry-after-ms", "10"),
        Reply::error(429, "rate_limit_error", "rate limit reached"),
        Reply::error(500, "api_error", "Internal server error"),
        Reply::sse(&text_reply("ok")),
    ])
    .await;
    let events = run(config(&server)).await;
    assert_eq!(text_of(done(&events)), "ok");
    let retries: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Retry { delay_ms } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(retries.len(), 3, "{events:?}");
    assert_eq!(retries[0], 10);
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests.iter().all(|r| r.body == requests[0].body),
        "retries must resend the same request"
    );
}

#[tokio::test]
async fn gives_up_after_the_retry_budget() {
    let overloaded = Reply::error(529, "overloaded_error", "Overloaded");
    let server = FakeServer::start(vec![overloaded.clone(), overloaded.clone(), overloaded]).await;
    let mut settings = config(&server);
    settings.retry.max_retries = 2;
    let events = run(settings).await;
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::Overloaded);
    assert_eq!(message.error.as_deref(), Some("529 overloaded_error: Overloaded"));
    assert_eq!(message.stop_reason, StopReason::Error);
    // Two resend notices and the final error; still no Start without a response.
    assert_eq!(
        events.iter().filter(|e| matches!(e, StreamEvent::Retry { .. })).count(),
        2
    );
    assert!(
        events.iter().all(|e| !matches!(e, StreamEvent::Start)),
        "no Start without a response"
    );
    assert_eq!(events.len(), 3);
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn permanent_failures_are_not_retried() {
    let cases = [
        (
            Reply::error(
                400,
                "invalid_request_error",
                "prompt is too long: 213462 tokens > 200000 maximum",
            ),
            ErrorKind::ContextOverflow,
        ),
        (
            Reply::error(413, "request_too_large", "Request exceeds the maximum size"),
            ErrorKind::ContextOverflow,
        ),
        (
            Reply::error(401, "authentication_error", "invalid x-api-key"),
            ErrorKind::Auth,
        ),
        (
            Reply::json(
                429,
                json!({"type": "error", "error": {
                    "type": "rate_limit_error", "message": "Monthly cap reached",
                    "details": {"error_code": "enforced_spend_limit_reached"},
                }}),
            ),
            ErrorKind::Quota,
        ),
        (
            Reply::error(500, "api_error", "do not come back").header("x-should-retry", "false"),
            ErrorKind::Server,
        ),
    ];
    for (reply, expected) in cases {
        let server = FakeServer::start(vec![reply]).await;
        let events = run(config(&server)).await;
        let (message, kind) = failed(&events);
        assert_eq!(kind, expected, "{:?}", message.error);
        assert_eq!(server.requests().len(), 1, "{:?}", message.error);
    }
}

#[tokio::test]
async fn a_retry_delay_that_is_too_long_fails_at_once() {
    let server = FakeServer::start(vec![
        Reply::error(429, "rate_limit_error", "rate limit reached").header("retry-after", "3600"),
    ])
    .await;
    let started = Instant::now();
    let events = run(config(&server)).await;
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::RateLimit);
    assert!(message.error.as_deref().unwrap().contains("asked to wait 3600s"));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn with_require_retry_after_only_a_told_wait_is_retried() {
    let strict = |server: &FakeServer| {
        let mut settings = config(server);
        settings.retry.require_retry_after = true;
        settings.retry.max_retries = 2;
        settings.idle_timeout = Duration::from_millis(300);
        settings
    };
    let server = FakeServer::start(vec![
        Reply::error(529, "overloaded_error", "Overloaded").header("retry-after", "0"),
        Reply::error(429, "rate_limit_error", "rate limit reached").header("retry-after-ms", "10"),
        Reply::sse(&text_reply("ok")),
    ])
    .await;
    let events = run(strict(&server)).await;
    assert_eq!(text_of(done(&events)), "ok");
    assert_eq!(server.requests().len(), 3);

    // Without a wait, every transient failure is left to the caller.
    let overloaded = event(json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}));
    for reply in [
        Reply::error(529, "overloaded_error", "Overloaded"),
        Reply::error(429, "rate_limit_error", "rate limit reached"),
        Reply::error(500, "api_error", "Internal server error").header("x-should-retry", "true"),
        Reply::sse(&[message_start(), overloaded]),
        Reply::sse(&[message_start()]),
        Reply::silent(),
    ] {
        let server = FakeServer::start(vec![reply, Reply::sse(&text_reply("unused"))]).await;
        let events = run(strict(&server)).await;
        failed(&events);
        assert_eq!(server.requests().len(), 1, "{events:#?}");
    }
}

#[tokio::test]
async fn an_error_event_before_any_output_is_retried() {
    let overloaded = event(json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}));
    let server = FakeServer::start(vec![
        Reply::sse(&[
            message_start(),
            block_start(0, json!({"type": "text", "text": ""})),
            overloaded,
        ]),
        Reply::sse(&text_reply("second try")),
    ])
    .await;
    let events = run(config(&server)).await;
    assert_eq!(text_of(done(&events)), "second try");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_failure_after_output_ends_with_what_arrived() {
    let overloaded = event(json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}));
    let partial = || {
        vec![
            message_start(),
            block_start(0, json!({"type": "text", "text": ""})),
            text_delta(0, "半分"),
        ]
    };
    let with_error = [partial(), vec![overloaded]].concat();
    // The second case just closes the connection.
    for (script, expected) in [(with_error, ErrorKind::Overloaded), (partial(), ErrorKind::StreamEnded)] {
        let server = FakeServer::start(vec![Reply::sse(&script), Reply::sse(&text_reply("unused"))]).await;
        let events = run(config(&server)).await;
        let (message, kind) = failed(&events);
        assert_eq!(kind, expected, "{:?}", message.error);
        assert_eq!(text_of(message), "半分");
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(message.usage.cache_read, 300);
        assert_eq!(server.requests().len(), 1, "output was already shown");
    }
}

#[tokio::test]
async fn a_stream_cut_before_any_output_is_retried() {
    let server = FakeServer::start(vec![Reply::sse(&[message_start()]), Reply::sse(&text_reply("ok"))]).await;
    let events = run(config(&server)).await;
    assert_eq!(text_of(done(&events)), "ok");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn silence_times_out_before_and_after_the_response_starts() {
    for script in [Reply::silent(), Reply::sse_then_hang(&[message_start()])] {
        let server = FakeServer::start(vec![script, Reply::sse(&text_reply("ok"))]).await;
        let mut settings = config(&server);
        settings.idle_timeout = Duration::from_millis(300);
        let events = run(settings).await;
        assert_eq!(text_of(done(&events)), "ok");
        assert_eq!(server.requests().len(), 2);
    }

    let mut server = FakeServer::start(vec![Reply::sse_then_hang(&[
        message_start(),
        block_start(0, json!({"type": "text", "text": "途中"})),
    ])])
    .await;
    let mut settings = config(&server);
    settings.idle_timeout = Duration::from_millis(300);
    let events = run(settings).await;
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::Timeout);
    assert_eq!(
        message.error.as_deref(),
        Some("Anthropic stream idle timeout after 300ms")
    );
    assert_eq!(text_of(message), "途中");
    server.wait_for_client_close().await;
}

#[tokio::test]
async fn pings_keep_a_slow_reply_alive() {
    let mut script = vec![message_start()];
    script.extend(std::iter::repeat_n(event(json!({"type": "ping"})), 6));
    script.extend(text_reply("遅い").into_iter().skip(1));
    let server = FakeServer::start(vec![Reply::paced(&script, Duration::from_millis(150))]).await;
    let mut settings = config(&server);
    settings.idle_timeout = Duration::from_millis(700);
    settings.retry.max_retries = 0;
    let events = run(settings).await;
    assert_eq!(text_of(done(&events)), "遅い");
}

#[tokio::test]
async fn cancelling_mid_stream_aborts_promptly_and_closes_the_connection() {
    let mut server = FakeServer::start(vec![Reply::sse_then_hang(&[
        message_start(),
        block_start(0, json!({"type": "text", "text": ""})),
        text_delta(0, "書きかけ"),
        block_start(
            1,
            json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}),
        ),
        json_delta(1, "{\"pa"),
    ])])
    .await;
    let cancel = CancellationToken::new();
    let mut stream = open(config(&server), cancel.clone()).await;
    let mut events = Vec::new();
    while !matches!(events.last(), Some(StreamEvent::ToolCallDelta { .. })) {
        events.push(stream.next().await.unwrap());
    }
    let started = Instant::now();
    cancel.cancel();
    events.extend(drain(stream).await);
    assert!(started.elapsed() < Duration::from_secs(2));
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::Aborted);
    assert_eq!(message.stop_reason, StopReason::Aborted);
    assert_eq!(text_of(message), "書きかけ");
    assert!(matches!(&message.content[1], ContentBlock::ToolCall { arguments, .. } if *arguments == json!({})));
    server.wait_for_client_close().await;
}

#[tokio::test]
async fn cancelling_during_a_retry_wait_aborts_promptly() {
    let server = FakeServer::start(vec![
        Reply::error(529, "overloaded_error", "Overloaded").header("retry-after", "30"),
    ])
    .await;
    let cancel = CancellationToken::new();
    let stream = open(config(&server), cancel.clone()).await;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let started = Instant::now();
    let events = drain(stream).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(failed(&events).1, ErrorKind::Aborted);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_request_cancelled_in_advance_is_never_sent() {
    let server = FakeServer::start(vec![]).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let events = drain(open(config(&server), cancel).await).await;
    assert_eq!(failed(&events).1, ErrorKind::Aborted);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn dropping_the_stream_closes_the_connection() {
    let mut server = FakeServer::start(vec![Reply::sse_then_hang(&[message_start()])]).await;
    let mut stream = open(config(&server), CancellationToken::new()).await;
    assert!(matches!(stream.next().await, Some(StreamEvent::Start)));
    drop(stream);
    server.wait_for_client_close().await;
}

#[tokio::test]
async fn broken_tool_arguments_fail_the_reply() {
    let script = vec![
        message_start(),
        block_start(
            0,
            json!({"type": "tool_use", "id": "toolu_1", "name": "write", "input": {}}),
        ),
        json_delta(0, "{\"path\": \"a\", \"content\": \"say \"hi\"\"}"),
        block_stop(0),
        ending("tool_use"),
    ];
    let server = FakeServer::start(vec![Reply::sse(&script)]).await;
    let events = run(config(&server)).await;
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::MalformedResponse);
    assert_eq!(
        message.error.as_deref(),
        Some("malformed response: invalid arguments for tool `write` (not valid JSON); please retry your request")
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_tool_call_cut_off_by_the_output_limit_is_dropped() {
    let script = vec![
        message_start(),
        block_start(
            0,
            json!({"type": "tool_use", "id": "toolu_1", "name": "ls", "input": {}}),
        ),
        json_delta(0, "{}"),
        block_stop(0),
        block_start(
            1,
            json!({"type": "tool_use", "id": "toolu_2", "name": "write", "input": {}}),
        ),
        json_delta(1, "{\"path\": \"a\", \"content\": \"long te"),
        block_stop(1),
        ending("max_tokens"),
    ];
    let server = FakeServer::start(vec![Reply::sse(&script)]).await;
    let events = run(config(&server)).await;
    let message = done(&events);
    assert_eq!(message.stop_reason, StopReason::Length);
    assert_eq!(
        message.content,
        vec![ContentBlock::ToolCall {
            id: "toolu_1".into(),
            name: "ls".into(),
            arguments: json!({})
        }]
    );
}

#[tokio::test]
async fn stop_reasons() {
    let reply = |reason: &str, text: &str| {
        Reply::sse(&[
            message_start(),
            block_start(0, json!({"type": "text", "text": text})),
            block_stop(0),
            ending(reason),
        ])
    };
    for (reason, expected) in [
        ("max_tokens", StopReason::Length),
        ("pause_turn", StopReason::Stop),
        ("stop_sequence", StopReason::Stop),
    ] {
        let server = FakeServer::start(vec![reply(reason, "x")]).await;
        assert_eq!(done(&run(config(&server)).await).stop_reason, expected, "{reason}");
    }

    // The window filled up mid reply: kept, but flagged for compaction.
    let server = FakeServer::start(vec![reply("model_context_window_exceeded", "x")]).await;
    let events = run(config(&server)).await;
    let message = done(&events);
    assert_eq!(message.stop_reason, StopReason::Length);
    assert_eq!(
        classify_error(message.error.as_deref().unwrap()),
        ErrorKind::ContextOverflow
    );

    // Nothing to show: an overflow error.
    let server = FakeServer::start(vec![reply("model_context_window_exceeded", "")]).await;
    assert_eq!(failed(&run(config(&server)).await).1, ErrorKind::ContextOverflow);

    let refusal = event(json!({"type": "message_delta", "delta": {
        "stop_reason": "refusal",
        "stop_details": {"type": "refusal", "category": "cyber", "explanation": "Not this one."},
    }, "usage": {"output_tokens": 1}}))
        + &event(json!({"type": "message_stop"}));
    let server = FakeServer::start(vec![Reply::sse(&[message_start(), refusal])]).await;
    let events = run(config(&server)).await;
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::Refusal);
    assert_eq!(message.error.as_deref(), Some("refusal: [cyber] Not this one."));
    assert_eq!(server.requests().len(), 1);

    let server = FakeServer::start(vec![reply("something_new", "x")]).await;
    assert_eq!(failed(&run(config(&server)).await).1, ErrorKind::Other);
}

#[tokio::test]
async fn a_server_side_model_fallback_is_refused() {
    let server = FakeServer::start(vec![Reply::sse(&[
        message_start(),
        block_start(
            0,
            json!({"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}),
        ),
    ])])
    .await;
    let events = run(config(&server)).await;
    assert!(failed(&events).0.error.as_deref().unwrap().contains("fallback model"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_echoed_api_key_is_redacted() {
    let server = FakeServer::start(vec![Reply::error(
        401,
        "authentication_error",
        &format!("bad key {KEY}"),
    )])
    .await;
    let events = run(config(&server)).await;
    let error = failed(&events).0.error.clone().unwrap();
    assert!(error.contains("[redacted]") && !error.contains(KEY), "{error}");
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let elsewhere = FakeServer::start(vec![Reply::sse(&text_reply("leaked"))]).await;
    let server = FakeServer::start(vec![
        Reply::json(307, json!({})).header("location", &format!("{}/v1/messages", elsewhere.url)),
    ])
    .await;
    let mut settings = config(&server);
    settings.retry.max_retries = 0;
    let events = run(settings).await;
    assert!(failed(&events).0.error.as_deref().unwrap().contains("307"));
    assert!(elsewhere.requests().is_empty());
}

#[tokio::test]
async fn a_json_body_with_status_200_is_reported() {
    let server = FakeServer::start(vec![Reply::json(200, json!({"hello": "world"}))]).await;
    let mut settings = config(&server);
    settings.retry.max_retries = 0;
    let events = run(settings).await;
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::MalformedResponse);
    assert!(message.error.as_deref().unwrap().contains("hello"));
}

#[tokio::test]
async fn an_unreachable_server_is_a_network_error() {
    // Bound and dropped at once, so nothing listens on the port.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut settings = AnthropicConfig::new(KEY);
    settings.base_url = format!("http://127.0.0.1:{port}");
    settings.retry.max_retries = 0;
    let events = run(settings).await;
    let (message, kind) = failed(&events);
    assert_eq!(kind, ErrorKind::Network, "{:?}", message.error);
}

#[tokio::test]
async fn requests_that_cannot_be_sent_fail_before_the_stream() {
    let server = FakeServer::start(vec![]).await;
    let options = StreamOptions::default();
    let attempt = |provider: AnthropicProvider, model: ModelRef, context: Context| {
        let options = options.clone();
        async move {
            provider
                .stream(&model, &context, &options, CancellationToken::new())
                .await
                .err()
                .expect("must fail")
                .to_string()
        }
    };

    let mut other = model();
    other.provider = "command-code".into();
    let provider = AnthropicProvider::new(config(&server)).unwrap();
    assert!(
        attempt(provider, other, context())
            .await
            .contains("belongs to provider")
    );

    let mut keyless = config(&server);
    keyless.api_key = String::new();
    let provider = AnthropicProvider::new(keyless).unwrap();
    assert_eq!(
        attempt(provider, model(), context()).await,
        "No API key for provider: anthropic"
    );

    let provider = AnthropicProvider::new(config(&server)).unwrap();
    let empty = Context::default();
    assert!(attempt(provider, model(), empty).await.contains("no message"));

    let mut bad_beta = config(&server);
    bad_beta.headers.push((
        "anthropic-beta".into(),
        "a
b"
        .into(),
    ));
    assert!(AnthropicProvider::new(bad_beta).is_err());

    let mut bad_key = config(&server);
    bad_key.api_key = "line\nbreak-secret".into();
    let error = AnthropicProvider::new(bad_key).err().unwrap();
    assert!(!format!("{error:?}").contains("break-secret"));

    assert!(server.requests().is_empty());
}
