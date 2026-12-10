//! The manager driven through a scripted pseudo terminal (the old
//! test/terminals.test.js and terminal-send-regressions.test.js).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::pty::{PtyCommand, PtyProcess, PtySink};
use crate::usage::NoPrices;
use crate::usage_limit::{FALLBACK_MARK, prompt_hash};

/// What the manager did with one process, and what the "program" says.
struct Process {
    command: PtyCommand,
    sink: Mutex<Option<Box<dyn PtySink>>>,
    written: Mutex<Vec<String>>,
    size: Mutex<(u16, u16)>,
    killed: AtomicBool,
    /// Stays running when killed, until the test ends it.
    stubborn: AtomicBool,
    fail_writes_of: Mutex<Option<String>>,
}

impl Process {
    fn emit(&self, text: &str) {
        if let Some(sink) = self.sink.lock().unwrap().as_mut() {
            sink.data(text.as_bytes());
        }
    }

    fn exit(&self, code: i32) {
        let sink = self.sink.lock().unwrap().take();
        if let Some(mut sink) = sink {
            sink.exited(code);
        }
    }

    fn written(&self) -> Vec<String> {
        self.written.lock().unwrap().clone()
    }

    fn arg_after(&self, flag: &str) -> Option<&str> {
        let args = &self.command.args;
        let at = args.iter().position(|arg| arg == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    fn env(&self, name: &str) -> Option<String> {
        self.command
            .env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.to_string_lossy().into_owned())
    }

    fn secret(&self) -> String {
        self.env("AGENT_DESK_TERMINAL_SECRET").unwrap()
    }
}

struct FakeProcess(Arc<Process>);

impl PtyProcess for FakeProcess {
    fn pid(&self) -> u32 {
        1
    }
    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        if self.0.fail_writes_of.lock().unwrap().as_ref() == Some(&text) {
            return Err(io::Error::other("closed"));
        }
        self.0.written.lock().unwrap().push(text);
        Ok(())
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        *self.0.size.lock().unwrap() = (cols, rows);
        Ok(())
    }
    fn kill(&self) {
        self.0.killed.store(true, Ordering::SeqCst);
        if !self.0.stubborn.load(Ordering::SeqCst) {
            // Never from inside the call: the manager holds its lock.
            let process = self.0.clone();
            std::thread::spawn(move || process.exit(0));
        }
    }
}

#[derive(Default)]
struct Pty {
    spawned: Mutex<Vec<Arc<Process>>>,
    fails: AtomicBool,
}

impl PtySpawner for Arc<Pty> {
    fn spawn(
        &self,
        command: PtyCommand,
        sink: Box<dyn PtySink>,
    ) -> io::Result<Arc<dyn PtyProcess>> {
        if self.fails.load(Ordering::SeqCst) {
            return Err(io::Error::other("no terminal"));
        }
        let size = (command.cols, command.rows);
        let process = Arc::new(Process {
            command,
            sink: Mutex::new(Some(sink)),
            written: Mutex::default(),
            size: Mutex::new(size),
            killed: AtomicBool::new(false),
            stubborn: AtomicBool::new(false),
            fail_writes_of: Mutex::default(),
        });
        self.spawned.lock().unwrap().push(process.clone());
        Ok(Arc::new(FakeProcess(process)))
    }
}

#[derive(Default)]
struct TestHost {
    settings: Mutex<TaskSettings>,
    mcp: Mutex<Option<Map<String, Value>>>,
    /// Leases given, those not dropped yet, and the turns said to have ended.
    leases: AtomicUsize,
    leased: Arc<AtomicUsize>,
    turns_ended: AtomicUsize,
    events: Mutex<Vec<Event>>,
    /// Lets a team leader pass the check; otherwise it refuses, as by default.
    cleared: AtomicBool,
    /// The folders asked about before leaders started.
    checked: Mutex<Vec<PathBuf>>,
}

/// Counts itself out when the manager drops it.
struct Counted(Arc<AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Host for TestHost {
    fn hook_url(&self) -> String {
        "http://127.0.0.1:47130/api/terminal-hook".into()
    }
    fn settings(&self) -> TaskSettings {
        self.settings.lock().unwrap().clone()
    }
    fn task_mcp(&self, _task: &str, _workspace: &Path) -> TaskMcp {
        let Some(servers) = self.mcp.lock().unwrap().clone() else {
            return TaskMcp::default();
        };
        self.leases.fetch_add(1, Ordering::SeqCst);
        self.leased.fetch_add(1, Ordering::SeqCst);
        TaskMcp {
            servers,
            lease: Some(Box::new(Counted(self.leased.clone()))),
        }
    }
    fn team_launch(
        &self,
        task: &str,
        team: &Value,
        _workspace: &Path,
    ) -> anyhow::Result<TeamLaunch> {
        if team["id"] == "gone" {
            anyhow::bail!("このリーダーは切り替え済みです");
        }
        self.leases.fetch_add(1, Ordering::SeqCst);
        self.leased.fetch_add(1, Ordering::SeqCst);
        let mut servers = Map::new();
        servers.insert("agent-team".into(), json!({ "type": "http", "url": task }));
        Ok(TeamLaunch {
            instructions: "あなたはリーダーです".into(),
            mcp: TaskMcp {
                servers,
                lease: Some(Box::new(Counted(self.leased.clone()))),
            },
            allowed_tools: vec!["mcp__agent-team".into()],
            bypass: true,
        })
    }
    fn team_preflight(&self, _claude: PathBuf, cwd: PathBuf, env: Env) -> Refusal {
        self.checked.lock().unwrap().push(cwd);
        let allowed = self.cleared.load(Ordering::SeqCst) && env.get("CLAUDECODE").is_none();
        Box::pin(async move { (!allowed).then(|| "確認が必要です".to_string()) })
    }
    fn turn_ended(&self) {
        self.turns_ended.fetch_add(1, Ordering::SeqCst);
    }
    fn event(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

fn quick() -> Timing {
    let ms = Duration::from_millis;
    Timing {
        prompt_start_limit: ms(300),
        send_enter: ms(10),
        send_enter_max: ms(20),
        send_retry: ms(60),
        send_retries: 2,
        ready_poll: ms(5),
        ready_delay: ms(20),
        ready_fallback: ms(400),
        redraw_delay: ms(20),
        idle_grace: ms(40),
        esc_fast: ms(10),
        esc_slow: ms(20),
        exit_wait: ms(500),
        watchdog_every: ms(3_600_000),
        watchdog_quiet: ms(30_000),
        quit_wait: ms(500),
    }
}

struct Setup {
    dir: tempfile::TempDir,
    workspace: PathBuf,
    claude_home: PathBuf,
    pty: Arc<Pty>,
    host: Arc<TestHost>,
    env: Arc<Mutex<Env>>,
    manager: Manager,
}

fn options(
    dir: &Path,
    pty: &Arc<Pty>,
    host: &Arc<TestHost>,
    env: &Arc<Mutex<Env>>,
    timing: Timing,
) -> Options {
    let env = env.clone();
    Options {
        store_file: dir.join("terminals.json"),
        data_dir: dir.join("data"),
        claude_home: dir.join("claude"),
        claude_config: dir.join("claude.json"),
        hook_program: PathBuf::from(r"C:\Program Files\Agent Planet\ad-server.exe"),
        spawner: Arc::new(pty.clone()),
        environment: Arc::new(move || env.lock().unwrap().clone()),
        find_claude: Arc::new(|env| env.get("NO_CLAUDE").is_none().then(|| "claude-exe".into())),
        host: host.clone(),
        pricer: Arc::new(NoPrices),
        timing,
    }
}

fn setup_with(timing: Timing) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("project");
    let claude_home = dir.path().join("claude");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&claude_home).unwrap();
    let pty = Arc::new(Pty::default());
    let host = Arc::new(TestHost::default());
    let env = Arc::new(Mutex::new(Env::from_pairs([("PATH", "p")])));
    let manager = Manager::load(options(dir.path(), &pty, &host, &env, timing)).unwrap();
    Setup {
        dir,
        workspace,
        claude_home,
        pty,
        host,
        env,
        manager,
    }
}

fn setup() -> Setup {
    setup_with(quick())
}

impl Setup {
    fn process(&self, index: usize) -> Arc<Process> {
        self.pty.spawned.lock().unwrap()[index].clone()
    }

    fn count(&self) -> usize {
        self.pty.spawned.lock().unwrap().len()
    }

    fn new_task(&self) -> NewTask {
        NewTask {
            workspace: self.workspace.to_string_lossy().into_owned(),
            ..NewTask::default()
        }
    }

    /// A task with its process and the hook's secret.
    fn task(&self) -> (String, Arc<Process>, String) {
        let summary = self.manager.create(self.new_task()).unwrap();
        let process = self.process(self.count() - 1);
        let secret = process.secret();
        (summary.id, process, secret)
    }

    fn hook(&self, id: &str, secret: &str, input: Value) -> bool {
        self.manager.hook(id, secret, &input)
    }

    fn activity(&self, id: &str) -> Activity {
        self.manager.summary(id).unwrap().activity
    }

    fn events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.host.events.lock().unwrap())
    }

    /// A conversation file with the first prompt, reported by SessionStart.
    fn with_transcript(&self, id: &str, secret: &str) -> PathBuf {
        let file = self.dir.path().join("transcript.jsonl");
        let session = self.manager.summary(id).unwrap().session_id;
        self.hook(
            id,
            secret,
            json!({ "hook_event_name": "SessionStart", "session_id": session, "transcript_path": file }),
        );
        self.hook(id, secret, json!({ "hook_event_name": "UserPromptSubmit" }));
        std::fs::write(&file, line("user", "u1", json!("hi"))).unwrap();
        file
    }
}

