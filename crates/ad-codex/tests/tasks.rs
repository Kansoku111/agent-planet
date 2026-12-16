//! GP tasks against the scripted app-server.

mod common;

use std::time::Duration;

use ad_codex::runner::Event as RunnerEvent;
use ad_codex::{Event, NewTask, Patch};
use common::{Folder, add_attachment, assert_conforms, open, open_with, timing};
use serde_json::{Value, json};

#[tokio::test]
async fn a_conversation_is_saved_priced_and_resumed() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    let image = add_attachment(&folder);
    setup
        .gp
        .runner
        .send(&task, "hello there\nsecond line", vec![image.clone()])
        .await
        .unwrap();
    assert_eq!(setup.finished(&task).await, "done");

    let summary = setup.gp.runner.get(&task).unwrap();
    assert_eq!(summary["title"], "hello there");
    assert_eq!(summary["status"], "done");
    assert_eq!(summary["state"], "idle");
    assert_eq!(summary["usage"], json!({ "used": 1100, "size": 272000 }));
    assert!(summary.get("accountKey").is_none(), "{summary}");
    let turn = setup.last_turn(&task);
    assert_eq!(turn["status"], "done");
    assert_eq!(turn["user"]["images"][0]["file"], image.file.as_str());
    let items = turn["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{items:#?}");
    assert_eq!(items[0]["type"], "thought");
    assert_eq!(items[0]["text"], "Greeting.");
    assert_eq!(items[1]["text"], "Hello from the fake.");
    // 800 uncached input tokens at $1 and 100 output tokens at $2.
    assert_eq!(turn["usage"]["requestsExact"], true);
    assert_eq!(turn["usage"]["input"], 800);
    assert_eq!(turn["usage"]["cacheRead"], 200);
    assert_eq!(turn["usage"]["score"]["points"], 1000.0 / 0.002);
    assert_eq!(turn["totalScore"], turn["usage"]["score"]);

    let start = folder.sent("thread/start").remove(0);
    assert_eq!(start["model"], "gpt-6-luna");
    assert_eq!(start["sandbox"], "workspace-write");
    assert_eq!(start["approvalPolicy"], "on-request");
    assert_eq!(start["ephemeral"], false);
    assert_eq!(start["developerInstructions"], "Answer in Japanese.");
    assert_eq!(start["config"]["model_reasoning_effort"], "low");
    assert_eq!(start["config"]["features.multi_agent"], false);
    assert_eq!(
        start["config"]["features.default_mode_request_user_input"],
        true
    );
    let first = folder.sent("turn/start").remove(0);
    assert_eq!(first["effort"], "low");
    // Luna has a fast tier: GP always asks for the standard one.
    assert_eq!(first["serviceTierForTurn"], "default");
    assert_eq!(
        first["sandboxPolicy"],
        json!({ "type": "workspaceWrite", "writableRoots": [summary["workspace"]], "networkAccess": true, "excludeTmpdirEnvVar": true, "excludeSlashTmp": true })
    );
    assert_eq!(first["input"][0]["text"], "hello there\nsecond line");
    assert!(
        first["input"][1]["path"]
            .as_str()
            .unwrap()
            .ends_with(&image.file)
    );

    // The next turn resumes the same conversation and is counted from the last total.
    setup.send(&task, "hello again").await;
    assert_eq!(setup.finished(&task).await, "done");
    let resume = folder.sent("thread/resume").remove(0);
    assert_eq!(resume["excludeTurns"], true);
    assert_eq!(resume["config"]["model_reasoning_effort"], "low");
    assert!(folder.sent("thread/unsubscribe").is_empty());
    let turn = setup.last_turn(&task);
    assert_eq!(turn["usage"]["input"], 800);
    assert_eq!(turn["totalScore"]["priced"], 2);

    // A loaded conversation keeps its level: it is unloaded so that the new one applies.
    setup
        .gp
        .runner
        .update(
            &task,
            Patch {
                effort: Some("high".into()),
                permission_mode: Some("read-only".into()),
                ..Patch::default()
            },
        )
        .await
        .unwrap();
    setup.send(&task, "hello once more").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(folder.sent("thread/unsubscribe").len(), 1);
    assert_eq!(folder.sent("thread/resume").len(), 3);
    let third = folder.sent("turn/start").remove(2);
    assert_eq!(third["effort"], "high");
    assert_eq!(third["approvalPolicy"], "never");
    assert_eq!(
        third["sandboxPolicy"],
        json!({ "type": "readOnly", "networkAccess": true })
    );

    // Only one work process, in My PC, with a CODEX_HOME in the data folder.
    let starts = folder.starts();
    assert_eq!(starts.len(), 1, "{starts:#?}");
    assert_eq!(
        std::path::Path::new(starts[0]["codexHome"].as_str().unwrap()),
        folder.home().join("codex-home")
    );
    assert_eq!(
        starts[0]["codexVariables"],
        json!(["CODEX_HOME", "CODEX_MANAGED_BY_NPM"])
    );
    assert!(
        starts[0]["args"]
            .as_array()
            .unwrap()
            .contains(&json!("features.shell_tool=true"))
    );
    let config = std::fs::read_to_string(folder.home().join("codex-home/config.toml")).unwrap();
    assert!(config.contains("cli_auth_credentials_store = \"file\""));
    assert_conforms(&folder);

    // The next launch reads the same history.
    setup.gp.shutdown().await;
    let again = open(&folder);
    assert_eq!(again.gp.runner.turns(&task).unwrap().len(), 3);
    assert_eq!(again.gp.runner.list().len(), 1);
    let saved: Value = serde_json::from_slice(
        &std::fs::read(folder.home().join(format!("codex-tasks/{task}.json"))).unwrap(),
    )
    .unwrap();
    assert!(saved["accountKey"].as_str().unwrap().len() == 64);
    assert!(!saved.to_string().contains("user@example.com"));
}

