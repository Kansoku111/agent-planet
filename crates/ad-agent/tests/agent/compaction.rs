use std::sync::{Arc, Mutex};

use ad_agent::{
    AgentError, AgentSettings, CompactionPolicy, CompactionReason, ContextPurpose, Event, Hooks,
    PRUNE_MARKER, RunStatus, is_summary_message, user_message,
};
use ad_core::{
    CancellationToken, ContentBlock, Message, ModelRef, StopReason, ToolResultMessage, Usage,
    now_ms,
};
use async_trait::async_trait;
use serde_json::json;

use crate::support::*;

const SUMMARY: &str = "## Primary Request and Intent\n- keep going";

/// しきい値 1700、直近 200 トークンを残す。
fn small_model() -> ModelRef {
    ModelRef {
        context_window: 2000,
        max_output: 100,
        ..model()
    }
}

fn small_settings() -> AgentSettings {
    AgentSettings {
        compaction: CompactionPolicy {
            headroom_tokens: 100,
            retain_tokens: Some(200),
            summary_max_tokens: Some(50),
            ..Default::default()
        },
        ..settings()
    }
}

/// およそ `tokens` トークンの会話を 2 往復分作る。
fn long_history(tokens: usize) -> Vec<Message> {
    let filler = "word ".repeat(tokens * 4 / 5 / 4);
    (1..=2)
        .flat_map(|n| {
            [
                Message::User(user_message(format!("question {n} {filler}"))),
                Message::Assistant(reply(
                    vec![ContentBlock::text(format!("answer {n} {filler}"))],
                    StopReason::Stop,
                )),
            ]
        })
        .collect()
}

/// 1 回のツール呼び出しと、`chars` 文字の結果。
fn history_with_result(chars: usize) -> Vec<Message> {
    vec![
        Message::User(user_message("look")),
        Message::Assistant(reply(
            vec![ContentBlock::ToolCall {
                id: "r1".into(),
                name: "read".into(),
                arguments: json!({}),
            }],
            StopReason::ToolUse,
        )),
        Message::ToolResult(ToolResultMessage {
            archive: None,
            tool_call_id: "r1".into(),
            tool_name: "read".into(),
            content: vec![ContentBlock::text("x".repeat(chars))],
            is_error: false,
            timestamp: now_ms(),
        }),
        Message::Assistant(reply(vec![ContentBlock::text("seen")], StopReason::Stop)),
    ]
}

fn has_marker(request: &Request) -> bool {
    request.context.messages.iter().any(|message| {
        matches!(message, Message::ToolResult(result)
            if matches!(result.content.first(), Some(ContentBlock::Text { text }) if text.contains(PRUNE_MARKER)))
    })
}

fn instruction_of(request: &Request) -> String {
    brief(request.context.messages.last().unwrap())
}

fn is_summary_request(request: &Request) -> bool {
    instruction_of(request).contains("compaction engine")
}

fn record(events: &[Event]) -> ad_agent::CompactionRecord {
    events
        .iter()
        .find_map(|event| match event {
            Event::Compacted(record) => Some(record.clone()),
            _ => None,
        })
        .expect("a compaction record")
}