fn line(kind: &str, uuid: &str, content: Value) -> String {
    format!(
        "{{\"parentUuid\":null,\"type\":\"{kind}\",\"uuid\":\"{uuid}\",\"timestamp\":\"{}\",\"message\":{}}}\n",
        chrono::Utc::now().to_rfc3339(),
        json!({ "role": kind, "content": content })
    )
}

fn append(file: &Path, text: &str) {
    use std::io::Write;
    let mut handle = std::fs::OpenOptions::new().append(true).open(file).unwrap();
    handle.write_all(text.as_bytes()).unwrap();
}

fn interrupted() -> String {
    line(
        "user",
        "u2",
        json!([{ "type": "text", "text": "[Request interrupted by user for tool use]" }]),
    )
}

fn turn_end() -> String {
    format!(
        "{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"s1\",\"timestamp\":\"{}\"}}\n",
        chrono::Utc::now().to_rfc3339()
    )
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..600 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never happened: {what}");
}

async fn pause(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

fn viewer(key: u64) -> (Viewer, Arc<Mutex<Vec<Value>>>) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let seen = frames.clone();
    let viewer = Viewer::new(key, move |frame| seen.lock().unwrap().push(frame.clone()));
    (viewer, frames)
}

fn size(cols: u16, rows: u16) -> Size {
    Size { cols, rows }
}

fn error(result: anyhow::Result<impl std::fmt::Debug>) -> String {
    format!("{:#}", result.unwrap_err())
}

#[tokio::test]
async fn a_task_starts_claude_with_its_session_and_hooks_and_no_parent_markers() {
    let t = setup();
    *t.env.lock().unwrap() = Env::from_pairs([
        ("CLAUDECODE", "1"),
        ("CLAUDE_CODE_SESSION_ID", "parent"),
        ("CLAUDE_CODE_SUBAGENT_MODEL", "parent-model"),
        ("AGENT_DESK_TERMINAL_SECRET", "parent-secret"),
        ("ANTHROPIC_API_KEY", "kept"),
    ]);
    let (id, process, secret) = t.task();
    let summary = t.manager.summary(&id).unwrap();
    assert_eq!(summary.title, "Claude Code");
    assert_eq!(summary.state, RunState::Running);
    assert_eq!(process.command.program, PathBuf::from("claude-exe"));
    assert_eq!(process.command.cwd, t.workspace);
    assert_eq!(*process.size.lock().unwrap(), (100, 30));
    assert_eq!(
        process.arg_after("--session-id"),
        Some(summary.session_id.as_str())
    );
    let settings_file = process.arg_after("--settings").unwrap();
    assert_eq!(process.command.args.last().unwrap(), settings_file);
    for flag in [
        "--model",
        "--effort",
        "--append-system-prompt-file",
        "--mcp-config",
        "--disallowedTools",
    ] {
        assert!(process.arg_after(flag).is_none(), "{flag}");
    }
    let settings: Value = serde_json::from_slice(&std::fs::read(settings_file).unwrap()).unwrap();
    assert_eq!(
        settings["hooks"]["Stop"][0]["hooks"][0]["command"],
        "\"C:/Program Files/Agent Planet/ad-server.exe\" claude-hook"
    );
    assert_eq!(process.env("AGENT_DESK_TERMINAL_ID"), Some(id.clone()));
    assert_eq!(
        process.env("AGENT_DESK_TERMINAL_HOOK").as_deref(),
        Some("http://127.0.0.1:47130/api/terminal-hook")
    );
    assert_eq!(secret.len(), 36);
    assert_ne!(secret, "parent-secret");
    for gone in [
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_SUBAGENT_MODEL",
        "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE",
    ] {
        assert_eq!(process.env(gone), None, "{gone}");
    }
    assert_eq!(process.env("ANTHROPIC_API_KEY").as_deref(), Some("kept"));
    assert_eq!(process.env("TERM").as_deref(), Some("xterm-256color"));
    assert!(matches!(t.events().as_slice(), [Event::Terminal(summary)] if summary.id == id));

    // The list is saved, newest first.
    t.manager.flush().await;
    let saved: Value =
        serde_json::from_slice(&std::fs::read(t.dir.path().join("terminals.json")).unwrap())
            .unwrap();
    assert_eq!(saved["terminals"][0]["id"], id.as_str());
    t.manager.shutdown().await;
    assert!(process.killed.load(Ordering::SeqCst));
    assert!(error(t.manager.create(t.new_task())).contains("終了しています"));
}

#[tokio::test]
async fn instructions_code_mode_subagents_and_mcp_follow_the_settings_at_each_start() {
    let t = setup();
    {
        let mut settings = t.host.settings.lock().unwrap();
        settings.instructions = " 日本語で ".into();
        settings.code_mode = true;
        settings.subagents = Subagents {
            native_off: false,
            model: Some("haiku".into()),
            effort: Some("low".into()),
        };
    }
    *t.host.mcp.lock().unwrap() = Some(
        json!({ "imagegen": { "command": "x" } })
            .as_object()
            .unwrap()
            .clone(),
    );
    // Code Mode needs the consent Claude Code records itself.
    std::fs::write(
        t.dir.path().join("claude.json"),
        r#"{"codeModeCaveatsAcceptedV1":true}"#,
    )
    .unwrap();
    let (id, process, _) = t.task();
    let instructions = process.arg_after("--append-system-prompt-file").unwrap();
    assert!(
        std::fs::read_to_string(instructions)
            .unwrap()
            .contains("<user_instructions>\n日本語で\n")
    );
    let mcp: Value =
        serde_json::from_slice(&std::fs::read(process.arg_after("--mcp-config").unwrap()).unwrap())
            .unwrap();
    assert_eq!(
        mcp,
        json!({ "mcpServers": { "imagegen": { "command": "x" } } })
    );
    assert_eq!(
        process.env("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE").as_deref(),
        Some("1")
    );
    assert_eq!(
        process.env("CLAUDE_CODE_SUBAGENT_MODEL").as_deref(),
        Some("haiku")
    );
    assert_eq!(
        process.env("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").as_deref(),
        Some("1")
    );
    assert_eq!(
        process.env("AGENT_DESK_SUBAGENT_EFFORT").as_deref(),
        Some("low")
    );
    let settings: Value =
        serde_json::from_slice(&std::fs::read(process.arg_after("--settings").unwrap()).unwrap())
            .unwrap();
    assert_eq!(settings["hooks"]["PreToolUse"][0]["matcher"], "Agent|Task");

    *t.host.settings.lock().unwrap() = TaskSettings {
        subagents: Subagents {
            native_off: true,
            ..Subagents::default()
        },
        ..TaskSettings::default()
    };
    *t.host.mcp.lock().unwrap() = None;
    process.exit(0);
    t.manager.restart(&id, None, None, None).unwrap();
    let again = t.process(1);
    assert!(again.arg_after("--append-system-prompt-file").is_none());
    assert!(again.arg_after("--mcp-config").is_none());
    assert_eq!(again.arg_after("--disallowedTools"), Some("Agent,Task"));
    // The task keeps the Code Mode it was made with.
    assert_eq!(
        again.env("CLAUDE_CODE_EXPERIMENTAL_CODE_MODE").as_deref(),
        Some("1")
    );
    assert_eq!(again.env("CLAUDE_CODE_SUBAGENT_MODEL"), None);
    assert!(!t.host.settings.lock().unwrap().code_mode);
}

