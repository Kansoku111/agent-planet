//! Side chats of GP and CL tasks through the WebSocket, with ad-codex's scripted app-server
//! and the fake claude. No model, network or sign-in of the user's is involved; the real
//! codex and claude are never run.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ad_server::server::Running;
use common::{Folder, TOKEN, Window, config, offline, start_config};
use serde_json::{Value, json};

const MARK: &str = "[Agent Desk side chat]";
const COPY: &str = "The conversation above is a copy of that task's conversation.";
const NOTHING_NEW: &str = "(No new activity in the task since your last answer.)";

fn workspace(folder: &Folder) -> PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn lines(file: &Path) -> Vec<Value> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Waits until `done` is true, for what other tasks of the server do after a reply.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what} never happened");
}

fn of(kind: &str, task: &str) -> Value {
    json!({ "kind": kind, "taskId": task })
}

fn question(kind: &str, task: &str, text: &str) -> Value {
    json!({ "kind": kind, "taskId": task, "text": text })
}

/// `side-chats.json` as saved.
fn saved_chats(folder: &Folder) -> Value {
    let file = folder.paths().home.join("side-chats.json");
    serde_json::from_slice(&std::fs::read(file).unwrap_or_default()).unwrap_or(Value::Null)
}

/// Asks, and returns the side chat's turn once it ended.
async fn ask(window: &mut Window, kind: &str, task: &str, text: &str) -> Value {
    answered(window, task, text, question(kind, task, text)).await
}

async fn answered(window: &mut Window, task: &str, text: &str, params: Value) -> Value {
    window.events.clear();
    window.ok("sideChat.send", params).await;
    let frame = window
        .wait_for("the side chat's answer", |frame| {
            frame["event"] == "sideChatTurn"
                && frame["id"] == task
                && frame["turn"]["user"]["text"] == text
                && frame["turn"]["status"] != "running"
        })
        .await;
    window
        .wait_for("the idle side chat", |frame| {
            frame["event"] == "sideChat" && frame["chat"]["running"] == false
        })
        .await;
    frame["turn"].clone()
}

/// Asks with a model picked for the side chat, and returns the turn once it ended.
async fn ask_on(window: &mut Window, kind: &str, task: &str, text: &str, choice: Value) -> Value {
    let mut params = question(kind, task, text);
    params["choice"] = choice;
    answered(window, task, text, params).await
}

/// Sends a question the server must refuse, and returns why.
async fn refused(window: &mut Window, kind: &str, task: &str, choice: Value) -> String {
    let mut params = question(kind, task, "だめ");
    params["choice"] = choice;
    window.request("sideChat.send", params).await.unwrap_err()
}

/// The side chat's model and level.
async fn side_choice(window: &mut Window, kind: &str, task: &str) -> (Value, Value) {
    let got = window.ok("sideChat.get", of(kind, task)).await;
    (got["chat"]["model"].clone(), got["chat"]["effort"].clone())
}

/// ad-codex's scripted app-server, writing what it is sent to `codex.log`.
async fn start_gp(folder: &Folder) -> (Running, Window) {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ad-codex/tests/fake/app-server.mjs"
    );
    let file = |name: &str| folder.0.join(name).to_string_lossy().into_owned();
    let program = ad_codex::Program {
        path: "node".into(),
        args: vec![
            script.into(),
            "--log".into(),
            file("codex.log"),
            "--control".into(),
            file("codex-control.json"),
        ],
    };
    let mut backend = offline();
    backend.codex = Some(Arc::new(move || Ok(program.clone())));
    let desktop = Arc::new(common::FakeDesktop::default());
    let running = start_config(config(folder, "s", TOKEN, backend, None, desktop)).await;
    running.app.gp.account.read().await.unwrap();
    let window = Window::open(&running).await;
    (running, window)
}