#[tokio::test]
async fn a_turns_time_breakdown_is_saved_and_kept() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup.send(&task, "timed please").await;
    assert_eq!(setup.finished(&task).await, "done");
    let turn = setup.last_turn(&task);
    let timing = &turn["timing"];
    assert!(timing["ttftMs"].is_u64(), "{timing}");
    let generation = timing["generationMs"]
        .as_u64()
        .unwrap_or_else(|| panic!("{timing}"));
    let tools = timing["toolsMs"]
        .as_u64()
        .unwrap_or_else(|| panic!("{timing}"));
    // Reasoning streamed for about 80ms; load may stretch timings, so only the lower bound
    // and the wiring are checked here (the exact arithmetic is unit-tested).
    assert!(generation >= 60, "{timing}");
    let tool_items: Vec<&Value> = turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "tool")
        .collect();
    assert_eq!(tool_items.len(), 2, "{turn:#}");
    let sum: i64 = tool_items
        .iter()
        .map(|item| item["endedAt"].as_i64().unwrap() - item["startedAt"].as_i64().unwrap())
        .sum();
    // The two parallel tools overlap (a union, not their sum) and each runs at least the
    // 120ms sleep. Compare with their own spans so a loaded machine only makes both bigger.
    assert!(tools >= 100, "{timing} spans={sum}");
    assert!(tools + 50 < sum as u64, "{timing} spans={sum}");
    assert_eq!(timing["retryMs"], 0, "{timing}");
    assert_eq!(timing["retries"], 0, "{timing}");
    assert_eq!(turn["usage"]["requests"], 2, "{turn:#}");
    assert_eq!(timing["requests"], 2, "{timing}");

    // Kept on disk and read back.
    setup.gp.shutdown().await;
    let again = open(&folder);
    assert_eq!(
        again.gp.runner.turns(&task).unwrap().pop().unwrap()["timing"],
        *timing
    );
    assert_conforms(&folder);
}

#[tokio::test]
async fn a_retried_request_is_counted_apart_from_waiting() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup.send(&task, "retry please").await;
    assert_eq!(setup.finished(&task).await, "done");
    let turn = setup.last_turn(&task);
    let timing = &turn["timing"];
    assert!(timing["retryMs"].as_u64().unwrap() >= 90, "{timing}");
    assert_eq!(timing["retries"], 1, "{timing}");
    assert_eq!(turn["usage"]["requests"], 1, "{turn:#}");
    // The retried attempt counts as a request sent, but never as a response.
    assert_eq!(timing["requests"], 2, "{timing}");

    setup.send(&task, "fail now").await;
    assert_eq!(setup.finished(&task).await, "error");
    let failed = setup.last_turn(&task);
    let timing = &failed["timing"];
    assert!(timing["retryMs"].as_u64().unwrap() >= 10, "{timing}");
    assert_eq!(timing["retries"], 1, "{timing}");
    assert_eq!(timing["requests"], 1, "{timing}");
    assert_conforms(&folder);
}

#[tokio::test]
async fn approval_wait_is_not_counted_as_tool_time() {
    use tokio::time::sleep;
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup.send(&task, "approve it").await;
    for kind in ["command", "file"] {
        let call = setup.pending(&task).await;
        assert_eq!(call["kind"], kind);
        sleep(Duration::from_millis(100)).await;
        setup
            .gp
            .runner
            .respond_permission(&task, call["requestId"].as_str().unwrap(), "accept")
            .unwrap();
    }
    assert_eq!(setup.finished(&task).await, "done");
    let turn = setup.last_turn(&task);
    let timing = &turn["timing"];
    let tools = timing["toolsMs"]
        .as_u64()
        .unwrap_or_else(|| panic!("{timing}"));
    let item = turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "tool")
        .unwrap();
    let span = item["endedAt"].as_i64().unwrap() - item["startedAt"].as_i64().unwrap();
    assert!(span >= 190, "{item}");
    // Both 100ms waits are inside the tool item's server-time span and must be taken out of
    // toolsMs. Scheduling delays under load lengthen the span and the residual by the same
    // amount, so compare against the span rather than an absolute ceiling.
    assert!(tools + 150 <= span as u64, "{timing} span={span}");
    assert_eq!(timing["requests"], 1, "{timing}");
    assert_eq!(timing["retries"], 0, "{timing}");
    assert_conforms(&folder);
}