#[tokio::test]
async fn a_missing_claude_or_folder_leaves_no_task_behind() {
    let t = setup();
    let missing = NewTask {
        workspace: t.dir.path().join("nowhere").to_string_lossy().into_owned(),
        ..NewTask::default()
    };
    assert!(error(t.manager.create(missing)).contains("フォルダが見つかりません"));
    assert!(
        error(t.manager.create(NewTask {
            workspace: "relative".into(),
            ..NewTask::default()
        }))
        .contains("フォルダが見つかりません")
    );
    let mut odd = t.new_task();
    odd.model = Some(Some("a b".into()));
    assert!(error(t.manager.create(odd)).contains("このモデルは指定できません"));
    let mut odd = t.new_task();
    odd.effort = Some(Some("turbo".into()));
    assert!(error(t.manager.create(odd)).contains("この推論レベルは指定できません"));
    t.env.lock().unwrap().set("NO_CLAUDE", "1");
    assert!(
        error(t.manager.create(t.new_task()))
            .contains("Claude Code（claude コマンド）が見つかりません")
    );
    t.env.lock().unwrap().remove("NO_CLAUDE");
    t.pty.fails.store(true, Ordering::SeqCst);
    assert!(
        error(t.manager.create(t.new_task()))
            .contains("Claude Code を起動できませんでした: no terminal")
    );
    assert!(t.manager.list().is_empty());
}

#[tokio::test]
async fn a_viewer_gets_the_screen_so_far_then_the_live_output() {
    let t = setup();
    let (id, process, _) = t.task();
    process.emit("hello \x1b[1mworld\x1b[0m");
    let (window, frames) = viewer(1);
    let reply = t.manager.attach(&id, window, size(100, 30)).unwrap();
    assert!(
        reply["snapshot"]
            .as_str()
            .unwrap()
            .contains("hello \u{1b}[0;1mworld")
    );
    assert_eq!(reply["size"], json!({ "cols": 100, "rows": 30 }));
    assert_eq!(reply["terminal"]["id"], id.as_str());
    assert!(frames.lock().unwrap().is_empty());
    process.emit("more");
    assert_eq!(
        frames.lock().unwrap().as_slice(),
        [json!({ "event": "termData", "terminalId": id, "data": "more" })]
    );
    t.manager.detach(&id, 1);
    process.emit("unseen");
    assert_eq!(frames.lock().unwrap().len(), 1);
    // Attaching a task not started since the app did starts it.
    let (window, _) = viewer(2);
    assert!(
        error(t.manager.attach("nope", window, size(80, 24))).contains("タスクが見つかりません")
    );
}

#[tokio::test]
async fn the_window_that_types_last_sizes_the_terminal_and_only_it_answers_queries() {
    let t = setup();
    let (id, process, _) = t.task();
    let (pc, pc_frames) = viewer(1);
    let (phone, _) = viewer(2);
    t.manager.attach(&id, pc, size(120, 40)).unwrap();
    assert_eq!(*process.size.lock().unwrap(), (120, 40));
    t.manager.attach(&id, phone, size(40, 20)).unwrap();
    assert_eq!(*process.size.lock().unwrap(), (40, 20));
    assert!(
        pc_frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["event"] == "termSize" && f["size"]["cols"] == 40)
    );
    // Ctrl+L redraws once after a burst of resizes.
    pause(60).await;
    assert_eq!(process.written(), ["\x0c"]);
    assert!(t.manager.input(&id, 1, "a", false));
    assert_eq!(*process.size.lock().unwrap(), (120, 40));
    assert!(!t.manager.input(&id, 2, "\x1b[1;1R", true));
    assert!(t.manager.input(&id, 1, "\x1b[2;2R", true));
    t.manager.resize(&id, 2, size(50, 20), false);
    assert_eq!(*process.size.lock().unwrap(), (120, 40));
    t.manager.resize(&id, 2, size(50, 20), true);
    assert_eq!(*process.size.lock().unwrap(), (50, 20));
    // Without a window in control, any may answer.
    t.manager.drop_viewer(2);
    assert!(t.manager.input(&id, 1, "\x1b[0n", true));
    assert!(!t.manager.input(&id, 1, "", false));
    process.exit(1);
    assert!(!t.manager.input(&id, 1, "x", false));
}

#[tokio::test]
async fn hooks_report_the_session_and_activity_only_with_the_processes_secret() {
    let t = setup();
    let (id, process, secret) = t.task();
    t.events();
    assert!(!t.hook(
        &id,
        "wrong",
        json!({ "hook_event_name": "UserPromptSubmit" })
    ));
    assert!(!t.hook(
        "other",
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit" })
    ));
    assert!(!t.manager.hook(&id, &secret, &json!("text")));
    assert_eq!(t.activity(&id), Activity::Idle);
    let new_session = "01234567-89ab-cdef-0123-456789abcdef";
    assert!(t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "SessionStart", "session_id": new_session,
        "transcript_path": "x.jsonl", "model": "claude-opus", "effort": { "level": "high" } })
    ));
    let summary = t.manager.summary(&id).unwrap();
    assert_eq!(summary.session_id, new_session);
    assert_eq!(summary.model_in_use.as_deref(), Some("claude-opus"));
    assert_eq!(summary.effort_in_use.as_deref(), Some("high"));
    assert!(t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "SessionStart", "session_id": "../../etc" })
    ));
    assert_eq!(t.manager.summary(&id).unwrap().session_id, new_session);
    t.events();

    assert!(t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit" })
    ));
    assert!(t.manager.busy());
    assert_eq!(t.activity(&id), Activity::Running);
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "Notification", "notification_type": "permission_prompt" }),
    );
    assert_eq!(t.activity(&id), Activity::Approval);
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "PostToolUseFailure" }),
    );
    assert_eq!(t.activity(&id), Activity::Running);
    t.hook(&id, &secret, json!({ "hook_event_name": "Stop" }));
    assert_eq!(t.activity(&id), Activity::Idle);
    assert!(!t.manager.busy());
    let events = t.events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ApprovalNeeded { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::TurnFinished { failed: false, .. }))
    );
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit" }),
    );
    t.hook(&id, &secret, json!({ "hook_event_name": "StopFailure" }));
    assert!(
        t.events()
            .iter()
            .any(|e| matches!(e, Event::TurnFinished { failed: true, .. }))
    );
    // Already idle: a second report of the end is not another finished turn.
    t.hook(&id, &secret, json!({ "hook_event_name": "Stop" }));
    assert!(
        !t.events()
            .iter()
            .any(|e| matches!(e, Event::TurnFinished { .. }))
    );
    process.exit(3);
    let summary = t.manager.summary(&id).unwrap();
    assert_eq!(
        (summary.state, summary.exit_code),
        (RunState::Exited, Some(3))
    );
    assert!(!t.hook(&id, &secret, json!({ "hook_event_name": "Stop" })));
}

#[tokio::test]
async fn background_agents_keep_the_task_busy_and_its_model_fixed() {
    let t = setup();
    let (id, _, secret) = t.task();
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit" }),
    );
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "SubagentStart", "agent_id": "a", "agent_type": "Explore" }),
    );
    t.hook(&id, &secret, json!({ "hook_event_name": "Stop" }));
    let summary = t.manager.summary(&id).unwrap();
    assert_eq!(summary.activity, Activity::Idle);
    assert_eq!(summary.background, 1);
    assert_eq!(summary.background_work[0].label, "Explore");
    assert!(t.manager.busy());
    let refused = t
        .manager
        .configure(&id, None, Some(Some("opus".into())), None, None)
        .await;
    assert!(error(refused).contains("裏でサブエージェント"));
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "SubagentStop", "agent_id": "a" }),
    );
    assert_eq!(t.manager.summary(&id).unwrap().background, 0);
    assert!(!t.manager.busy());
}

#[tokio::test]
async fn claude_names_the_task_until_the_user_renames_it() {
    let t = setup();
    let (id, process, _) = t.task();
    process.emit("\x1b]0;C:\\Tools\\claude.exe\x07");
    process.emit("\x1b]0;✳ Claude Code\x07");
    assert_eq!(t.manager.summary(&id).unwrap().title, "Claude Code");
    process.emit("\x1b]0;✳ ログインを直す\x07");
    assert_eq!(t.manager.summary(&id).unwrap().title, "ログインを直す");
    t.manager
        .update(&id, Some(" 自分の名前 "), Some(true), Some(true))
        .unwrap();
    process.emit("\x1b]0;⠐ Something else\x07");
    let summary = t.manager.summary(&id).unwrap();
    assert_eq!(summary.title, "自分の名前");
    assert!(summary.archived && summary.pinned);
    // A blank title changes nothing.
    t.manager.update(&id, Some("  "), None, None).unwrap();
    assert_eq!(t.manager.summary(&id).unwrap().title, "自分の名前");
}

