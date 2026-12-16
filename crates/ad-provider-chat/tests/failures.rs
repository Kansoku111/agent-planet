//! Retries, timeouts, cancellation and how failures are reported.

mod support;

use std::time::{Duration, Instant};

use ad_core::{CancellationToken, ContentBlock, Provider, StopReason, StreamEvent, StreamOptions};
use ad_provider_chat::{ChatConfig, ChatProvider, ErrorKind, is_context_overflow, is_retryable, kind_of, presets};
use futures::StreamExt;
use serde_json::json;
use support::*;

fn deepseek_model() -> ad_core::ModelRef {
    model("deepseek", "deepseek-flash")
}

fn provider(server: &Server, edit: impl FnOnce(&mut ChatConfig)) -> ChatProvider {
    let mut config = presets::deepseek();
    edit(&mut config);
    provider_at(&server.url, config)
}

fn failure(status: u16, message: &str) -> Reply {
    Reply::json(status, json!({ "error": { "message": message } }))
}

#[tokio::test]
async fn retries_transient_failures_until_a_reply_arrives() {
    let server = Server::start(vec![
        failure(500, "boom"),
        failure(429, "slow down").header("retry-after-ms", "20"),
        failure(503, "busy").header("retry-after", "0"),
        // Cut off before any output.
        Reply::sse(&[delta(json!({ "role": "assistant" }))]),
        Reply::sse(&[finish("insufficient_system_resource"), done()]),
        // An empty reply is also worth another try.
        Reply::sse(&[finish("stop"), done()]),
        hello(),
    ])
    .await;
    let provider = provider(&server, |c| c.retry.max_retries = 6);
    let run = run(&provider, &deepseek_model()).await;
    assert_eq!(run.message.stop_reason, StopReason::Stop, "{:?}", run.message.error);
    assert_eq!(run.message.content, [ContentBlock::text("hello")]);
    assert_eq!(server.requests().len(), 7);
    // Each resend inside the provider tells the caller how long it waits, so the
    // agent can count that time as retry instead of TTFT.
    let retries: Vec<u64> = run
        .events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Retry { delay_ms } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    assert_eq!(retries.len(), 6, "{:?}", run.events);
    assert_eq!(retries[1], 20);
    let requests = server.requests();
    assert!(
        requests.iter().all(|r| r.body == requests[0].body),
        "a retry repeats the same request"
    );
}

#[tokio::test]
async fn does_not_retry_what_will_fail_again() {
    for (reply, kind) in [
        (failure(400, "bad tool schema"), ErrorKind::InvalidRequest),
        (failure(401, "Authentication Fails"), ErrorKind::Auth),
        (failure(402, "Insufficient Balance"), ErrorKind::Quota),
        (
            Reply::json(
                429,
                json!({ "type": "error", "error": { "type": "GoUsageLimitError", "message": "limit" } }),
            ),
            ErrorKind::Quota,
        ),
        (
            failure(500, "boom").header("x-should-retry", "false"),
            ErrorKind::Server,
        ),
        (Reply::sse(&[finish("content_filter"), done()]), ErrorKind::Other),
    ] {
        let server = Server::start(vec![reply, hello()]).await;
        let provider = provider(&server, |_| {});
        let message = run(&provider, &deepseek_model()).await.message;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(kind_of(&message), Some(kind), "{:?}", message.error);
        assert!(
            message.error.as_deref().unwrap().starts_with("DeepSeek: "),
            "{:?}",
            message.error
        );
        assert_eq!(server.requests().len(), 1, "{kind:?}");
    }
}

