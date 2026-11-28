//! steer、follow-up、中断、再開。

use std::sync::Arc;
use std::time::Duration;

use ad_agent::{
    ABORTED_TEXT, Hooks, MISSING_RESULT_TEXT, RunStatus, ToolCallInfo, ToolDecision, user_message,
};
use ad_core::{CancellationToken, ContentBlock, Message, StopReason, StreamEvent};
use async_trait::async_trait;
use serde_json::json;
use tokio::time::Instant;

use crate::support::*;

fn gated_text(gate: &Arc<tokio::sync::Semaphore>, text: &str) -> Script {
    let mut steps = text_steps(text);
    steps.insert(2, Step::Wait(gate.clone()));
    Script::Steps(steps)
}

#[tokio::test(start_paused = true)]
async fn steering_enters_after_the_current_tools_and_before_the_next_request() {
    let log = Log::default();
    let release = gate();
    let provider = FakeProvider::new([
        calls(&[
            ("g", "wait", json!({})),
            ("e", "read", json!({"reply": "E"})),
        ]),
        text("ok"),
    ]);
    let agent = builder(&provider)
        .tools(vec![
            FakeTool::new("wait", Behaviour::Gate(release.clone()), &log),
            FakeTool::new("read", Behaviour::Echo, &log),
        ])
        .build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("start")).unwrap();
    let mut seen = until(&mut events, "tool_update g").await;

    agent.steer(user_message("use tabs")).unwrap();
    agent.steer(user_message("be brief")).unwrap();
    assert_eq!(agent.snapshot().queued_steering.len(), 2);
    release.add_permits(1);
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(
        provider.sent(1),
        [
            "user:start",
            "assistant:<call g>|<call e>",
            "result:g:gate opened",
            "result:e:E",
            "user:use tabs",
            "user:be brief",
        ]
    );
    // 実行中のツールは止めない。
    assert!(entries(&log).contains(&"end:g".to_string()));
    seen.extend(drain(&mut events));
    assert_eq!(replay(vec![], &seen), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn steering_during_a_final_answer_starts_another_turn() {
    let release = gate();
    let provider = FakeProvider::new([gated_text(&release, "draft"), text("revised")]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("write")).unwrap();
    until(&mut events, "update").await;

    agent.steer(user_message("shorter")).unwrap();
    release.add_permits(1);
    run.wait().await;

    assert_eq!(
        provider.sent(1),
        ["user:write", "assistant:draft", "user:shorter"]
    );
}

#[tokio::test(start_paused = true)]
async fn follow_ups_wait_for_the_work_and_run_one_at_a_time() {
    let log = Log::default();
    let release = gate();
    let mut first = call_steps(&[("a", "read", json!({"reply": "A"}))], StopReason::ToolUse);
    first.insert(1, Step::Wait(release.clone()));
    let provider = FakeProvider::new([
        Script::Steps(first),
        text("work done"),
        text("answer one"),
        text("answer two"),
    ]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("work")).unwrap();
    until(&mut events, "start assistant").await;

    agent.follow_up(user_message("then one")).unwrap();
    agent.follow_up(user_message("then two")).unwrap();
    release.add_permits(1);
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(provider.sent(1).last().unwrap(), "result:a:A");
    assert_eq!(provider.sent(2).last().unwrap(), "user:then one");
    assert_eq!(
        provider.sent(3)[provider.sent(3).len() - 2..],
        ["assistant:answer one", "user:then two"]
    );
    let seen = labels(&drain(&mut events));
    assert_eq!(seen.iter().filter(|l| *l == "agent_end").count(), 1);
}

#[tokio::test(start_paused = true)]
async fn instructions_are_returned_when_nothing_is_running() {
    let provider = FakeProvider::new([text("ok")]);
    let agent = builder(&provider).build();

    let refused = agent.steer(user_message("lost?")).unwrap_err();
    assert_eq!(brief(&Message::User(refused.0)), "user:lost?");
    assert!(agent.follow_up(user_message("later")).is_err());
    assert!(!agent.abort());

    agent.prompt(user_message("hi")).unwrap().wait().await;
    assert!(agent.steer(user_message("after")).is_err());
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn queued_instructions_can_be_withdrawn() {
    let release = gate();
    let provider = FakeProvider::new([gated_text(&release, "only")]);
    let agent = builder(&provider).build();
    let run = agent.prompt(user_message("go")).unwrap();

    agent.steer(user_message("s")).unwrap();
    agent.follow_up(user_message("f")).unwrap();
    let (steering, follow_ups) = agent.clear_queued();
    assert_eq!((steering.len(), follow_ups.len()), (1, 1));
    release.add_permits(1);

    let outcome = run.wait().await;
    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn abort_while_streaming_keeps_what_arrived() {
    let provider = FakeProvider::new([Script::Steps(vec![
        Step::Event(StreamEvent::Start),
        Step::Event(StreamEvent::ThinkingDelta {
            index: 0,
            delta: "hmm".into(),
        }),
        Step::Event(StreamEvent::TextDelta {
            index: 1,
            delta: "half an answer".into(),
        }),
        Step::AwaitCancel,
    ])]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("question")).unwrap();
    let mut seen = until(&mut events, "update").await;
    seen.extend(until(&mut events, "update").await);
    agent.steer(user_message("never delivered")).unwrap();

    assert!(agent.abort());
    assert!(agent.steer(user_message("too late")).is_err());
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert_eq!(outcome.undelivered_steering.len(), 1);
    assert_eq!(
        outcome.usage.input, 7,
        "usage from the provider's final event"
    );
    assert_eq!(
        briefs(&agent.messages()),
        ["user:question", "assistant:half an answer"]
    );
    assert_eq!(
        assistant(&agent.messages()[1]).stop_reason,
        StopReason::Aborted
    );
    assert!(provider.requests()[0].cancel.is_cancelled());
    seen.extend(drain(&mut events));
    assert_eq!(
        labels(&seen)
            .iter()
            .rev()
            .take(4)
            .rev()
            .cloned()
            .collect::<Vec<_>>(),
        ["end assistant", "turn_end", "undelivered", "agent_end"]
    );
    assert_eq!(replay(vec![], &seen), agent.messages());

    // 次の要求には、途中までの本文を通常の応答として送る。
    provider.push(text("full answer"));
    agent.prompt(user_message("again")).unwrap().wait().await;
    assert_eq!(
        provider.sent(1),
        ["user:question", "assistant:half an answer", "user:again"]
    );
    assert_eq!(
        assistant(&provider.requests()[1].context.messages[1]).stop_reason,
        StopReason::Stop
    );
}

#[tokio::test(start_paused = true)]
async fn abort_before_the_response_starts() {
    let provider = FakeProvider::new([Script::NeverStarts]);
    let agent = builder(&provider).build();
    let run = agent.prompt(user_message("question")).unwrap();
    while provider.requests().is_empty() {
        tokio::task::yield_now().await;
    }

    agent.abort();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert_eq!(briefs(&agent.messages()), ["user:question", "assistant:"]);
    provider.push(text("ok"));
    agent.prompt(user_message("again")).unwrap().wait().await;
    assert_eq!(provider.sent(1), ["user:question", "user:again"]);
}

#[tokio::test(start_paused = true)]
async fn abort_right_after_the_prompt_still_records_it() {
    let provider = FakeProvider::new([]);
    let agent = builder(&provider).build();

    let run = agent.prompt(user_message("question")).unwrap();
    agent.abort();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert_eq!(briefs(&agent.messages()), ["user:question"]);
    assert!(provider.requests().is_empty());
}

#[tokio::test(start_paused = true)]
async fn abort_does_not_wait_for_a_provider_that_ignores_it() {
    let provider = FakeProvider::new([Script::Steps(vec![
        Step::Event(StreamEvent::TextDelta {
            index: 0,
            delta: "partial".into(),
        }),
        Step::Hang,
    ])]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("q")).unwrap();
    until(&mut events, "update").await;

    let started = Instant::now();
    agent.abort();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert!(
        started.elapsed() <= Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(briefs(&agent.messages()), ["user:q", "assistant:partial"]);
}

#[tokio::test(start_paused = true)]
async fn abort_stops_running_tools_and_records_every_result() {
    let log = Log::default();
    let provider = FakeProvider::new([calls(&[
        ("g", "wait", json!({})),
        ("s", "stubborn", json!({})),
        ("w", "write", json!({})),
    ])]);
    let agent = builder(&provider)
        .tools(vec![
            FakeTool::new("wait", Behaviour::Gate(gate()), &log),
            FakeTool::new("stubborn", Behaviour::Stubborn, &log),
            FakeTool::mutating("write", Behaviour::Echo, &log),
        ])
        .build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("go")).unwrap();
    let mut seen = until(&mut events, "tool_update s").await;
    agent.follow_up(user_message("next")).unwrap();

    let started = Instant::now();
    agent.abort();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert!(
        started.elapsed() <= Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(outcome.undelivered_follow_ups.len(), 1);
    assert_eq!(
        briefs(&agent.messages())[2..],
        [
            "error:g:tool stopped itself".to_string(),
            format!("error:s:half done|{ABORTED_TEXT}"),
            format!("error:w:{ABORTED_TEXT}"),
        ]
    );
    assert!(
        !entries(&log).contains(&"start:w".to_string()),
        "the write never started"
    );
    assert_eq!(provider.requests().len(), 1);
    assert!(agent.snapshot().pending_tool_calls.is_empty());
    seen.extend(drain(&mut events));
    let seen_labels = labels(&seen);
    for id in ["g", "s", "w"] {
        assert!(
            seen_labels.contains(&format!("tool_end {id}")),
            "{seen_labels:?}"
        );
    }
    assert_eq!(replay(vec![], &seen), agent.messages());
}

struct NeverAnswers;

#[async_trait]
impl Hooks for NeverAnswers {
    async fn before_tool_call(
        &self,
        _call: &ToolCallInfo<'_>,
        _cancel: &CancellationToken,
    ) -> ToolDecision {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn abort_cancels_a_pending_permission_question() {
    let log = Log::default();
    let provider = FakeProvider::new([calls(&[("a", "read", json!({}))])]);
    let agent = builder(&provider)
        .hooks(Arc::new(NeverAnswers))
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("go")).unwrap();
    until(&mut events, "tool_start a").await;
    tokio::task::yield_now().await;

    agent.abort();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert!(entries(&log).is_empty());
    assert_eq!(
        briefs(&agent.messages())[2],
        format!("error:a:{ABORTED_TEXT}")
    );
}

#[tokio::test(start_paused = true)]
async fn a_saved_conversation_resumes_with_the_same_history() {
    let log = Log::default();
    let tools = || vec![FakeTool::new("read", Behaviour::Echo, &log)];
    let provider = FakeProvider::new([
        calls(&[("a", "read", json!({"reply": "A"}))]),
        text("first"),
    ]);
    let first = builder(&provider).tools(tools()).build();
    first.prompt(user_message("one")).unwrap().wait().await;
    let saved = serde_json::to_string(&first.messages()).unwrap();

    let restored: Vec<Message> = serde_json::from_str(&saved).unwrap();
    let provider = FakeProvider::new([text("second")]);
    let resumed = builder(&provider).tools(tools()).messages(restored).build();
    resumed.prompt(user_message("two")).unwrap().wait().await;

    assert_eq!(
        provider.sent(0),
        [
            "user:one",
            "assistant:<call a>",
            "result:a:A",
            "assistant:first",
            "user:two"
        ]
    );
    assert_eq!(resumed.messages().len(), first.messages().len() + 2);
}

#[tokio::test(start_paused = true)]
async fn a_history_cut_off_during_tools_can_be_continued() {
    let interrupted = vec![
        Message::User(user_message("one")),
        Message::Assistant(reply(
            vec![ContentBlock::ToolCall {
                id: "a".into(),
                name: "read".into(),
                arguments: json!({}),
            }],
            StopReason::ToolUse,
        )),
    ];
    let provider = FakeProvider::new([text("carrying on")]);
    let agent = builder(&provider).messages(interrupted).build();

    let outcome = agent.continue_run().unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(
        provider.sent(0)[2],
        format!("error:a:{MISSING_RESULT_TEXT}")
    );
    assert_eq!(outcome.new_messages.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn continue_run_retries_after_a_failed_or_aborted_response() {
    let provider = FakeProvider::new([failure("401 unauthorized")]);
    let agent = builder(&provider).build();
    let outcome = agent.prompt(user_message("q")).unwrap().wait().await;
    assert_eq!(outcome.status, RunStatus::Failed("401 unauthorized".into()));

    provider.push(text("works now"));
    let outcome = agent.continue_run().unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(provider.sent(1), ["user:q"]);
}