#[tokio::test]
async fn a_task_resumes_its_conversation_after_claude_or_the_app_ends() {
    let t = setup();
    let (id, process, _) = t.task();
    let session = t.manager.summary(&id).unwrap().session_id;
    process.exit(0);
    let (window, frames) = viewer(1);
    t.manager.attach(&id, window, size(80, 24)).unwrap();
    assert_eq!(t.count(), 1, "an ended task is only shown until restarted");
    // Nothing saved yet: the same session ID starts anew.
    t.manager
        .restart(&id, Some(1), Some(size(90, 25)), None)
        .unwrap();
    assert!(
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["event"] == "termReset")
    );
    assert_eq!(
        t.process(1).arg_after("--session-id"),
        Some(session.as_str())
    );
    assert_eq!(*t.process(1).size.lock().unwrap(), (90, 25));
    // Restarting a running one does nothing.
    t.manager.restart(&id, None, None, None).unwrap();
    assert_eq!(t.count(), 2);

    let projects = t.claude_home.join("projects").join("F--project");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(projects.join(format!("{session}.jsonl")), "").unwrap();
    t.manager.shutdown().await;
    let reloaded = Manager::load(options(t.dir.path(), &t.pty, &t.host, &t.env, quick())).unwrap();
    let summary = reloaded.summary(&id).unwrap();
    assert_eq!(summary.state, RunState::Stopped);
    let (window, _) = viewer(2);
    reloaded.attach(&id, window, size(80, 24)).unwrap();
    let resumed = t.process(2);
    assert_eq!(resumed.arg_after("--resume"), Some(session.as_str()));
    assert!(resumed.arg_after("--session-id").is_none());
}

#[tokio::test]
async fn a_new_model_restarts_an_idle_claude_on_the_same_conversation() {
    let t = setup();
    let (id, first, secret) = t.task();
    let session = t.manager.summary(&id).unwrap().session_id;
    let (window, frames) = viewer(1);
    t.manager.attach(&id, window, size(90, 28)).unwrap();
    t.events();
    let summary = t
        .manager
        .configure(
            &id,
            Some(1),
            Some(Some("opus".into())),
            Some(Some("max".into())),
            None,
        )
        .await
        .unwrap();
    assert!(first.killed.load(Ordering::SeqCst));
    let second = t.process(1);
    assert_eq!(second.arg_after("--session-id"), Some(session.as_str()));
    assert_eq!(second.arg_after("--model"), Some("opus"));
    assert_eq!(second.arg_after("--effort"), Some("max"));
    assert_eq!(*second.size.lock().unwrap(), (90, 28));
    assert_eq!(summary.state, RunState::Running);
    assert!(
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f["event"] == "termReset")
    );
    // Not shown as ended in between.
    assert!(
        t.events()
            .iter()
            .all(|e| !matches!(e, Event::Terminal(s) if s.state != RunState::Running))
    );
    // The next new task starts with the same choices; `null` is Claude Code's default.
    let (other, process, _) = t.task();
    assert_eq!(process.arg_after("--model"), Some("opus"));
    t.manager
        .configure(&other, None, Some(None), None, None)
        .await
        .unwrap();
    assert!(t.process(3).arg_after("--model").is_none());
    assert_eq!(t.process(3).arg_after("--effort"), Some("max"));

    let secret_now = second.secret();
    assert_ne!(secret_now, secret);
    t.hook(
        &id,
        &secret_now,
        json!({ "hook_event_name": "UserPromptSubmit" }),
    );
    let refused = t
        .manager
        .configure(&id, None, Some(Some("sonnet".into())), None, None)
        .await;
    assert!(error(refused).contains("作業中です"));
    let refused = t
        .manager
        .configure(&id, None, Some(Some("so net".into())), None, None)
        .await;
    assert!(error(refused).contains("このモデルは指定できません"));
}

#[tokio::test]
async fn a_claude_that_will_not_end_keeps_running_and_the_choice_waits() {
    let mut timing = quick();
    timing.exit_wait = Duration::from_millis(50);
    let t = setup_with(timing);
    let (id, process, _) = t.task();
    process.stubborn.store(true, Ordering::SeqCst);
    let refused = t
        .manager
        .configure(&id, None, Some(Some("haiku".into())), None, None)
        .await;
    assert!(error(refused).contains("終了できませんでした"));
    assert_eq!(t.count(), 1);
    assert_eq!(
        t.manager.summary(&id).unwrap().model.as_deref(),
        Some("haiku")
    );
}

#[tokio::test]
async fn removing_a_task_ends_its_process_and_forgets_it() {
    let t = setup();
    *t.host.mcp.lock().unwrap() = Some(json!({ "x": {} }).as_object().unwrap().clone());
    let (id, process, _) = t.task();
    let mcp = PathBuf::from(process.arg_after("--mcp-config").unwrap());
    assert!(mcp.is_file());
    t.events();
    assert_eq!(t.manager.remove(&id).unwrap(), json!({ "removed": true }));
    assert!(process.killed.load(Ordering::SeqCst));
    assert!(!mcp.exists());
    assert!(t.manager.list().is_empty());
    assert!(matches!(t.events().as_slice(), [Event::Removed { id: gone }] if *gone == id));
    assert_eq!(t.manager.remove(&id).unwrap(), json!({ "removed": false }));
    assert!(error(t.manager.stop(&id)).contains("見つかりません"));
}

#[tokio::test]
async fn quitting_waits_for_the_processes_of_deleted_tasks_too() {
    let t = setup();
    let (id, process, _) = t.task();
    process.stubborn.store(true, Ordering::SeqCst);
    t.manager.remove(&id).unwrap();
    let manager = t.manager.clone();
    let quitting = tokio::spawn(async move { manager.shutdown().await });
    pause(60).await;
    assert!(!quitting.is_finished());
    process.exit(0);
    tokio::time::timeout(Duration::from_millis(300), quitting)
        .await
        .expect("done once the program ended")
        .unwrap();
}

#[tokio::test]
async fn the_conversation_is_found_by_session_and_a_watching_chat_hears_of_changes() {
    let t = setup();
    let (id, _, _) = t.task();
    let (snapshot, file) = t.manager.conversation(&id, None, 0, None).await.unwrap();
    assert!(file.is_none() && snapshot.epoch.is_none() && snapshot.reset);
    let session = t.manager.summary(&id).unwrap().session_id;
    let folder = t.claude_home.join("projects").join("p");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("{session}.jsonl"));
    std::fs::write(&path, line("user", "u1", json!("質問"))).unwrap();
    let (window, frames) = viewer(7);
    let (snapshot, file) = t
        .manager
        .conversation(&id, None, 0, Some(window))
        .await
        .unwrap();
    assert_eq!(file.as_deref(), Some(path.as_path()));
    assert_eq!(snapshot.turns[0].user.text, "質問");
    append(
        &path,
        &line(
            "assistant",
            "a1",
            json!([{ "type": "text", "text": "答え" }]),
        ),
    );
    eventually("a notice of the change", || {
        frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f == &json!({ "event": "termConversation", "terminalId": id }))
    })
    .await;
    let (next, _) = t
        .manager
        .conversation(&id, snapshot.epoch.clone(), snapshot.rev, None)
        .await
        .unwrap();
    assert!(!next.reset);
    assert_eq!(next.turns.len(), 1);
    // Reading it scored the task.
    assert_eq!(
        t.manager.summary(&id).unwrap().score.map(|s| s.priced),
        Some(0)
    );
}

#[tokio::test]
async fn a_message_is_pasted_and_entered_with_retries_while_claude_stays_idle() {
    let t = setup();
    let (id, process, secret) = t.task();
    // Not ready until Claude Code reports its session (or a while passed).
    let manager = t.manager.clone();
    let task = id.clone();
    let sending = tokio::spawn(async move {
        manager
            .send_message(&task, "一行目\n二行目\x1b[201~".into())
            .await
    });
    pause(40).await;
    assert!(process.written().is_empty());
    process.emit("\x1b[?2004h");
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    sending.await.unwrap().unwrap();
    assert_eq!(
        process.written(),
        ["\x1b[200~一行目\n二行目\x1b[201~", "\r"]
    );
    eventually("two more Enters", || process.written().len() == 4).await;
    pause(150).await;
    assert_eq!(process.written().len(), 4);
}