#[tokio::test]
async fn approvals_questions_and_other_requests() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;

    setup.send(&task, "approve it").await;
    let command = setup.pending(&task).await;
    assert_eq!(command["kind"], "command");
    assert_eq!(command["title"], "git push");
    assert_eq!(command["details"], "/w");
    assert_eq!(setup.gp.runner.get(&task).unwrap()["pendingApproval"], true);
    let request = command["requestId"].as_str().unwrap();
    let wrong = setup.gp.runner.respond_permission(&task, request, "yes");
    assert_eq!(wrong.unwrap_err().to_string(), "承認の選択が不正です");
    setup
        .gp
        .runner
        .respond_permission(&task, request, "accept")
        .unwrap();
    let file = setup.pending(&task).await;
    assert_eq!(file["kind"], "file");
    assert_eq!(file["title"], "ファイル変更の承認");
    assert_eq!(file["details"], "outside the workspace");
    setup
        .gp
        .runner
        .respond_permission(&task, file["requestId"].as_str().unwrap(), "decline")
        .unwrap();
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(
        setup.answer(&task),
        r#"approvals: [{"decision":"accept"},{"decision":"decline"}]"#
    );
    let gone = setup.gp.runner.respond_permission(&task, request, "accept");
    assert_eq!(
        gone.unwrap_err().to_string(),
        "この承認はすでに終了しています"
    );

    setup.send(&task, "question time").await;
    let question = setup.pending(&task).await;
    assert_eq!(question["kind"], "user-input");
    assert_eq!(question["questions"][0]["id"], "color");
    let id = question["requestId"].as_str().unwrap();
    let as_approval = setup.gp.runner.respond_permission(&task, id, "accept");
    assert_eq!(
        as_approval.unwrap_err().to_string(),
        "この質問には回答を送信してください"
    );
    for partial in [
        json!({ "color": { "answers": ["red"] } }),
        json!({ "color": { "answers": ["green"] }, "name": { "answers": ["x"] } }),
        json!({ "color": { "answers": ["red"] }, "name": { "answers": [" "] } }),
    ] {
        let error = setup.gp.runner.respond_user_input(&task, id, &partial);
        assert!(error.is_err(), "{partial}");
    }
    setup
        .gp
        .runner
        .respond_user_input(
            &task,
            id,
            &json!({ "color": { "answers": ["blue"] }, "name": { "answers": ["secret-word"] } }),
        )
        .unwrap();
    assert_eq!(setup.finished(&task).await, "done");
    assert!(
        setup
            .answer(&task)
            .contains(r#""color":{"answers":["blue"]}"#)
    );

    setup.send(&task, "tools please").await;
    assert_eq!(setup.finished(&task).await, "done");
    let answer = setup.answer(&task);
    assert!(answer.contains(r#"{"action":"accept"}"#), "{answer}");
    assert_eq!(answer.matches("-32601").count(), 2, "{answer}");

    assert_conforms(&folder);
}

#[tokio::test]
async fn read_only_tasks_decline_and_stopping_dismisses_requests() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup
        .gp
        .runner
        .update(
            &task,
            Patch {
                permission_mode: Some("read-only".into()),
                ..Patch::default()
            },
        )
        .await
        .unwrap();
    setup.send(&task, "approve it").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(
        setup.answer(&task),
        r#"approvals: [{"decision":"decline"},{"decision":"decline"}]"#
    );

    setup
        .gp
        .runner
        .update(
            &task,
            Patch {
                permission_mode: Some("workspace-write".into()),
                ..Patch::default()
            },
        )
        .await
        .unwrap();
    setup.send(&task, "question time").await;
    let question = setup.pending(&task).await;
    let stopped = setup.gp.runner.stop(&task).await.unwrap().unwrap();
    assert_eq!(stopped["status"], "stopped");
    assert!(setup.gp.runner.pending_permissions(&task).is_empty());
    let gone = setup.gp.runner.respond_user_input(
        &task,
        question["requestId"].as_str().unwrap(),
        &serde_json::json!({}),
    );
    assert_eq!(
        gone.unwrap_err().to_string(),
        "この質問はすでに終了しています"
    );
    // Codex was told to go on without an answer.
    setup.gp.shutdown().await;
    assert!(
        folder
            .entries()
            .iter()
            .any(|entry| entry["in"]["result"] == json!({ "answers": {} })),
    );
    assert_conforms(&folder);
}

#[tokio::test]
async fn the_context_ring_moves_while_the_turn_runs() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup.send(&task, "progress please").await;
    let id = task.clone();
    let summary = setup
        .wait(
            "the context of the first response",
            move |event| match event {
                Event::Runner(RunnerEvent::Task(summary))
                    if summary["id"] == id.as_str() && !summary["usage"].is_null() =>
                {
                    Some(summary.clone())
                }
                _ => None,
            },
        )
        .await;
    assert_eq!(summary["state"], "running");
    assert_eq!(summary["usage"], json!({ "used": 1100, "size": 272000 }));
    setup.send(&task, "go on").await;
    assert_eq!(setup.finished(&task).await, "done");
}

