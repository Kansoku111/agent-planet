//! Runs without a terminal against the fake claude (as real processes over pipes), with the
//! check of the sign-in before them. The real claude is never run.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ad_claude::auth::{AUTH_REQUIRED, Auth, Confirmation, LOGGED_OUT, Mode};
use ad_claude::headless::{
    Cli, Extras, NewSession, Runner, RunnerEvent, RunnerOptions, Waits, worker_args,
};
use ad_claude::launch::Env;
use ad_claude::manager::{Environment, FindClaude};
use ad_claude::usage::NoPrices;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

/// Cargo builds the example beside the tests' folder.
fn fake_claude() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let fake = test
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("examples")
        .join(format!("fake-claude{}", std::env::consts::EXE_SUFFIX));
    assert!(
        fake.is_file(),
        "{} is missing: run `cargo test -p ad-claude` (it builds the examples)",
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
        Setup { folder }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// Only what the fake needs, and nothing of the user's Claude Code. `extra` is added.
    fn environment(&self, extra: &[(&str, &str)]) -> Environment {
        let kept = ["SystemRoot", "PATH", "TEMP", "TMP"];
        let mut pairs: Vec<(String, String)> = kept
            .iter()
            .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
            .collect();
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        pairs.push(("CLAUDE_CONFIG_DIR".into(), text(self.path("claude"))));
        pairs.push(("FAKE_CLAUDE_LOG".into(), text(self.path("starts.jsonl"))));
        // As if the app were started from a Claude Code session.
        pairs.push(("CLAUDECODE".into(), "1".into()));
        pairs.push(("CLAUDE_CODE_SESSION_ID".into(), "outer".into()));
        pairs.extend(
            extra
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        Arc::new(move || Env::from_pairs(pairs.clone()))
    }

    fn find(&self) -> FindClaude {
        let fake = fake_claude();
        Arc::new(move |_: &Env| Some(fake.clone()))
    }

    fn options(&self, waits: Waits) -> RunnerOptions {
        RunnerOptions {
            dir: self.path("runs"),
            environment: self.environment(&[]),
            find_claude: self.find(),
            find_agy: self.find(),
            pricer: Arc::new(NoPrices),
            preflight: None,
            waits,
        }
    }

    /// The `-p` runs the fake was started for, oldest first.
    fn starts(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("starts.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|start| start["args"][0] != "auth")
            .collect()
    }

    fn session(&self, runner: &Runner) -> String {
        let new = NewSession {
            workspace: self.path("work").to_string_lossy().into_owned(),
            model: Some("haiku".into()),
            effort: Some("low".into()),
            args: worker_args(false, "手順"),
            ..NewSession::default()
        };
        runner.create(new).id
    }

    fn agy_session(&self, runner: &Runner) -> String {
        let new = NewSession {
            cli: Cli::Agy,
            workspace: self.path("work").to_string_lossy().into_owned(),
            model: Some("gemini-x".into()),
            args: ad_claude::agy::worker_args(true),
            instructions: "手順".into(),
            ..NewSession::default()
        };
        runner.create(new).id
    }
}

type Events = UnboundedReceiver<RunnerEvent>;

async fn next(events: &mut Events) -> RunnerEvent {
    tokio::time::timeout(Duration::from_secs(30), events.recv())
        .await
        .expect("no event")
        .expect("the runner is gone")
}

/// The next ended turn, as (status, reply, error).
async fn finished(events: &mut Events) -> (String, String, Option<String>) {
    loop {
        if let RunnerEvent::Finished { report, .. } = next(events).await {
            let status = serde_json::to_value(report.status).unwrap();
            return (
                status.as_str().unwrap().to_string(),
                report.text,
                report.error,
            );
        }
    }
}

/// Waits until the running turn shows an item of `kind`, or Claude Code has started.
async fn wait_for(events: &mut Events, wanted: impl Fn(&RunnerEvent) -> bool) {
    while !wanted(&next(events).await) {}
}

fn started(event: &RunnerEvent) -> bool {
    matches!(event, RunnerEvent::Session(session) if session.model_in_use.is_some())
}

fn item_types(turn: &Value) -> Vec<&str> {
    turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn turns_run_one_after_another_in_one_conversation() {
    let setup = Setup::new();
    let (runner, mut events) = Runner::load(setup.options(Waits::default())).unwrap();
    let id = setup.session(&runner);
    let missing = runner.run("nobody", "x", Extras::default());
    assert_eq!(
        missing.unwrap_err().to_string(),
        "このセッションは見つかりません"
    );

    let summary = runner.run(&id, "こんにちは", Extras::default()).unwrap();
    assert_eq!(summary.state, "running");
    assert!(runner.busy());
    let busy = runner.run(&id, "x", Extras::default());
    assert!(busy.unwrap_err().to_string().contains("作業中"));
    assert!(runner.set_args(&id, Vec::new()).is_err());
    let mut limits = None;
    let report = loop {
        match next(&mut events).await {
            RunnerEvent::RateLimits(value) => limits = Some(value),
            RunnerEvent::Finished { report, score, .. } => {
                // No price is known: unknown, never free.
                assert_eq!((score.priced, score.unpriced), (0, 1));
                break report;
            }
            _ => {}
        }
    };
    assert_eq!(report.text, "echo: こんにちは");
    assert_eq!(report.error, None);
    assert_eq!(limits.unwrap()["windows"][0]["usedPercent"], 25.0);
    assert!(!runner.busy());
    let turns = runner.turns(&id).unwrap();
    assert_eq!(turns[0]["status"], "done");
    assert_eq!(turns[0]["usage"]["output"], 20);
    assert_eq!(item_types(&turns[0]), ["agent"]);

    // The next turn resumes the conversation, with tools and pictures along.
    runner.set_args(&id, worker_args(true, "実装")).unwrap();
    // The prefix goes before the text (the fake acts on the first word it gets).
    let extras = Extras {
        prefix: "tool".into(),
        ..Extras::default()
    };
    runner.run(&id, "ファイルは？", extras).unwrap();
    let (status, text, _) = finished(&mut events).await;
    assert_eq!((status.as_str(), text.as_str()), ("done", "one file"));
    let turn = runner.turns(&id).unwrap().pop().unwrap();
    assert_eq!(turn["user"]["text"], "ファイルは？");
    assert_eq!(item_types(&turn), ["thought", "tool", "agent"]);
    assert_eq!(turn["items"][1]["output"], "a.txt");

    let starts = setup.starts();
    let args: Vec<&str> = starts[0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    let session = runner.get(&id).unwrap().session_id;
    assert_eq!(args[..3], ["--session-id", &session, "-p"]);
    let flags = args.join(" ");
    assert!(
        flags.contains("--permission-prompts none --model haiku --effort low"),
        "{flags}"
    );
    assert!(flags.contains("--tools Read,Glob,Grep,WebSearch,WebFetch"));
    assert_eq!(starts[1]["args"][0], "--resume");
    assert_eq!(starts[1]["args"][1], session.as_str());
    assert!(!starts[1]["args"].to_string().contains("--tools"));
    // The markers of the session the app was started from are not passed on.
    assert!(starts[0]["env"].get("CLAUDECODE").is_none());
    assert!(starts[0]["env"].get("CLAUDE_CODE_SESSION_ID").is_none());

    // Saved: the next start of the app has the same sessions and scores.
    runner.flush().await;
    let (again, _events) = Runner::load(setup.options(Waits::default())).unwrap();
    assert_eq!(again.get(&id).unwrap().state, "idle");
    assert_eq!(
        again.get(&id).unwrap().score,
        runner.get(&id).unwrap().score
    );
    assert_eq!(again.turns(&id).unwrap(), runner.turns(&id).unwrap());
}

#[tokio::test]
async fn a_message_added_to_a_running_turn_reaches_it() {
    let setup = Setup::new();
    let (runner, mut events) = Runner::load(setup.options(Waits::default())).unwrap();
    let id = setup.session(&runner);
    assert!(!runner.steer(&id, "no turn runs"));
    runner.run(&id, "steer", Extras::default()).unwrap();
    // Added before Claude Code has started: it goes in behind the prompt.
    assert!(runner.steer(&id, "ついでに音量も"));
    let (_, text, _) = finished(&mut events).await;
    assert_eq!(text, "got: ついでに音量も");
    let turn = runner.turns(&id).unwrap().pop().unwrap();
    assert_eq!(item_types(&turn), ["steer", "agent"]);
    assert!(!runner.steer(&id, "too late"));

    // One it never reads: the turn waits for it a while, then says so.
    let waits = Waits {
        steer_grace: Duration::from_millis(300),
        ..Waits::default()
    };
    let (runner, mut events) = Runner::load(setup.options(waits)).unwrap();
    runner
        .run(&id, "ignore-steer 500", Extras::default())
        .unwrap();
    wait_for(&mut events, started).await;
    assert!(runner.steer(&id, "届かない指示"));
    let (status, text, _) = finished(&mut events).await;
    assert_eq!(
        (status.as_str(), text.as_str()),
        ("done", "done without it")
    );
    let turn = runner.turns(&id).unwrap().pop().unwrap();
    let notice = turn["items"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(notice["type"], "notice", "{turn}");
}

#[tokio::test]
async fn work_in_the_background_is_waited_for() {
    let setup = Setup::new();
    let waits = Waits {
        wake_grace: Duration::from_millis(300),
        ..Waits::default()
    };
    let (runner, mut events) = Runner::load(setup.options(waits)).unwrap();
    let id = setup.session(&runner);
    runner
        .run(&id, "background 300", Extras::default())
        .unwrap();
    // No work in the turn that followed: it adds to the report.
    assert_eq!(finished(&mut events).await.1, "started\n\nfinished");
    runner
        .run(&id, "background-quiet 300", Extras::default())
        .unwrap();
    assert_eq!(finished(&mut events).await.1, "started");

    let waits = Waits {
        background: Duration::from_millis(300),
        ..Waits::default()
    };
    let (runner, mut events) = Runner::load(setup.options(waits)).unwrap();
    runner.run(&id, "background 0", Extras::default()).unwrap();
    let (status, text, _) = finished(&mut events).await;
    assert_eq!(status, "done");
    assert!(text.ends_with("止まった作業: npm test）"), "{text}");

    // A watch holds the process past a closed input: it is asked to stop.
    let waits = Waits {
        watch: Duration::from_millis(300),
        ..Waits::default()
    };
    let (runner, mut events) = Runner::load(setup.options(waits)).unwrap();
    runner.run(&id, "watch", Extras::default()).unwrap();
    let (status, text, _) = finished(&mut events).await;
    assert_eq!(status, "done");
    assert!(
        text.starts_with("report") && text.ends_with("止まった作業: log watch）"),
        "{text}"
    );

    let waiting = |event: &RunnerEvent| matches!(event, RunnerEvent::Turn { turn, .. } if turn["background"].is_array());
    let left = "started\n\n（終わっていないバックグラウンドの作業は止めました: npm test）";

    // A stop while it only waits keeps the answer.
    let (runner, mut events) = Runner::load(setup.options(Waits::default())).unwrap();
    runner.run(&id, "background 0", Extras::default()).unwrap();
    wait_for(&mut events, waiting).await;
    assert_eq!(runner.waiting(&id)[0].label, "npm test");
    assert!(runner.stop(&id));
    let (status, text, _) = finished(&mut events).await;
    assert_eq!((status.as_str(), text.as_str()), ("done", left));

    // So does the app's end, which nobody hears of: the next start tells it, once.
    runner.run(&id, "background 0", Extras::default()).unwrap();
    wait_for(&mut events, waiting).await;
    runner.shutdown().await;
    let (again, _events) = Runner::load(setup.options(Waits::default())).unwrap();
    let turn = again.turns(&id).unwrap().pop().unwrap();
    assert_eq!(
        (turn["status"].as_str(), turn.get("background")),
        (Some("done"), None)
    );
    let Some(RunnerEvent::Finished { report, .. }) = again.take_unheard(&id) else {
        panic!("the answer is kept");
    };
    assert_eq!(report.text, left);
    assert!(again.take_unheard(&id).is_none());
}

#[tokio::test]
async fn stops_and_failures_end_the_turn_and_say_why() {
    let setup = Setup::new();
    let (runner, mut events) = Runner::load(setup.options(Waits::default())).unwrap();
    let id = setup.session(&runner);
    runner.run(&id, "hang", Extras::default()).unwrap();
    wait_for(&mut events, started).await;
    let asked = std::time::Instant::now();
    assert!(runner.stop(&id));
    assert_eq!(finished(&mut events).await.0, "cancelled");
    assert!(
        asked.elapsed() < Duration::from_secs(4),
        "{:?}",
        asked.elapsed()
    );
    assert!(!runner.stop(&id));

    runner.run(&id, "crash", Extras::default()).unwrap();
    let (status, _, error) = finished(&mut events).await;
    assert_eq!(status, "error");
    let error = error.unwrap();
    assert_eq!(
        error,
        "Claude Code が終了しました（終了コード 3）\nfake crash"
    );
    let turn = runner.turns(&id).unwrap().pop().unwrap();
    assert_eq!(turn["error"], json!({ "message": error }));

    runner.run(&id, "fail", Extras::default()).unwrap();
    assert_eq!(finished(&mut events).await.2.as_deref(), Some("boom"));

    runner.run(&id, "deny", Extras::default()).unwrap();
    let denials = loop {
        if let RunnerEvent::Finished { report, .. } = next(&mut events).await {
            break report.denials;
        }
    };
    assert_eq!(denials[0]["tool_name"], "Bash");
}

#[tokio::test]
async fn the_apps_end_and_deleting_end_the_runs() {
    let setup = Setup::new();
    let (runner, mut events) = Runner::load(setup.options(Waits::default())).unwrap();
    let id = setup.session(&runner);
    let other = setup.session(&runner);
    runner.run(&id, "hang", Extras::default()).unwrap();
    wait_for(&mut events, started).await;
    runner.run(&other, "hang", Extras::default()).unwrap();
    assert!(runner.remove(&other));
    assert!(runner.get(&other).is_none());
    // Its run still ends, and its file is not written again.
    assert_eq!(finished(&mut events).await.0, "cancelled");

    runner.shutdown().await;
    assert!(!runner.busy());
    assert!(runner.run(&id, "x", Extras::default()).is_err());
    // The app's end is not reported: the next start shows the cut off turn.
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, RunnerEvent::Finished { .. }), "{event:?}");
    }
    assert!(!setup.path("runs").join(format!("{other}.json")).exists());
    let (again, _events) = Runner::load(setup.options(Waits::default())).unwrap();
    let turn = again.turns(&id).unwrap().pop().unwrap();
    assert!(
        turn["error"]["message"]
            .as_str()
            .unwrap()
            .contains("途中で止まりました"),
        "{turn}"
    );
    // Claude Code had started: the next run resumes the conversation.
    let (runner, mut events) = (again, _events);
    runner.run(&id, "after", Extras::default()).unwrap();
    assert_eq!(finished(&mut events).await.1, "echo: after");
    assert_eq!(setup.starts().last().unwrap()["args"][0], "--resume");
}

#[tokio::test]
async fn a_turn_starts_only_after_the_user_confirmed_how_it_is_paid() {
    let setup = Setup::new();
    let work = setup.path("work");
    let consent = setup.path("claude-auth-consent.json");
    let auth = |extra: &[(&str, &str)]| {
        Arc::new(Auth::load(
            consent.clone(),
            setup.environment(extra),
            setup.find(),
        ))
    };
    let checked = |auth: &Arc<Auth>| {
        let mut options = setup.options(Waits::default());
        options.preflight = Some(auth.preflight());
        Runner::load(options).unwrap()
    };

    let subscription = auth(&[]);
    let (runner, mut events) = checked(&subscription);
    let id = setup.session(&runner);
    runner.run(&id, "hello", Extras::default()).unwrap();
    let (status, _, error) = finished(&mut events).await;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("error", Some(AUTH_REQUIRED))
    );
    assert!(setup.starts().is_empty(), "nothing billable started");

    let inspected = subscription.inspect(&work).await;
    assert_eq!(inspected.descriptor.mode, Mode::Subscription);
    assert!(!inspected.confirmed);
    let confirmation = Confirmation {
        challenge: inspected.challenge.unwrap(),
        acknowledge_unknown: false,
    };
    // A challenge is for the folder it showed.
    assert!(
        subscription
            .confirm(&setup.path("claude"), &confirmation)
            .await
            .is_err()
    );
    subscription.confirm(&work, &confirmation).await.unwrap();
    let again = subscription.confirm(&work, &confirmation).await;
    assert_eq!(again.unwrap_err().to_string(), AUTH_REQUIRED, "only once");
    assert_eq!(subscription.problem(&work).await, None);
    runner.run(&id, "hello", Extras::default()).unwrap();
    assert_eq!(finished(&mut events).await.1, "echo: hello");

    // Remembered across starts; another way of paying needs its own confirmation.
    assert!(auth(&[]).inspect(&work).await.confirmed);
    let key = json!({ "loggedIn": true, "authMethod": "api_key", "apiProvider": "firstParty" });
    let billed = auth(&[("FAKE_CLAUDE_AUTH", &key.to_string())]);
    let inspected = billed.inspect(&work).await;
    assert_eq!(
        (inspected.descriptor.mode, inspected.confirmed),
        (Mode::Api, false)
    );
    assert_eq!(billed.problem(&work).await.as_deref(), Some(AUTH_REQUIRED));

    // An unknown way needs its risk named.
    let strange = json!({ "loggedIn": true, "authMethod": "sso", "apiProvider": "firstParty" });
    let unknown = auth(&[("FAKE_CLAUDE_AUTH", &strange.to_string())]);
    let challenge = unknown.inspect(&work).await.challenge.unwrap();
    let mut confirmation = Confirmation {
        challenge,
        acknowledge_unknown: false,
    };
    assert!(unknown.confirm(&work, &confirmation).await.is_err());
    confirmation.acknowledge_unknown = true;
    unknown.confirm(&work, &confirmation).await.unwrap();
    assert_eq!(unknown.problem(&work).await, None);

    let out = json!({ "loggedIn": false });
    let logged_out = auth(&[
        ("FAKE_CLAUDE_AUTH", &out.to_string()),
        ("FAKE_CLAUDE_AUTH_EXIT", "1"),
    ]);
    assert_eq!(logged_out.inspect(&work).await.challenge, None);
    assert_eq!(logged_out.problem(&work).await.as_deref(), Some(LOGGED_OUT));
}

#[tokio::test]
async fn the_speed_of_a_reply_is_shown_while_it_arrives_and_kept_with_the_turn() {
    let setup = Setup::new();
    let (runner, mut events) = Runner::load(setup.options(Waits::default())).unwrap();
    let id = setup.session(&runner);

    // The rates shown while the turn ran, and the turn as it ended.
    async fn measured(runner: &Runner, events: &mut Events, id: &str) -> (Vec<Value>, Value) {
        let mut shown = Vec::new();
        let mut last = Value::Null;
        loop {
            match next(events).await {
                RunnerEvent::Speed { turn_id, speed, .. } => {
                    assert_eq!(turn_id, runner.turns(id).unwrap().last().unwrap()["id"]);
                    shown.push(serde_json::to_value(speed).unwrap());
                }
                RunnerEvent::Turn { turn, .. } => last = turn,
                RunnerEvent::Finished { .. } => return (shown, last),
                _ => {}
            }
        }
    }

    runner.run(&id, "stream", Extras::default()).unwrap();
    let (shown, turn) = measured(&runner, &mut events, &id).await;
    assert!(
        shown.iter().any(|speed| speed["state"] == "streaming"),
        "{shown:?}"
    );
    assert_eq!(turn["outputSpeed"]["state"], "done", "{turn}");
    assert!(turn["outputSpeed"]["tokensPerSecond"].as_f64().unwrap() > 10.0);
    // The streamed reply also carries the received time breakdown.
    let timing = &turn["timing"];
    assert_eq!(timing["requests"], 1, "{turn}");
    assert!(timing["ttftMs"].as_u64().is_some(), "{turn}");
    assert!(timing["generationMs"].as_u64().unwrap() >= 1_000, "{turn}");
    runner.flush().await;
    let saved = std::fs::read_to_string(setup.path("runs").join(format!("{id}.json"))).unwrap();
    assert!(saved.contains("tokensPerSecond"));

    // A reply that ends in a tool call leaves no speed.
    runner.run(&id, "stream-tool", Extras::default()).unwrap();
    let (shown, turn) = measured(&runner, &mut events, &id).await;
    assert_eq!(shown.last(), Some(&Value::Null), "{shown:?}");
    assert_eq!(turn.get("outputSpeed"), None, "{turn}");
}

#[tokio::test]
async fn checks_of_the_sign_in_asked_together_run_once_and_a_started_one_is_not_joined() {
    let setup = Setup::new();
    let work = setup.path("work");
    let auth = Arc::new(Auth::load(
        setup.path("auth.json"),
        setup.environment(&[("FAKE_CLAUDE_AUTH_WAIT_MS", "500")]),
        setup.find(),
    ));
    let asked = || {
        std::fs::read_to_string(setup.path("starts.jsonl"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let (first, second, third) = tokio::join!(
        auth.problem(&work),
        auth.problem(&work),
        auth.inspect(&work)
    );
    assert_eq!(
        (first.as_deref(), second.as_deref(), third.confirmed),
        (Some(AUTH_REQUIRED), Some(AUTH_REQUIRED), false)
    );
    assert_eq!(asked(), 1);
    // Each of them gets its own challenge to answer.
    let (one, two) = tokio::join!(auth.inspect(&work), auth.inspect(&work));
    assert_ne!(one.challenge, two.challenge);
    assert_eq!(asked(), 2);

    // While a check shown to the user runs, another to show joins it, but a check before
    // work starts its own.
    let running = tokio::spawn({
        let (auth, work) = (auth.clone(), work.clone());
        async move { auth.inspect(&work).await }
    });
    for _ in 0..600 {
        if asked() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(asked(), 3, "the shown check started");
    let (shown, guarded) = tokio::join!(auth.inspect(&work), auth.problem(&work));
    assert!(shown.challenge.is_some());
    assert_eq!(guarded.as_deref(), Some(AUTH_REQUIRED));
    running.await.unwrap();
    assert_eq!(asked(), 4);
}

#[tokio::test]
async fn an_agy_session_resumes_its_conversation_and_takes_its_instructions_once() {
    let setup = Setup::new();
    let (runner, mut events) = Runner::load(setup.options(Waits::default())).unwrap();
    let id = setup.agy_session(&runner);
    runner.run(&id, "こんにちは", Extras::default()).unwrap();
    // AGY would take it as a turn of its own: the caller keeps it for the next one.
    assert!(!runner.steer(&id, "追加"));
    let (status, text, error) = finished(&mut events).await;
    assert_eq!((status.as_str(), error), ("done", None));
    assert_eq!(text, "echo: 手順\n\nこんにちは");
    let session = runner.get(&id).unwrap();
    assert_eq!(session.cli, Cli::Agy);
    assert_eq!(session.model_in_use.as_deref(), Some("gemini-x"));

    runner.run(&id, "続き", Extras::default()).unwrap();
    let (_, text, _) = finished(&mut events).await;
    assert_eq!(text, "echo: 続き");
    let starts = setup.starts();
    let args =
        |at: usize| -> Vec<String> { serde_json::from_value(starts[at]["args"].clone()).unwrap() };
    assert!(!args(0).contains(&"--conversation".to_string()));
    assert!(args(0).contains(&"--dangerously-skip-permissions".to_string()));
    let second = args(1);
    let at = second
        .iter()
        .position(|arg| arg == "--conversation")
        .unwrap();
    assert_eq!(second[at + 1], session.session_id);

    runner.run(&id, "fail now", Extras::default()).unwrap();
    let (status, _, error) = finished(&mut events).await;
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("error", Some("fake failure"))
    );
    let turns = runner.turns(&id).unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0]["usage"]["requests"], 1);
    assert_eq!(turns[0]["items"][0]["text"], "echo: 手順\n\nこんにちは");
}