#[tokio::test]
async fn the_apps_messages_reach_claude_as_text_pasted_or_typed() {
    let t = setup();
    let (id, process, secret) = t.task();
    process.emit("\x1b[?2004h");
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    pause(30).await;
    // A child's report that tries to end the paste and press Shift+Tab and Enter.
    let report = "報告\x1b[20\x1b[201~1~\x1b[Z\r\nok";
    t.manager.send_app_message(&id, report).await.unwrap();
    assert_eq!(
        process.written()[..2],
        ["\x1b[200~報告[20[201~1~[Z\nok\x1b[201~", "\r"]
    );

    // Without bracketed paste the text is typed: no key may be in it either.
    let t = setup();
    let (id, process, secret) = t.task();
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    pause(30).await;
    t.manager
        .send_app_message(&id, "a\x1b[Zb\x03c")
        .await
        .unwrap();
    assert_eq!(process.written()[..2], ["a[Zbc", "\r"]);
    // What the user types goes as it is.
    t.manager.send_message(&id, "\x1b[Z".into()).await.unwrap();
    assert!(process.written().contains(&"\x1b[Z".to_string()));
}

#[tokio::test]
async fn messages_are_typed_one_at_a_time_and_stop_retrying_once_claude_works() {
    let t = setup();
    let (id, process, secret) = t.task();
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    pause(30).await;
    let (first, second) = tokio::join!(
        t.manager.send_message(&id, "first".into()),
        t.manager.send_message(&id, "second".into())
    );
    first.unwrap();
    second.unwrap();
    // The second is typed after the first one's retries.
    assert_eq!(
        process.written()[..6],
        ["first", "\r", "\r", "\r", "second", "\r"]
    );
    eventually("its retries", || process.written().len() == 8).await;
    // An empty message only presses Enter.
    t.manager.send_message(&id, String::new()).await.unwrap();
    assert_eq!(process.written()[8], "\r");

    let t = setup();
    let (id, process, secret) = t.task();
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    pause(30).await;
    t.manager.send_message(&id, "go".into()).await.unwrap();
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit" }),
    );
    pause(150).await;
    assert_eq!(process.written(), ["go", "\r"]);
}

#[tokio::test]
async fn a_stop_or_failure_before_enter_is_reported_and_blocks_what_may_be_half_typed() {
    let t = setup();
    let (id, process, secret) = t.task();
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    pause(30).await;
    process.stubborn.store(true, Ordering::SeqCst);
    let manager = t.manager.clone();
    let task = id.clone();
    let sending = tokio::spawn(async move { manager.send_message(&task, "text".into()).await });
    eventually("the paste", || process.written() == ["text"]).await;
    t.manager.stop(&id).unwrap();
    assert!(error(sending.await.unwrap()).contains("送信状態が不明です"));
    process.exit(0);
    assert!(
        error(t.manager.send_message(&id, "x".into()).await)
            .contains("Claude Code が動いていません")
    );

    let t = setup();
    let (id, process, secret) = t.task();
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    pause(30).await;
    *process.fail_writes_of.lock().unwrap() = Some("\r".into());
    assert!(error(t.manager.send_message(&id, "body".into()).await).contains("送信状態が不明です"));
    *process.fail_writes_of.lock().unwrap() = None;
    assert!(
        error(t.manager.send_message(&id, "again".into()).await)
            .contains("前回の送信状態が不明です")
    );
    assert_eq!(process.written(), ["body"]);
    // A restart clears it.
    process.exit(0);
    t.manager.restart(&id, None, None, None).unwrap();
    let next = t.process(1);
    t.hook(
        &id,
        &next.secret(),
        json!({ "hook_event_name": "SessionStart" }),
    );
    t.manager.send_message(&id, "ok".into()).await.unwrap();
    assert_eq!(next.written()[..2], ["ok", "\r"]);
}

#[tokio::test]
async fn the_folder_trust_question_stops_messages_until_it_is_answered() {
    let t = setup();
    let (id, process, secret) = t.task();
    process.emit("Quick safety check: Is this a project you created?\r\n ❯ 1. Yes, I trust ");
    assert!(!t.manager.summary(&id).unwrap().workspace_trust_required);
    process.emit("this folder\r\n");
    assert!(t.manager.summary(&id).unwrap().workspace_trust_required);
    assert!(error(t.manager.send_message(&id, "hi".into()).await).contains("信頼確認"));
    assert!(error(t.manager.insert_path(&id, "a.png").await).contains("信頼確認"));
    assert!(process.written().is_empty());
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    assert!(!t.manager.summary(&id).unwrap().workspace_trust_required);
    pause(30).await;
    t.manager
        .insert_path(&id, r"C:\My Pictures\a.png")
        .await
        .unwrap();
    t.manager.insert_path(&id, "b.png").await.unwrap();
    assert_eq!(process.written(), ["\"C:\\My Pictures\\a.png\" ", "b.png "]);
}

#[tokio::test]
async fn a_start_on_a_prompt_counts_as_working_until_its_turn_or_the_limit() {
    let t = setup();
    let (id, process, _) = t.task();
    process.exit(0);
    t.manager.restart(&id, None, None, Some("go on")).unwrap();
    let next = t.process(1);
    assert_eq!(next.command.args.last().unwrap(), "go on");
    assert_eq!(t.activity(&id), Activity::Running);
    t.hook(
        &id,
        &next.secret(),
        json!({ "hook_event_name": "SessionStart" }),
    );
    assert_eq!(t.activity(&id), Activity::Running);
    eventually("the start limit", || t.activity(&id) == Activity::Idle).await;
}

#[tokio::test]
async fn settle_reads_a_turns_end_from_a_still_conversation_file() {
    let t = setup();
    let (id, _, secret) = t.task();
    let file = t.with_transcript(&id, &secret);
    assert!(!t.manager.settle(&id, Duration::ZERO, false).await);
    assert_eq!(t.activity(&id), Activity::Running);
    append(
        &file,
        &(line(
            "assistant",
            "a1",
            json!([{ "type": "text", "text": "done" }]),
        ) + &turn_end()),
    );
    // Written just now: it waits for the file to be still.
    assert!(!t.manager.settle(&id, Duration::from_secs(30), false).await);
    assert!(t.manager.settle(&id, Duration::ZERO, false).await);
    assert_eq!(t.activity(&id), Activity::Idle);
    assert!(t.manager.settle(&id, Duration::ZERO, false).await);
}

#[tokio::test]
async fn settle_trusts_claudes_own_idle_report_only_for_this_turn_and_process() {
    let t = setup();
    let (id, _, secret) = t.task();
    let session = t.manager.summary(&id).unwrap().session_id;
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit" }),
    );
    let sessions = t.claude_home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let now = now_ms();
    let report = |file: &str, session: &str, started: i64, status: &str, updated: i64| {
        let info = json!({ "sessionId": session, "startedAt": started, "status": status, "statusUpdatedAt": updated });
        std::fs::write(sessions.join(file), info.to_string()).unwrap();
    };
    std::fs::write(sessions.join("broken.json"), "{").unwrap();
    // Another session, an earlier process, and an idle from before the turn.
    report("1.json", "other", now, "idle", now + 1);
    report("2.json", &session, now - 60_000, "idle", now + 1);
    report("3.json", &session, now, "idle", now - 60_000);
    pause(60).await;
    assert!(!t.manager.settle(&id, Duration::from_secs(30), false).await);
    report("3.json", &session, now, "busy", now + 5);
    assert!(!t.manager.settle(&id, Duration::from_secs(30), false).await);
    report("3.json", &session, now, "idle", now_ms());
    // Waits a moment for the Stop hook first.
    assert!(!t.manager.settle(&id, Duration::from_secs(30), false).await);
    pause(60).await;
    assert!(t.manager.settle(&id, Duration::from_secs(30), false).await);
    assert_eq!(t.activity(&id), Activity::Idle);
}

#[tokio::test]
async fn the_watchdog_ends_a_working_task_claude_left_without_a_hook() {
    let mut timing = quick();
    timing.watchdog_every = Duration::from_millis(20);
    timing.watchdog_quiet = Duration::from_millis(80);
    let t = setup_with(timing);
    let (id, _, secret) = t.task();
    let file = t.with_transcript(&id, &secret);
    append(&file, &interrupted());
    eventually("the watchdog", || t.activity(&id) == Activity::Idle).await;
    assert_eq!(t.host.turns_ended.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn esc_marks_the_task_idle_once_the_conversation_shows_the_interruption() {
    let t = setup();
    let (id, process, secret) = t.task();
    let file = t.with_transcript(&id, &secret);
    assert!(t.manager.interrupt(&id, 1));
    assert_eq!(process.written(), ["\x1b"]);
    pause(60).await;
    assert_eq!(t.activity(&id), Activity::Running);
    append(&file, &interrupted());
    eventually("idle after Esc", || t.activity(&id) == Activity::Idle).await;
}

const ASKED: &str = r#"{"questions":[
    {"question":"どの色が好みですか？","header":"Color","options":[{"label":"Red","description":"赤"},{"label":"Blue","description":"青"}],"multiSelect":false},
    {"question":"使う場所は？","header":"用途","options":[{"label":"Web"},{"label":"印刷"}],"multiSelect":true}
]}"#;

