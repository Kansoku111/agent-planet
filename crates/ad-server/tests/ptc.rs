//! PTC tasks (`toolMode: "ptc"`) through the WebSocket, with a scripted model that calls `js`.
//! The engine (ptc/engine) and the sandbox are real; no model is called. Skipped when Node or
//! the engine's packages are missing.

mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Usage,
};
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use async_trait::async_trait;
use common::{Folder, TOKEN, Window, serve_with};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

const MODEL: &str = r#"["local-llm","scripted"]"#;

enum Step {
    Text(&'static str),
    Js(Value),
}

#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<Vec<Message>>>,
    offered: Mutex<Vec<Vec<String>>>,
    systems: Mutex<Vec<String>>,
    tool_texts: Mutex<Vec<String>>,
}

impl Script {
    fn new() -> Arc<Self> {
        Arc::new(Script::default())
    }

    fn push(&self, steps: impl IntoIterator<Item = Step>) {
        self.steps.lock().unwrap().extend(steps);
    }

    /// The text of the last tool result the model was sent.
    fn last_result(&self) -> String {
        let seen = self.seen.lock().unwrap();
        seen.last()
            .unwrap()
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::ToolResult(result) => Some(texts(&result.content)),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// The text of the last user message the model was sent.
    fn last_user(&self) -> String {
        let seen = self.seen.lock().unwrap();
        seen.last()
            .unwrap()
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User(user) => Some(texts(&user.content)),
                _ => None,
            })
            .unwrap_or_default()
    }
}

fn texts(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn reply(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        content,
        provider: "local-llm".into(),
        model: "scripted".into(),
        usage: Usage {
            input: 100,
            output: 10,
            ..Usage::default()
        },
        stop_reason,
        error: None,
        provider_state: None,
        timestamp: ad_core::now_ms(),
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "local-llm"
    }

    async fn stream(
        &self,
        _model: &ModelRef,
        context: &Context,
        _options: &StreamOptions,
        _cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        self.systems
            .lock()
            .unwrap()
            .push(context.system_prompt.clone());
        self.offered
            .lock()
            .unwrap()
            .push(context.tools.iter().map(|tool| tool.name.clone()).collect());
        if let Some(js) = context.tools.iter().find(|tool| tool.name == "js") {
            self.tool_texts.lock().unwrap().push(js.description.clone());
        }
        let call = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(context.messages.clone());
            seen.len()
        };
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Text("（台本の終わり）"));
        let events = match step {
            Step::Text(text) => vec![
                StreamEvent::Start,
                StreamEvent::Done {
                    message: reply(vec![ContentBlock::text(text)], StopReason::Stop),
                },
            ],
            Step::Js(arguments) => {
                let id = format!("call-{call}");
                vec![
                    StreamEvent::Start,
                    StreamEvent::Done {
                        message: reply(
                            vec![ContentBlock::ToolCall {
                                id,
                                name: "js".into(),
                                arguments,
                            }],
                            StopReason::ToolUse,
                        ),
                    },
                ]
            }
        };
        Ok(futures::stream::iter(events).boxed())
    }
}

struct ScriptSetup(Arc<Script>);

impl Setup for ScriptSetup {
    fn catalog(&self) -> Value {
        json!({ "providers": { "local-llm": "ローカル LLM" }, "effortsByModel": {},
            "fallbackEfforts": [], "models": [{ "value": MODEL, "provider": "local-llm",
            "id": "scripted", "name": "scripted", "description": null }] })
    }