/// The parameters of the app's requests to Codex of `method`.
fn sent(folder: &Folder, method: &str) -> Vec<Value> {
    lines(&folder.0.join("codex.log"))
        .into_iter()
        .filter(|entry| entry["in"]["method"] == method)
        .map(|entry| entry["in"]["params"].clone())
        .collect()
}

/// The context the newest question to Codex went with.
fn codex_context(folder: &Folder) -> String {
    let turn = sent(folder, "turn/start").pop().unwrap();
    let first = turn["input"][0].to_string();
    assert!(first.contains(MARK), "{turn}");
    first
}

async fn codex_send(window: &mut Window, task: &str, text: &str) {
    window.events.clear();
    window
        .ok("codex.task.send", json!({ "taskId": task, "text": text }))
        .await;
    window
        .wait_for("a finished Codex turn", |frame| {
            frame["event"] == "codexTurn"
                && frame["taskId"] == task
                && frame["turn"]["status"] != "running"
        })
        .await;
}

async fn codex_task(window: &mut Window, work: &Path) -> String {
    let params = json!({ "workspace": work, "model": "gpt-6-luna", "effort": "low",
        "permissionMode": "danger-full-access" });
    let created = window.ok("codex.task.create", params).await;
    created["task"]["id"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gp_side_chat_asks_a_read_only_copy_of_the_conversation() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let (running, mut window) = start_gp(&folder).await;
    let task = codex_task(&mut window, &work).await;
    codex_send(&mut window, &task, "hello").await;
    let empty = window.ok("sideChat.get", of("codex", &task)).await;
    assert_eq!(empty, json!({ "chat": null, "turns": [] }));

    let turn = ask(&mut window, "codex", &task, "何をした?").await;
    assert_eq!(turn["status"], "done", "{turn}");
    let forked = sent(&folder, "thread/fork");
    assert_eq!(forked.len(), 1);
    assert_eq!(forked[0]["sandbox"], "read-only");
    let context = codex_context(&folder);
    assert!(context.contains(COPY), "{context}");
    assert!(!context.contains("<task_conversation>"), "{context}");
    assert!(!context.contains(NOTHING_NEW), "{context}");
    // The side chat is never listed or told as a task.
    for frame in &window.events {
        let event = frame["event"].as_str().unwrap_or_default();
        assert!(
            !["codexTurn", "codexTask", "notify"].contains(&event),
            "{frame}"
        );
    }
    let got = window.ok("sideChat.get", of("codex", &task)).await;
    assert_eq!(got["chat"]["engine"], "codex");
    assert_eq!(got["chat"]["model"], "gpt-6-luna");
    assert_eq!(got["chat"]["effort"], "low");
    assert_eq!(got["turns"][0]["user"]["text"], "何をした?");
    let reopened = Window::open(&running).await;
    let listed = reopened.hello["codexTasks"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");

    // Later questions carry only what the task did since.
    ask(&mut window, "codex", &task, "ほかには?").await;
    let context = codex_context(&folder);
    assert!(context.contains(NOTHING_NEW), "{context}");
    assert!(!context.contains(COPY), "{context}");
    codex_send(&mut window, &task, "hello again").await;
    ask(&mut window, "codex", &task, "その後は?").await;
    let context = codex_context(&folder);
    assert!(context.contains("<task_activity"), "{context}");
    assert!(context.contains("User: hello again"), "{context}");
    assert!(!context.contains("User: hello\\n"), "{context}");
    assert_eq!(sent(&folder, "thread/fork").len(), 1);

    // Deleting the task deletes its side chat and the copy.
    assert_eq!(running.app.gp.runner.list().len(), 2);
    window
        .ok("codex.task.remove", json!({ "taskId": task }))
        .await;
    eventually("the side chat going", || {
        running.app.gp.runner.list().is_empty() && saved_chats(&folder) == json!({ "chats": {} })
    })
    .await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gp_side_chat_runs_on_the_model_picked_for_it() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let (running, mut window) = start_gp(&folder).await;
    let task = codex_task(&mut window, &work).await;
    codex_send(&mut window, &task, "hello").await;
    let own = || {
        let meta = running.app.gp.runner.meta(&task).unwrap();
        (meta.model, meta.effort)
    };
    let task_own = own();
    let turned = || {
        let turn = sent(&folder, "turn/start").pop().unwrap();
        (turn["model"].clone(), turn["effort"].clone())
    };

    // A pick Codex does not have makes no side chat and no copy.
    let unknown = json!({ "model": "gpt-unknown", "effort": "low" });
    let error = refused(&mut window, "codex", &task, unknown).await;
    assert!(error.contains("利用できません"), "{error}");
    assert!(sent(&folder, "thread/fork").is_empty());
    assert_eq!(running.app.gp.runner.list().len(), 1);
    assert_eq!(
        window.ok("sideChat.get", of("codex", &task)).await,
        json!({ "chat": null, "turns": [] })
    );

    // Picked before the first question: the copy is made for it.
    let high = json!({ "model": "gpt-6.1-sol", "effort": "high" });
    let turn = ask_on(&mut window, "codex", &task, "一", high.clone()).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(sent(&folder, "thread/fork")[0]["model"], "gpt-6.1-sol");
    let on_sol = (json!("gpt-6.1-sol"), json!("high"));
    assert_eq!(turned(), on_sol);
    assert_eq!(side_choice(&mut window, "codex", &task).await, on_sol);

    // Without a pick it keeps it; changed midway, twice, the same conversation goes on.
    ask(&mut window, "codex", &task, "二").await;
    assert_eq!(turned(), on_sol);
    let luna = json!({ "model": "gpt-6-luna", "effort": "medium" });
    for text in ["三", "四"] {
        let turn = ask_on(&mut window, "codex", &task, text, luna.clone()).await;
        assert_eq!(turn["status"], "done", "{turn}");
        assert_eq!(turned(), (json!("gpt-6-luna"), json!("medium")));
    }
    let got = window.ok("sideChat.get", of("codex", &task)).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 4);
    assert_eq!(sent(&folder, "thread/fork").len(), 1);

    // A pick without a level takes the model's own; a refused one changes nothing.
    let unset = json!({ "model": "gpt-6.1-sol", "effort": null });
    let turn = ask_on(&mut window, "codex", &task, "五", unset).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let on_default = (json!("gpt-6.1-sol"), json!("medium"));
    assert_eq!(turned(), on_default);
    for (choice, expected) in [
        (
            json!({ "model": "gpt-6-luna", "effort": "max" }),
            "推論レベル",
        ),
        (
            json!({ "model": null, "effort": "low" }),
            "モデルを選択してください",
        ),
    ] {
        let error = refused(&mut window, "codex", &task, choice).await;
        assert!(error.contains(expected), "{error}");
    }
    assert_eq!(side_choice(&mut window, "codex", &task).await, on_default);
    assert_eq!(own(), task_own);

    // After a reset, a new copy follows the task unless a model is picked.
    window.ok("sideChat.reset", of("codex", &task)).await;
    ask(&mut window, "codex", &task, "六").await;
    assert_eq!(turned(), (json!("gpt-6-luna"), json!("low")));
    window.ok("sideChat.reset", of("codex", &task)).await;
    ask_on(&mut window, "codex", &task, "七", high).await;
    assert_eq!(turned(), on_sol);
    assert_eq!(own(), task_own);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_deletes_the_copies_no_side_chat_names() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let (running, mut window) = start_gp(&folder).await;
    let task = codex_task(&mut window, &work).await;
    codex_send(&mut window, &task, "hello").await;
    ask(&mut window, "codex", &task, "何をした?").await;
    running.stop().await.unwrap();

    // The side chat survives a restart.
    let (running, mut window) = start_gp(&folder).await;
    let got = window.ok("sideChat.get", of("codex", &task)).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 1, "{got}");
    running.stop().await.unwrap();

    // As if the app had ended between making a copy and naming it.
    let file = folder.paths().home.join("side-chats.json");
    std::fs::write(&file, json!({ "chats": {} }).to_string()).unwrap();
    let (running, mut window) = start_gp(&folder).await;
    eventually("the copy going", || running.app.gp.runner.list().len() == 1).await;
    let got = window.ok("sideChat.get", of("codex", &task)).await;
    assert_eq!(got, json!({ "chat": null, "turns": [] }));

    // A list that cannot be read keeps every copy.
    ask(&mut window, "codex", &task, "もう一度").await;
    running.stop().await.unwrap();
    std::fs::write(&file, "broken").unwrap();
    let (running, _window) = start_gp(&folder).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(running.app.gp.runner.list().len(), 2);
    running.stop().await.unwrap();
}