#[tokio::test]
async fn gives_up_after_the_retry_limit_or_on_a_long_wait() {
    let server = Server::start(vec![
        failure(500, "a"),
        failure(500, "b"),
        failure(500, "last"),
        hello(),
    ])
    .await;
    let limited = provider(&server, |c| c.retry.max_retries = 2);
    let message = run(&limited, &deepseek_model()).await.message;
    assert_eq!(message.error.as_deref(), Some("DeepSeek: HTTP 500: last"));
    assert!(is_retryable(&message));
    assert_eq!(server.requests().len(), 3);

    let server = Server::start(vec![failure(429, "later").header("retry-after", "3600"), hello()]).await;
    let message = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
    assert!(
        message.error.as_deref().unwrap().contains("wait 3600000ms"),
        "{:?}",
        message.error
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn with_require_retry_after_only_a_told_wait_is_retried() {
    let strict = |c: &mut ChatConfig| {
        c.retry.require_retry_after = true;
        c.retry.max_retries = 2;
        c.timeouts.idle_ms = 300;
    };
    let server = Server::start(vec![
        failure(429, "slow down").header("retry-after-ms", "10"),
        failure(503, "busy").header("retry-after", "0"),
        hello(),
    ])
    .await;
    let message = run(&provider(&server, strict), &deepseek_model()).await.message;
    assert_eq!(message.stop_reason, StopReason::Stop, "{:?}", message.error);
    assert_eq!(server.requests().len(), 3);

    // Without a wait, every transient failure is left to the caller.
    for reply in [
        failure(500, "boom"),
        failure(429, "slow down"),
        failure(503, "busy").header("x-should-retry", "true"),
        Reply::sse(&[delta(json!({ "role": "assistant" }))]),
        Reply::sse(&[data(json!({ "error": { "message": "Overloaded", "code": 503 } }))]),
        Reply::sse(&[finish("stop"), done()]),
        Reply::steps(vec![Step::Hang]),
    ] {
        let server = Server::start(vec![reply, hello()]).await;
        let message = run(&provider(&server, strict), &deepseek_model()).await.message;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert!(
            is_retryable(&message),
            "the caller can still retry: {:?}",
            message.error
        );
        assert_eq!(server.requests().len(), 1, "{:?}", message.error);
    }
}

#[tokio::test]
async fn reports_context_overflow_without_retrying() {
    for reply in [
        failure(
            400,
            "This model's maximum context length is 1000000 tokens. However, you requested 1200000 tokens.",
        ),
        failure(500, "the request exceeds the available context size, try increasing it"),
        Reply::json(
            400,
            json!({ "error": { "message": "Too long", "code": "context_length_exceeded" } }),
        ),
        // An error inside a 200 response.
        Reply::sse(&[data(json!({ "error": { "message": "prompt is too long: 9 > 8" } }))]),
        // The server cut the prompt to fit, leaving no room to answer.
        Reply::sse(&[
            data(json!({ "choices": [{ "delta": {}, "finish_reason": "length" }],
                "usage": { "prompt_tokens": 127_900, "completion_tokens": 0 } })),
            done(),
        ]),
    ] {
        let server = Server::start(vec![reply, hello()]).await;
        let message = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
        assert!(is_context_overflow(&message), "{:?}", message.error);
        assert!(!is_retryable(&message));
        assert!(
            message
                .error
                .as_deref()
                .unwrap()
                .starts_with("context_length_exceeded: DeepSeek: ")
        );
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn an_echoed_key_does_not_reach_the_message() {
    let server = Server::start(vec![failure(401, &format!("Incorrect API key provided: {KEY}"))]).await;
    let message = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
    let error = message.error.unwrap();
    assert!(error.contains("***") && !error.contains(KEY), "{error}");
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let elsewhere = Server::start(vec![hello()]).await;
    let target = format!("{}/chat/completions", elsewhere.url);
    let server = Server::start(vec![
        Reply::new(307, "text/plain", Vec::new()).header("location", &target),
    ])
    .await;
    let message = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
    assert!(
        message.error.as_deref().unwrap().contains("HTTP 307"),
        "{:?}",
        message.error
    );
    assert!(elsewhere.requests().is_empty());
}

#[tokio::test]
async fn stream_errors_before_output_are_retried() {
    let server = Server::start(vec![
        Reply::sse(&[data(json!({ "error": { "message": "Overloaded", "code": 503 } }))]),
        Reply::sse(&["event: error\ndata: upstream connect error\n\n".into()]),
        Reply::json(
            200,
            json!({ "error": { "message": "server_error, please retry your request" } }),
        ),
        Reply::sse(&["data: {not json\n\n".into()]),
        hello(),
    ])
    .await;
    let message = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
    assert_eq!(message.stop_reason, StopReason::Stop, "{:?}", message.error);
    assert_eq!(server.requests().len(), 5);
}

#[tokio::test]
async fn a_failure_after_output_keeps_it_and_is_not_retried() {
    for tail in [
        // The connection closes without finish_reason.
        Vec::new(),
        vec![data(json!({ "error": { "message": "internal error" } }))],
    ] {
        let mut events = vec![
            delta(json!({ "reasoning_content": "t" })),
            text("part"),
            delta(
                json!({ "tool_calls": [{ "index": 0, "id": "a", "function": { "name": "read", "arguments": "{\"p" } }] }),
            ),
        ];
        events.extend(tail);
        let server = Server::start(vec![Reply::sse(&events), hello()]).await;
        let message = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert!(
            is_retryable(&message),
            "the caller may run the turn again: {:?}",
            message.error
        );
        assert_eq!(message.content.len(), 3);
        assert_eq!(message.content[1], ContentBlock::text("part"));
        assert_eq!(server.requests().len(), 1);
    }
}

#[tokio::test]
async fn silence_times_out_and_is_retried() {
    let hang = || Reply::steps(vec![Step::Hang]);
    let mut server = Server::start(vec![hang(), hang()]).await;
    let provider = provider(&server, |c| {
        c.timeouts.idle_ms = 150;
        c.retry.max_retries = 1;
    });
    let message = run(&provider, &deepseek_model()).await.message;
    assert_eq!(kind_of(&message), Some(ErrorKind::Timeout), "{:?}", message.error);
    assert_eq!(server.requests().len(), 2);
    // The abandoned connections are closed, not left open.
    server.wait_for_close().await;
    server.wait_for_close().await;
}

#[tokio::test]
async fn keep_alive_comments_hold_off_the_idle_timeout() {
    let mut steps = Vec::new();
    for _ in 0..8 {
        steps.push(Step::Sleep(100));
        steps.push(Step::Send(b": keep-alive\n\n".to_vec()));
    }
    steps.push(Step::Send([text("late"), finish("stop"), done()].concat().into_bytes()));
    let server = Server::start(vec![Reply::steps(steps)]).await;
    let message = run(&provider(&server, |c| c.timeouts.idle_ms = 500), &deepseek_model())
        .await
        .message;
    assert_eq!(message.stop_reason, StopReason::Stop, "{:?}", message.error);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn heartbeats_in_other_forms_are_ignored() {
    let server = Server::start(vec![Reply::sse(&[
        "data:\r\n\r\n".into(),
        "event: ping\ndata: ping\n\n".into(),
        "retry: 100\nid: 1\n\n".into(),
        text("ok"),
        finish("stop"),
        done(),
    ])])
    .await;
    let message = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
    assert_eq!(message.content, [ContentBlock::text("ok")], "{:?}", message.error);
}

#[tokio::test]
async fn a_finished_reply_does_not_wait_for_done() {
    // Neither [DONE] nor a closed connection.
    let steps = vec![
        Step::Send([text("all"), finish("stop")].concat().into_bytes()),
        Step::Hang,
    ];
    let mut server = Server::start(vec![Reply::steps(steps)]).await;
    let started = Instant::now();
    let message = run(
        &provider(&server, |c| c.timeouts.finish_grace_ms = 100),
        &deepseek_model(),
    )
    .await
    .message;
    assert_eq!(message.stop_reason, StopReason::Stop, "{:?}", message.error);
    assert!(started.elapsed() < Duration::from_secs(5));
    server.wait_for_close().await;
}

#[tokio::test]
async fn finish_reason_can_be_made_optional() {
    let reply = || Reply::sse(&[text("x"), done()]);
    let server = Server::start(vec![reply(), reply()]).await;
    let strict = run(&provider(&server, |_| {}), &deepseek_model()).await.message;
    assert_eq!(strict.stop_reason, StopReason::Error);
    let lenient = run(
        &provider(&server, |c| c.compat.require_finish_reason = false),
        &deepseek_model(),
    )
    .await
    .message;
    assert_eq!(lenient.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn cancelling_ends_the_stream_at_once_with_what_arrived() {
    let steps = vec![Step::Send(text("partial").into_bytes()), Step::Hang];
    let mut server = Server::start(vec![Reply::steps(steps)]).await;
    let provider = provider(&server, |_| {});
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream(
            &deepseek_model(),
            &context("hi"),
            &StreamOptions::default(),
            cancel.clone(),
        )
        .await
        .unwrap();
    let mut events = Vec::new();
    while !matches!(events.last(), Some(StreamEvent::TextDelta { .. })) {
        events.push(stream.next().await.unwrap());
    }
    let cancelled = Instant::now();
    cancel.cancel();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    assert!(cancelled.elapsed() < Duration::from_secs(2));
    let run = check(events);
    assert_eq!(run.message.stop_reason, StopReason::Aborted);
    assert_eq!(run.message.error, None);
    assert_eq!(run.message.content, [ContentBlock::text("partial")]);
    assert_eq!(kind_of(&run.message), None);
    server.wait_for_close().await;
}

#[tokio::test]
async fn cancelling_interrupts_the_wait_before_a_retry() {
    let server = Server::start(vec![failure(503, "busy").header("retry-after", "30"), hello()]).await;
    let provider = provider(&server, |_| {});
    let cancel = CancellationToken::new();
    let stream = provider
        .stream(
            &deepseek_model(),
            &context("hi"),
            &StreamOptions::default(),
            cancel.clone(),
        )
        .await
        .unwrap();
    let started = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let message = collect(stream).await.message;
    assert_eq!(message.stop_reason, StopReason::Aborted);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_already_cancelled_request_is_not_sent() {
    let server = Server::start(vec![hello()]).await;
    let provider = provider(&server, |_| {});
    let cancel = CancellationToken::new();
    cancel.cancel();
    let stream = provider
        .stream(&deepseek_model(), &context("hi"), &StreamOptions::default(), cancel)
        .await
        .unwrap();
    assert_eq!(collect(stream).await.message.stop_reason, StopReason::Aborted);
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn dropping_the_stream_closes_the_connection() {
    let steps = vec![Step::Send(text("partial").into_bytes()), Step::Hang];
    let mut server = Server::start(vec![Reply::steps(steps)]).await;
    let provider = provider(&server, |_| {});
    let mut stream = provider
        .stream(
            &deepseek_model(),
            &context("hi"),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while !matches!(stream.next().await, Some(StreamEvent::TextDelta { .. })) {}
    drop(stream);
    server.wait_for_close().await;
}

#[tokio::test]
async fn an_unreachable_server_is_a_network_failure() {
    // A port that was just free: nothing listens on it.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut config = presets::local_llm("http://127.0.0.1/v1");
    config.retry.max_retries = 1;
    let provider = provider_at(&format!("http://127.0.0.1:{port}/v1"), config);
    let message = run(&provider, &model("local-llm", "m")).await.message;
    assert_eq!(kind_of(&message), Some(ErrorKind::Network), "{:?}", message.error);
}