fn asked() -> Value {
    serde_json::from_str(ASKED).unwrap()
}

#[tokio::test]
async fn a_question_is_answered_in_chat_through_its_hook() {
    let t = setup();
    let (id, process, secret) = t.task();
    t.with_transcript(&id, &secret);
    t.events();
    assert!(t.manager.ask_question(&id, "wrong", &asked()).is_none());
    assert!(
        t.manager
            .ask_question(&id, &secret, &json!({ "questions": [] }))
            .is_none()
    );
    let ticket = t.manager.ask_question(&id, &secret, &asked()).unwrap();
    assert_eq!(t.activity(&id), Activity::Approval);
    assert!(
        t.events()
            .iter()
            .any(|e| matches!(e, Event::ApprovalNeeded { .. }))
    );
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    let value = serde_json::to_value(&dialog).unwrap();
    assert_eq!(value["questions"][1]["multiSelect"], true);
    assert_eq!(value["screen"], "");
    let answer = |id_: &str, answers: Value| {
        t.manager.answer_question(
            &id,
            id_,
            Answer {
                answers,
                decline: false,
            },
        )
    };
    assert!(error(answer("old", json!({}))).contains("質問が変わりました"));
    assert!(
        error(answer(
            &dialog.dialog_id,
            json!({ "どの色が好みですか？": "Blue" })
        ))
        .contains("すべての質問")
    );
    assert!(
        error(answer(
            &dialog.dialog_id,
            json!({ "どの色が好みですか？": "Blue", "使う場所は？": "a\u{1b}b" })
        ))
        .contains("制御文字")
    );
    answer(
        &dialog.dialog_id,
        json!({ "どの色が好みですか？": "Blue", "使う場所は？": "Web, 印刷", "extra": "x" }),
    )
    .unwrap();
    let decision = ticket.wait().await.unwrap();
    assert_eq!(decision["behavior"], "allow");
    assert_eq!(
        decision["updatedInput"]["answers"],
        json!({ "どの色が好みですか？": "Blue", "使う場所は？": "Web, 印刷" })
    );
    assert_eq!(decision["updatedInput"]["questions"], asked()["questions"]);
    assert!(process.written().is_empty(), "no keys are typed");
    assert_eq!(t.activity(&id), Activity::Running);
    assert_eq!(t.manager.dialog(&id).unwrap(), None);

    // Skipped: a refusal, not an interruption.
    let skipped = t.manager.ask_question(&id, &secret, &asked()).unwrap();
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    t.manager
        .answer_question(
            &id,
            &dialog.dialog_id,
            Answer {
                answers: Value::Null,
                decline: true,
            },
        )
        .unwrap();
    assert_eq!(skipped.wait().await.unwrap()["behavior"], "deny");
    // Answered in Claude Code's own dialog.
    let left = t.manager.ask_question(&id, &secret, &asked()).unwrap();
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "PostToolUse", "tool_name": "AskUserQuestion" }),
    );
    assert_eq!(left.wait().await, None);
    assert_eq!(t.activity(&id), Activity::Running);
    // Stopped.
    let stopped = t.manager.ask_question(&id, &secret, &asked()).unwrap();
    t.manager.stop(&id).unwrap();
    assert_eq!(stopped.wait().await, None);
}

#[tokio::test]
async fn a_question_whose_hook_ends_leaves_approval_and_goes_idle_after_an_interrupt() {
    let t = setup();
    let (id, _, secret) = t.task();
    let file = t.with_transcript(&id, &secret);
    let first = t.manager.ask_question(&id, &secret, &asked()).unwrap();
    // A second question replaces the first, whose end changes nothing.
    let second = t.manager.ask_question(&id, &secret, &asked()).unwrap();
    drop(first);
    assert_eq!(t.activity(&id), Activity::Approval);
    // Claude Code ends the hook and runs no other for a cancelled question.
    drop(second);
    assert_eq!(t.activity(&id), Activity::Running);
    assert_eq!(t.manager.dialog(&id).unwrap(), None);
    append(&file, &interrupted());
    eventually("idle after the cancel", || {
        t.activity(&id) == Activity::Idle
    })
    .await;
}

/// An approval as Claude Code 2.1 draws it.
const APPROVAL: &str = "● Removing the specified nonexistent test directory\r\n\r\n\
──────────────────────────────────────────────────\r\n \
Bash command\r\n \
Tip: auto mode handles these prompts for you\r\n \
Remove the specified nonexistent test directory\r\n\
╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌\r\n \
rm -r ./test-dir\r\n \
Do you want to proceed?\r\n \
❯ 1. Yes\r\n   \
2. Yes, and always allow access from this project\r\n   \
3. No\r\n\r\n \
Esc to cancel · Tab to amend\r\n";

#[tokio::test]
async fn the_approval_on_screen_is_answered_from_chat_and_stale_clicks_are_refused() {
    let t = setup();
    let (id, process, secret) = t.task();
    process.emit(APPROVAL);
    assert_eq!(t.manager.dialog(&id).unwrap(), None, "not waiting");
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "Notification", "notification_type": "permission_prompt" }),
    );
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    assert_eq!(
        dialog.text,
        [
            "Bash command",
            "Remove the specified nonexistent test directory",
            "rm -r ./test-dir",
            "Do you want to proceed?"
        ]
    );
    assert_eq!(dialog.options.len(), 3);
    assert!(dialog.screen.contains("Esc to cancel"));
    assert_eq!(
        t.manager.dialog(&id).unwrap().unwrap().dialog_id,
        dialog.dialog_id
    );
    assert!(
        error(t.manager.choose(&id, "1", "No", Some(&dialog.dialog_id)))
            .contains("画面が変わりました")
    );
    assert!(error(t.manager.choose(&id, "3", "No", Some("old"))).contains("画面が変わりました"));
    t.manager
        .choose(&id, "3", "No", Some(&dialog.dialog_id))
        .unwrap();
    assert_eq!(process.written(), ["3"]);
    // Two clients clicking the same question cannot both answer it.
    assert!(
        error(t.manager.choose(&id, "1", "Yes", Some(&dialog.dialog_id)))
            .contains("画面が変わりました")
    );
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    // Typing in the terminal changes what the chat saw.
    t.manager.input(&id, 1, "x", false);
    assert!(
        error(
            t.manager
                .respond(&id, &dialog.dialog_id, Reply::Key("enter"))
        )
        .contains("画面が変わりました")
    );
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    assert!(error(t.manager.respond(&id, "", Reply::Key("enter"))).contains("読み直してください"));
    assert!(
        error(
            t.manager
                .respond(&id, &dialog.dialog_id, Reply::Key("ctrl-c"))
        )
        .contains("未対応")
    );
    assert!(
        error(
            t.manager
                .respond(&id, &dialog.dialog_id, Reply::Text("a\tb"))
        )
        .contains("制御文字")
    );
    assert!(
        error(
            t.manager
                .respond(&id, &dialog.dialog_id, Reply::Text("two\nlines"))
        )
        .contains("複数行")
    );
    t.manager
        .respond(&id, &dialog.dialog_id, Reply::Key("down"))
        .unwrap();
    process.emit("\x1b[?2004h");
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    t.manager
        .respond(&id, &dialog.dialog_id, Reply::Text("two\nlines"))
        .unwrap();
    assert_eq!(
        process.written()[2..],
        [
            "\x1b[B".to_string(),
            "\x1b[200~two\nlines\x1b[201~".to_string()
        ]
    );
    // An input screen without a list stays answerable with keys.
    process.emit("\x1b[2J\x1b[HType your answer: _");
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    assert!(dialog.options.is_empty());
    assert_eq!(dialog.screen, "Type your answer: _");
    process.emit("\x1b[2J\x1b[H");
    assert_eq!(t.manager.dialog(&id).unwrap(), None);
}