#[tokio::test]
async fn steering_stopping_and_late_requests() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;

    setup.send(&task, "steer me").await;
    setup.said(&task, "waiting").await;
    let running = setup.gp.runner.run(&task, "another", Vec::new(), "");
    assert_eq!(
        running.unwrap_err().to_string(),
        "作業中です。追加指示として送ってください"
    );
    // While it runs, a message is more instructions.
    setup
        .send(&task, "use $review and ($alpha), not $off or $missing")
        .await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(
        setup.answer(&task),
        "steered: use $review and ($alpha), not $off or $missing"
    );
    let steer = folder.sent("turn/steer").remove(0);
    assert!(
        steer["expectedTurnId"]
            .as_str()
            .unwrap()
            .starts_with("turn-")
    );
    let skills: Vec<&Value> = steer["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "skill")
        .collect();
    assert_eq!(
        skills,
        [
            &json!({ "type": "skill", "name": "alpha", "path": "/skills/alpha/SKILL.md" }),
            &json!({ "type": "skill", "name": "review", "path": "/skills/review/SKILL.md" }),
        ]
    );
    let steered = setup.last_turn(&task)["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "steer")
        .cloned()
        .unwrap();
    assert_eq!(steered["id"], steer["clientUserMessageId"]);
    assert!(
        !setup
            .gp
            .runner
            .steer(&task, "too late", Vec::new())
            .await
            .unwrap()
    );

    setup.send(&task, "wait here").await;
    setup.said(&task, "waiting").await;
    assert!(setup.gp.runner.busy());
    let busy = setup
        .gp
        .runner
        .update(
            &task,
            Patch {
                model: Some("gpt-6.1-sol".into()),
                ..Patch::default()
            },
        )
        .await;
    let busy = busy.unwrap_err();
    assert_eq!(busy.to_string(), "作業が終わってから設定を変更してください");
    // A team's hand-over retries on the type.
    assert!(busy.is::<ad_codex::runner::Busy>());
    let after = setup.gp.runner.stop(&task).await.unwrap().unwrap();
    assert_eq!(after["state"], "idle");
    assert_eq!(after["status"], "stopped");
    assert_eq!(setup.last_turn(&task)["status"], "cancelled");

    // A request that arrives after the stop is declined, not shown.
    setup.send(&task, "ask_after_stop please").await;
    setup.said(&task, "waiting").await;
    setup.gp.runner.stop(&task).await.unwrap();
    assert_eq!(setup.answer(&task), r#"late: {"decision":"decline"}"#);
    assert!(
        !setup
            .seen
            .iter()
            .any(|event| matches!(event, Event::Runner(RunnerEvent::Approval { .. })))
    );
    assert_conforms(&folder);
}

#[tokio::test]
async fn another_model_stops_the_turn() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup.send(&task, "reroute me").await;
    assert_eq!(setup.finished(&task).await, "error");
    let turn = setup.last_turn(&task);
    assert!(
        turn["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gpt-other"),
        "{turn:#}"
    );
    assert_eq!(
        turn["items"].as_array().unwrap().last().unwrap()["type"],
        "notice"
    );
    // The rerouted turn is not priced as the chosen model.
    assert!(turn.get("usage").is_none(), "{turn:#}");
    assert_eq!(turn["totalScore"]["unpriced"], 1);
    assert_eq!(folder.sent("turn/interrupt").len(), 1);
    assert_conforms(&folder);
}

#[tokio::test]
async fn failures_crashes_and_early_completions() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;

    // The turn ends before turn/start is answered.
    setup.send(&task, "early bird").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(setup.answer(&task), "quick");

    setup.send(&task, "fail now").await;
    assert_eq!(setup.finished(&task).await, "error");
    assert_eq!(
        setup.last_turn(&task)["error"]["message"],
        "the model failed"
    );

    setup
        .gp
        .runner
        .send(&task, "crash", Vec::new())
        .await
        .unwrap();
    assert_eq!(setup.finished(&task).await, "error");
    assert_eq!(
        setup.last_turn(&task)["error"]["message"],
        "Codex app-server stopped"
    );
    // A new process takes the next turn.
    setup.send(&task, "hello").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(folder.starts().len(), 2);
    assert_conforms(&folder);
}

