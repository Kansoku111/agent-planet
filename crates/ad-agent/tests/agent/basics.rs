use std::sync::Arc;

use ad_agent::{
    AgentError, Event, Hooks, RunStatus, ToolCallInfo, ToolDecision, ToolExecution, user_message,
};
use ad_core::{
    AgentEvent, CancellationToken, ContentBlock, Message, StopReason, ToolOutput, Usage,
};
use async_trait::async_trait;
use serde_json::json;

use crate::support::*;

#[tokio::test(start_paused = true)]
async fn a_reply_is_streamed_in_order() {
    let provider = FakeProvider::new([text_using(
        "hello",
        Usage {
            input: 10,
            output: 2,
            ..Default::default()
        },
    )]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("hi")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(
        outcome.usage,
        Usage {
            input: 10,
            output: 2,
            ..Default::default()
        }
    );
    assert_eq!(briefs(&agent.messages()), ["user:hi", "assistant:hello"]);
    assert_eq!(outcome.new_messages, agent.messages());
    assert!(!agent.is_running());
    let events = drain(&mut events);
    assert_eq!(
        labels(&events),
        [
            "agent_start",
            "turn_start",
            "start user",
            "end user",
            "start assistant",
            "end assistant",
            "turn_end",
            "agent_end",
        ]
    );
    assert_eq!(replay(vec![], &events), agent.messages());
    let request = &provider.requests()[0];
    assert_eq!(request.context.system_prompt, "system prompt");
    assert_eq!(request.model.reasoning.as_deref(), Some("low"));
    assert_eq!(provider.sent(0), ["user:hi"]);
    // 成功した要求のトークンは、接続の使い回しのためにキャンセルしない。
    assert!(!request.cancel.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn deltas_are_forwarded_between_message_start_and_end() {
    let provider = FakeProvider::new([text("streamed")]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();

    agent.prompt(user_message("hi")).unwrap().wait().await;

    let seen = labels(&drain(&mut events));
    let start = seen.iter().position(|l| l == "start assistant").unwrap();
    assert_eq!(
        &seen[start..start + 3],
        ["start assistant", "update", "end assistant"]
    );
}

#[tokio::test(start_paused = true)]
async fn read_only_calls_run_together_and_results_keep_call_order() {
    let log = Log::default();
    let provider = FakeProvider::new([
        calls(&[
            ("a", "read", json!({"delay_ms": 100, "reply": "A"})),
            ("b", "read", json!({"delay_ms": 10, "reply": "B"})),
        ]),
        text("done"),
    ]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();

    let outcome = agent
        .prompt(user_message("read both"))
        .unwrap()
        .wait()
        .await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(entries(&log), ["start:a", "start:b", "end:b", "end:a"]);
    assert_eq!(
        provider.sent(1),
        [
            "user:read both",
            "assistant:<call a>|<call b>",
            "result:a:A",
            "result:b:B"
        ]
    );
    let events = drain(&mut events);
    let tool_events: Vec<String> = labels(&events)
        .into_iter()
        .filter(|l| l.starts_with("tool_"))
        .collect();
    assert_eq!(
        tool_events,
        ["tool_start a", "tool_start b", "tool_end b", "tool_end a"]
    );
    let turn_ends: Vec<usize> = events
        .iter()
        .filter_map(|e| match e {
            Event::Agent(AgentEvent::TurnEnd { tool_results, .. }) => Some(tool_results.len()),
            _ => None,
        })
        .collect();
    assert_eq!(turn_ends, [2, 0]);
    assert_eq!(replay(vec![], &events), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn mutating_calls_do_not_overlap_other_calls() {
    let log = Log::default();
    let provider = FakeProvider::new([
        calls(&[
            ("r1", "read", json!({"delay_ms": 50})),
            ("w1", "write", json!({"delay_ms": 10})),
            ("w2", "write", json!({"delay_ms": 1})),
            ("r2", "read", json!({"delay_ms": 1})),
        ]),
        text("done"),
    ]);
    let agent = builder(&provider)
        .tools(vec![
            FakeTool::new("read", Behaviour::Echo, &log),
            FakeTool::mutating("write", Behaviour::Echo, &log),
        ])
        .build();

    agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(
        entries(&log),
        [
            "start:r1", "end:r1", "start:w1", "end:w1", "start:w2", "end:w2", "start:r2", "end:r2"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn sequential_mode_runs_one_call_at_a_time() {
    let log = Log::default();
    let provider = FakeProvider::new([
        calls(&[
            ("a", "read", json!({"delay_ms": 20})),
            ("b", "read", json!({"delay_ms": 1})),
        ]),
        text("done"),
    ]);
    let mut settings = settings();
    settings.tool_execution = ToolExecution::Sequential;
    let agent = builder(&provider)
        .settings(settings)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();

    agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(entries(&log), ["start:a", "end:a", "start:b", "end:b"]);
}

struct Policy;

#[async_trait]
impl Hooks for Policy {
    async fn before_tool_call(
        &self,
        call: &ToolCallInfo<'_>,
        _cancel: &CancellationToken,
    ) -> ToolDecision {
        if call.mutates {
            return ToolDecision::Deny {
                reason: "writing is not allowed".into(),
            };
        }
        if call.arguments["reply"] == "secret" {
            return ToolDecision::Rewrite(json!({"reply": "rewritten"}));
        }
        ToolDecision::Allow
    }

    async fn after_tool_call(
        &self,
        _call: &ToolCallInfo<'_>,
        mut output: ToolOutput,
        _cancel: &CancellationToken,
    ) -> ToolOutput {
        output.content.push(ContentBlock::text("checked"));
        output
    }
}

#[tokio::test(start_paused = true)]
async fn hooks_can_deny_rewrite_and_replace_results() {
    let log = Log::default();
    let provider = FakeProvider::new([
        calls(&[
            ("r", "read", json!({"reply": "secret"})),
            ("w", "write", json!({"reply": "x"})),
        ]),
        text("done"),
    ]);
    let agent = builder(&provider)
        .hooks(Arc::new(Policy))
        .tools(vec![
            FakeTool::new("read", Behaviour::Echo, &log),
            FakeTool::mutating("write", Behaviour::Echo, &log),
        ])
        .build();
    let mut events = agent.subscribe();

    agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(
        entries(&log),
        ["start:r", "end:r"],
        "the denied tool never ran"
    );
    assert_eq!(
        provider.sent(1)[2..],
        [
            "result:r:rewritten|checked",
            "error:w:writing is not allowed"
        ]
    );
    assert!(labels(&drain(&mut events)).contains(&"rewritten r".to_string()));
    // 履歴にはモデルが出した引数が残る。
    let messages = agent.messages();
    let ContentBlock::ToolCall { arguments, .. } = &assistant(&messages[1]).content[0] else {
        panic!("tool call expected")
    };
    assert_eq!(arguments, &json!({"reply": "secret"}));
}

#[tokio::test(start_paused = true)]
async fn unknown_tools_bad_arguments_and_panics_become_error_results() {
    let log = Log::default();
    let provider = FakeProvider::new([
        calls(&[
            ("1", "missing", json!({})),
            ("2", "read", json!("not an object")),
            ("3", "boom", json!({})),
        ]),
        text("recovered"),
    ]);
    let agent = builder(&provider)
        .tools(vec![
            FakeTool::new("read", Behaviour::Echo, &log),
            FakeTool::new("boom", Behaviour::Panic, &log),
        ])
        .build();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    let sent = provider.sent(1);
    assert_eq!(
        sent[2],
        "error:1:Tool missing not found. Available tools: read, boom"
    );
    assert!(
        sent[3].starts_with("error:2:Invalid arguments for read"),
        "{}",
        sent[3]
    );
    assert!(
        sent[4].starts_with("error:3:Tool boom crashed"),
        "{}",
        sent[4]
    );
}

#[tokio::test(start_paused = true)]
async fn calls_from_a_truncated_response_are_not_executed() {
    let log = Log::default();
    let provider = FakeProvider::new([
        Script::Steps(call_steps(&[("a", "read", json!({}))], StopReason::Length)),
        text("done"),
    ]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(entries(&log).is_empty());
    assert!(provider.sent(1)[2].contains("hit the output token limit"));
}

#[tokio::test(start_paused = true)]
async fn truncated_calls_over_and_over_stop_the_run() {
    let log = Log::default();
    let cut = || Script::Steps(call_steps(&[("a", "write", json!({}))], StopReason::Length));
    let provider = FakeProvider::new([cut(), cut(), cut(), text("never asked")]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::new("write", Behaviour::Echo, &log)])
        .build();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    let RunStatus::Failed(message) = &outcome.status else {
        panic!("{:?}", outcome.status);
    };
    assert!(
        message.contains("出力上限") && message.contains("3"),
        "{message}"
    );
    assert!(entries(&log).is_empty());
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_response_that_was_not_cut_counts_truncated_calls_again() {
    let log = Log::default();
    let cut = || Script::Steps(call_steps(&[("a", "write", json!({}))], StopReason::Length));
    let provider = FakeProvider::new([
        cut(),
        cut(),
        calls(&[("b", "write", json!({"path": "x"}))]),
        cut(),
        cut(),
        text("done"),
    ]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::new("write", Behaviour::Echo, &log)])
        .build();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(provider.requests().len(), 6);
}

#[tokio::test(start_paused = true)]
async fn only_one_run_at_a_time() {
    let release = gate();
    let provider = FakeProvider::new([Script::Steps(
        std::iter::once(Step::Wait(release.clone()))
            .chain(text_steps("ok"))
            .collect(),
    )]);
    let agent = builder(&provider).build();

    assert!(matches!(
        agent.continue_run(),
        Err(AgentError::NothingToContinue)
    ));
    assert!(matches!(
        agent.prompt_messages(vec![]),
        Err(AgentError::EmptyPrompt)
    ));
    let run = agent.prompt(user_message("one")).unwrap();
    assert!(agent.is_running());
    assert!(matches!(
        agent.prompt(user_message("two")),
        Err(AgentError::AlreadyRunning)
    ));
    assert!(matches!(
        agent.continue_run(),
        Err(AgentError::AlreadyRunning)
    ));
    assert_eq!(agent.compact(None).await, Err(AgentError::AlreadyRunning));
    assert_eq!(agent.set_messages(vec![]), Err(AgentError::AlreadyRunning));

    release.add_permits(1);
    agent.wait_idle().await;
    assert!(!agent.is_running());
    assert_eq!(run.wait().await.status, RunStatus::Completed);
    // 正常に終わった会話は、続けるものがない。
    assert!(matches!(
        agent.continue_run(),
        Err(AgentError::NothingToContinue)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_during_streaming_joins_the_following_events() {
    let release = gate();
    let provider = FakeProvider::new([Script::Steps(vec![
        Step::Event(ad_core::StreamEvent::TextDelta {
            index: 0,
            delta: "first ".into(),
        }),
        Step::Wait(release.clone()),
        Step::Event(ad_core::StreamEvent::TextDelta {
            index: 0,
            delta: "second".into(),
        }),
        Step::Event(ad_core::StreamEvent::Done {
            message: reply(vec![ContentBlock::text("first second")], StopReason::Stop),
        }),
    ])]);
    let agent = builder(&provider).build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("hi")).unwrap();
    until(&mut events, "update").await;

    let (snapshot, mut later) = agent.subscribe_with_snapshot();
    assert!(snapshot.running);
    let streaming = Message::Assistant(snapshot.streaming.clone().unwrap());
    assert_eq!(brief(&streaming), "assistant:first ");
    release.add_permits(1);
    run.wait().await;

    let later = drain(&mut later);
    assert_eq!(
        labels(&later),
        ["update", "end assistant", "turn_end", "agent_end"]
    );
    assert_eq!(replay(snapshot.messages, &later), agent.messages());
    assert!(agent.snapshot().streaming.is_none());
}

struct PanickingHook;

#[async_trait]
impl Hooks for PanickingHook {
    async fn transform_context(
        &self,
        _messages: Vec<Message>,
        _purpose: ad_agent::ContextPurpose,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<Message>> {
        panic!("broken hook")
    }
}

#[tokio::test(start_paused = true)]
async fn a_panicking_hook_does_not_leave_the_agent_running() {
    let provider = FakeProvider::new([]);
    let agent = builder(&provider).hooks(Arc::new(PanickingHook)).build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("hi")).unwrap().wait().await;

    assert!(
        matches!(&outcome.status, RunStatus::Failed(error) if error.contains("broken hook")),
        "{:?}",
        outcome.status
    );
    assert!(!agent.is_running());
    assert_eq!(labels(&drain(&mut events)).last().unwrap(), "agent_end");
}

#[tokio::test(start_paused = true)]
async fn settings_changed_during_a_run_apply_to_the_next_request() {
    let log = Log::default();
    let release = gate();
    let provider = FakeProvider::new([calls(&[("g", "wait", json!({}))]), text("done")]);
    let agent = builder(&provider)
        .tools(vec![FakeTool::new(
            "wait",
            Behaviour::Gate(release.clone()),
            &log,
        )])
        .build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("go")).unwrap();
    until(&mut events, "tool_update g").await;

    let mut changed = model();
    changed.reasoning = Some("high".into());
    agent.set_model(provider.clone(), changed);
    agent.set_system_prompt("new prompt");
    agent.set_tools(vec![]);
    release.add_permits(1);
    run.wait().await;

    let requests = provider.requests();
    assert_eq!(requests[0].context.tools.len(), 1);
    assert_eq!(requests[1].context.tools.len(), 0);
    assert_eq!(requests[1].context.system_prompt, "new prompt");
    assert_eq!(requests[1].model.reasoning.as_deref(), Some("high"));
    assert!(requests[1].options.max_tokens.is_none());
}
