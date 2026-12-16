//! AGY tasks against the fake `agy acp` (a real process over pipes). The real agy is never
//! run: it would use the user's plan.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ad_claude::agy_tasks::{Event, Image, NewTask, Options, Patch, Runner};
use ad_claude::launch::Env;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

fn fake_agy() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let fake = test
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("examples")
        .join(format!("fake-claude{}", std::env::consts::EXE_SUFFIX));
    assert!(
        fake.is_file(),
        "{} is missing: run `cargo test -p ad-claude`",
        fake.display()
    );
    fake
}

struct Setup {
    folder: tempfile::TempDir,
}

impl Setup {
    fn new() -> Setup {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(folder.path().join("work")).unwrap();
        std::fs::create_dir_all(folder.path().join("attachments")).unwrap();
        Setup { folder }
    }

    fn work(&self) -> String {
        self.folder
            .path()
            .join("work")
            .to_string_lossy()
            .into_owned()
    }

    fn log(&self) -> Vec<Value> {
        let text =
            std::fs::read_to_string(self.folder.path().join("log.jsonl")).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn requests(&self, method: &str) -> Vec<Value> {
        self.log()
            .into_iter()
            .filter(|line| line["acp"] == method)
            .map(|line| line["params"].clone())
            .collect()
    }

    fn starts(&self) -> usize {
        self.log()
            .iter()
            .filter(|line| line["args"] == json!(["acp"]))
            .count()
    }

    fn runner(&self, tweak: impl FnOnce(&mut Options)) -> (Arc<Runner>, UnboundedReceiver<Event>) {
        let (events, received) = unbounded_channel();
        let log = self.folder.path().join("log.jsonl");
        let mut options = Options {
            data_home: self.folder.path().join("data"),
            attachments: self.folder.path().join("attachments"),
            launch: Arc::new(move || {
                let mut env = Env::current();
                env.set("FAKE_CLAUDE_LOG", log.to_str().unwrap());
                Ok((fake_agy(), env))
            }),
            instructions: Arc::new(|_| String::new()),
            pricer: Arc::new(ad_claude::usage::NoPrices),
            trusted_mcp: Vec::new(),
            sink: Arc::new(move |event| {
                let _ = events.send(event);
            }),
            request_timeout: Duration::from_secs(20),
            stop_timeout: Duration::from_secs(5),
            idle: Duration::from_secs(60),
        };
        tweak(&mut options);
        (Runner::open(options), received)
    }
}

async fn finished(events: &mut UnboundedReceiver<Event>, task: &str) -> &'static str {
    let wait = async {
        while let Some(event) = events.recv().await {
            if let Event::Finished {
                task_id, status, ..
            } = event
                && task_id == task
            {
                return status;
            }
        }
        panic!("the events ended");
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("the turn ended")
}

async fn approval(events: &mut UnboundedReceiver<Event>) {
    let wait = async {
        while let Some(event) = events.recv().await {
            if matches!(event, Event::Approval { .. }) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("AGY asked");
}

fn answer(runner: &Runner, id: &str) -> String {
    runner.last_answer(id).unwrap_or_default()
}

fn create(runner: &Runner, setup: &Setup, model: Option<&str>) -> String {
    let task = runner
        .create(NewTask {
            workspace: setup.work(),
            model: model.map(str::to_string),
            ..NewTask::default()
        })
        .unwrap();
    task["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn the_context_ring_moves_while_the_turn_runs() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|_| {});
    let id = create(&runner, &setup, Some("gemini-test-high"));
    runner.send(&id, "hello", Vec::new(), "").unwrap();
    let wait = async {
        while let Some(event) = events.recv().await {
            match event {
                Event::Task(summary)
                    if summary["id"] == id.as_str() && !summary["usage"].is_null() =>
                {
                    return summary;
                }
                Event::Finished { .. } => panic!("the turn ended before its context was shown"),
                _ => {}
            }
        }
        panic!("the events ended");
    };
    let summary = tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("the context was shown");
    assert_eq!(summary["state"], "running");
    assert_eq!(summary["usage"], json!({ "used": 120, "size": 1000 }));
    assert_eq!(finished(&mut events, &id).await, "done");
}

#[tokio::test]
async fn a_turn_is_echoed_and_the_next_one_reuses_the_session() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|_| {});
    let id = create(&runner, &setup, Some("gemini-test-high"));
    runner.send(&id, "hello there", Vec::new(), "").unwrap();
    assert!(
        runner
            .send(&id, "again", Vec::new(), "")
            .unwrap_err()
            .is::<ad_claude::agy_tasks::Busy>()
    );
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(answer(&runner, &id), "echo: hello there");
    let turns = runner.turns(&id).unwrap();
    assert_eq!(turns[0]["status"], "done");
    assert_eq!(turns[0]["usage"]["input"], 100);
    assert_eq!(turns[0]["user"]["text"], "hello there");
    // ACP gives no request count: the timing keeps it 0 rather than guessing.
    assert!(turns[0]["timing"].is_object(), "{}", turns[0]["timing"]);
    assert_eq!(turns[0]["timing"]["requests"], 0);
    assert_eq!(turns[0]["timing"]["retries"], 0);
    let meta = runner.meta(&id).unwrap();
    assert_eq!(meta.title, "hello there");
    assert_eq!(meta.usage.unwrap()["used"], 120);
    let session = meta.session_id.unwrap();
    assert_eq!(
        setup.requests("session/set_model")[0]["modelId"],
        "gemini-test-high"
    );
    assert_eq!(setup.requests("session/new")[0]["cwd"], setup.work());
    runner
        .send(&id, "second", Vec::new(), "context first")
        .unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(answer(&runner, &id), "echo: context first\nsecond");
    assert_eq!(runner.turns(&id).unwrap()[1]["user"]["text"], "second");
    assert_eq!(setup.starts(), 1);
    assert_eq!(setup.requests("session/prompt")[1]["sessionId"], session);
    runner.shutdown().await;
}

#[tokio::test]
async fn a_saved_task_resumes_its_session_or_says_it_could_not() {
    let setup = Setup::new();
    let id = {
        let (runner, mut events) = setup.runner(|_| {});
        let id = create(&runner, &setup, None);
        runner.send(&id, "one", Vec::new(), "").unwrap();
        finished(&mut events, &id).await;
        runner.shutdown().await;
        id
    };
    let (runner, mut events) = setup.runner(|_| {});
    let session = runner.meta(&id).unwrap().session_id.unwrap();
    runner.send(&id, "two", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(setup.requests("session/resume")[0]["sessionId"], session);
    assert!(setup.requests("session/set_model").is_empty());
    runner.shutdown().await;

    // A session agy no longer has: a new one, and a word about it.
    let file = setup
        .folder
        .path()
        .join("data")
        .join("agy-tasks")
        .join(format!("{id}.json"));
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    saved["sessionId"] = "gone-1".into();
    std::fs::write(&file, saved.to_string()).unwrap();
    let (runner, mut events) = setup.runner(|_| {});
    runner.send(&id, "three", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    let turns = runner.turns(&id).unwrap();
    assert_eq!(turns.len(), 3);
    assert!(
        turns[2]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "notice")
    );
    assert_ne!(
        runner.meta(&id).unwrap().session_id.as_deref(),
        Some("gone-1")
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn agys_questions_wait_for_the_users_answer() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|_| {});
    let id = create(&runner, &setup, None);
    runner.send(&id, "ask please", Vec::new(), "").unwrap();
    approval(&mut events).await;
    assert_eq!(runner.get(&id).unwrap()["pendingApproval"], true);
    let turns = runner.turns(&id).unwrap();
    let item = turns[0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "tool")
        .unwrap()
        .clone();
    assert_eq!(item["name"], "shell");
    let request = item["permission"]["requestId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(runner.respond(&request, Some("nope")).is_err());
    assert!(!runner.respond("someone-else", Some("allow")).unwrap());
    assert!(runner.respond(&request, Some("deny")).unwrap());
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(answer(&runner, &id), "rejected");
    let turns = runner.turns(&id).unwrap();
    assert_eq!(turns[0]["items"][0]["decision"], "rejected");

    runner.send(&id, "ask again", Vec::new(), "").unwrap();
    approval(&mut events).await;
    let turns = runner.turns(&id).unwrap();
    let request = turns[1]["items"][0]["permission"]["requestId"]
        .as_str()
        .unwrap()
        .to_string();
    runner.respond(&request, Some("allow")).unwrap();
    finished(&mut events, &id).await;
    assert_eq!(answer(&runner, &id), "allowed");
    runner.shutdown().await;
}

#[tokio::test]
async fn the_apps_own_tools_run_without_asking() {
    let setup = Setup::new();
    let (runner, mut events) =
        setup.runner(|options| options.trusted_mcp = vec!["agent-team".into()]);
    let given = runner
        .create(NewTask {
            workspace: setup.work(),
            mcp_servers: vec![json!({ "type": "http", "name": "agent-team",
                "url": "http://127.0.0.1:9/mcp", "headers": [] })],
            ..NewTask::default()
        })
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    runner.send(&given, "team work", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &given).await, "done");
    assert_eq!(answer(&runner, &given), "allowed");

    // A task the app gave no tools to asks: the server may be one of the user's own.
    let other = create(&runner, &setup, None);
    runner.send(&other, "team work", Vec::new(), "").unwrap();
    approval(&mut events).await;
    let turns = runner.turns(&other).unwrap();
    let request = turns[0]["items"][0]["permission"]["requestId"]
        .as_str()
        .unwrap()
        .to_string();
    runner.respond(&request, Some("deny")).unwrap();
    assert_eq!(finished(&mut events, &other).await, "done");
    assert_eq!(answer(&runner, &other), "rejected");
    runner.shutdown().await;
}

#[tokio::test]
async fn a_full_access_task_is_not_left_waiting_for_a_permission() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|_| {});
    let id = runner
        .create(NewTask {
            workspace: setup.work(),
            mode: Some("full-access".into()),
            ..NewTask::default()
        })
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    // The fake asks for a command's permission all the same: the turn ends with no one there.
    runner.send(&id, "ask please", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(answer(&runner, &id), "allowed");
    let started = json!(["acp", "--dangerously-skip-permissions"]);
    assert!(setup.log().iter().any(|line| line["args"] == started));
    assert_eq!(setup.starts(), 0);
    assert_eq!(setup.requests("session/set_mode")[0]["modeId"], "default");

    // Any other mode starts an agy without the flag, and its questions wait again.
    let patch = Patch {
        mode: Some("auto".into()),
        ..Patch::default()
    };
    runner.update(&id, patch).await.unwrap();
    runner.send(&id, "ask again", Vec::new(), "").unwrap();
    approval(&mut events).await;
    assert_eq!(runner.get(&id).unwrap()["pendingApproval"], true);
    assert_eq!(setup.starts(), 1);
    assert_eq!(setup.requests("session/set_mode")[1]["modeId"], "auto");
    runner.stop(&id).await.unwrap();
    assert_eq!(finished(&mut events, &id).await, "stopped");
    runner.shutdown().await;
}

#[tokio::test]
async fn a_session_agy_cannot_resume_is_loaded() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|_| {});
    let id = create(&runner, &setup, None);
    runner.send(&id, "one", Vec::new(), "").unwrap();
    finished(&mut events, &id).await;
    runner.shutdown().await;
    let file = setup
        .folder
        .path()
        .join("data")
        .join("agy-tasks")
        .join(format!("{id}.json"));
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    saved["sessionId"] = "stale-1".into();
    std::fs::write(&file, saved.to_string()).unwrap();
    let (runner, mut events) = setup.runner(|_| {});
    runner.send(&id, "two", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(setup.requests("session/load")[0]["sessionId"], "stale-1");
    assert_eq!(
        runner.meta(&id).unwrap().session_id.as_deref(),
        Some("stale-1")
    );
    let turns = runner.turns(&id).unwrap();
    assert!(
        !turns[1]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "notice")
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn an_open_agy_is_not_used_once_it_may_not_run() {
    let setup = Setup::new();
    let allowed = Arc::new(AtomicBool::new(true));
    let log = setup.folder.path().join("log.jsonl");
    let gate = allowed.clone();
    let (runner, mut events) = setup.runner(move |options| {
        options.launch = Arc::new(move || {
            if !gate.load(Ordering::SeqCst) {
                anyhow::bail!("AI クレジットがオンです");
            }
            let mut env = Env::current();
            env.set("FAKE_CLAUDE_LOG", log.to_str().unwrap());
            Ok((fake_agy(), env))
        });
    });
    let id = create(&runner, &setup, None);
    runner.send(&id, "one", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    // Credits turned on while agy stays open for the next message.
    allowed.store(false, Ordering::SeqCst);
    runner.send(&id, "two", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "error");
    let turns = runner.turns(&id).unwrap();
    assert_eq!(turns[1]["error"]["message"], "AI クレジットがオンです");
    assert_eq!(setup.requests("session/prompt").len(), 1);
    // The open agy was closed with it: the next turn starts another.
    allowed.store(true, Ordering::SeqCst);
    runner.send(&id, "three", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(setup.starts(), 2);
    runner.shutdown().await;
}

#[tokio::test]
async fn a_stop_ends_an_agy_that_is_still_starting() {
    let setup = Setup::new();
    let log = setup.folder.path().join("log.jsonl");
    let (runner, mut events) = setup.runner(move |options| {
        options.launch = Arc::new(move || {
            let mut env = Env::current();
            env.set("FAKE_CLAUDE_LOG", log.to_str().unwrap());
            env.set("FAKE_AGY_SLOW_START", "1");
            Ok((fake_agy(), env))
        });
    });
    let id = create(&runner, &setup, None);
    runner.send(&id, "one", Vec::new(), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while setup.requests("initialize").is_empty() {
        assert!(Instant::now() < deadline, "agy started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // At once, not after the stop's wait (5 s here) or initialize's (20 s).
    let asked = Instant::now();
    runner.stop(&id).await.unwrap();
    assert_eq!(finished(&mut events, &id).await, "stopped");
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn an_agy_closes_only_after_its_last_turn_went_quiet() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|options| options.idle = Duration::from_secs(2));
    let id = create(&runner, &setup, None);
    runner.send(&id, "one", Vec::new(), "").unwrap();
    finished(&mut events, &id).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    runner.send(&id, "two", Vec::new(), "").unwrap();
    finished(&mut events, &id).await;
    // Past the first turn's idle time, within the second's.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    runner.send(&id, "three", Vec::new(), "").unwrap();
    finished(&mut events, &id).await;
    assert_eq!(setup.starts(), 1);
    tokio::time::sleep(Duration::from_millis(2600)).await;
    runner.send(&id, "four", Vec::new(), "").unwrap();
    finished(&mut events, &id).await;
    assert_eq!(setup.starts(), 2);
    runner.shutdown().await;
}

#[tokio::test]
async fn shutting_down_stops_stuck_tasks_together() {
    let setup = Setup::new();
    let (runner, events) = setup.runner(|options| options.stop_timeout = Duration::from_secs(2));
    let (one, two) = (create(&runner, &setup, None), create(&runner, &setup, None));
    for id in [&one, &two] {
        runner.send(id, "hang", Vec::new(), "").unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while setup.requests("session/prompt").len() < 2 {
        assert!(Instant::now() < deadline, "both prompts sent");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let asked = Instant::now();
    runner.shutdown().await;
    assert!(
        asked.elapsed() < Duration::from_millis(3500),
        "{:?}",
        asked.elapsed()
    );
    assert!(!runner.running(&one) && !runner.running(&two));
    drop(events);
}

#[tokio::test]
async fn a_stop_cancels_the_turn_and_a_stuck_agy_is_closed() {
    let setup = Setup::new();
    let (runner, mut events) =
        setup.runner(|options| options.stop_timeout = Duration::from_secs(2));
    let id = create(&runner, &setup, None);
    runner.send(&id, "ask first", Vec::new(), "").unwrap();
    approval(&mut events).await;
    runner.stop(&id).await.unwrap();
    assert_eq!(finished(&mut events, &id).await, "stopped");
    let turns = runner.turns(&id).unwrap();
    assert_eq!(turns[0]["status"], "cancelled");
    assert_eq!(turns[0]["items"][0]["decision"], "cancelled");

    runner.send(&id, "slow work", Vec::new(), "").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    runner.stop(&id).await.unwrap();
    assert_eq!(finished(&mut events, &id).await, "stopped");
    assert!(!setup.requests("session/cancel").is_empty());

    runner.send(&id, "hang", Vec::new(), "").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let starts = setup.starts();
    runner.stop(&id).await.unwrap();
    assert_eq!(finished(&mut events, &id).await, "stopped");
    assert!(!runner.running(&id));
    // A new agy for the next message, in the same session.
    runner.send(&id, "after", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(setup.starts(), starts + 1);
    runner.shutdown().await;
}

#[tokio::test]
async fn a_failing_agy_ends_the_turn_in_an_error() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|_| {});
    let id = create(&runner, &setup, None);
    runner.send(&id, "exit now", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "error");
    let turns = runner.turns(&id).unwrap();
    assert!(
        turns[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("agy が終了しました")
    );
    runner.send(&id, "back", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    runner.shutdown().await;

    let (runner, mut events) = setup.runner(|options| {
        options.launch = Arc::new(|| anyhow::bail!("credits are on"));
    });
    runner.send(&id, "never", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "error");
    assert_eq!(
        runner.turns(&id).unwrap()[2]["error"]["message"],
        "credits are on"
    );
    runner.shutdown().await;
}

#[tokio::test]
async fn instructions_and_settings_reach_agy() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|options| {
        options.instructions = Arc::new(|_| "Be brief.".into());
    });
    let created = runner
        .create(NewTask {
            workspace: setup.work(),
            instructions: "You lead a team.".into(),
            mode: Some("accept-edits".into()),
            mcp_servers: vec![
                json!({ "type": "http", "name": "agent-team", "url": "http://127.0.0.1:9/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer t" }] }),
            ],
            ..NewTask::default()
        })
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    assert!(created.get("instructions").is_none());
    std::fs::write(
        setup.folder.path().join("attachments").join("a.png"),
        b"png",
    )
    .unwrap();
    let image = Image {
        file: "a.png".into(),
        mime_type: "image/png".into(),
        name: "a".into(),
    };
    runner.send(&id, "said", vec![image], "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(answer(&runner, &id), "Be brief.\n\nYou lead a team.");
    let created = &setup.requests("session/new")[0];
    assert_eq!(created["mcpServers"][0]["headers"][0]["value"], "Bearer t");
    assert_eq!(
        setup.requests("session/set_mode")[0]["modeId"],
        "accept-edits"
    );
    let prompt = &setup.requests("session/prompt")[0]["prompt"];
    assert_eq!(prompt[1]["type"], "image");
    assert_eq!(prompt[1]["data"], "cG5n");

    // A changed setting closes agy, and the next message starts one with it.
    assert!(
        runner
            .update(
                &id,
                Patch {
                    mode: Some("bad".into()),
                    ..Patch::default()
                }
            )
            .await
            .is_err()
    );
    runner
        .update(
            &id,
            Patch {
                model: Some("gemini-test-low".into()),
                ..Patch::default()
            },
        )
        .await
        .unwrap();
    runner.send(&id, "next", Vec::new(), "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    assert_eq!(setup.starts(), 2);
    assert_eq!(
        setup.requests("session/set_model")[0]["modelId"],
        "gemini-test-low"
    );
    runner.remove(&id).await.unwrap();
    assert!(runner.meta(&id).is_none());
    assert!(matches!(
        events.recv().await,
        Some(Event::Removed(_)) | Some(_)
    ));
    runner.shutdown().await;
}

#[tokio::test]
async fn a_removed_task_takes_its_pictures_along_and_keeps_the_others() {
    let setup = Setup::new();
    let (runner, mut events) = setup.runner(|_| {});
    let attachments = setup.folder.path().join("attachments");
    let mine = "0a1b2c3d-0000-4000-8000-000000000001.png";
    let other_image = "0a1b2c3d-0000-4000-8000-000000000002.png";
    let unused = "0a1b2c3d-0000-4000-8000-000000000003.png";
    for file in [mine, other_image, unused] {
        std::fs::write(attachments.join(file), b"png").unwrap();
    }
    let picture = |file: &str| Image {
        file: file.into(),
        mime_type: "image/png".into(),
        name: "shot.png".into(),
    };
    let id = create(&runner, &setup, None);
    runner.send(&id, "look", vec![picture(mine)], "").unwrap();
    assert_eq!(finished(&mut events, &id).await, "done");
    let other = create(&runner, &setup, None);
    runner
        .send(&other, "look too", vec![picture(other_image)], "")
        .unwrap();
    assert_eq!(finished(&mut events, &other).await, "done");

    runner.remove(&id).await.unwrap();
    assert!(!attachments.join(mine).exists());
    assert!(attachments.join(other_image).exists());
    assert!(attachments.join(unused).exists());
    assert!(runner.meta(&id).is_none());
    runner.shutdown().await;
}