#[tokio::test]
async fn a_conversation_that_moved_is_not_continued_elsewhere() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup.send(&task, "hello").await;
    setup.finished(&task).await;

    folder.control(json!({ "resumedThread": "another-thread" }));
    let error = setup.gp.runner.send(&task, "hello", Vec::new()).await;
    assert!(
        error
            .unwrap_err()
            .to_string()
            .contains("会話IDが一致しません")
    );
    assert_eq!(setup.finished(&task).await, "error");

    // Another account must not continue the conversation.
    folder.control(json!({ "email": "other@example.com" }));
    setup.gp.runner.invalidate_models();
    let error = setup.gp.runner.send(&task, "hello", Vec::new()).await;
    assert!(
        error
            .unwrap_err()
            .to_string()
            .contains("サインイン先が変わりました")
    );
    setup.finished(&task).await;
    let change = setup
        .gp
        .runner
        .update(
            &task,
            Patch {
                effort: Some("high".into()),
                ..Patch::default()
            },
        )
        .await;
    assert!(
        change
            .unwrap_err()
            .to_string()
            .contains("サインイン先が変わったか")
    );
    assert_eq!(folder.sent("turn/start").len(), 1);

    // A level the conversation does not take is an error, not another level.
    folder.control(json!({ "stickyEffort": "max" }));
    setup.gp.runner.invalidate_models();
    setup.gp.runner.server.stop().await;
    let error = setup.gp.runner.send(&task, "hello", Vec::new()).await;
    assert!(
        error
            .unwrap_err()
            .to_string()
            .contains("推論レベルを反映できませんでした")
    );
    setup.finished(&task).await;
    assert_conforms(&folder);
}

#[tokio::test]
async fn selection_never_substitutes_and_needs_the_sign_in() {
    let folder = Folder::new();
    folder.control(json!({ "signedIn": false }));
    let setup = open(&folder);
    let new = |model: Option<&str>, effort: Option<&str>| NewTask {
        workspace: folder.workspace().to_string_lossy().into_owned(),
        model: model.map(str::to_string),
        effort: effort.map(str::to_string),
        ..NewTask::default()
    };
    let error = setup.gp.runner.create(new(None, None)).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "設定 → アカウントで Codex にサインインしてください。"
    );

    folder.control(json!({}));
    let error = setup.gp.runner.create(new(Some("gpt-4"), None)).await;
    assert!(error.unwrap_err().to_string().contains("利用できません"));
    let error = setup.gp.runner.create(new(None, Some("xhigh"))).await;
    assert!(
        error
            .unwrap_err()
            .to_string()
            .contains("推論レベルに対応していません")
    );
    let error = setup
        .gp
        .runner
        .create(NewTask {
            workspace: folder.0.join("nowhere").to_string_lossy().into_owned(),
            ..NewTask::default()
        })
        .await;
    assert_eq!(
        error.unwrap_err().to_string(),
        "ワークスペースのフォルダが不正です"
    );
    // The account's default model and its default level.
    let task = setup.gp.runner.create(new(None, None)).await.unwrap();
    assert_eq!(task["model"], "gpt-6.1-sol");
    assert_eq!(task["effort"], "medium");
    assert_eq!(task["permissionMode"], "workspace-write");
    let models = setup.gp.runner.models(false).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(ids, ["gpt-6-luna", "gpt-6.1-sol"]);
    let skills = setup
        .gp
        .runner
        .skills(&folder.workspace().to_string_lossy())
        .await
        .unwrap();
    assert_eq!(skills[0].description, "From the interface");
    assert_eq!(skills.len(), 2);

    // Deleting removes the task and its history, not Codex's conversation.
    let id = task["id"].as_str().unwrap();
    let file = folder.home().join(format!("codex-tasks/{id}.json"));
    assert!(file.is_file());
    setup.gp.runner.remove(id).await.unwrap();
    assert!(!file.exists());
    assert!(setup.gp.runner.list().is_empty());
    let index = std::fs::read_to_string(folder.home().join("codex-tasks.json")).unwrap();
    assert_eq!(index, "[]");
    assert_conforms(&folder);
}

#[tokio::test]
async fn an_unfinished_turn_is_cancelled_at_the_next_start() {
    let folder = Folder::new();
    let mut setup = open_with(
        &folder,
        ad_codex::Timing {
            stop_timeout: Duration::from_millis(300),
            ..timing()
        },
    );
    let task = setup.create(&folder).await;
    setup.send(&task, "stubborn one").await;
    setup.said(&task, "ignoring").await;
    let error = setup.gp.runner.stop(&task).await.unwrap_err();
    assert_eq!(error.to_string(), "Codex の停止完了を確認できませんでした");
    // As after a crash: the file still says the turn is running.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let file = folder.home().join(format!("codex-tasks/{task}.json"));
    let saved = std::fs::read(&file).unwrap();
    setup.gp.shutdown().await;
    std::fs::write(&file, saved).unwrap();

    let again = open(&folder);
    let summary = again.gp.runner.get(&task).unwrap();
    assert_eq!(summary["status"], "stopped");
    let turn = again.last_turn(&task);
    assert_eq!(turn["status"], "cancelled");
    assert!(
        turn["error"]["message"]
            .as_str()
            .unwrap()
            .contains("中断されました")
    );
    assert_eq!(turn["totalScore"]["unpriced"], 1);
    // Nothing was sent again.
    assert_eq!(folder.sent("turn/start").len(), 1);
}

