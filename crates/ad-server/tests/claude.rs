//! Claude Code tasks through the server, with the fake claude in the Windows terminal. Its
//! hooks run the real `ad-server` executable, which reports to the server under test. The real
//! claude is never run and nothing of the user's Claude Code is read.
#![cfg(windows)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use ad_builtin_mcp::history::HistoryStore;
use ad_server::backend::BackendOptions;
use ad_server::server::{self, Running, ServerConfig};
use common::{Folder, TOKEN, Window, claude_options, offline};
use serde_json::{Value, json};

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

/// Where the fake writes what it was started with.
fn start_log(folder: &Folder) -> PathBuf {
    folder.0.join("starts.jsonl")
}

fn starts(folder: &Folder) -> Vec<Value> {
    std::fs::read_to_string(start_log(folder))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Waits until the fake has written `text` as the user's message to a conversation file. Claude
/// Code writes the prompt after its UserPromptSubmit hook, which is what marks the task working,
/// so a restart right then can come before there is anything to resume.
async fn recorded(folder: &Folder, text: &str) {
    let wanted = format!("\"content\":{}", json!(text));
    let projects = folder.0.join("claude").join("projects");
    for _ in 0..500 {
        let found = std::fs::read_dir(&projects)
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|project| {
                std::fs::read_dir(project.path())
                    .into_iter()
                    .flatten()
                    .flatten()
            })
            .any(|file| {
                std::fs::read_to_string(file.path()).is_ok_and(|content| content.contains(&wanted))
            });
        if found {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the fake did not write {text:?} to its conversation");
}

/// Waits for the fake's `count`th start.
async fn started(folder: &Folder, count: usize) {
    for _ in 0..500 {
        if starts(folder).len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("Claude Code did not start {count} times");
}

/// A server whose CL tasks run the fake claude.
async fn serve(folder: &Folder) -> Running {
    serve_with(folder, offline()).await
}

async fn serve_with(folder: &Folder, backend: BackendOptions) -> Running {
    let log = start_log(folder).to_string_lossy().into_owned();
    let config = ServerConfig {
        paths: folder.paths(),
        web_dist: folder.0.join("ui"),
        dev: false,
        code_stamp: "stamp".into(),
        token: TOKEN.into(),
        backend,
        setup: None,
        desktop: std::sync::Arc::new(common::FakeDesktop::default()),
        user: ad_server::config::UserFolders {
            home: Some(folder.0.join("user")),
            agents: Some(folder.0.join("user").join(".agents")),
        },
        claude: claude_options(folder, Some(fake_claude()), &[("FAKE_CLAUDE_LOG", &log)]),
        ops: ad_server::ops::OpsOptions::offline(),
    };
    server::start(config, server::bind(0, 1).await.unwrap()).unwrap()
}

/// The screen's text without escape sequences and spaces (a serialized screen may move the
/// cursor over blanks instead of writing them).
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            if !ch.is_whitespace() && !ch.is_control() {
                out.push(ch);
            }
            continue;
        }
        match chars.next() {
            // A control sequence ends with a letter or a mark.
            Some('[') => {
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            // A title ends with BEL or ESC \.
            Some(']') => {
                while let Some(ch) = chars.next() {
                    if ch == '\u{7}' || (ch == '\u{1b}' && chars.next().is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

const SIZE: (u16, u16) = (100, 30);

fn size() -> Value {
    json!({ "cols": SIZE.0, "rows": SIZE.1 })
}

/// Waits until the task's screen shows `text`, as a window that opens it sees it.
async fn shows(window: &mut Window, id: &str, text: &str) {
    let wanted = plain(text);
    let mut screen = String::new();
    for _ in 0..750 {
        let reply = window
            .ok(
                "terminal.attach",
                json!({ "terminalId": id, "size": size() }),
            )
            .await;
        screen = plain(reply["snapshot"].as_str().unwrap());
        if screen.contains(&wanted) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the screen never showed {text:?}: {screen:?}");
}

/// The next report of the task that `found` accepts. An earlier report still waiting to be
/// read can match too: clear the events before the action waited for.
async fn terminal_where(
    window: &mut Window,
    what: &str,
    id: &str,
    found: impl Fn(&Value) -> bool,
) -> Value {
    let frame = window
        .wait_for(what, |frame| {
            frame["event"] == "terminal"
                && frame["terminal"]["id"] == id
                && found(&frame["terminal"])
        })
        .await;
    frame["terminal"].clone()
}

async fn notice(window: &mut Window, kind: &str, id: &str) -> Value {
    window
        .wait_for(kind, |frame| {
            frame["event"] == "notify" && frame["kind"] == kind && frame["threadId"] == id
        })
        .await
}

async fn send(window: &mut Window, id: &str, text: &str) {
    // Reports from before say nothing about this message.
    window.events.clear();
    let sent = window
        .ok("terminal.send", json!({ "terminalId": id, "text": text }))
        .await;
    assert_eq!(sent, json!({ "sent": true }));
}

async fn dialog(window: &mut Window, id: &str, found: impl Fn(&Value) -> bool) -> Value {
    let mut dialog = Value::Null;
    for _ in 0..500 {
        let reply = window
            .ok("terminal.dialog", json!({ "terminalId": id }))
            .await;
        dialog = reply["dialog"].clone();
        if !dialog.is_null() && found(&dialog) {
            return dialog;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no such dialog: {dialog}");
}

async fn busy(running: &Running) -> bool {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://127.0.0.1:{}/api/ping", running.port);
    let ping = client.get(url).send().await.unwrap().bytes().await.unwrap();
    serde_json::from_slice::<Value>(&ping).unwrap()["busy"] == true
}

/// The `mcpServers` a start gave Claude Code, if it gave any.
fn given_mcp(start: &Value) -> Option<Value> {
    let args = start["args"].as_array().unwrap();
    let at = args.iter().position(|arg| arg == "--mcp-config")?;
    let file = std::fs::read(args[at + 1].as_str().unwrap()).unwrap();
    Some(serde_json::from_slice::<Value>(&file).unwrap()["mcpServers"].take())
}

fn server_names(servers: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = servers
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    names
}

/// ad-codex's scripted app-server in place of Codex: no model, network or sign-in files. It
/// writes what it is sent to `codex.log`.
fn scripted_codex(folder: &Folder) -> BackendOptions {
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
    backend.codex = Some(std::sync::Arc::new(move || Ok(program.clone())));
    backend
}

/// How often the app has asked Codex for the account's allowance.
fn allowance_reads(folder: &Folder) -> usize {
    std::fs::read_to_string(folder.0.join("codex.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["in"]["method"] == "account/rateLimits/read")
        .count()
}

/// A new task whose Claude Code has reported its session.
async fn create(window: &mut Window, work: &Path) -> String {
    let created = window
        .ok(
            "terminal.create",
            json!({ "workspace": work, "size": size() }),
        )
        .await;
    let id = created["terminal"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["terminal"]["state"], "running");
    // SessionStart came through `ad-server claude-hook`.
    terminal_where(window, "SessionStart", &id, |t| {
        t["modelInUse"] == "claude-fake"
    })
    .await;
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_code_task_is_run_shown_and_answered_through_the_window() {
    let folder = Folder::new();
    let work = folder.0.join("作業 フォルダ");
    std::fs::create_dir_all(&work).unwrap();
    let running = serve(&folder).await;
    let mut window = Window::open(&running).await;
    assert_eq!(window.hello["terminals"], json!([]));
    assert_eq!(window.hello["app"]["codeModeConsented"], false);

    let id = create(&mut window, &work).await;
    let id = id.as_str();
    // The folder joined the projects.
    let settings = window
        .wait_for("settings", |frame| frame["event"] == "settings")
        .await;
    assert_eq!(settings["settings"]["workspaces"][0], json!(work));
    let attached = window
        .ok(
            "terminal.attach",
            json!({ "terminalId": id, "size": size() }),
        )
        .await;
    assert_eq!(attached["size"], size());
    assert_eq!(attached["terminal"]["id"], id);
    shows(&mut window, id, "mode: new").await;

    // A message: its output reaches the attached window, its turn is reported.
    send(&mut window, id, "こんにちは").await;
    window
        .wait_for("output", |frame| {
            frame["event"] == "termData" && frame["terminalId"] == id
        })
        .await;
    let finished = notice(&mut window, "turn-finished", id).await;
    assert_eq!(finished["terminal"], true);
    assert!(finished.get("status").is_none(), "{finished}");
    shows(&mut window, id, "echo: こんにちは").await;
    let watch = json!({ "terminalId": id, "epoch": null, "since": 0, "watch": true });
    let chat = window.ok("terminal.conversation", watch).await;
    assert_eq!(chat["reset"], true, "{chat}");
    assert_eq!(chat["turns"][0]["user"]["text"], "こんにちは", "{chat}");
    assert_eq!(
        chat["turns"][0]["items"][0]["text"], "echo: こんにちは",
        "{chat}"
    );
    assert!(chat["file"].as_str().unwrap().ends_with(".jsonl"), "{chat}");
    // The watching chat hears of the next change.
    send(&mut window, id, "again").await;
    window
        .wait_for("conversation change", |frame| {
            frame["event"] == "termConversation" && frame["terminalId"] == id
        })
        .await;
    notice(&mut window, "turn-finished", id).await;
    let since = json!({ "terminalId": id, "epoch": chat["epoch"], "since": chat["rev"] });
    let more = window.ok("terminal.conversation", since).await;
    assert_eq!(more["reset"], false, "{more}");

    // AskUserQuestion, answered in chat.
    send(&mut window, id, "ask").await;
    let asked = notice(&mut window, "approval-needed", id).await;
    assert_eq!(asked["terminal"], true);
    let question = dialog(&mut window, id, |_| true).await;
    assert_eq!(question["questions"][0]["header"], "Color", "{question}");
    let both =
        json!({ "terminalId": id, "dialogId": question["dialogId"], "key": null, "text": "x" });
    let refused = window.request("terminal.respond", both).await;
    assert_eq!(refused.unwrap_err(), "回答の操作を一つ指定してください");
    let answer = json!({ "terminalId": id, "dialogId": question["dialogId"],
        "answers": { "どの色が好みですか？": "Blue" } });
    let answered = window.ok("terminal.answer", answer).await;
    assert_eq!(answered, json!({ "answered": true }));
    notice(&mut window, "turn-finished", id).await;
    shows(&mut window, id, "answered: Blue").await;

    // Cancelled in the terminal instead: Claude Code ends the question hook, whose closed
    // connection gives the question up.
    send(&mut window, id, "ask").await;
    notice(&mut window, "approval-needed", id).await;
    window.events.clear();
    window
        .ok(
            "terminal.input",
            json!({ "terminalId": id, "data": "\u{1b}" }),
        )
        .await;
    terminal_where(&mut window, "idle after the cancel", id, |t| {
        t["activity"] == "idle"
    })
    .await;
    let gone = window
        .ok("terminal.dialog", json!({ "terminalId": id }))
        .await;
    assert_eq!(gone, json!({ "dialog": null }));

    // An approval on screen, answered by its number.
    send(&mut window, id, "approve").await;
    notice(&mut window, "approval-needed", id).await;
    let approval = dialog(&mut window, id, |dialog| {
        dialog["options"].as_array().is_some_and(|o| o.len() == 2)
    })
    .await;
    let stale = json!({ "terminalId": id, "key": "1", "label": "Yes", "dialogId": "old" });
    assert!(window.request("terminal.choose", stale).await.is_err());
    let choice = json!({ "terminalId": id, "key": "1", "label": "Yes",
        "dialogId": approval["dialogId"] });
    let chosen = window.ok("terminal.choose", choice).await;
    assert_eq!(chosen, json!({ "chosen": "1" }));
    notice(&mut window, "turn-finished", id).await;
    shows(&mut window, id, "approved").await;

    // A working task keeps the app busy until it is stopped with Esc.
    send(&mut window, id, "work").await;
    terminal_where(&mut window, "working", id, |t| t["activity"] == "running").await;
    assert!(busy(&running).await);
    window.events.clear();
    window
        .ok("terminal.interrupt", json!({ "terminalId": id }))
        .await;
    terminal_where(&mut window, "idle", id, |t| t["activity"] == "idle").await;
    assert!(!busy(&running).await);

    // The history search (ad-builtin-mcp) reads this app's list and the conversation.
    let claude_home = Some(folder.0.join("claude"));
    let workspace = work.to_string_lossy().into_owned();
    let history = HistoryStore::new(&folder.paths().home, &workspace, claude_home);
    running.app.claude.flush().await;
    let found = history.search(&json!({ "query": "こんにちは" })).unwrap();
    assert_eq!(
        found["results"][0]["session_id"],
        format!("terminal:{id}"),
        "{found}"
    );

    // Turned on now, the desktop tool is given to the next start. The fake runs no server.
    let first = given_mcp(&starts(&folder)[0]).unwrap();
    assert_eq!(server_names(&first), ["imagegen"], "on by default");
    let on = |settings: &mut ad_config::Settings| {
        settings.desktop_tool = true;
        Ok(())
    };
    running.app.backend.settings.mutate(on).unwrap();
    let server = PathBuf::from(env!("CARGO_BIN_EXE_ad-server"));
    running.app.builtin_mcp.enable(server.clone());

    // A model: the idle Claude Code starts again on the same conversation.
    let choose = json!({ "terminalId": id, "model": "haiku", "effort": "low" });
    let configured = window.ok("terminal.configure", choose).await;
    assert_eq!(configured["terminal"]["model"], "haiku");
    shows(&mut window, id, "mode: resumed").await;
    shows(&mut window, id, "model: haiku").await;
    let started = starts(&folder);
    assert_eq!(started.len(), 2, "{started:?}");
    assert_eq!(started[1]["args"][0], "--resume");
    assert_eq!(started[1]["env"]["AGENT_DESK_TERMINAL_ID"], id);
    let hook_url = format!("http://127.0.0.1:{}/api/terminal-hook", running.port);
    assert_eq!(
        started[1]["env"]["AGENT_DESK_TERMINAL_HOOK"],
        hook_url.as_str()
    );
    let desktop = json!({ "type": "stdio", "command": server,
        "args": ["mcp", "desktop", "--home", folder.paths().home], "env": {} });
    let second = given_mcp(&started[1]).unwrap();
    assert_eq!(server_names(&second), ["desktop", "imagegen"]);
    assert_eq!(second["desktop"], desktop);
    assert_ne!(
        second["imagegen"], first["imagegen"],
        "a new address per start"
    );
    let wrong = json!({ "terminalId": id, "model": 5 });
    let refused = window.request("terminal.configure", wrong).await;
    assert_eq!(refused.unwrap_err(), "このモデルは指定できません");

    // A file from the window is typed into the terminal as its path.
    terminal_where(&mut window, "the new session", id, |t| {
        t["modelInUse"] == "haiku" && t["state"] == "running"
    })
    .await;
    let upload = json!({ "name": "memo.txt", "mimeType": "text/plain", "data": "aGVsbG8=" });
    let saved = window.ok("attachment.add", upload).await;
    let insert = json!({ "terminalId": id, "file": saved["file"] });
    let inserted = window.ok("terminal.insertFile", insert).await;
    assert_eq!(inserted, json!({ "inserted": true }));
    shows(&mut window, id, "memo.txt").await;
    let missing = json!({ "terminalId": id, "file": "../server.json" });
    let refused = window.request("terminal.insertFile", missing).await;
    assert_eq!(refused.unwrap_err(), "添付ファイルが見つかりません");

    // Names, the skills picker, stop, start again and delete.
    let rename = json!({ "terminalId": id, "title": "名前", "pinned": true });
    let renamed = window.ok("terminal.update", rename).await;
    assert_eq!(renamed["terminal"]["title"], "名前");
    assert_eq!(renamed["terminal"]["pinned"], true);
    let skills = window
        .ok("terminal.skills", json!({ "terminalId": id }))
        .await;
    assert_eq!(skills, json!({ "skills": [] }));
    let unknown = window
        .request("terminal.skills", json!({ "terminalId": "x" }))
        .await;
    assert_eq!(unknown.unwrap_err(), "Claude Code タスクが見つかりません");
    window.events.clear();
    window
        .ok("terminal.stop", json!({ "terminalId": id }))
        .await;
    terminal_where(&mut window, "the stop", id, |t| t["state"] == "exited").await;
    let restarted = window
        .ok(
            "terminal.restart",
            json!({ "terminalId": id, "size": size() }),
        )
        .await;
    assert_eq!(restarted["terminal"]["state"], "running");
    window
        .wait_for("a cleared screen", |frame| {
            frame["event"] == "termReset" && frame["terminalId"] == id
        })
        .await;
    let removed = window
        .ok("terminal.remove", json!({ "terminalId": id }))
        .await;
    assert_eq!(removed, json!({ "removed": true }));
    window
        .wait_for("the removal", |frame| {
            frame["event"] == "terminalRemoved" && frame["terminalId"] == id
        })
        .await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_question_does_not_hold_up_quitting_and_the_task_resumes() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let running = serve(&folder).await;
    let mut window = Window::open(&running).await;
    let id = create(&mut window, &work).await;
    send(&mut window, &id, "ask").await;
    notice(&mut window, "approval-needed", &id).await;
    let started = std::time::Instant::now();
    running.stop().await.unwrap();
    // Neither the held request nor the process is waited out.
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );

    let running = serve(&folder).await;
    let mut window = Window::open(&running).await;
    let saved = &window.hello["terminals"][0];
    assert_eq!(saved["id"], id.as_str(), "{saved}");
    assert_eq!(saved["state"], "stopped", "{saved}");
    shows(&mut window, &id, "mode: resumed").await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_the_restart_cut_off_starts_again_with_a_message_to_go_on() {
    use ad_server::ops::update::resume::{self, Cut, Kind};

    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let running = serve(&folder).await;
    let mut window = Window::open(&running).await;
    let idle = create(&mut window, &work).await;
    let id = create(&mut window, &work).await;
    send(&mut window, &id, "work").await;
    terminal_where(&mut window, "working", &id, |t| t["activity"] == "running").await;
    recorded(&folder, "work").await;
    // Only the task in the middle of a turn.
    assert_eq!(
        resume::working(&running.app),
        vec![Cut {
            kind: Kind::Terminal,
            id: id.clone()
        }]
    );
    resume::record(&running.app);
    running.stop().await.unwrap();

    let cut = resume::take(&folder.paths().home, true);
    let running = serve(&folder).await;
    let mut window = Window::open(&running).await;
    resume::continue_all(running.app.clone(), cut).await;
    started(&folder, 3).await;
    let start = starts(&folder).pop().unwrap();
    let args = start["args"].as_array().unwrap();
    assert!(args.iter().any(|arg| arg == "--resume"), "{start}");
    assert_eq!(args.last().and_then(Value::as_str), Some(resume::TEXT));
    shows(&mut window, &id, "mode: resumed").await;
    let summary = running.app.claude.summary(&idle).unwrap();
    assert_eq!(summary.state, ad_claude::manager::RunState::Stopped);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_code_task_draws_pictures_for_as_long_as_it_runs() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let running = serve_with(&folder, scripted_codex(&folder)).await;
    let mut window = Window::open(&running).await;
    // Signed in to Codex: the allowance is read anew after turns.
    running.app.gp.account.read().await.unwrap();
    assert!(running.app.gp.account.current().signed_in);
    let id = create(&mut window, &work).await;

    let servers = given_mcp(&starts(&folder)[0]).unwrap();
    let entry = &servers["imagegen"];
    assert_eq!(entry["type"], "http");
    // Longer than the five minutes a drawing may take.
    let limit = u128::from(entry["timeout"].as_u64().unwrap());
    assert!(
        limit > ad_codex::images::TURN_TIMEOUT.as_millis(),
        "{limit}"
    );
    let url = entry["url"].as_str().unwrap().to_string();
    let base = format!("http://127.0.0.1:{}/mcp/", running.port);
    let grant = url.strip_prefix(&base).unwrap().to_string();
    let headers = serde_json::from_value(entry["headers"].clone()).unwrap();
    let transport = ad_mcp::McpTransport::Http { url, headers };
    let cancel = tokio_util::sync::CancellationToken::new();
    let client =
        ad_mcp::McpServer::start(ad_mcp::McpServerConfig::new("imagegen", transport), &cancel)
            .await
            .unwrap();
    let drawn = client
        .call_tool(
            "generate_image",
            json!({ "prompt": "a blue bird" }),
            &cancel,
        )
        .await
        .unwrap();
    assert_ne!(drawn["isError"], true, "{drawn}");
    // Into the task's own folder.
    assert!(work.join("generated-images/a-blue-bird.png").is_file());

    // The end of a turn reads the allowance (after a moment, once per burst).
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = allowance_reads(&folder);
    send(&mut window, &id, "こんにちは").await;
    notice(&mut window, "turn-finished", &id).await;
    for _ in 0..500 {
        if allowance_reads(&folder) > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(allowance_reads(&folder) > before);

    // The process ends: its address stops working and the file holding its token is gone.
    let args = starts(&folder)[0]["args"].clone();
    let args = args.as_array().unwrap();
    let at = args.iter().position(|arg| arg == "--mcp-config").unwrap();
    let file = PathBuf::from(args[at + 1].as_str().unwrap());
    assert!(file.is_file());
    window.events.clear();
    window
        .ok("terminal.stop", json!({ "terminalId": id }))
        .await;
    terminal_where(&mut window, "the stop", &id, |t| t["state"] == "exited").await;
    assert!(
        !running.app.builtin_mcp.http.revoke(&grant),
        "still granted"
    );
    assert!(!file.exists());
    client.shutdown().await;

    // Switched off, the next start gets no server.
    let off = json!({ "patch": { "imageTool": false } });
    window.ok("settings.update", off).await;
    let restart = json!({ "terminalId": id, "size": size() });
    window.ok("terminal.restart", restart).await;
    shows(&mut window, &id, "mode: resumed").await;
    assert_eq!(given_mcp(&starts(&folder)[1]), None);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_code_task_sends_its_subagents_to_codex_when_the_settings_say_so() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let running = serve_with(&folder, scripted_codex(&folder)).await;
    let mut window = Window::open(&running).await;
    running.app.gp.account.read().await.unwrap();
    let patch = json!({ "patch": { "subagentRoutes": { "cl":
        { "target": "gp", "model": "codex:gpt-6-luna", "effort": "low" } } } });
    window.ok("settings.update", patch).await;
    let id = create(&mut window, &work).await;

    let start = &starts(&folder)[0];
    let args: Vec<&str> = start["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    // Claude Code's own subagents would run on another model than the chosen one.
    let off = args
        .iter()
        .position(|arg| *arg == "--disallowedTools")
        .unwrap();
    assert_eq!(args[off + 1], "Agent,Task");
    let entry = given_mcp(start).unwrap()["agent-desk-subagent"].clone();
    assert_eq!(entry["timeout"], 21_600_000);
    let url = entry["url"].as_str().unwrap().to_string();
    let grant = url.rsplit('/').next().unwrap().to_string();
    let headers = serde_json::from_value(entry["headers"].clone()).unwrap();
    let transport = ad_mcp::McpTransport::Http { url, headers };
    let cancel = tokio_util::sync::CancellationToken::new();
    let config = ad_mcp::McpServerConfig::new("agent-desk-subagent", transport);
    let client = ad_mcp::McpServer::start(config, &cancel).await.unwrap();
    let reply = client
        .call_tool("subagent", json!({ "prompt": "hello" }), &cancel)
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    assert_eq!(
        reply["content"][0]["text"],
        "Ran on: Codex gpt-6-luna (reasoning low)\n\nHello from the fake."
    );
    let list = window.ok("subagents.list", json!({ "threadId": id })).await;
    assert_eq!(list["subagents"][0]["status"], "done", "{list}");
    assert_eq!(list["subagents"][0]["modelName"], "Codex gpt-6-luna");

    // The address ends with the process, the panel with the task.
    client.shutdown().await;
    window
        .ok("terminal.stop", json!({ "terminalId": id }))
        .await;
    terminal_where(&mut window, "the stop", &id, |t| t["state"] == "exited").await;
    assert!(
        !running.app.builtin_mcp.http.revoke(&grant),
        "still granted"
    );
    window.events.clear();
    window
        .ok("terminal.remove", json!({ "terminalId": id }))
        .await;
    for _ in 0..500 {
        let list = window.ok("subagents.list", json!({ "threadId": id })).await;
        if list["subagents"] == json!([]) {
            running.stop().await.unwrap();
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the removed task's subagents stayed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_code_task_runs_a_custom_model_as_its_orchestrator() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let running = serve_with(&folder, scripted_codex(&folder)).await;
    let mut window = Window::open(&running).await;
    running.app.gp.account.read().await.unwrap();
    let patch = json!({ "patch": { "customModelsBase": [], "customModels": [{
        "id": "pair", "name": "Pair", "orchestrator": "claude:haiku", "orchestratorEffort": "high",
        "worker": "codex:gpt-6-luna", "workerEffort": "low", "maxCalls": 1 }] } });
    window.ok("settings.update", patch).await;
    let created = window
        .ok(
            "terminal.create",
            json!({ "workspace": work, "size": size(), "custom": "custom:pair" }),
        )
        .await;
    let id = created["terminal"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["terminal"]["custom"], "custom:pair");
    assert_eq!(created["terminal"]["model"], "haiku");
    // The fake writes what it was started with once it runs.
    started(&folder, 1).await;
    let start = &starts(&folder)[0];
    let args: Vec<&str> = start["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let after = |flag: &str| args[args.iter().position(|arg| *arg == flag).unwrap() + 1];
    assert_eq!(after("--model"), "haiku");
    assert_eq!(after("--effort"), "high");
    // The worker is its only way to delegate.
    assert_eq!(after("--disallowedTools"), "Agent,Task");
    let told = std::fs::read_to_string(after("--append-system-prompt-file")).unwrap();
    assert!(told.contains("orchestrator of a custom model"), "{told}");
    assert!(told.contains("mcp__agent-desk-worker__worker"), "{told}");
    let servers = given_mcp(start).unwrap();
    assert!(servers["agent-desk-subagent"].is_null(), "{servers}");
    let entry = servers["agent-desk-worker"].clone();
    assert_eq!(entry["timeout"], 21_600_000);
    let url = entry["url"].as_str().unwrap().to_string();
    let headers = serde_json::from_value(entry["headers"].clone()).unwrap();
    let transport = ad_mcp::McpTransport::Http { url, headers };
    let cancel = tokio_util::sync::CancellationToken::new();
    let config = ad_mcp::McpServerConfig::new("agent-desk-worker", transport);
    let client = ad_mcp::McpServer::start(config, &cancel).await.unwrap();
    assert_eq!(client.tools()[0].name, "worker");
    let brief = json!({ "goal": "Say hello.", "steps": ["hello"] });
    let reply = client
        .call_tool("worker", brief.clone(), &cancel)
        .await
        .unwrap();
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    for wanted in [
        "Worker call 1 of 1 (0 left).",
        "Ran on: Codex gpt-6-luna (reasoning low)",
        "## Changed files",
    ] {
        assert!(text.contains(wanted), "{wanted}: {text}");
    }
    let reply = client.call_tool("worker", brief, &cancel).await.unwrap();
    assert!(reply.to_string().contains("used up"), "{reply}");
    let list = window.ok("subagents.list", json!({ "threadId": id })).await;
    assert_eq!(list["subagents"][0]["modelName"], "Codex gpt-6-luna");
    client.shutdown().await;
    // The next task starts as the same custom model.
    window
        .ok("terminal.stop", json!({ "terminalId": id }))
        .await;
    terminal_where(&mut window, "the stop", &id, |t| t["state"] == "exited").await;
    let next = window
        .ok(
            "terminal.create",
            json!({ "workspace": work, "size": size() }),
        )
        .await;
    assert_eq!(next["terminal"]["custom"], "custom:pair", "{next}");
    // A model chosen on its own ends the custom model.
    let other = next["terminal"]["id"].as_str().unwrap().to_string();
    started(&folder, 2).await;
    let plain = window
        .ok(
            "terminal.configure",
            json!({ "terminalId": other, "model": "sonnet" }),
        )
        .await;
    assert!(plain["terminal"]["custom"].is_null(), "{plain}");
    assert_eq!(plain["terminal"]["model"], "sonnet");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_way_claude_code_is_paid_is_shown_and_confirmed() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let running = serve(&folder).await;
    let mut window = Window::open(&running).await;
    let ask = json!({ "workspace": work });
    let shown = window.ok("team.claudeAuth", ask.clone()).await;
    assert_eq!(
        shown["descriptor"],
        json!({ "version": 1, "mode": "subscription", "authMethod": "claude.ai",
            "apiProvider": "firstParty" })
    );
    assert_eq!(shown["confirmed"], false);
    let unconfirmed = window.request("claude.confirmAuth", ask.clone()).await;
    assert_eq!(unconfirmed.unwrap_err(), ad_claude::auth::AUTH_REQUIRED);
    let confirm = json!({ "workspace": work,
        "confirmation": { "challenge": shown["challenge"] } });
    let confirmed = window.ok("claude.confirmAuth", confirm).await;
    assert_eq!(confirmed, json!({ "confirmed": true }));
    let saved = folder.paths().home.join("claude-auth-consent.json");
    let saved: Value = serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
    assert_eq!(saved["accepted"][0]["descriptor"]["mode"], "subscription");
    let again = window.ok("team.claudeAuth", ask).await;
    assert_eq!(again["confirmed"], true);

    let relative = window
        .request("team.claudeAuth", json!({ "workspace": "work" }))
        .await;
    assert_eq!(relative.unwrap_err(), "作業フォルダが見つかりません");
    let team = json!({ "workspace": work, "teamId": "x" });
    let team = window.request("team.claudeAuth", team).await;
    assert_eq!(team.unwrap_err(), "チームが見つかりません");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_hook_paths_take_only_a_tasks_own_reports() {
    let folder = Folder::new();
    let running = serve(&folder).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = |path: &str| format!("http://127.0.0.1:{}{path}", running.port);
    let report = json!({ "id": "x", "secret": "y", "event": {}, "input": {} }).to_string();
    for (path, accepted, max) in [
        ("/api/terminal-hook", 403, 256 * 1024),
        ("/api/terminal-question", 204, 1024 * 1024),
    ] {
        let get = client.get(url(path)).send().await.unwrap();
        assert_eq!(get.status().as_u16(), 405, "{path}");
        let post = client.post(url(path)).body(report.clone()).send();
        assert_eq!(post.await.unwrap().status().as_u16(), accepted, "{path}");
        let large = client.post(url(path)).body(vec![b' '; max + 1]).send();
        assert_eq!(large.await.unwrap().status().as_u16(), 413, "{path}");
        let foreign = client
            .post(url(path))
            .header("host", "example.com")
            .body(report.clone());
        assert_eq!(foreign.send().await.unwrap().status().as_u16(), 421);
    }
    running.stop().await.unwrap();
}