    fn select(&self, model: &str, _effort: &str) -> anyhow::Result<Selection> {
        anyhow::ensure!(model == MODEL, "このモデルは利用できません: {model}");
        Ok(Selection {
            provider: self.0.clone(),
            model: ModelRef {
                provider: "local-llm".into(),
                id: "scripted".into(),
                reasoning: None,
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }
}

async fn start(folder: &Folder, script: &Arc<Script>) -> (Running, Window) {
    let running = serve_with(folder, "s", TOKEN, Arc::new(ScriptSetup(script.clone()))).await;
    let window = Window::open(&running).await;
    (running, window)
}

/// The windows' hello says whether PTC can be used; the tests need it.
fn usable(window: &Window) -> bool {
    let ptc = &window.hello["app"]["ptc"];
    if ptc["available"] != true {
        eprintln!("skipped: {}", ptc["reason"]);
        return false;
    }
    true
}

fn workspace(folder: &Folder) -> std::path::PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn create(window: &mut Window, work: &Path, mode: &str, text: &str) -> Value {
    let params = json!({
        "workspace": work.to_string_lossy(), "model": MODEL, "effort": "medium",
        "permissionMode": mode, "toolMode": "ptc", "text": text, "images": [],
        "createId": new_id(),
    });
    window.ok("thread.create", params).await["thread"].clone()
}

async fn send(window: &mut Window, thread: &str, text: &str) {
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "messageId": new_id(), "text": text, "images": [] }),
        )
        .await;
}

fn tool_items(turn: &Value) -> Vec<&Value> {
    turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "tool")
        .collect()
}

/// The turn frame in which a cell's command waits for an answer. `answered` is a card already
/// answered: frames sent before that answer still show it, and answering it again is refused.
async fn asking(window: &mut Window, thread: &str, answered: Option<&str>) -> (Value, String) {
    let open = |item: &Value| {
        item["permission"]["requestId"]
            .as_str()
            .is_some_and(|id| Some(id) != answered)
    };
    let frame = window
        .wait_for("approval card", |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == thread
                && tool_items(&frame["turn"]).iter().any(|item| open(item))
        })
        .await;
    let item = tool_items(&frame["turn"])
        .into_iter()
        .find(|item| open(item))
        .unwrap()
        .clone();
    let request = item["permission"]["requestId"]
        .as_str()
        .unwrap()
        .to_string();
    (item, request)
}