#[tokio::test]
async fn a_record_of_the_wrong_shape_is_set_aside_and_the_rest_still_opens() {
    let folder = Folder::new();
    let setup = open(&folder);
    let kept = setup.create(&folder).await;
    let broken = setup.create(&folder).await;
    setup.gp.shutdown().await;
    drop(setup);
    // Valid JSON that is not a task: no list of turns.
    let file = folder.home().join(format!("codex-tasks/{broken}.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["turns"] = json!({ "not": "a list" });
    std::fs::write(&file, record.to_string()).unwrap();

    let again = open(&folder);
    assert!(again.gp.runner.get(&kept).is_some());
    assert!(again.gp.runner.get(&broken).is_none());
    let damaged = again.gp.runner.damaged();
    assert!(damaged[0].contains("退避しました"), "{damaged:?}");
    assert!(!file.exists());
    let aside = std::fs::read_dir(folder.home().join("codex-tasks"))
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy()
                .starts_with(&format!("{broken}.json.corrupt-"))
        })
        .count();
    assert_eq!(aside, 1);
}

#[tokio::test]
async fn an_unused_server_stops_and_starts_again() {
    let folder = Folder::new();
    let mut setup = open_with(
        &folder,
        ad_codex::Timing {
            idle: Duration::from_millis(200),
            ..timing()
        },
    );
    let task = setup.create(&folder).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while setup.gp.runner.server.running() {
        assert!(tokio::time::Instant::now() < deadline, "still running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The list the windows show stays after an expected stop.
    assert_eq!(setup.gp.runner.cached_models().len(), 2);
    setup.send(&task, "hello").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(folder.starts().len(), 2);
}

#[tokio::test]
async fn an_unattended_subagent_never_asks_and_new_mcp_servers_reload_its_conversation() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup
        .gp
        .runner
        .create(NewTask {
            workspace: folder.workspace().to_string_lossy().into_owned(),
            model: Some("gpt-6-luna".into()),
            effort: Some("low".into()),
            permission_mode: Some("workspace-write".into()),
            unattended: true,
            subagent: Some(json!({ "parent": "cl:one" })),
            ..NewTask::default()
        })
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(setup.gp.runner.meta(&task).unwrap().is_subagent());

    setup.send(&task, "approve this").await;
    assert_eq!(setup.finished(&task).await, "done");
    let started = folder.sent("thread/start").remove(0);
    assert_eq!(started["approvalPolicy"], "never");
    assert_eq!(
        started["config"]["features.default_mode_request_user_input"],
        false
    );
    // What it asked anyway was refused without waiting for anyone.
    assert!(setup.answer(&task).contains("\"decision\":\"decline\""));
    assert!(setup.gp.runner.pending_permissions(&task).is_empty());

    // A loaded conversation keeps the MCP servers it was loaded with.
    let servers = json!({ "agent-desk-subagent": { "url": "http://127.0.0.1:1/mcp/x" } });
    let patch = Patch {
        mcp_servers: servers.as_object().cloned(),
        ..Patch::default()
    };
    setup.gp.runner.update(&task, patch.clone()).await.unwrap();
    setup.send(&task, "hello again").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(folder.sent("thread/unsubscribe").len(), 1);
    let resumed = folder.sent("thread/resume");
    assert_eq!(resumed.len(), 2);
    assert_eq!(resumed[1]["config"]["mcp_servers"], servers);
    // The same servers again change nothing.
    setup.gp.runner.update(&task, patch).await.unwrap();
    setup.send(&task, "hello once more").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(folder.sent("thread/unsubscribe").len(), 1);
    assert_conforms(&folder);
}

#[tokio::test]
async fn new_mcp_servers_still_reload_after_a_turn_that_failed_first() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    setup.send(&task, "hello").await;
    assert_eq!(setup.finished(&task).await, "done");

    let servers = json!({ "agent-desk-subagent": { "url": "http://127.0.0.1:1/mcp/x" } });
    let patch = Patch {
        mcp_servers: servers.as_object().cloned(),
        ..Patch::default()
    };
    setup.gp.runner.update(&task, patch).await.unwrap();
    // Ends before the conversation is loaded again: no model without the sign-in.
    folder.control(json!({ "signedIn": false }));
    let error = setup
        .gp
        .runner
        .send(&task, "not now", Vec::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("サインイン"), "{error:#}");
    assert_eq!(setup.finished(&task).await, "error");
    assert!(folder.sent("thread/unsubscribe").is_empty());

    folder.control(json!({}));
    setup.send(&task, "hello again").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(folder.sent("thread/unsubscribe").len(), 1);
    let resumed = folder.sent("thread/resume");
    assert_eq!(resumed.last().unwrap()["config"]["mcp_servers"], servers);
    assert_conforms(&folder);
}