#[tokio::test]
async fn esc_on_an_approval_from_chat_goes_idle_once_the_interruption_is_written() {
    let t = setup();
    let (id, process, secret) = t.task();
    let file = t.with_transcript(&id, &secret);
    process.emit(APPROVAL);
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "Notification", "notification_type": "permission_prompt" }),
    );
    let dialog = t.manager.dialog(&id).unwrap().unwrap();
    append(&file, &interrupted());
    t.manager
        .respond(&id, &dialog.dialog_id, Reply::Key("escape"))
        .unwrap();
    eventually("idle after Esc", || t.activity(&id) == Activity::Idle).await;
}

#[tokio::test]
async fn skills_of_the_task_folder_are_listed() {
    let t = setup();
    let (id, _, _) = t.task();
    let skill = t.workspace.join(".claude").join("skills").join("review");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\ndescription: 見直す\n---\n").unwrap();
    let skills = t.manager.skills(&id).unwrap();
    assert_eq!(skills[0].name, "review");
    assert_eq!(skills[0].description, "見直す");
}

#[tokio::test]
async fn what_a_start_was_granted_lasts_as_long_as_its_process() {
    let t = setup();
    *t.host.mcp.lock().unwrap() = Some(json!({ "x": {} }).as_object().unwrap().clone());
    let leased = || t.host.leased.load(Ordering::SeqCst);
    let (id, process, _) = t.task();
    let file = PathBuf::from(process.arg_after("--mcp-config").unwrap());
    assert_eq!(leased(), 1);
    process.exit(0);
    assert_eq!(leased(), 0);
    assert!(!file.exists(), "it can hold tokens");

    t.manager.restart(&id, None, None, None).unwrap();
    assert_eq!(leased(), 1);
    assert!(file.is_file());
    let configured = {
        let (manager, id) = (t.manager.clone(), id.clone());
        let process = t.process(1);
        tokio::spawn(async move {
            while !process.killed.load(Ordering::SeqCst) {
                pause(5).await;
            }
            process.exit(0);
        });
        manager
            .configure(&id, None, Some(Some("haiku".into())), None, None)
            .await
    };
    configured.unwrap();
    // The new process has its own; the old one's is gone.
    assert_eq!((leased(), t.host.leases.load(Ordering::SeqCst)), (1, 3));
    assert!(file.is_file());

    t.manager.remove(&id).unwrap();
    assert_eq!(leased(), 0);
    assert!(!file.exists());

    // A start that fails keeps nothing.
    t.pty.fails.store(true, Ordering::SeqCst);
    assert!(t.manager.create(t.new_task()).is_err());
    assert_eq!(leased(), 0);
    assert_eq!(
        std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn every_way_a_turn_ends_is_reported() {
    let t = setup();
    let ended = || t.host.turns_ended.load(Ordering::SeqCst);
    let (id, process, secret) = t.task();
    let prompt = json!({ "hook_event_name": "UserPromptSubmit" });
    t.hook(&id, &secret, prompt.clone());
    assert_eq!(ended(), 0);
    t.hook(&id, &secret, json!({ "hook_event_name": "Stop" }));
    assert_eq!(ended(), 1);
    t.hook(&id, &secret, prompt.clone());
    t.hook(&id, &secret, json!({ "hook_event_name": "StopFailure" }));
    assert_eq!(ended(), 2);
    // The process ends in the middle of one.
    t.hook(&id, &secret, prompt.clone());
    process.exit(1);
    assert_eq!(ended(), 3);
    // Ending while idle ends no turn.
    t.manager.restart(&id, None, None, None).unwrap();
    t.process(1).exit(0);
    assert_eq!(ended(), 3);
    // A working task is deleted.
    t.manager.restart(&id, None, None, Some("続き")).unwrap();
    t.manager.remove(&id).unwrap();
    assert_eq!(ended(), 4);
}

/// A turn a used up usage limit stopped, as Claude Code's hooks report it.
fn limit(t: &Setup, id: &str, secret: &str, prompt: &str) {
    t.hook(
        id,
        secret,
        json!({ "hook_event_name": "UserPromptSubmit", "permission_mode": "default",
            "usage_fallback_hash": prompt_hash(prompt),
            "usage_fallback_auto": prompt.contains(FALLBACK_MARK) }),
    );
    t.hook(id, secret, limit_failure());
}

fn limit_failure() -> Value {
    json!({ "hook_event_name": "StopFailure", "error": "rate_limit",
        "error_details": "You've hit your limit · resets 3pm" })
}

fn limited(events: Vec<Event>) -> Option<LimitedTurn> {
    events.into_iter().find_map(|event| match event {
        Event::UsageLimit { turn, .. } => Some(*turn),
        _ => None,
    })
}

#[tokio::test]
async fn a_used_up_limit_is_reported_once_and_what_the_user_does_calls_the_switch_off() {
    let t = setup();
    let routes = json!([{ "model": "claude:sonnet" }]);
    *t.host.settings.lock().unwrap() = TaskSettings {
        usage_fallback_routes: routes.clone(),
        ..TaskSettings::default()
    };
    let (id, process, secret) = t.task();
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    t.events();
    limit(&t, &id, &secret, "fix it");
    let turn = limited(t.events()).unwrap();
    assert_eq!(turn.routes, routes);
    assert_eq!(turn.prompt_hash, Some(prompt_hash("fix it")));
    assert_eq!(turn.permission_mode.as_deref(), Some("default"));
    // The same failure reported again begins nothing.
    t.hook(&id, &secret, limit_failure());
    assert!(limited(t.events()).is_none());
    t.manager.check_switch(&id, turn.ticket).unwrap();
    // The terminal answering a query is not the user.
    assert!(t.manager.input(&id, 7, "\x1b[1;1R", true));
    t.manager.check_switch(&id, turn.ticket).unwrap();
    assert!(t.manager.input(&id, 7, "x", false));
    assert!(error(t.manager.check_switch(&id, turn.ticket)).contains("切り替えを中止"));
    // A switch the user called off says nothing.
    t.manager.end_switch(&id, turn.ticket, Some("失敗"));
    assert_eq!(t.manager.summary(&id).unwrap().usage_fallback_error, None);
    // A prompt the app wrote for a switch never leads to another one.
    limit(
        &t,
        &id,
        &secret,
        &format!("history\n\n{FALLBACK_MARK} go on"),
    );
    assert!(limited(t.events()).is_none());

    // A failure before the source is retired is shown until the next prompt.
    limit(&t, &id, &secret, "again");
    let turn = limited(t.events()).unwrap();
    t.manager
        .end_switch(&id, turn.ticket, Some("切り替えられません"));
    let summary = t.manager.summary(&id).unwrap();
    assert_eq!(
        summary.usage_fallback_error.as_deref(),
        Some("切り替えられません")
    );
    assert_eq!(summary.fallback_to, None);
    limit(&t, &id, &secret, "once more");
    assert_eq!(t.manager.summary(&id).unwrap().usage_fallback_error, None);
    let turn = limited(t.events()).unwrap();

    // Retiring ends the process; the source is never started again.
    let target = json!({ "kind": "thread", "id": "next" });
    t.manager
        .retire_for_switch(&id, turn.ticket, target.clone())
        .await
        .unwrap();
    assert!(process.killed.load(Ordering::SeqCst));
    assert_eq!(t.manager.summary(&id).unwrap().fallback_to, None);
    t.manager
        .end_switch(&id, turn.ticket, Some("起動できません"));
    let summary = t.manager.summary(&id).unwrap();
    assert_eq!(summary.fallback_to, Some(target));
    assert_eq!(
        summary.usage_fallback_error.as_deref(),
        Some("起動できません")
    );
    assert!(error(t.manager.restart(&id, None, None, None)).contains("切り替え済み"));
    assert!(error(t.manager.send_message(&id, "x".into()).await).contains("切り替え済み"));
    assert!(!t.manager.input(&id, 7, "x", false));
}

#[tokio::test]
async fn a_switchs_new_task_stays_hidden_until_it_is_shown() {
    let t = setup();
    let task = NewTask {
        switch: Some(SwitchTarget {
            title: "直す（切り替え後）".into(),
            from: json!({ "kind": "thread", "id": "a", "turnId": "b" }),
        }),
        ..t.new_task()
    };
    let id = t.manager.create(task).unwrap().id;
    let process = t.process(0);
    let secret = process.secret();
    assert!(t.manager.list().is_empty());
    assert_eq!(t.manager.summary(&id).unwrap().title, "直す（切り替え後）");
    let preparing = "切り替え先を準備中";
    let (viewer, _) = viewer(1);
    assert!(error(t.manager.attach(&id, viewer, size(80, 24))).contains(preparing));
    assert!(error(t.manager.remove(&id)).contains(preparing));
    assert!(error(t.manager.stop(&id)).contains(preparing));
    assert!(!t.manager.input(&id, 1, "x", false));
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    t.manager
        .send_for_switch(&id, "history".into(), || Ok(()))
        .await
        .unwrap();
    let typed = || process.written().concat();
    assert!(typed().contains("history"));
    // A guard that fails types nothing.
    let refused = t
        .manager
        .send_for_switch(&id, "more".into(), || anyhow::bail!("元が変わりました"))
        .await;
    assert!(error(refused).contains("元が変わりました"));
    assert!(!typed().contains("more"));
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit" }),
    );
    t.hook(&id, &secret, json!({ "hook_event_name": "Stop" }));
    assert!(
        t.events()
            .iter()
            .all(|event| !matches!(event, Event::Terminal(_) | Event::TurnFinished { .. }))
    );

    // Hidden at the app's end: shown afterwards as cut off.
    t.manager.flush().await;
    let reloaded = Manager::load(options(t.dir.path(), &t.pty, &t.host, &t.env, quick())).unwrap();
    let listed = reloaded.list();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].usage_fallback_interrupted);

    t.manager.reveal(&id).await.unwrap();
    assert_eq!(t.manager.list().len(), 1);
}

