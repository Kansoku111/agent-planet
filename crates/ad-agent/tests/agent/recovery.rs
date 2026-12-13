//! 再試行、無通信、ストリーム切れ、引数の暴走。

use std::sync::Arc;
use std::time::Duration;

use ad_agent::{
    ARGUMENT_REPEAT_ERROR, ARGUMENT_RUNAWAY_ERROR, ErrorKind, Event, Hooks, IDLE_TIMEOUT_ERROR,
    RetryPolicy, RunStatus, TRUNCATED_STREAM_ERROR, user_message,
};
use ad_core::{AssistantMessage, StopReason, StreamEvent};
use tokio::time::Instant;

use crate::support::*;

fn discarded(events: &[Event]) -> Vec<(u64, AssistantMessage)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Retrying {
                delay_ms, message, ..
            } => Some((*delay_ms, (**message).clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn transient_failures_are_retried_with_backoff() {
    let provider = FakeProvider::new([
        failure("503 service unavailable"),
        Script::Refuse("fetch failed".into()),
        text("answer"),
    ]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let started = Instant::now();

    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(briefs(&agent.messages()), ["user:q", "assistant:answer"]);
    for n in 0..3 {
        assert_eq!(provider.sent(n), ["user:q"]);
        assert_eq!(
            provider.requests()[n].model.id,
            "fake-model",
            "never another model"
        );
    }
    let events = drain(&mut events);
    let delays: Vec<u64> = discarded(&events).iter().map(|(delay, _)| *delay).collect();
    assert_eq!(delays, [500, 1000]);
    // 配った開始は、捨てたことの通知で閉じる。
    let seen = labels(&events);
    let first = seen.iter().position(|l| l == "start assistant").unwrap();
    assert_eq!(seen[first + 1], "retry Transient 1");
    assert_eq!(replay(vec![], &events), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn steering_during_backoff_is_included_in_the_retry() {
    let provider = FakeProvider::new([
        failure("503 service unavailable"),
        text("preview"),
        text("unused"),
    ]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("edit")).unwrap();
    until(&mut events, "retry Transient 1").await;

    agent.steer(user_message("preview only")).unwrap();
    let outcome = run.wait().await;

    assert_eq!(provider.sent(1), ["user:edit", "user:preview only"]);
    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(
        briefs(&agent.messages()),
        ["user:edit", "user:preview only", "assistant:preview"]
    );
}

#[tokio::test(start_paused = true)]
async fn permanent_failures_are_not_retried() {
    for error in [
        "401 unauthorized",
        "429 insufficient_quota",
        "400 invalid_request_error",
    ] {
        let provider = FakeProvider::new([failure(error), text("unused")]);
        let agent = builder(&provider).build();

        let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

        assert_eq!(outcome.status, RunStatus::Failed(error.into()));
        assert_eq!(provider.requests().len(), 1, "{error}");
        assert_eq!(
            assistant(&agent.messages()[1]).error.as_deref(),
            Some(error)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn retries_stop_at_the_limit() {
    let provider = FakeProvider::new((0..5).map(|_| failure("overloaded")));
    let mut settings = settings();
    settings.retry = RetryPolicy {
        max_retries: 2,
        ..settings.retry
    };
    let agent = builder(&provider).settings(settings).build();

    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Failed("overloaded".into()));
    assert_eq!(provider.requests().len(), 3);
    assert_eq!(agent.messages().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn abort_during_the_backoff_ends_the_run() {
    let provider = FakeProvider::new([failure("overloaded"), text("unused")]);
    let mut settings = settings();
    settings.retry = RetryPolicy {
        initial_delay: Duration::from_secs(3600),
        max_delay: Duration::from_secs(3600),
        ..settings.retry
    };
    let agent = builder(&provider).settings(settings).build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("q")).unwrap();
    let mut seen = until(&mut events, "retry Transient 1").await;
    let started = Instant::now();

    agent.abort();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(
        assistant(&agent.messages()[1]).stop_reason,
        StopReason::Aborted
    );
    seen.extend(drain(&mut events));
    assert_eq!(replay(vec![], &seen), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn an_empty_response_is_retried() {
    let provider = FakeProvider::new([done(reply(vec![], StopReason::Stop)), text("not empty")]);
    let agent = builder(&provider).build();

    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(briefs(&agent.messages()), ["user:q", "assistant:not empty"]);
}

#[tokio::test(start_paused = true)]
async fn a_silent_stream_times_out_and_is_retried() {
    let provider = FakeProvider::new([
        Script::Steps(vec![Step::Event(StreamEvent::Start), Step::Hang]),
        Script::NeverStarts,
        text("finally"),
    ]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let started = Instant::now();

    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(
        started.elapsed() >= Duration::from_secs(1200),
        "{:?}",
        started.elapsed()
    );
    for (_, message) in discarded(&drain(&mut events)) {
        assert!(message.error.unwrap().starts_with(IDLE_TIMEOUT_ERROR));
    }
    let requests = provider.requests();
    assert!(requests[0].cancel.is_cancelled() && requests[1].cancel.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_ends_early_keeps_nothing_and_is_retried() {
    let provider = FakeProvider::new([
        Script::Steps(vec![Step::Event(StreamEvent::TextDelta {
            index: 0,
            delta: "cut".into(),
        })]),
        text("whole"),
    ]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();

    agent.prompt(user_message("q")).unwrap().wait().await;

    let dropped = discarded(&drain(&mut events));
    assert!(
        dropped[0]
            .1
            .error
            .as_ref()
            .unwrap()
            .starts_with(TRUNCATED_STREAM_ERROR)
    );
    assert_eq!(
        brief(&ad_core::Message::Assistant(dropped[0].1.clone())),
        "assistant:cut"
    );
    assert_eq!(briefs(&agent.messages()), ["user:q", "assistant:whole"]);
}

fn runaway(chunk: &str, chunks: usize) -> Script {
    let mut steps = vec![
        Step::Event(StreamEvent::Start),
        Step::Event(StreamEvent::ToolCallStart {
            index: 0,
            id: "x".into(),
            name: "write".into(),
        }),
        Step::Event(StreamEvent::ToolCallDelta {
            index: 0,
            delta: "{\"content\":".into(),
        }),
    ];
    steps.extend((0..chunks).map(|_| {
        Step::Event(StreamEvent::ToolCallDelta {
            index: 0,
            delta: chunk.to_string(),
        })
    }));
    steps.push(Step::Hang);
    Script::Steps(steps)
}

#[tokio::test(start_paused = true)]
async fn a_repeating_tool_argument_is_cut_off_and_retried_without_running_it() {
    let log = Log::default();
    let provider = FakeProvider::new([runaway(&"}]} (sic) ".repeat(100), 60), text("fine")]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::mutating("write", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(entries(&log).is_empty());
    assert!(provider.requests()[0].cancel.is_cancelled());
    let dropped = discarded(&drain(&mut events));
    assert!(
        dropped[0]
            .1
            .error
            .as_ref()
            .unwrap()
            .starts_with(ARGUMENT_REPEAT_ERROR)
    );
}

#[tokio::test(start_paused = true)]
async fn whitespace_retries_discard_partial_calls_even_across_a_network_error() {
    let log = Log::default();
    let provider = FakeProvider::new([
        runaway(&" ".repeat(1000), 12),
        failure("503 service unavailable"),
        runaway(&"\n".repeat(1000), 12),
        text("fine"),
    ]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::mutating("write", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(entries(&log).is_empty());
    assert_eq!(briefs(&agent.messages()), ["user:q", "assistant:fine"]);
    let requests = provider.requests();
    assert!(requests[0].cancel.is_cancelled() && requests[2].cancel.is_cancelled());
    for n in 1..4 {
        assert_eq!(provider.sent(n), ["user:q"]);
        assert_eq!(requests[n].model, requests[0].model);
    }
    let events = drain(&mut events);
    let retries: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Retrying {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => Some((*attempt, *max_attempts, *delay_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(retries, [(1, 2, 500), (2, 5, 1000), (2, 2, 2000)]);
    assert_eq!(replay(vec![], &events), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn whitespace_retries_stop_at_two_or_the_lower_configured_limit() {
    for (limit, expected) in [(8, 2), (1, 1), (0, 0)] {
        let provider = FakeProvider::new((0..4).map(|_| runaway(&" ".repeat(1000), 12)));
        let mut settings = settings();
        settings.retry.max_retries = limit;
        let agent = builder(&provider).settings(settings).build();

        let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

        assert!(
            matches!(&outcome.status, RunStatus::Failed(e) if e.starts_with(ARGUMENT_RUNAWAY_ERROR))
        );
        assert_eq!(provider.requests().len(), 1 + expected);
        // 切れた呼び出しは実行せず、最後の失敗だけに結果を足して対にしておく。
        let history = briefs(&agent.messages());
        assert_eq!(history.len(), 3);
        assert!(history[2].starts_with("error:x:Not executed"));
    }
}

struct RetryEverything;

impl Hooks for RetryEverything {
    fn classify_error(&self, _message: &AssistantMessage) -> ErrorKind {
        ErrorKind::Transient
    }
}

#[tokio::test(start_paused = true)]
async fn hooks_can_replace_the_error_classification() {
    let provider = FakeProvider::new([failure("a provider specific hiccup"), text("ok")]);
    let agent = builder(&provider).hooks(Arc::new(RetryEverything)).build();

    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
}

#[tokio::test(start_paused = true)]
async fn a_failed_response_with_tool_calls_leaves_a_sendable_history() {
    let mut steps = call_steps(&[("a", "read", serde_json::json!({}))], StopReason::ToolUse);
    steps.pop();
    let mut message = reply(vec![], StopReason::Error);
    message.error = Some("401 unauthorized".into());
    steps.push(Step::Event(StreamEvent::Error { message }));
    let provider = FakeProvider::new([Script::Steps(steps), text("ok")]);
    let agent = builder(&provider).build();

    agent.prompt(user_message("q")).unwrap().wait().await;
    agent.prompt(user_message("again")).unwrap().wait().await;

    assert_eq!(provider.sent(1), ["user:q", "user:again"]);
}