#[tokio::test]
async fn a_side_chat_starts_from_a_read_only_copy_of_the_conversation() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let source = setup.create(&folder).await;
    let side = || json!({ "kind": "codex", "id": "source" });

    // Nothing has run: there is no conversation to copy.
    let empty = setup.gp.runner.fork(&source, side(), None).await.unwrap();
    assert!(!empty.copied && !empty.running);
    assert!(folder.sent("thread/fork").is_empty());

    setup.send(&source, "hello").await;
    assert_eq!(setup.finished(&source).await, "done");
    let copy = setup.gp.runner.fork(&source, side(), None).await.unwrap();
    assert!(copy.copied && !copy.running);
    assert_eq!(copy.task["permissionMode"], "read-only");
    assert_eq!(copy.task["title"], "サイドチャット");
    let id = copy.task["id"].as_str().unwrap().to_string();
    let meta = setup.gp.runner.meta(&id).unwrap();
    assert!(meta.is_side_chat());
    assert_eq!(meta.permission_policy, "deny");
    assert!(meta.mcp_servers.is_empty());
    let thread = setup.gp.runner.meta(&source).unwrap().session_id.unwrap();
    let forked = folder.sent("thread/fork").remove(0);
    assert_eq!(forked["threadId"], thread.as_str());
    assert_eq!(forked["sandbox"], "read-only");
    assert_eq!(forked["approvalPolicy"], "never");
    assert_eq!(forked["excludeTurns"], true);
    assert_eq!(forked["config"]["model_reasoning_effort"], "low");
    assert!(forked["lastTurnId"].is_null(), "{forked}");
    assert!(folder.sent("thread/turns/list").is_empty());

    // Its first turn unloads the copy, so that the settings of every conversation apply.
    setup
        .gp
        .runner
        .run_to_start(&id, "what happened", Vec::new(), "context for this answer")
        .await
        .unwrap();
    assert_eq!(setup.finished(&id).await, "done");
    let copy_thread = setup.gp.runner.meta(&id).unwrap().session_id.unwrap();
    assert_ne!(copy_thread, thread);
    let unloaded = folder.sent("thread/unsubscribe").remove(0);
    assert_eq!(unloaded["threadId"], copy_thread.as_str());
    let resumed = folder.sent("thread/resume").pop().unwrap();
    assert_eq!(resumed["config"]["features.multi_agent"], false);
    assert_eq!(resumed["approvalPolicy"], "never");
    let asked = folder.sent("turn/start").pop().unwrap();
    assert!(
        asked["input"][0]
            .to_string()
            .contains("context for this answer"),
        "{asked}"
    );
    assert_eq!(setup.last_turn(&id)["user"]["text"], "what happened");

    // A working task is copied up to its last finished turn.
    setup.send(&source, "wait here").await;
    setup.said(&source, "waiting").await;
    let busy = setup.gp.runner.fork(&source, side(), None).await.unwrap();
    assert!(busy.copied && busy.running);
    assert_eq!(folder.sent("thread/fork")[1]["lastTurnId"], "turn-finished");
    assert_eq!(folder.sent("thread/turns/list")[0]["sortDirection"], "desc");
    // Its first turn has not finished: nothing to copy.
    folder.control(json!({ "listedTurns": [{ "id": "t", "items": [], "status": "inProgress" }] }));
    let early = setup.gp.runner.fork(&source, side(), None).await.unwrap();
    assert!(!early.copied && early.running);
    assert_eq!(folder.sent("thread/fork").len(), 2);
    setup.gp.runner.stop(&source).await.unwrap();

    // The conversation never moves to another account.
    folder.control(json!({ "email": "other@example.com" }));
    let refused = setup
        .gp
        .runner
        .fork(&source, side(), None)
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "Codex のサインイン先が変わったため、このタスクの会話を写せません"
    );
    assert_eq!(folder.sent("thread/fork").len(), 2);
    assert_conforms(&folder);
}

/// A team's child is asked nothing, as in the old app: it must not wait in a turn for an
/// answer. A task's own rule decides the user's instructions it is told.
#[tokio::test]
async fn a_team_child_is_asked_no_questions() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let member = |team: serde_json::Value| NewTask {
        workspace: folder.workspace().to_string_lossy().into_owned(),
        model: Some("gpt-6-luna".into()),
        effort: Some("low".into()),
        permission_mode: Some("danger-full-access".into()),
        team: Some(team),
        ..NewTask::default()
    };
    let new = member(json!({ "id": "t1", "childId": "c1" }));
    let task = setup.gp.runner.create(new).await.unwrap();
    assert_eq!(task["team"], json!({ "id": "t1", "childId": "c1" }));
    let task = task["id"].as_str().unwrap().to_string();
    assert!(setup.gp.runner.meta(&task).unwrap().is_team_child());

    setup.send(&task, "question time").await;
    assert_eq!(setup.finished(&task).await, "done");
    assert_eq!(setup.answer(&task), r#"answers: {"answers":{}}"#);
    let started = folder.sent("thread/start").remove(0);
    assert_eq!(
        started["config"]["features.default_mode_request_user_input"],
        false
    );
    assert_eq!(started["developerInstructions"], "Answer in Japanese.");
    // What it asks to be allowed still waits: its leader answers.
    setup.send(&task, "approve it").await;
    for kind in ["command", "file"] {
        let call = setup.pending(&task).await;
        assert_eq!(call["kind"], kind);
        let request = call["requestId"].as_str().unwrap();
        setup
            .gp
            .runner
            .respond_permission(&task, request, "accept")
            .unwrap();
    }
    assert_eq!(setup.finished(&task).await, "done");

    let new = member(json!({ "id": "t1", "role": "quiet" }));
    let task = setup.gp.runner.create(new).await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    setup.send(&task, "hello").await;
    assert_eq!(setup.finished(&task).await, "done");
    let started = folder.sent("thread/start").remove(1);
    assert_eq!(started["developerInstructions"], "");
    assert_eq!(
        started["config"]["features.default_mode_request_user_input"],
        true
    );
    assert_conforms(&folder);
}