#[tokio::test(start_paused = true)]
async fn old_history_is_summarized_before_the_request_that_would_be_too_large() {
    let history = long_history(2000);
    let provider = FakeProvider::new([
        text_using(
            SUMMARY,
            Usage {
                input: 1900,
                output: 20,
                ..Default::default()
            },
        ),
        text_using(
            "ok",
            Usage {
                input: 300,
                output: 2,
                ..Default::default()
            },
        ),
        text("again"),
    ]);
    let log = Log::default();
    let agent = builder(&provider)
        .settings(small_settings())
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .messages(history.clone())
        .build();
    agent.set_model(provider.clone(), small_model());
    let mut events = agent.subscribe();

    let outcome = agent
        .prompt(user_message("next step"))
        .unwrap()
        .wait()
        .await;

    assert_eq!(outcome.status, RunStatus::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    // 要約の要求は、同じシステムプロンプトとツールで会話の先頭を送り直す。
    let summary_request = &requests[0];
    assert!(is_summary_request(summary_request));
    assert_eq!(summary_request.context.system_prompt, "system prompt");
    assert_eq!(summary_request.context.tools.len(), 1);
    assert_eq!(summary_request.context.messages[0], history[0]);
    assert_eq!(summary_request.options.max_tokens, Some(50));
    assert_eq!(summary_request.model.reasoning, None);
    assert_eq!(requests[1].model.reasoning.as_deref(), Some("low"));

    let events = drain(&mut events);
    let record = record(&events);
    assert_eq!(record.reason, CompactionReason::Threshold);
    assert!(record.tokens_before > record.tokens_after, "{record:?}");
    assert_eq!(record.usage.input, 1900);
    assert_eq!(outcome.usage.input, 2200, "the summary call is counted");
    let messages = agent.messages();
    assert!(is_summary_message(&messages[0]));
    assert!(brief(&messages[0]).contains("- keep going"));
    assert_eq!(
        briefs(&messages)[messages.len() - 2..],
        ["user:next step", "assistant:ok"]
    );
    assert_eq!(messages.len(), history.len() + 3 - record.replaced);
    assert_eq!(requests[1].context.messages[0], messages[0]);
    assert_eq!(replay(history, &events), messages);

    // 残した応答が要約前の使用量を持っていても、すぐには要約し直さない。
    agent.prompt(user_message("more")).unwrap().wait().await;
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn pruning_long_tool_results_can_make_a_summary_unnecessary() {
    let mut history = history_with_result(9000);
    // 削る前の大きさを報告した使用量。減った分を引けば、しきい値を下回る。
    let Message::Assistant(last) = history.last_mut().unwrap() else {
        unreachable!()
    };
    last.usage = Usage {
        input: 2400,
        output: 5,
        ..Default::default()
    };
    let provider = FakeProvider::new([text("ok")]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(history.clone())
        .build();
    agent.set_model(provider.clone(), small_model());
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(provider.requests().len(), 1);
    assert!(has_marker(&provider.requests()[0]));
    let events = drain(&mut events);
    assert!(labels(&events).contains(&"pruned Threshold 1".to_string()));
    assert_eq!(replay(history, &events), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn an_overflow_prunes_before_it_summarizes() {
    let history = history_with_result(20_000);
    let provider = FakeProvider::new([
        failure("prompt is too long"),
        text(SUMMARY),
        text("recovered"),
    ]);
    let agent = builder(&provider).messages(history.clone()).build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    let events = drain(&mut events);
    let seen = labels(&events);
    let retry = seen
        .iter()
        .position(|l| l == "retry ContextOverflow 1")
        .unwrap();
    assert_eq!(
        seen[retry + 1..retry + 3],
        ["pruned Overflow 1", "compaction_start Overflow"]
    );
    assert!(
        has_marker(&provider.requests()[1]),
        "the summary sees the pruned result"
    );
    assert_eq!(replay(history, &events), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn pruning_alone_is_enough_to_retry_an_overflow() {
    let provider = FakeProvider::new([
        failure("prompt is too long"),
        failure("401 unauthorized"),
        text("recovered"),
    ]);
    let agent = builder(&provider)
        .messages(history_with_result(20_000))
        .build();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(provider.requests().len(), 3);
    assert!(has_marker(&provider.requests()[2]));
}

#[tokio::test(start_paused = true)]
async fn an_empty_reply_cut_for_lack_of_context_counts_as_an_overflow() {
    let mut cut = reply(vec![], StopReason::Length);
    cut.error = Some("context_length_exceeded: model_context_window_exceeded".into());
    let provider = FakeProvider::new([done(cut), text(SUMMARY), text("recovered")]);
    let agent = builder(&provider).messages(long_history(1000)).build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(labels(&drain(&mut events)).contains(&"retry ContextOverflow 1".to_string()));
    assert_eq!(
        briefs(&agent.messages()).last().unwrap(),
        "assistant:recovered"
    );
}

#[tokio::test(start_paused = true)]
async fn manual_compaction_prunes_first() {
    let mut history = history_with_result(20_000);
    history.extend(long_history(100));
    let provider = FakeProvider::new([text(SUMMARY)]);
    let agent = builder(&provider).messages(history.clone()).build();
    let mut events = agent.subscribe();

    agent.compact(None).await.unwrap().unwrap();

    let events = drain(&mut events);
    assert_eq!(
        labels(&events)[..2],
        ["pruned Manual 1", "compaction_start Manual"]
    );
    assert!(has_marker(&provider.requests()[0]));
    assert_eq!(replay(history, &events), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn reported_usage_triggers_compaction_even_when_the_estimate_is_small() {
    let mut history = long_history(600);
    let Message::Assistant(last) = history.last_mut().unwrap() else {
        unreachable!()
    };
    last.usage = Usage {
        input: 100,
        cache_read: 1600,
        output: 10,
        ..Default::default()
    };
    let provider = FakeProvider::new([text(SUMMARY), text("ok")]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(history)
        .build();
    agent.set_model(provider.clone(), small_model());

    agent.prompt(user_message("next")).unwrap().wait().await;

    assert!(is_summary_request(&provider.requests()[0]));
}

#[tokio::test(start_paused = true)]
async fn nothing_happens_below_the_threshold() {
    let provider = FakeProvider::new([text("ok")]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(long_history(900))
        .build();
    agent.set_model(provider.clone(), small_model());

    agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_overflow_error_is_answered_by_summarizing_and_retrying() {
    let history = long_history(1000);
    let provider = FakeProvider::new([
        failure("prompt is too long: 3000 tokens > 2000 maximum"),
        text(SUMMARY),
        text("recovered"),
    ]);
    let agent = builder(&provider).messages(history.clone()).build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    let events = drain(&mut events);
    let seen = labels(&events);
    let retry = seen
        .iter()
        .position(|l| l == "retry ContextOverflow 1")
        .unwrap();
    assert_eq!(seen[retry + 1], "compaction_start Overflow");
    assert_eq!(record(&events).reason, CompactionReason::Overflow);
    assert_eq!(provider.requests().len(), 3);
    // 直近の 1 件だけを残して縮める。失敗した応答は履歴に入れない。
    let messages = agent.messages();
    assert_eq!(briefs(&messages)[1..], ["user:next", "assistant:recovered"]);
    assert_eq!(replay(history, &events), messages);
}

#[tokio::test(start_paused = true)]
async fn a_second_overflow_ends_the_run() {
    let overflow = "Your input exceeds the context window of this model";
    let provider = FakeProvider::new([failure(overflow), text(SUMMARY), failure(overflow)]);
    let agent = builder(&provider).messages(long_history(1000)).build();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Failed(overflow.into()));
    assert_eq!(provider.requests().len(), 3);
    assert_eq!(
        assistant(agent.messages().last().unwrap()).stop_reason,
        StopReason::Error
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_overflow_summary_reports_the_original_error() {
    let overflow = "context_length_exceeded";
    let provider = FakeProvider::new([failure(overflow), failure("401 unauthorized")]);
    let agent = builder(&provider).messages(long_history(1000)).build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Failed(overflow.into()));
    let events = drain(&mut events);
    assert!(labels(&events).contains(&"compaction_failed".to_string()));
    assert_eq!(
        replay(long_history(1000), &events).len(),
        agent.messages().len()
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_summary_is_not_retried_on_every_turn() {
    let log = Log::default();
    let provider = FakeProvider::new([
        failure("400 bad summary request"),
        calls(&[("a", "read", json!({}))]),
        text("done"),
    ]);
    let agent = builder(&provider)
        .settings(small_settings())
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .messages(long_history(2000))
        .build();
    agent.set_model(provider.clone(), small_model());
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(!is_summary_request(&requests[1]) && !is_summary_request(&requests[2]));
    let failures = labels(&drain(&mut events))
        .iter()
        .filter(|l| *l == "compaction_failed")
        .count();
    assert_eq!(failures, 1);
}

#[tokio::test(start_paused = true)]
async fn a_summary_that_does_not_shrink_the_history_is_rejected() {
    let history = long_history(2000);
    let huge = "word ".repeat(4000);
    let provider = FakeProvider::new([text(&huge), text("ok")]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(history.clone())
        .build();
    agent.set_model(provider.clone(), small_model());

    agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(agent.messages().len(), history.len() + 2);
    assert!(!is_summary_message(&agent.messages()[0]));
}

#[tokio::test(start_paused = true)]
async fn manual_compaction_condenses_even_below_the_threshold() {
    let history = long_history(1000);
    let release = gate();
    let mut steps = text_steps(SUMMARY);
    steps.insert(0, Step::Wait(release.clone()));
    let provider = FakeProvider::new([Script::Steps(steps)]);
    let agent = builder(&provider).messages(history.clone()).build();
    let mut events = agent.subscribe();

    let task = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.compact(Some("keep the file names".into())).await })
    };
    until(&mut events, "compaction_start Manual").await;
    assert!(agent.is_running());
    assert!(matches!(
        agent.prompt(user_message("x")),
        Err(AgentError::AlreadyRunning)
    ));
    assert!(agent.steer(user_message("x")).is_err());
    release.add_permits(1);
    let record = task.await.unwrap().unwrap().unwrap();

    assert!(!agent.is_running());
    assert!(instruction_of(&provider.requests()[0]).contains("keep the file names"));
    assert_eq!(record.replaced, history.len() - 1);
    assert_eq!(agent.messages().len(), 2);
    assert_eq!(agent.messages()[1], history[3]);
}

#[tokio::test(start_paused = true)]
async fn manual_compaction_can_be_aborted_and_may_find_nothing() {
    let provider = FakeProvider::new([Script::Steps(vec![Step::AwaitCancel])]);
    let agent = builder(&provider).messages(long_history(1000)).build();
    let mut events = agent.subscribe();
    let task = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.compact(None).await })
    };
    until(&mut events, "compaction_start Manual").await;
    agent.abort();
    assert_eq!(task.await.unwrap(), Err(AgentError::Aborted));
    assert!(!agent.is_running());
    assert_eq!(agent.messages().len(), 4);

    agent
        .set_messages(vec![Message::User(user_message("only one"))])
        .unwrap();
    assert_eq!(agent.compact(None).await, Ok(None));
}

#[tokio::test(start_paused = true)]
async fn transient_summary_errors_are_retried() {
    let provider = FakeProvider::new([
        failure("503 service unavailable"),
        text(SUMMARY),
        text("ok"),
    ]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(long_history(2000))
        .build();
    agent.set_model(provider.clone(), small_model());

    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(is_summary_message(&agent.messages()[0]));
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn whitespace_retries_are_also_bounded_during_compaction() {
    let error = ad_agent::ARGUMENT_RUNAWAY_ERROR;
    let provider = FakeProvider::new((0..4).map(|_| failure(error)));
    let history = long_history(1000);
    let agent = builder(&provider).messages(history.clone()).build();

    assert_eq!(
        agent.compact(None).await,
        Err(AgentError::Compaction(error.into()))
    );
    assert_eq!(provider.requests().len(), 3);
    assert_eq!(agent.messages(), history);
}

#[tokio::test(start_paused = true)]
async fn a_summary_interrupted_by_abort_leaves_the_history_unchanged() {
    let history = long_history(2000);
    let provider = FakeProvider::new([Script::Steps(vec![Step::AwaitCancel])]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(history.clone())
        .build();
    agent.set_model(provider.clone(), small_model());
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("next")).unwrap();
    until(&mut events, "compaction_start Threshold").await;

    agent.abort();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Aborted);
    assert_eq!(agent.messages().len(), history.len() + 1);
    assert_eq!(agent.messages()[..history.len()], history[..]);
}

#[derive(Default)]
struct Redactor {
    purposes: Mutex<Vec<ContextPurpose>>,
}

#[async_trait]
impl Hooks for Redactor {
    async fn transform_context(
        &self,
        mut messages: Vec<Message>,
        purpose: ContextPurpose,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<Message>> {
        self.purposes.lock().unwrap().push(purpose);
        for message in &mut messages {
            if let Message::User(user) = message {
                for block in &mut user.content {
                    if let ContentBlock::Text { text } = block {
                        *text = text.replace("secret", "[redacted]");
                    }
                }
            }
        }
        if purpose == ContextPurpose::Turn {
            messages.push(Message::User(ad_core::UserMessage {
                content: vec![ContentBlock::text("reminder")],
                timestamp: now_ms(),
            }));
        }
        Ok(messages)
    }
}

#[tokio::test(start_paused = true)]
async fn the_context_transform_changes_requests_but_not_the_history() {
    let mut history = long_history(2000);
    history[0] = Message::User(user_message(format!("secret {}", "word ".repeat(500))));
    let provider = FakeProvider::new([text(SUMMARY), text("ok")]);
    let hooks = Arc::new(Redactor::default());
    let agent = builder(&provider)
        .settings(small_settings())
        .hooks(hooks.clone())
        .messages(history)
        .build();
    agent.set_model(provider.clone(), small_model());

    agent
        .prompt(user_message("a secret question"))
        .unwrap()
        .wait()
        .await;

    assert!(provider.sent(0)[0].starts_with("user:[redacted]"));
    let turn = provider.sent(1);
    assert_eq!(
        turn[turn.len() - 2..],
        ["user:a [redacted] question", "user:reminder"]
    );
    assert_eq!(
        *hooks.purposes.lock().unwrap(),
        [ContextPurpose::Compaction, ContextPurpose::Turn]
    );
    assert!(briefs(&agent.messages()).contains(&"user:a secret question".to_string()));
    assert!(!briefs(&agent.messages()).contains(&"user:reminder".to_string()));
}

struct Failing;

#[async_trait]
impl Hooks for Failing {
    async fn transform_context(
        &self,
        _messages: Vec<Message>,
        _purpose: ContextPurpose,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<Message>> {
        anyhow::bail!("cannot read the project notes")
    }
}

#[tokio::test(start_paused = true)]
async fn a_failing_context_transform_sends_nothing() {
    let provider = FakeProvider::new([]);
    let agent = builder(&provider).hooks(Arc::new(Failing)).build();

    let outcome = agent.prompt(user_message("hi")).unwrap().wait().await;

    assert!(
        matches!(&outcome.status, RunStatus::Failed(e) if e.contains("project notes")),
        "{:?}",
        outcome.status
    );
    assert!(provider.requests().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_checkpoint_cut_at_the_cap_is_asked_for_again_shorter() {
    let history = long_history(1000);
    let provider = FakeProvider::new([
        done(reply(
            vec![ContentBlock::text("## Primary")],
            StopReason::Length,
        )),
        text(SUMMARY),
    ]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(history.clone())
        .build();
    let mut events = agent.subscribe();

    agent.compact(None).await.unwrap().unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(instruction_of(&requests[0]).contains("fit in about 16 tokens"));
    assert!(instruction_of(&requests[1]).contains("fit in about 8 tokens"));
    assert_eq!(replay(history, &drain(&mut events)), agent.messages());
}

#[tokio::test]
async fn a_checkpoint_cut_twice_is_kept_as_far_as_it_goes() {
    let history = long_history(1000);
    let cut = || {
        done(reply(
            vec![ContentBlock::text("## Primary request\nkeep going")],
            StopReason::Length,
        ))
    };
    let provider = FakeProvider::new([cut(), cut()]);
    let agent = builder(&provider)
        .settings(small_settings())
        .messages(history)
        .build();

    agent.compact(None).await.unwrap().unwrap();

    assert_eq!(provider.requests().len(), 2);
    let checkpoint = format!("{:?}", agent.messages()[0]);
    assert!(checkpoint.contains("keep going"), "{checkpoint}");
    assert!(checkpoint.contains("cut off here"), "{checkpoint}");
}

struct Archive;
#[async_trait]
impl ad_agent::ToolHistory for Archive {
    async fn record(
        &self,
        _: &mut ToolResultMessage,
        _: &serde_json::Value,
        _: Option<serde_json::Value>,
    ) {
    }
    async fn markers(&self, ids: Vec<String>) -> std::collections::HashMap<String, String> {
        ids.into_iter()
            .filter(|id| id != "missing")
            .map(|id| (id.clone(), format!("[recall {id}]")))
            .collect()
    }
}
impl Hooks for Archive {
    fn tool_history(&self) -> Option<&dyn ad_agent::ToolHistory> {
        Some(self)
    }
}

/// Reused tool call IDs, a mix of images and text, a short error and a missing file.
fn archived_history() -> Vec<Message> {
    let mut history = vec![Message::User(user_message("keep this instruction"))];
    for i in 0..22 {
        let mut batch = history_with_result(5_200);
        let Message::ToolResult(result) = &mut batch[2] else {
            unreachable!()
        };
        result.archive = Some(ad_core::ToolArchive {
            id: if i == 0 {
                "missing".into()
            } else {
                format!("r{i}")
            },
            evicted_at: None,
            evicted_tokens: None,
        });
        if [1, 5, 6].contains(&i) {
            result.content = vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: "AA==".into(),
            }];
        }
        if i == 1 {
            result.content.push(ContentBlock::text(
                "<system-reminder>project rules</system-reminder>",
            ));
        }
        result.is_error = i == 2;
        history.extend(batch.drain(1..3));
    }
    let mut last = reply(vec![ContentBlock::text("seen")], StopReason::Stop);
    last.usage.input = 17_000;
    history.push(Message::Assistant(last));
    history
}

#[tokio::test(start_paused = true)]
async fn a_cacheable_prefix_stays_intact_until_the_summary_threshold() {
    let mut history = archived_history();
    let Message::Assistant(last) = history.last_mut().unwrap() else {
        unreachable!()
    };
    last.usage.input = 16_500; // Above 80%, below the 85% trigger.
    let provider = FakeProvider::new([text("ok")]);
    let agent = builder(&provider)
        .hooks(Arc::new(Archive))
        .settings(small_settings())
        .messages(history.clone())
        .build();
    agent.set_model(
        provider.clone(),
        ModelRef {
            context_window: 20_000,
            max_output: 100,
            ..model()
        },
    );
    let mut events = agent.subscribe();
    agent.prompt(user_message("next")).unwrap().wait().await;
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(agent.messages()[..history.len()], history);
    assert!(
        !drain(&mut events)
            .iter()
            .any(|e| matches!(e, Event::ToolResultsPruned { .. } | Event::Compacted(_)))
    );
}

#[tokio::test(start_paused = true)]
async fn default_272k_trigger_preserves_the_batch_target() {
    for tokens in [231_199, 231_200] {
        let mut history = archived_history();
        // Seven eligible text results of about 22k each. Stopping after six would
        // satisfy a target of 85% / 2, but not the intended 86,848.
        for i in [3, 4, 7, 8, 9, 10, 11] {
            let Message::ToolResult(tool) = &mut history[2 + 2 * i] else {
                unreachable!()
            };
            tool.content = vec![ContentBlock::text("x".repeat(88_000))];
        }
        let next = user_message("next");
        let Message::Assistant(last) = history.last_mut().unwrap() else {
            unreachable!()
        };
        last.usage.input = tokens - ad_agent::estimate_message_tokens(&Message::User(next.clone()));
        let provider = FakeProvider::new([text("ok")]);
        let agent = builder(&provider)
            .hooks(Arc::new(Archive))
            .messages(history)
            .build();
        agent.set_model(
            provider.clone(),
            ModelRef {
                context_window: 272_000,
                max_output: 32_768,
                ..model()
            },
        );
        let mut events = agent.subscribe();
        assert_eq!(
            agent.prompt(next).unwrap().wait().await.status,
            RunStatus::Completed
        );
        assert_eq!(provider.requests().len(), 1);
        assert!(!is_summary_request(&provider.requests()[0]));
        let after = drain(&mut events)
            .into_iter()
            .find_map(|event| match event {
                Event::ToolResultsPruned { tokens_after, .. } => tokens_after,
                _ => None,
            });
        if tokens < 231_200 {
            assert_eq!(after, None);
        } else {
            assert!(after.unwrap() <= 86_848);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn insufficient_headroom_goes_straight_to_a_smaller_summary_request() {
    let mut history = archived_history();
    // One available result saves over 10% of the threshold but cannot cover both
    // the overshoot and the safety margin. Missing and failed results must survive.
    for i in 0..22 {
        let Message::ToolResult(tool) = &mut history[2 + 2 * i] else {
            unreachable!()
        };
        tool.content = vec![ContentBlock::text(format!("body{i}:{}", "x".repeat(8_000)))];
        if i >= 3 {
            tool.archive = None;
        }
    }
    let provider = FakeProvider::new([text(SUMMARY), text("ok")]);
    let agent = builder(&provider)
        .hooks(Arc::new(Archive))
        .settings(small_settings())
        .messages(history.clone())
        .build();
    agent.set_model(
        provider.clone(),
        ModelRef {
            context_window: 20_000,
            max_output: 100,
            ..model()
        },
    );
    let mut events = agent.subscribe();
    let outcome = agent.prompt(user_message("next")).unwrap().wait().await;
    assert_eq!(outcome.status, RunStatus::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(is_summary_request(&requests[0]));
    let body = format!("{:?}", requests[0].context.messages);
    assert!(body.contains("[recall r1]") && !body.contains("body1:"));
    assert!(body.contains("body0:") && body.contains("body2:") && body.contains("body3:"));
    let events = drain(&mut events);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ToolResultsPruned { .. }))
    );
    assert_eq!(record(&events).reason, CompactionReason::Threshold);
    assert_eq!(replay(history, &events), agent.messages());
}

#[tokio::test(start_paused = true)]
async fn old_results_are_evicted_once_before_summary_and_usage_survives_restart() {
    // The provider reports 17k, right at the 85% trigger.
    let history = archived_history();
    let provider = FakeProvider::new([text("ok"), text("more")]);
    let agent = builder(&provider)
        .hooks(Arc::new(Archive))
        .settings(small_settings())
        .messages(history.clone())
        .build();
    agent.set_model(
        provider.clone(),
        ModelRef {
            context_window: 20_000,
            max_output: 100,
            supports_images: true,
            ..model()
        },
    );
    let mut events = agent.subscribe();
    assert_eq!(
        agent
            .prompt(user_message("next"))
            .unwrap()
            .wait()
            .await
            .status,
        RunStatus::Completed
    );
    let events = drain(&mut events);
    let first = agent.messages();
    assert_eq!(replay(history.clone(), &events), first);
    let batches = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolResultsPruned { tokens_after, .. } => *tokens_after,
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(batches.len(), 1);
    let rolled = &first[..history.len() + 1];
    let reloaded: Vec<Message> =
        serde_json::from_slice(&serde_json::to_vec(rolled).unwrap()).unwrap();
    assert_eq!(
        ad_agent::context_tokens("system prompt", &[], &reloaded),
        batches[0]
    );
    let before = ad_agent::context_tokens("system prompt", &[], &history);
    let saved: u64 = rolled
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(result) => result.archive.as_ref()?.evicted_tokens,
            _ => None,
        })
        .sum();
    // With a 10k eviction basis we must get below 9k, not just below 17k.
    assert!(saved >= 8_000);
    assert!(batches[0] <= 9_000);
    assert_eq!(
        batches[0] + saved,
        before + ad_agent::estimate_message_tokens(&rolled[history.len()])
    );
    // A later provider sample supersedes the saved delta; don't subtract twice.
    let mut later = reply(vec![ContentBlock::text("new")], StopReason::Stop);
    later.timestamp = i64::MAX;
    later.usage = Usage {
        cache_read: 12_000,
        output: 20,
        ..Default::default()
    };
    let mut updated = reloaded.clone();
    updated.push(Message::Assistant(later));
    assert_eq!(
        ad_agent::context_tokens("system prompt", &[], &updated),
        12_020
    );
    let legacy =
        serde_json::from_str::<ad_core::ToolArchive>(r#"{"id":"x","evicted_at":1}"#).unwrap();
    assert_eq!(legacy.evicted_tokens, None);
    assert_eq!(first[0], history[0]);
    for i in 0..22 {
        let index = 2 + 2 * i;
        assert_eq!(first[index - 1], history[index - 1], "call {i}");
        let Message::ToolResult(result) = &first[index] else {
            unreachable!()
        };
        if [0, 2, 5, 6].contains(&i) || i >= 12 {
            assert_eq!(first[index], history[index], "protected {i}");
        }
        if i == 1 {
            assert!(result.archive.as_ref().unwrap().evicted_at.is_some());
            assert_eq!(result.content[0], ContentBlock::text("[recall r1]"));
            assert_eq!(
                result.content[1],
                ContentBlock::text("<system-reminder>project rules</system-reminder>")
            );
        }
    }
    let request = &provider.requests()[0];
    assert_eq!(request.context.messages.len(), rolled.len());
    assert!(
        request
            .context
            .messages
            .iter()
            .all(|m| !matches!(m,Message::ToolResult(r) if r.archive.is_some()))
    );
    let mut events = agent.subscribe();
    agent.prompt(user_message("go")).unwrap().wait().await;
    assert_eq!(provider.requests().len(), 2);
    assert!(
        !drain(&mut events)
            .iter()
            .any(|e| matches!(e, Event::ToolResultsPruned { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn pending_parallel_results_survive_a_steer_and_pressure() {
    let mut history = history_with_result(12_000);
    history.pop();
    // An old enough prefix to summarize; the batch before a steer has not reached the model yet.
    history[0] = Message::User(user_message("x".repeat(3000)));
    let Message::Assistant(call) = &mut history[1] else {
        unreachable!()
    };
    for i in 0..6 {
        call.content.push(ContentBlock::ToolCall {
            id: format!("extra{i}"),
            name: "t".into(),
            arguments: json!({}),
        });
    }
    for i in 0..6 {
        let Message::ToolResult(mut result) = history[2].clone() else {
            unreachable!()
        };
        result.tool_call_id = format!("extra{i}");
        result.archive = Some(ad_core::ToolArchive {
            id: format!("fresh{i}"),
            evicted_at: None,
            evicted_tokens: None,
        });
        history.push(Message::ToolResult(result));
    }
    let provider = FakeProvider::new([text(SUMMARY), text("ok")]);
    let agent = builder(&provider)
        .hooks(Arc::new(Archive))
        .settings(small_settings())
        .messages(history)
        .build();
    agent.set_model(provider.clone(), small_model());
    agent
        .prompt(user_message("steer".repeat(300)))
        .unwrap()
        .wait()
        .await;
    let requests = provider.requests();
    assert!(is_summary_request(&requests[0]));
    assert!(
        !requests[0]
            .context
            .messages
            .iter()
            .any(|m| matches!(m, Message::ToolResult(_)))
    );
    let lengths = requests
        .last()
        .unwrap()
        .context
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(r) => match &r.content[0] {
                ContentBlock::Text { text } => Some(text.len()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(lengths, vec![12_000; 7]);
}

#[tokio::test(start_paused = true)]
async fn an_unarchived_log_goes_to_the_fallback_summary_without_lossy_pruning() {
    let provider = FakeProvider::new([text(SUMMARY), text("ok")]);
    let mut config = small_settings();
    config.compaction.retain_tokens = Some(1);
    let agent = builder(&provider)
        .hooks(Arc::new(Archive))
        .settings(config)
        .messages(history_with_result(12_000))
        .build();
    agent.set_model(provider.clone(), small_model());
    assert_eq!(
        agent
            .prompt(user_message("next"))
            .unwrap()
            .wait()
            .await
            .status,
        RunStatus::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(is_summary_request(&requests[0]));
    assert!(!has_marker(&requests[0]));
    assert!(requests[0].context.messages.iter().any(|message| {
        matches!(message, Message::ToolResult(r) if r.content == [ContentBlock::text("x".repeat(12_000))])
    }));
}

#[tokio::test(start_paused = true)]
async fn a_recoverable_batch_instead_of_an_automatic_summary() {
    let mut history = archived_history();
    let Message::Assistant(last) = history.last_mut().unwrap() else {
        unreachable!()
    };
    last.usage.input = 17_000;
    let mut config = small_settings();
    config.compaction.retain_tokens = Some(1);
    let model = ModelRef {
        context_window: 20_000,
        max_output: 100,
        supports_images: true,
        ..model()
    };
    for enabled in [false, true] {
        let provider = if enabled {
            FakeProvider::new([text("ok")])
        } else {
            FakeProvider::new([text(SUMMARY), text("ok")])
        };
        let mut b = builder(&provider)
            .messages(history.clone())
            .settings(config.clone());
        if enabled {
            b = b.hooks(Arc::new(Archive));
        }
        let agent = b.build();
        agent.set_model(provider.clone(), model.clone());
        let outcome = agent.prompt(user_message("continue")).unwrap().wait().await;
        assert_eq!(outcome.status, RunStatus::Completed);
        let requests = provider.requests();
        assert_eq!(
            requests.iter().filter(|r| is_summary_request(r)).count(),
            usize::from(!enabled)
        );
        assert_eq!(requests.len(), if enabled { 1 } else { 2 });
    }
}
