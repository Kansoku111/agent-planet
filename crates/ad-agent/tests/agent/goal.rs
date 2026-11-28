//! goal の自動継続と、同じツール呼び出しの繰り返し対策。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use ad_agent::{
    EndDecision, EndInfo, Event, Hooks, RepetitionPolicy, RunStatus, TurnDecision, TurnInfo,
    user_message,
};
use ad_core::CancellationToken;
use async_trait::async_trait;
use serde_json::json;

use crate::support::*;

/// 「目標が終わるまで」を、決めた回数だけ続けるものとして表す。
#[derive(Default)]
struct Goal {
    rounds: u32,
    seen: Mutex<Vec<(u32, u32)>>,
}

#[async_trait]
impl Hooks for Goal {
    async fn on_agent_end(&self, end: &EndInfo, _cancel: &CancellationToken) -> EndDecision {
        self.seen
            .lock()
            .unwrap()
            .push((end.turns, end.continuations));
        if end.continuations < self.rounds {
            EndDecision::Continue(vec![user_message(format!(
                "round {}",
                end.continuations + 1
            ))])
        } else {
            EndDecision::Finish
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_goal_keeps_the_run_going_until_the_hook_is_satisfied() {
    let provider = FakeProvider::new([text("a"), text("b"), text("c")]);
    let goal = Arc::new(Goal {
        rounds: 2,
        ..Default::default()
    });
    let agent = builder(&provider).hooks(goal.clone()).build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("goal")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(*goal.seen.lock().unwrap(), [(1, 0), (2, 1), (3, 2)]);
    assert_eq!(
        briefs(&agent.messages()),
        [
            "user:goal",
            "assistant:a",
            "user:round 1",
            "assistant:b",
            "user:round 2",
            "assistant:c"
        ]
    );
    let seen = labels(&drain(&mut events));
    assert_eq!(seen.iter().filter(|l| *l == "agent_end").count(), 1);
}

struct Budget {
    turns: u32,
}

#[async_trait]
impl Hooks for Budget {
    async fn should_continue(&self, turn: &TurnInfo, _cancel: &CancellationToken) -> TurnDecision {
        if turn.turn >= self.turns {
            TurnDecision::Stop
        } else {
            TurnDecision::Proceed
        }
    }

    async fn on_agent_end(&self, _end: &EndInfo, _cancel: &CancellationToken) -> EndDecision {
        panic!("a stopped run does not ask for more work")
    }
}

#[tokio::test(start_paused = true)]
async fn should_continue_can_stop_after_a_turn_with_tool_calls() {
    let log = Log::default();
    let release = gate();
    let provider = FakeProvider::new([calls(&[("g", "wait", json!({}))])]);
    let agent = builder(&provider)
        .hooks(Arc::new(Budget { turns: 1 }))
        .tools(vec![FakeTool::new(
            "wait",
            Behaviour::Gate(release.clone()),
            &log,
        )])
        .build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("go")).unwrap();
    until(&mut events, "tool_update g").await;
    agent.follow_up(user_message("after")).unwrap();
    release.add_permits(1);

    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::StoppedByHook);
    assert_eq!(outcome.undelivered_follow_ups.len(), 1);
    assert_eq!(
        briefs(&agent.messages()).last().unwrap(),
        "result:g:gate opened"
    );
    assert_eq!(provider.requests().len(), 1);
}

/// 最初の呼び出しは外部の作業を待つ (チームの親が子を待つ場合など)。
#[derive(Default)]
struct Waiting {
    calls: AtomicU32,
}

#[async_trait]
impl Hooks for Waiting {
    async fn on_agent_end(&self, _end: &EndInfo, _cancel: &CancellationToken) -> EndDecision {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            std::future::pending::<()>().await;
        }
        EndDecision::Finish
    }
}

#[tokio::test(start_paused = true)]
async fn an_instruction_interrupts_a_waiting_goal_hook() {
    let provider = FakeProvider::new([text("waiting"), text("handled")]);
    let hooks = Arc::new(Waiting::default());
    let agent = builder(&provider).hooks(hooks.clone()).build();
    let mut events = agent.subscribe();
    let run = agent.prompt(user_message("go")).unwrap();
    until(&mut events, "turn_end").await;
    while hooks.calls.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }

    agent.steer(user_message("news")).unwrap();
    let outcome = run.wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(
        provider.sent(1),
        ["user:go", "assistant:waiting", "user:news"]
    );
    assert_eq!(hooks.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn abort_ends_a_waiting_goal_hook() {
    let provider = FakeProvider::new([text("waiting")]);
    let hooks = Arc::new(Waiting::default());
    let agent = builder(&provider).hooks(hooks.clone()).build();
    let run = agent.prompt(user_message("go")).unwrap();
    while hooks.calls.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }

    agent.abort();

    assert_eq!(run.wait().await.status, RunStatus::Aborted);
}

