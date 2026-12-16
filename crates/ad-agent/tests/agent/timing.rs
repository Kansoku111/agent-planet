//! ターンの時間内訳（応答待ち・生成・ツール・再試行）を実時間で確かめる。
//! 仮想時間では単調時計が進まないので、このファイルのテストは実際に待つ。

use std::sync::Arc;
use std::time::Duration;

use ad_agent::{Event, Hooks, RetryPolicy, RunStatus, ToolCallInfo, ToolDecision, user_message};
use ad_core::{AgentEvent, CancellationToken, StreamEvent, TurnTiming};
use async_trait::async_trait;
use serde_json::json;

use crate::support::*;

fn timings(events: &[Event]) -> Vec<TurnTiming> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Agent(AgentEvent::TurnEnd { timing, .. }) => timing.clone(),
            _ => None,
        })
        .collect()
}

fn text_steps_with_waits(ttft_ms: u64, generation_ms: u64) -> Vec<Step> {
    vec![
        Step::Event(StreamEvent::Start),
        Step::Sleep(ttft_ms),
        Step::Event(StreamEvent::TextDelta {
            index: 0,
            delta: "hello".into(),
        }),
        Step::Sleep(generation_ms),
        Step::Event(StreamEvent::Done {
            message: reply(
                vec![ad_core::ContentBlock::text("hello")],
                ad_core::StopReason::Stop,
            ),
        }),
    ]
}

#[tokio::test]
async fn ttft_and_generation_are_measured_separately() {
    let provider = FakeProvider::new([Script::Steps(text_steps_with_waits(90, 150))]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let outcome = agent.prompt(user_message("hi")).unwrap().wait().await;
    assert_eq!(outcome.status, RunStatus::Completed);

    let timing = timings(&drain(&mut events)).pop().expect("turn timing");
    assert!((60..300).contains(&timing.ttft_ms), "{timing:?}");
    assert!((100..450).contains(&timing.generation_ms), "{timing:?}");
    assert_eq!(timing.tools_ms, 0, "{timing:?}");
    assert_eq!(timing.retry_ms, 0, "{timing:?}");
    assert_eq!((timing.requests, timing.retries), (1, 0));
}

#[tokio::test]
async fn tool_time_is_measured_and_parallel_span_is_a_union() {
    let log = Log::default();
    let provider = FakeProvider::new([
        calls(&[
            ("a", "read", json!({"delay_ms": 170})),
            ("b", "read", json!({"delay_ms": 170})),
        ]),
        Script::Steps(text_steps_with_waits(0, 0)),
    ]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();
    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;
    assert_eq!(outcome.status, RunStatus::Completed);

    let all = timings(&drain(&mut events));
    assert_eq!(all.len(), 2, "{all:?}");
    // 2 つが並列に走った時間は、直列の 340ms ではなく約 170ms。
    assert!(
        (120..300).contains(&all[0].tools_ms),
        "parallel union: {:?}",
        all[0]
    );
    assert_eq!(all[1].tools_ms, 0, "{:?}", all[1]);
    assert_eq!((all[0].requests, all[0].retries), (1, 0));
    assert_eq!((all[1].requests, all[1].retries), (1, 0));
}

struct SlowApproval;

#[async_trait]
impl Hooks for SlowApproval {
    async fn before_tool_call(
        &self,
        _call: &ToolCallInfo<'_>,
        _cancel: &CancellationToken,
    ) -> ToolDecision {
        tokio::time::sleep(Duration::from_millis(160)).await;
        ToolDecision::Allow
    }
}

#[tokio::test]
async fn approval_wait_is_not_counted_as_tool_time() {
    let log = Log::default();
    let provider = FakeProvider::new([
        calls(&[("a", "read", json!({"delay_ms": 30}))]),
        Script::Steps(text_steps_with_waits(0, 0)),
    ]);
    let agent = builder(&provider)
        .hooks(Arc::new(SlowApproval))
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();
    let started = std::time::Instant::now();
    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;
    let total = started.elapsed();
    assert_eq!(outcome.status, RunStatus::Completed);

    let all = timings(&drain(&mut events));
    assert!(total.as_millis() >= 160, "{total:?}");
    // 承認待ちの約 160ms はツール時間に入らず、実行の約 30ms だけが入る。
    assert!(all[0].tools_ms < 110, "{:?}", all[0]);
    assert!(all[0].tools_ms >= 15, "{:?}", all[0]);
}

#[tokio::test]
async fn outer_retry_counts_the_discarded_request_and_backoff() {
    let mut failed = reply(vec![], ad_core::StopReason::Error);
    failed.error = Some("connection reset".into());
    let provider = FakeProvider::new([
        Script::Steps(vec![
            Step::Event(StreamEvent::Start),
            Step::Sleep(60),
            Step::Event(StreamEvent::Error { message: failed }),
        ]),
        Script::Steps(text_steps_with_waits(0, 0)),
    ]);
    let mut settings = settings();
    settings.retry = RetryPolicy {
        max_retries: 2,
        initial_delay: Duration::from_millis(80),
        max_delay: Duration::from_millis(200),
        jitter: 0.0,
    };
    let agent = builder(&provider).settings(settings).build();
    let mut events = agent.subscribe();
    let outcome = agent.prompt(user_message("hi")).unwrap().wait().await;
    assert_eq!(outcome.status, RunStatus::Completed);

    let timing = timings(&drain(&mut events)).pop().expect("turn timing");
    // 捨てた要求の約 60ms と、送り直す前の待ち 80ms。
    assert!((110..350).contains(&timing.retry_ms), "{timing:?}");
    assert!(timing.ttft_ms < 80, "{timing:?}");
    assert_eq!((timing.requests, timing.retries), (2, 1), "{timing:?}");
}

#[tokio::test]
async fn provider_internal_retry_is_kept_out_of_ttft() {
    let provider = FakeProvider::new([Script::Steps(vec![
        Step::Event(StreamEvent::Start),
        Step::Event(StreamEvent::Retry { delay_ms: 120 }),
        Step::Sleep(120),
        Step::Event(StreamEvent::TextDelta {
            index: 0,
            delta: "hello".into(),
        }),
        Step::Sleep(40),
        Step::Event(StreamEvent::Done {
            message: reply(
                vec![ad_core::ContentBlock::text("hello")],
                ad_core::StopReason::Stop,
            ),
        }),
    ])]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let outcome = agent.prompt(user_message("hi")).unwrap().wait().await;
    assert_eq!(outcome.status, RunStatus::Completed);

    let seen = drain(&mut events);
    let timing = timings(&seen).pop().expect("turn timing");
    assert!((95..300).contains(&timing.retry_ms), "{timing:?}");
    assert!(
        timing.ttft_ms < 80,
        "TTFT must not include the retry: {timing:?}"
    );
    assert!(timing.generation_ms >= 20, "{timing:?}");
    assert_eq!((timing.requests, timing.retries), (2, 1), "{timing:?}");
    // 内部の再試行は利用者に見せる更新イベントにしない。
    assert!(
        !seen.iter().any(|event| matches!(
            event,
            Event::Agent(AgentEvent::MessageUpdate {
                event: StreamEvent::Retry { .. }
            })
        )),
        "retry marker leaked to subscribers"
    );
}