/// CL tasks need the Windows terminal the fake claude runs in.
#[cfg(windows)]
mod claude_code {
    use super::*;
    use common::claude_options;

    /// Cargo builds the example beside the tests' folder.
    fn fake_claude() -> PathBuf {
        let test = std::env::current_exe().unwrap();
        let fake = test
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("examples")
            .join("fake-claude-server.exe");
        assert!(
            fake.is_file(),
            "{} is missing: run `cargo test -p ad-server` (it builds the examples)",
            fake.display()
        );
        fake
    }

    async fn start(folder: &Folder, log: &Path) -> (Running, Window) {
        let desktop = Arc::new(common::FakeDesktop::default());
        let mut config = config(folder, "s", TOKEN, offline(), None, desktop);
        let log = log.to_string_lossy().into_owned();
        config.claude = claude_options(folder, Some(fake_claude()), &[("FAKE_CLAUDE_LOG", &log)]);
        let running = start_config(config).await;
        let window = Window::open(&running).await;
        (running, window)
    }

    /// The arguments of every `claude -p` started.
    fn print_runs(log: &Path) -> Vec<Vec<String>> {
        lines(log)
            .iter()
            .filter_map(|start| {
                let args: Vec<String> =
                    serde_json::from_value(start["args"].clone()).unwrap_or_default();
                args.iter().any(|arg| arg == "-p").then_some(args)
            })
            .collect()
    }

    fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|arg| arg == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    fn sessions(folder: &Folder) -> usize {
        let dir = folder.paths().home.join("side-chat-agents");
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
                    .count()
            })
            .unwrap_or_default()
    }

    /// The reply the fake gives: it echoes what it was sent.
    fn answer(turn: &Value) -> &str {
        turn["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "agent")
            .and_then(|item| item["text"].as_str())
            .unwrap_or_else(|| panic!("no reply: {turn}"))
    }

    /// The task's conversation once its newest turn ended.
    async fn conversation(window: &mut Window, task: &str, turns: usize) -> Value {
        for _ in 0..500 {
            let reply = window
                .ok("terminal.conversation", json!({ "terminalId": task }))
                .await;
            if reply["turns"][turns - 1]["status"] == "done" {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the task never replied");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cl_side_chat_runs_on_the_model_picked_for_it() {
        let folder = Folder::new();
        let work = workspace(&folder);
        let log = folder.0.join("starts.jsonl");
        let (running, mut window) = start(&folder, &log).await;
        let created = window
            .ok(
                "terminal.create",
                json!({ "workspace": work.to_string_lossy() }),
            )
            .await;
        let task = created["terminal"]["id"].as_str().unwrap().to_string();
        let own = json!({ "terminalId": task, "model": "opus", "effort": "high" });
        window.ok("terminal.configure", own).await;
        window
            .ok(
                "terminal.send",
                json!({ "terminalId": task, "text": "調べて" }),
            )
            .await;
        conversation(&mut window, &task, 1).await;
        let shown = window
            .ok("team.claudeAuth", json!({ "workspace": work }))
            .await;
        let confirm = json!({ "workspace": work,
            "confirmation": { "challenge": shown["challenge"] } });
        window.ok("fallback.confirmClaude", confirm).await;
        let flags = || {
            let run = print_runs(&log).pop().unwrap();
            (
                after(&run, "--model").map(str::to_string),
                after(&run, "--effort").map(str::to_string),
            )
        };
        let given = |model: &str, effort: &str| (Some(model.to_string()), Some(effort.to_string()));

        // What cannot be a flag's value never reaches the command line, and nothing is kept.
        for (model, effort, expected) in [
            (
                "--dangerously-skip-permissions",
                "low",
                "このモデルは指定できません",
            ),
            ("a b", "low", "このモデルは指定できません"),
            ("haiku", "huge", "この推論レベルは指定できません"),
        ] {
            let choice = json!({ "model": model, "effort": effort });
            let error = refused(&mut window, "terminal", &task, choice).await;
            assert_eq!(error, expected);
        }
        assert!(print_runs(&log).is_empty());
        assert_eq!(sessions(&folder), 0);

        // Picked before the first question.
        let haiku = json!({ "model": "haiku", "effort": "low" });
        let turn = ask_on(&mut window, "terminal", &task, "一", haiku).await;
        assert_eq!(turn["status"], "done", "{turn}");
        assert_eq!(flags(), given("haiku", "low"));
        assert_eq!(
            side_choice(&mut window, "terminal", &task).await,
            (json!("haiku"), json!("low"))
        );

        // Kept without a pick; changed midway, twice, resuming the same conversation.
        ask(&mut window, "terminal", &task, "二").await;
        assert_eq!(flags(), given("haiku", "low"));
        let second = print_runs(&log).pop().unwrap();
        let copy = after(&second, "--resume").unwrap().to_string();
        let sonnet = json!({ "model": "sonnet", "effort": "max" });
        for text in ["三", "四"] {
            ask_on(&mut window, "terminal", &task, text, sonnet.clone()).await;
            assert_eq!(flags(), given("sonnet", "max"));
            let run = print_runs(&log).pop().unwrap();
            assert_eq!(after(&run, "--resume"), Some(copy.as_str()), "{run:?}");
        }

        // Claude Code's own default is a pick too: no flag.
        let default = json!({ "model": null, "effort": null });
        ask_on(&mut window, "terminal", &task, "五", default).await;
        assert_eq!(flags(), (None, None));
        let broken = json!({ "model": "a;b", "effort": null });
        refused(&mut window, "terminal", &task, broken).await;
        assert_eq!(
            side_choice(&mut window, "terminal", &task).await,
            (Value::Null, Value::Null)
        );
        assert_eq!(sessions(&folder), 1);

        // The task keeps its own, and a new side chat follows it unless picked.
        let reopened = Window::open(&running).await;
        let own = &reopened.hello["terminals"][0];
        assert_eq!(
            (&own["model"], &own["effort"]),
            (&json!("opus"), &json!("high"))
        );
        window.ok("sideChat.reset", of("terminal", &task)).await;
        eventually("the side chat's record going", || sessions(&folder) == 0).await;
        ask(&mut window, "terminal", &task, "六").await;
        assert_eq!(flags(), given("opus", "high"));
        running.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cl_side_chat_continues_a_copy_once_the_sign_in_is_agreed_to() {
        let folder = Folder::new();
        let work = workspace(&folder);
        let log = folder.0.join("starts.jsonl");
        let (running, mut window) = start(&folder, &log).await;
        let created = window
            .ok(
                "terminal.create",
                json!({ "workspace": work.to_string_lossy() }),
            )
            .await;
        let task = created["terminal"]["id"].as_str().unwrap().to_string();
        let session = created["terminal"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        window
            .ok(
                "terminal.send",
                json!({ "terminalId": task, "text": "調べて" }),
            )
            .await;
        conversation(&mut window, &task, 1).await;

        // `claude -p` runs only on a sign-in the user agreed to, and nothing is kept of a
        // refusal.
        let refused = window
            .request("sideChat.send", question("terminal", &task, "何をした?"))
            .await
            .unwrap_err();
        assert_eq!(refused, ad_server::side_copies::CONSENT_REQUIRED);
        assert!(print_runs(&log).is_empty());
        assert_eq!(sessions(&folder), 0);
        let got = window.ok("sideChat.get", of("terminal", &task)).await;
        assert_eq!(got, json!({ "chat": null, "turns": [] }));

        let shown = window
            .ok("team.claudeAuth", json!({ "workspace": work }))
            .await;
        let confirm = json!({ "workspace": work,
            "confirmation": { "challenge": shown["challenge"] } });
        window.ok("fallback.confirmClaude", confirm).await;

        let turn = ask(&mut window, "terminal", &task, "何をした?").await;
        assert_eq!(turn["status"], "done", "{turn}");
        let said = answer(&turn);
        assert!(said.contains(MARK) && said.contains(COPY), "{said}");
        assert!(!said.contains("<task_conversation>"), "{said}");
        assert!(said.ends_with("何をした?"), "{said}");
        // The subscription's limits the run reported reach the windows.
        window
            .wait_for("the limits", |frame| {
                frame["event"] == "claudeLimits"
                    && frame["limits"]["windows"][0]["usedPercent"] == 25.0
            })
            .await;
        // A copy of the task's session, with tools that only read.
        let first = print_runs(&log).pop().unwrap();
        assert_eq!(
            after(&first, "--resume"),
            Some(session.as_str()),
            "{first:?}"
        );
        assert!(first.iter().any(|arg| arg == "--fork-session"), "{first:?}");
        assert_eq!(
            after(&first, "--tools"),
            Some("Read,Glob,Grep,WebSearch,WebFetch")
        );
        assert!(first.iter().any(|arg| arg == "--strict-mcp-config"));
        let copy = after(&first, "--session-id").unwrap().to_string();
        assert_ne!(copy, session);
        let got = window.ok("sideChat.get", of("terminal", &task)).await;
        assert_eq!(got["chat"]["engine"], "claude");
        assert_eq!(got["turns"][0]["user"]["text"], "何をした?");

        // The next question goes on with the copy, and tells what the task did since.
        window
            .ok(
                "terminal.send",
                json!({ "terminalId": task, "text": "直して" }),
            )
            .await;
        conversation(&mut window, &task, 2).await;
        let turn = ask(&mut window, "terminal", &task, "その後は?").await;
        let said = answer(&turn);
        assert!(said.contains("<task_activity"), "{said}");
        assert!(said.contains("User: 直して"), "{said}");
        assert!(!said.contains("User: 調べて"), "{said}");
        let second = print_runs(&log).pop().unwrap();
        assert_eq!(
            after(&second, "--resume"),
            Some(copy.as_str()),
            "{second:?}"
        );
        assert!(!second.iter().any(|arg| arg == "--fork-session"));
        // The task's own conversation is as it was.
        let kept = conversation(&mut window, &task, 2).await;
        assert_eq!(kept["turns"].as_array().unwrap().len(), 2, "{kept}");

        window.ok("sideChat.reset", of("terminal", &task)).await;
        eventually("the side chat's record going", || sessions(&folder) == 0).await;
        ask(&mut window, "terminal", &task, "もう一度").await;
        assert_eq!(sessions(&folder), 1);
        window
            .ok("terminal.remove", json!({ "terminalId": task }))
            .await;
        eventually("the side chat going with its task", || {
            sessions(&folder) == 0 && saved_chats(&folder) == json!({ "chats": {} })
        })
        .await;
        running.stop().await.unwrap();
    }
}