#[tokio::test(start_paused = true)]
async fn a_goal_stops_when_the_run_fails() {
    let provider = FakeProvider::new([failure("401 unauthorized")]);
    let goal = Arc::new(Goal {
        rounds: 5,
        ..Default::default()
    });
    let agent = builder(&provider).hooks(goal.clone()).build();

    let outcome = agent.prompt(user_message("goal")).unwrap().wait().await;

    assert!(matches!(outcome.status, RunStatus::Failed(_)));
    assert!(goal.seen.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------- repetition

fn same_call(n: usize) -> Script {
    calls(&[(
        Box::leak(format!("c{n}").into_boxed_str()),
        "read",
        json!({"path": "a"}),
    )])
}

fn reminders(events: &[Event]) -> Vec<(u32, bool)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::RepetitionDetected { count, stopped, .. } => Some((*count, *stopped)),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_model_repeating_the_same_call_is_reminded_then_stopped() {
    let log = Log::default();
    let provider = FakeProvider::new((1..=12).map(same_call));
    let agent = builder(&provider)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();
    let mut events = agent.subscribe();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(
        outcome.status,
        RunStatus::RepetitionStopped {
            tool_name: "read".into(),
            count: 8
        }
    );
    assert_eq!(provider.requests().len(), 8);
    assert_eq!(
        reminders(&drain(&mut events)),
        [(3, false), (5, false), (8, true)]
    );
    let sent = provider.sent(5);
    let results: Vec<&String> = sent.iter().filter(|m| m.starts_with("result:")).collect();
    assert!(!results[1].contains("repeating the exact same tool call"));
    assert!(
        results[2].contains("repeating the exact same tool call"),
        "{}",
        results[2]
    );
    assert!(
        results[4].contains("consecutive_calls: 5"),
        "{}",
        results[4]
    );
    assert!(
        briefs(&agent.messages())
            .last()
            .unwrap()
            .contains("実行を停止しました")
    );
}

#[tokio::test(start_paused = true)]
async fn polling_with_changing_results_is_not_stopped_early() {
    let log = Log::default();
    let provider = FakeProvider::new((1..=10).map(same_call).chain([text("finished")]));
    let agent = builder(&provider)
        .tools(vec![FakeTool::new(
            "read",
            Behaviour::Counter(AtomicU32::new(0)),
            &log,
        )])
        .build();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(provider.requests().len(), 11);
}

#[tokio::test(start_paused = true)]
async fn the_same_call_many_times_in_one_response_is_cut_off() {
    let log = Log::default();
    let many: Vec<(&str, &str, serde_json::Value)> = ["1", "2", "3", "4", "5", "6"]
        .into_iter()
        .map(|id| (id, "read", json!({"path": "a"})))
        .collect();
    let provider = FakeProvider::new([calls(&many)]);
    let mut settings = settings();
    settings.repetition = RepetitionPolicy {
        stop_at: Some(4),
        hard_stop_at: Some(4),
        ..Default::default()
    };
    let agent = builder(&provider)
        .settings(settings)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    assert!(
        matches!(outcome.status, RunStatus::RepetitionStopped { .. }),
        "{:?}",
        outcome.status
    );
    let started = entries(&log)
        .iter()
        .filter(|e| e.starts_with("start:"))
        .count();
    assert_eq!(started, 4);
    assert_eq!(agent.messages().len(), 8, "every call still has a result");
}

#[tokio::test(start_paused = true)]
async fn repetition_can_be_turned_off() {
    let log = Log::default();
    let provider = FakeProvider::new((1..=25).map(same_call).chain([text("finished")]));
    let mut settings = settings();
    settings.repetition = RepetitionPolicy::disabled();
    let agent = builder(&provider)
        .settings(settings)
        .tools(vec![FakeTool::new("read", Behaviour::Echo, &log)])
        .build();

    let outcome = agent.prompt(user_message("go")).unwrap().wait().await;

    assert_eq!(outcome.status, RunStatus::Completed);
}