#[tokio::test]
async fn a_removed_task_takes_its_pictures_along_and_keeps_the_others() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let task = setup.create(&folder).await;
    let sent = add_attachment(&folder);
    let steered = add_attachment(&folder);
    let other = add_attachment(&folder);
    let unused = add_attachment(&folder);
    setup
        .gp
        .runner
        .send(&task, "steer me", vec![sent.clone()])
        .await
        .unwrap();
    setup.said(&task, "waiting").await;
    setup
        .gp
        .runner
        .send(&task, "and this", vec![steered.clone()])
        .await
        .unwrap();
    assert_eq!(setup.finished(&task).await, "done");
    let kept = setup.create(&folder).await;
    setup
        .gp
        .runner
        .send(&kept, "hello", vec![other.clone()])
        .await
        .unwrap();
    assert_eq!(setup.finished(&kept).await, "done");

    setup.gp.runner.remove(&task).await.unwrap();
    let pictures = folder.home().join("attachments");
    assert!(!pictures.join(&sent.file).exists());
    assert!(!pictures.join(&steered.file).exists());
    assert!(pictures.join(&other.file).exists());
    assert!(pictures.join(&unused.file).exists());
    assert!(setup.gp.runner.meta(&task).is_none());
}

fn persistent_model(listed: bool) -> Value {
    let mut efforts = vec!["low", "medium"];
    if listed {
        efforts.push("persistent");
    }
    json!([{
        "id": "gpt-6.3-astra", "model": "gpt-6.3-astra", "displayName": "GPT-6.3 Astra",
        "description": "", "hidden": false, "isDefault": true, "serviceTiers": [],
        "supportedReasoningEfforts": efforts
            .iter()
            .map(|effort| json!({ "reasoningEffort": effort, "description": "" }))
            .collect::<Vec<_>>(),
        "defaultReasoningEffort": "medium",
    }])
}

#[tokio::test]
async fn persistent_is_sent_only_when_the_model_list_offers_it() {
    let folder = Folder::new();
    let mut setup = open(&folder);
    let new = || NewTask {
        workspace: folder.workspace().to_string_lossy().into_owned(),
        model: Some("gpt-6.3-astra".into()),
        effort: Some("persistent".into()),
        ..NewTask::default()
    };

    // Not listed (an older Codex, or a model without it): never substituted by another level.
    folder.control(json!({ "models": persistent_model(false) }));
    let error = setup.gp.runner.create(new()).await.unwrap_err();
    assert!(error.to_string().contains("推論レベルに対応していません"));
    let models = setup.gp.runner.models(false).await.unwrap();
    assert_eq!(models[0].efforts, ["low", "medium"]);

    // Listed: it can be picked, is the level of the thread and of every turn.
    folder.control(json!({ "models": persistent_model(true) }));
    setup.gp.runner.invalidate_models();
    let models = setup.gp.runner.models(false).await.unwrap();
    assert_eq!(models[0].efforts, ["low", "medium", "persistent"]);
    let task = setup.gp.runner.create(new()).await.unwrap();
    assert_eq!(task["effort"], "persistent");
    let task = task["id"].as_str().unwrap().to_string();
    setup.send(&task, "hello").await;
    assert_eq!(setup.finished(&task).await, "done");
    let start = folder.sent("thread/start").remove(0);
    assert_eq!(start["config"]["model_reasoning_effort"], "persistent");
    assert_eq!(folder.sent("turn/start").remove(0)["effort"], "persistent");
    assert_conforms(&folder);

    // The list advertised persistent but the thread was actually opened at the default.
    folder.control(json!({ "models": persistent_model(true), "startEffort": "medium" }));
    let changed = setup.gp.runner.create(new()).await.unwrap();
    let error = setup
        .gp
        .runner
        .send(changed["id"].as_str().unwrap(), "hello", Vec::new())
        .await;
    assert!(error.unwrap_err().to_string().contains("持続モード"));
    assert_eq!(folder.sent("turn/start").len(), 1);

    // A model that stops listing it cannot send it again.
    folder.control(json!({ "models": persistent_model(false) }));
    setup.gp.runner.invalidate_models();
    let error = setup.gp.runner.send(&task, "again", Vec::new()).await;
    assert!(
        error
            .unwrap_err()
            .to_string()
            .contains("推論レベルに対応していません")
    );
    assert_eq!(folder.sent("turn/start").len(), 1);
}