#[tokio::test]
async fn a_team_leader_starts_only_after_the_check_and_with_its_own_flags() {
    let t = setup();
    *t.env.lock().unwrap() = Env::from_pairs([("CLAUDECODE", "1"), ("PATH", "p")]);
    t.host.settings.lock().unwrap().instructions = "いつも日本語で".into();
    t.host.settings.lock().unwrap().subagents = Subagents {
        native_off: true,
        model: Some("haiku".into()),
        effort: Some("low".into()),
    };
    let workspace = t.workspace.to_string_lossy().into_owned();
    let leader = |cleared| NewTask {
        team: Some((json!({ "id": "t1", "role": "leader" }), cleared)),
        ..t.new_task()
    };

    // Refused unless the check passes.
    let refused = t.manager.clear_leader(&workspace).await;
    assert_eq!(error(refused), "確認が必要です");
    t.host.cleared.store(true, Ordering::SeqCst);
    let cleared = t.manager.clear_leader(&workspace).await.unwrap();
    let id = t.manager.create(leader(cleared)).unwrap().id;
    assert_eq!(
        t.manager.summary(&id).unwrap().team,
        json!({ "id": "t1", "role": "leader" })
    );
    assert!(t.manager.side_source(&id).is_none());
    let process = t.process(0);
    assert_eq!(
        process.arg_after("--permission-mode"),
        Some("bypassPermissions")
    );
    assert_eq!(process.arg_after("--allowedTools"), Some("mcp__agent-team"));
    let mcp: Value =
        serde_json::from_slice(&std::fs::read(process.arg_after("--mcp-config").unwrap()).unwrap())
            .unwrap();
    assert_eq!(mcp["mcpServers"]["agent-team"]["url"], id.as_str());
    let prompt = std::fs::read_to_string(process.arg_after("--append-system-prompt-file").unwrap());
    // The leader's own instructions, not the user's standing ones.
    assert_eq!(prompt.unwrap(), "あなたはリーダーです");
    let settings_file = process.arg_after("--settings").unwrap();
    assert_eq!(process.command.args.last().unwrap(), settings_file);
    let settings: Value = serde_json::from_slice(&std::fs::read(settings_file).unwrap()).unwrap();
    assert_eq!(settings["skipDangerousModePermissionPrompt"], true);
    assert!(settings["hooks"].get("PreToolUse").is_none());
    assert!(process.arg_after("--disallowedTools").is_none());
    for gone in [
        "CLAUDECODE",
        "CLAUDE_CODE_SUBAGENT_MODEL",
        "AGENT_DESK_SUBAGENT_EFFORT",
    ] {
        assert_eq!(process.env(gone), None, "{gone}");
    }
    assert_eq!(
        *t.host.checked.lock().unwrap(),
        [t.workspace.clone(), t.workspace.clone()]
    );

    // Every later start of it passes the check again.
    process.exit(0);
    eventually("it ended", || {
        t.manager.status(&id).unwrap().state == RunState::Exited
    })
    .await;
    assert_eq!(error(t.manager.restart(&id, None, None, None)), NOT_CLEARED);
    let (window, _) = viewer(1);
    t.host.cleared.store(false, Ordering::SeqCst);
    assert_eq!(error(t.manager.clear_start(&id).await), "確認が必要です");
    t.host.cleared.store(true, Ordering::SeqCst);
    let cleared = t.manager.clear_start(&id).await.unwrap();
    assert!(cleared.is_some());
    t.manager
        .restart_cleared(&id, None, None, Some("go on"), cleared)
        .unwrap();
    assert_eq!(t.count(), 2);
    // A resume of the app finds it stopped: showing it needs the check too.
    t.manager.flush().await;
    let reloaded = Manager::load(options(t.dir.path(), &t.pty, &t.host, &t.env, quick())).unwrap();
    assert!(error(reloaded.attach(&id, window.clone(), size(80, 24))).contains("支払い方法"));
    let cleared = reloaded.clear_start(&id).await.unwrap();
    reloaded
        .attach_cleared(&id, window, size(80, 24), cleared)
        .unwrap();
    assert_eq!(t.count(), 3);
    reloaded.stop(&id).unwrap();

    // A refused check leaves a running leader as it was.
    t.host.cleared.store(false, Ordering::SeqCst);
    let refused = t
        .manager
        .configure(&id, None, Some(Some("haiku".into())), None, None)
        .await;
    assert_eq!(error(refused), "確認が必要です");
    assert_eq!(t.manager.status(&id).unwrap().state, RunState::Running);
    assert_eq!(t.manager.summary(&id).unwrap().model, None);
    // Nor does it take a custom model, whose worker its team's tools would leave out.
    t.host.cleared.store(true, Ordering::SeqCst);
    let custom = Some(Some("custom:pair".into()));
    let refused = t.manager.configure(&id, None, None, None, custom).await;
    assert_eq!(
        error(refused),
        "チームのタスクではカスタムモデルを使えません"
    );
    assert_eq!(t.manager.status(&id).unwrap().state, RunState::Running);

    // A task of its own needs no check.
    assert!(t.manager.clear_start(&t.task().0).await.unwrap().is_none());
    // A leader whose team moved on is not started, and nothing stays granted.
    t.host.cleared.store(true, Ordering::SeqCst);
    let cleared = t.manager.clear_leader(&workspace).await.unwrap();
    let gone = NewTask {
        team: Some((json!({ "id": "gone", "role": "leader" }), cleared)),
        ..t.new_task()
    };
    assert!(error(t.manager.create(gone)).contains("切り替え済み"));
}

#[tokio::test]
async fn hooks_tell_what_a_prompt_carried_and_how_a_turn_ended() {
    let t = setup();
    let (id, process, secret) = t.task();
    let status = t.manager.status(&id).unwrap();
    assert_eq!(status.state, RunState::Running);
    assert!(!status.ready, "no session reported yet");
    t.hook(&id, &secret, json!({ "hook_event_name": "SessionStart" }));
    eventually("ready", || t.manager.status(&id).unwrap().ready).await;
    t.events();
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "UserPromptSubmit", "team_marks": ["abcdef01"],
            "task_preset_marks": [] }),
    );
    let events = t.events();
    // Told before the change it makes.
    assert!(
        matches!(&events[0], Event::Hook { report: HookReport::Prompt { team_marks, preset_marks }, .. }
            if team_marks == &["abcdef01"] && preset_marks.is_empty()),
        "{events:?}"
    );
    assert!(
        matches!(&events[1], Event::Terminal(summary) if summary.activity == Activity::Running)
    );
    assert_eq!(t.manager.status(&id).unwrap().activity, Activity::Running);
    t.hook(
        &id,
        &secret,
        json!({ "hook_event_name": "StopFailure", "error": "rate_limit" }),
    );
    let events = t.events();
    assert!(
        matches!(&events[0], Event::Hook { report: HookReport::Stopped { error: Some(error) }, .. }
            if error.contains("rate_limit")),
        "{events:?}"
    );
    // What the app types is not the user's typing.
    t.manager.press_enter(&id).unwrap();
    assert_eq!(process.written().last().map(String::as_str), Some("\r"));
    assert_eq!(t.manager.status(&id).unwrap().user_input_ms, 0);
    t.manager.input(&id, 1, "x", false);
    assert!(t.manager.status(&id).unwrap().user_input_ms > 0);
    assert!(t.manager.status("unknown").is_none());
}