#[tokio::test(flavor = "multi_thread")]
async fn instruction_regression_ptc_returns_nested_rules_before_editing() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    if !usable(&window) {
        running.stop().await.unwrap();
        return;
    }
    std::fs::create_dir(work.join("cards")).unwrap();
    std::fs::write(work.join("cards/AGENTS.md"), "CARD-RULE").unwrap();
    std::fs::write(work.join("cards/card.txt"), "old").unwrap();
    script.push([
        Step::Js(json!({ "code": "await read('cards/card.txt'); await write('cards/card.txt', 'premature')" })),
        Step::Text("ok"),
    ]);
    let thread = create(&mut window, &work, "workspace-write", "check").await;
    let id = thread["id"].as_str().unwrap();
    window.turn_ended(id).await;
    let first = script.last_result();
    let initial = std::fs::read_to_string(work.join("cards/card.txt")).unwrap();
    script.push([
        Step::Js(json!({ "code": "await edit('cards/card.txt', 'old', 'updated')" })),
        Step::Text("ok"),
    ]);
    send(&mut window, id, "continue").await;
    window.turn_ended(id).await;
    running.stop().await.unwrap();
    assert_eq!(initial, "old");
    assert_eq!(first.matches("CARD-RULE").count(), 1, "{first}");
    assert!(!script.last_result().contains("CARD-RULE"));
    assert_eq!(
        std::fs::read_to_string(work.join("cards/card.txt")).unwrap(),
        "updated"
    );
}
#[tokio::test(flavor = "multi_thread")]
async fn a_ptc_task_gets_js_relays_its_commands_and_keeps_its_names() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    if !usable(&window) {
        running.stop().await.unwrap();
        return;
    }
    script.push([
        Step::Js(
            json!({ "code": "const n = 41; const said = await sh('echo hello'); said.trim()" }),
        ),
        Step::Js(json!({ "code": "n + 1" })),
        Step::Text("終わりです"),
    ]);
    let thread = create(&mut window, &work, "workspace-write", "数えて").await;
    assert_eq!(thread["toolMode"], "ptc");
    let id = thread["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&id).await;
    assert_eq!(turn["status"], "done", "{turn}");

    // The built-in tools are replaced by js; the instructions are PTC's.
    let offered = script.offered.lock().unwrap()[0].clone();
    assert!(offered.contains(&"js".to_string()), "{offered:?}");
    for native in ["read", "write", "edit", "pwsh", "bash", "grep"] {
        assert!(!offered.contains(&native.to_string()), "{offered:?}");
    }
    assert!(script.systems.lock().unwrap()[0].contains("You act mainly through the js tool"));
    let description = script.tool_texts.lock().unwrap()[0].clone();
    assert!(description.contains("sandbox_permissions"), "{description}");
    assert_eq!(script.last_result(), "42");

    // The cell's command shows under the js call, with its output.
    let tools = tool_items(&turn);
    let js = tools.iter().find(|item| item["name"] == "js").unwrap();
    let command = tools.iter().find(|item| item["name"] == "sh").unwrap();
    assert_eq!(command["parentCallId"], js["id"], "{turn}");
    assert_eq!(command["input"]["command"], "echo hello");
    assert_eq!(command["status"], "completed");
    assert!(command["output"].as_str().unwrap().contains("hello"));
    assert_eq!(js["input"]["code"].as_str().unwrap().lines().count(), 1);
    assert_eq!(js["output"], "hello");
    // With how often each call used a helper, and their sum in 「セッションのデータ」.
    assert_eq!(js["ops"], json!({ "sh": 1 }), "{turn}");
    let ask = json!({ "kind": "thread", "taskId": id });
    let mut data = Value::Null;
    for _ in 0..100 {
        data = window.ok("session.data", ask.clone()).await;
        if data["turns"] == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        data["ptc"],
        json!({ "calls": 2, "counted": 2, "total": 1, "max": 1, "ops": { "sh": 1 } })
    );

    // The next new task starts with the same choice.
    let settings = window.ok("state.get", json!({})).await["settings"].clone();
    assert_eq!(settings["defaultToolMode"], "ptc", "{settings}");

    // Saved and reported as PTC; switched back, the next turn is native again.
    let listed = window.ok("thread.get", json!({ "threadId": id })).await;
    assert_eq!(listed["thread"]["toolMode"], "ptc");
    let updated = window
        .ok(
            "thread.update",
            json!({ "threadId": id, "toolMode": "native" }),
        )
        .await;
    assert_eq!(updated["thread"]["toolMode"], "native");
    let settings = window.ok("state.get", json!({})).await["settings"].clone();
    assert_eq!(settings["defaultToolMode"], "native", "{settings}");
    send(&mut window, &id, "続けて").await;
    window.turn_ended(&id).await;
    let offered = script.offered.lock().unwrap().last().unwrap().clone();
    assert!(offered.contains(&"read".to_string()) && !offered.contains(&"js".to_string()));
    let unknown = window
        .request(
            "thread.update",
            json!({ "threadId": id, "toolMode": "fast" }),
        )
        .await
        .unwrap_err();
    assert!(unknown.contains("不明なツールモード"), "{unknown}");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_asking_for_more_gets_the_approval_card() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let outside = folder.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let target = outside.join("approved.txt");
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    if !usable(&window) {
        running.stop().await.unwrap();
        return;
    }
    let write = format!("Set-Content -LiteralPath '{}' x", target.display());
    let code = "await sh(data.c, { sandbox_permissions: 'danger-full-access', justification: '外のフォルダーに書くため' })";
    script.push([
        Step::Js(json!({ "code": code, "data": { "c": write } })),
        Step::Js(json!({ "code": code, "data": { "c": write.replace("approved", "rejected") } })),
        Step::Text("終わりです"),
    ]);
    let thread = create(&mut window, &work, "workspace-write", "書いて").await;
    let id = thread["id"].as_str().unwrap().to_string();

    let (item, request) = asking(&mut window, &id, None).await;
    // The card is on the command, with its reason, not on the whole cell.
    assert_eq!(item["name"], "sh");
    assert_eq!(item["input"]["justification"], "外のフォルダーに書くため");
    assert!(item["parentCallId"].is_string());
    assert!(!target.exists(), "nothing ran before the answer");
    window
        .ok(
            "permission.respond",
            json!({ "requestId": request, "optionId": "allow-once" }),
        )
        .await;

    let (_, second) = asking(&mut window, &id, Some(&request)).await;
    window
        .ok(
            "permission.respond",
            json!({ "requestId": second, "optionId": "reject-once" }),
        )
        .await;
    let turn = window.turn_ended(&id).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert!(target.exists(), "the approved command did not run");
    assert!(!outside.join("rejected.txt").exists());
    assert!(
        script
            .last_result()
            .contains("[not run: the user rejected escalating this command"),
        "{}",
        script.last_result()
    );
    let decisions: Vec<&Value> = tool_items(&turn)
        .into_iter()
        .filter(|item| item["name"] == "sh")
        .map(|item| &item["decision"])
        .collect();
    assert_eq!(decisions, [&json!("allowed"), &json!("rejected")]);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_and_restarting_tell_the_model_its_names_are_gone() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    if !usable(&window) {
        running.stop().await.unwrap();
        return;
    }
    script.push([
        Step::Js(json!({ "code": "const kept = 1" })),
        Step::Text("覚えました"),
    ]);
    let thread = create(&mut window, &work, "workspace-write", "覚えて").await;
    let id = thread["id"].as_str().unwrap().to_string();
    window.turn_ended(&id).await;

    // The next turn still has the engine: no note.
    script.push([Step::Js(json!({ "code": "typeof kept" })), Step::Text("ok")]);
    send(&mut window, &id, "まだある？").await;
    window.turn_ended(&id).await;
    assert_eq!(script.last_result(), "number");
    assert!(!script.last_user().contains("REPL"));

    // Stopped while a command of a cell runs.
    script.push([Step::Js(
        json!({ "code": "await sh('Start-Sleep -Seconds 60')" }),
    )]);
    send(&mut window, &id, "待って").await;
    window
        .wait_for("the running command", |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == id.as_str()
                && tool_items(&frame["turn"])
                    .iter()
                    .any(|item| item["name"] == "sh" && item["status"] == "in_progress")
        })
        .await;
    window.ok("thread.cancel", json!({ "threadId": id })).await;
    let turn = window.turn_ended(&id).await;
    assert_eq!(turn["status"], "cancelled", "{turn}");

    script.push([Step::Js(json!({ "code": "typeof kept" })), Step::Text("ok")]);
    send(&mut window, &id, "続けて").await;
    window.turn_ended(&id).await;
    assert!(
        script
            .last_user()
            .contains("REPL behind the js tool was restarted"),
        "{}",
        script.last_user()
    );
    assert_eq!(script.last_result(), "undefined");
    running.stop().await.unwrap();

    // A restarted app has no engine; the conversation has js calls, so the model is told.
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    script.push([Step::Text("はい")]);
    send(&mut window, &id, "再開").await;
    window.turn_ended(&id).await;
    assert!(
        script
            .last_user()
            .contains("REPL behind the js tool was restarted")
    );
    // Once.
    script.push([Step::Text("はい")]);
    send(&mut window, &id, "もう一度").await;
    window.turn_ended(&id).await;
    assert!(!script.last_user().contains("REPL"));
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_ptc_can_find_a_clipped_cell_after_restart_without_printing_the_full_output() {
    let folder = Folder::new();
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    if !usable(&window) {
        running.stop().await.unwrap();
        return;
    }
    script.push([
        Step::Js(
            json!({"code":"'a'.repeat(40000) + '\\nonly-in-the-middle\\n' + 'z'.repeat(40000)"}),
        ),
        Step::Text("ok"),
    ]);
    let thread = create(
        &mut window,
        &workspace(&folder),
        "workspace-write",
        "collect",
    )
    .await;
    let id = thread["id"].as_str().unwrap();
    let turn = window.turn_ended(id).await;
    assert_eq!(turn["status"], "done");
    let first = script.last_result();
    assert!(!first.contains("only-in-the-middle"));
    let description = script.tool_texts.lock().unwrap()[0].clone();
    assert!(description.contains("first 18000 and last 12000"));
    assert!(first.contains("output lines 1-3") && (30_000..31_000).contains(&first.len()));
    assert!(first.contains("await recall.read('") && first.contains("', 1, 3, 18000)"));
    let (_, suggestion) = first.split_once("archived: ").unwrap();
    let recovery = suggestion.strip_suffix(']').unwrap();
    assert!(!turn.to_string().contains("archiveText"));
    assert!(
        !script.offered.lock().unwrap()[0]
            .iter()
            .any(|name| name == "recall")
    );
    running.stop().await.unwrap();

    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    script.push([
        Step::Js(json!({"code":format!(
            "const found = await recall.search('only-in-the-middle'); const saved = {recovery}; \
             found.includes('id=') && saved.startsWith('a'.repeat(40000 - 18000) + '\\n') && saved.split('\\n')[1]"
        )})),
        Step::Text("ok"),
    ]);
    send(&mut window, id, "recall").await;
    window.turn_ended(id).await;
    assert_eq!(script.last_result(), "only-in-the-middle");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_ptc_retrieves_a_failed_shell_log_outside_the_old_tail() {
    let folder = Folder::new();
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    if !usable(&window) {
        running.stop().await.unwrap();
        return;
    }
    let cmd = if cfg!(windows) {
        "'a' * 6000; 'before-tail'; 'x' * 90000; exit 7"
    } else {
        "printf '%06000d\\nbefore-tail\\n%090000d\\n' 0 0; exit 7"
    };
    script.push([
        Step::Js(json!({"code":"await sh(data.cmd)", "data":{"cmd":cmd}})),
        Step::Js(json!({"code":"const failures = await recall.errors(); const log = await recall.read(failures.match(/id=(\\w+)/)[1]); [failures.includes('exit=7'), log.includes('before-tail')].join(',')"})),
        Step::Text("ok"),
    ]);
    let thread = create(&mut window, &workspace(&folder), "workspace-write", "logs").await;
    let turn = window.turn_ended(thread["id"].as_str().unwrap()).await;
    assert_eq!(turn["status"], "done");
    assert_eq!(script.last_result(), "true,true");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_ptc_indexes_the_resolved_file_but_not_the_literal_call() {
    let folder = Folder::new();
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    if !usable(&window) {
        running.stop().await.unwrap();
        return;
    }
    let work = workspace(&folder);
    std::fs::write(
        work.join("chosen.txt"),
        format!("skip\n{}\nend", "a".repeat(1500)),
    )
    .unwrap();
    script.push([
        Step::Js(json!({"code":"const choices = ['chosen.txt']; await read('chosen.txt', 2)"})),
        Step::Js(json!({"code":"await read(choices[0], 2, 2)"})),
        Step::Js(json!({"code":r#"const hits = await recall.search('chosen.txt'); const raw = await recall.read(hits.match(/id=(\w+)/)[1]); [hits.split('id=').length - 1, hits.includes('read chosen.txt:2-3'), raw === 'a'.repeat(1500)+'\nend'].join(',')"#})),
        Step::Text("ok"),
    ]);
    let thread = create(&mut window, &work, "workspace-write", "collect").await;
    let turn = window.turn_ended(thread["id"].as_str().unwrap()).await;
    assert_eq!(turn["status"], "done");
    assert!(!turn.to_string().contains("archiveSources"));
    assert_eq!(script.last_result(), "1,true,true");
    running.stop().await.unwrap();
}
