//! The manager with the real Windows pseudo console and the fake claude: the
//! hooks go the whole way (the command from `--settings` → the hook client →
//! HTTP → the manager). The real claude is never run.
#![cfg(windows)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ad_claude::hook_client::{HOOK_PATH, QUESTION_PATH};
use ad_claude::hooks::Activity;
use ad_claude::launch::Env;
use ad_claude::manager::{
    Answer, Event, Host, Manager, NewTask, Options, RunState, TaskSettings, Timing, Viewer,
};
use ad_claude::pty::{NativePty, PtyCommand, PtySink, PtySpawner};
use ad_claude::screen::Size;
use ad_claude::usage::NoPrices;
use serde_json::{Value, json};

/// Cargo builds the example beside the tests' folder.
fn fake_claude() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let fake = test
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("examples")
        .join("fake-claude.exe");
    assert!(
        fake.is_file(),
        "{} is missing: run `cargo test -p ad-claude` (it builds the examples)",
        fake.display()
    );
    fake
}

struct TestHost {
    url: String,
    events: Mutex<Vec<Event>>,
}

impl Host for TestHost {
    fn hook_url(&self) -> String {
        self.url.clone()
    }
    fn settings(&self, _model: Option<&str>) -> TaskSettings {
        TaskSettings::default()
    }
    fn event(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

/// The server's two hook paths, enough of them for this test.
fn serve(mut stream: TcpStream, manager: &Manager, runtime: &tokio::runtime::Handle) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    let (path, body) = loop {
        let count = stream.read(&mut chunk).unwrap_or(0);
        if count == 0 {
            return;
        }
        request.extend_from_slice(&chunk[..count]);
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&request[..end]).into_owned();
        let length: usize = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .unwrap_or(0);
        if request.len() >= end + 4 + length {
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let body: Value = serde_json::from_slice(&request[end + 4..end + 4 + length]).unwrap();
            break (path, body);
        }
    };
    let id = body["id"].as_str().unwrap_or("");
    let secret = body["secret"].as_str().unwrap_or("");
    let (status, reply) = match path.as_str() {
        HOOK_PATH if manager.hook(id, secret, &body["event"]) => (204, String::new()),
        QUESTION_PATH => match manager.ask_question(id, secret, &body["input"]) {
            Some(ticket) => match runtime.block_on(ticket.wait()) {
                Some(decision) => (200, json!({ "decision": decision }).to_string()),
                None => (204, String::new()),
            },
            None => (204, String::new()),
        },
        _ => (403, String::new()),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
}

struct Setup {
    _dir: tempfile::TempDir,
    manager: Manager,
    host: Arc<TestHost>,
    log: PathBuf,
    workspace: PathBuf,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("作業 フォルダ");
    let claude_home = dir.path().join("claude");
    let log = dir.path().join("starts.jsonl");
    std::fs::create_dir_all(&workspace).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = Arc::new(TestHost {
        url: format!("http://127.0.0.1:{port}{HOOK_PATH}"),
        events: Mutex::default(),
    });
    // Only what a Windows program needs: nothing of the user's reaches the fake.
    let mut pairs: Vec<(String, String)> = ["SystemRoot", "PATH", "TEMP", "TMP"]
        .into_iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
        .collect();
    pairs.push((
        "CLAUDE_CONFIG_DIR".into(),
        claude_home.to_string_lossy().into_owned(),
    ));
    pairs.push(("FAKE_CLAUDE_LOG".into(), log.to_string_lossy().into_owned()));
    let env = Env::from_pairs(pairs);
    let fake = fake_claude();
    let program = fake.clone();
    let manager = Manager::load(Options {
        store_file: dir.path().join("terminals.json"),
        data_dir: dir.path().join("data with space"),
        claude_home,
        claude_config: dir.path().join("claude.json"),
        hook_program: fake,
        spawner: Arc::new(NativePty),
        environment: Arc::new(move || env.clone()),
        find_claude: Arc::new(move |_| Some(program.clone())),
        host: host.clone(),
        pricer: Arc::new(NoPrices),
        timing: Timing {
            ready_delay: Duration::from_millis(100),
            send_retry: Duration::from_millis(300),
            idle_grace: Duration::from_millis(100),
            ..Timing::default()
        },
    })
    .unwrap();
    let hooks = Arc::new(OnceLock::new());
    let _ = hooks.set(manager.clone());
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let hooks = hooks.clone();
            let runtime = runtime.clone();
            std::thread::spawn(move || {
                if let Some(manager) = hooks.get() {
                    serve(stream, manager, &runtime);
                }
            });
        }
    });
    Setup {
        _dir: dir,
        manager,
        host,
        log,
        workspace,
    }
}

/// The screen's text without escape sequences and spaces (a serialized screen
/// may move the cursor over blanks instead of writing them).
fn plain(snapshot: &str) -> String {
    let sequences =
        regex::Regex::new("\x1b(\\[[0-9;?<>=]*[ -/]*[@-~]|\\][^\x07\x1b]*(\x07|\x1b\\\\)|.)")
            .unwrap();
    sequences
        .replace_all(snapshot, "")
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect()
}

const SIZE: Size = Size {
    cols: 100,
    rows: 30,
};

impl Setup {
    /// What a window that opens the task now sees.
    fn screen(&self, id: &str) -> String {
        let reply = self
            .manager
            .attach(id, Viewer::new(99, |_| {}), SIZE)
            .unwrap();
        self.manager.detach(id, 99);
        reply["snapshot"].as_str().unwrap().to_string()
    }

    async fn until(&self, what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..1500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never happened: {what}");
    }

    async fn shows(&self, id: &str, text: &str) {
        let wanted: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
        for _ in 0..1500 {
            if plain(&self.screen(id)).contains(&wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the screen never showed {text:?}:\n{:?}", self.screen(id));
    }

    fn activity(&self, id: &str) -> Activity {
        self.manager.summary(id).unwrap().activity
    }

    fn finished_turns(&self) -> usize {
        self.host
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::TurnFinished { .. }))
            .count()
    }

    fn starts(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Sends a message and waits until its turn ended.
    async fn turn(&self, id: &str, text: &str) {
        let before = self.finished_turns();
        self.manager.send_message(id, text.into()).await.unwrap();
        self.until("the turn's end", || self.finished_turns() > before)
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_runs_in_the_windows_terminal_and_reports_through_its_hooks() {
    let t = setup();
    let manager = &t.manager;
    let task = manager
        .create(NewTask {
            workspace: t.workspace.to_string_lossy().into_owned(),
            ..NewTask::default()
        })
        .unwrap();
    let id = task.id.as_str();

    // Started, shown, and its session reported by a hook.
    t.shows(id, "mode: new").await;
    t.shows(id, &format!("session: {}", task.session_id)).await;
    t.until("SessionStart", || {
        manager.summary(id).unwrap().model_in_use.as_deref() == Some("claude-fake")
    })
    .await;

    // A message typed from outside, with wide characters and two lines.
    t.turn(id, "こんにちは 世界").await;
    t.shows(id, "echo: こんにちは 世界").await;
    t.turn(id, "一行目\n二行目").await;
    let (chat, file) = manager.conversation(id, None, 0, None).await.unwrap();
    assert!(file.is_some());
    let chat = serde_json::to_value(&chat).unwrap();
    assert_eq!(
        chat["turns"][0]["user"]["text"], "こんにちは 世界",
        "{chat}"
    );
    assert_eq!(chat["turns"][1]["user"]["text"], "一行目\n二行目", "{chat}");
    assert_eq!(chat["turns"][1]["status"], "done", "{chat}");
    // The title came from the terminal, and the default one is not a name.
    assert_eq!(manager.summary(id).unwrap().title, "Claude Code");

    // AskUserQuestion: shown as questions, answered through the hook.
    manager.send_message(id, "ask".into()).await.unwrap();
    t.until("the question", || t.activity(id) == Activity::Approval)
        .await;
    let dialog = manager.dialog(id).unwrap().unwrap();
    assert_eq!(dialog.questions.as_ref().unwrap()[0].header, "Color");
    let before = t.finished_turns();
    manager
        .answer_question(
            id,
            &dialog.dialog_id,
            Answer {
                answers: json!({ "どの色が好みですか？": "Blue" }),
                decline: false,
            },
        )
        .unwrap();
    t.shows(id, "answered: Blue").await;
    t.until("the answer's turn end", || t.finished_turns() > before)
        .await;

    // An approval read off the screen and answered by its number.
    manager.send_message(id, "approve".into()).await.unwrap();
    t.until("the approval", || t.activity(id) == Activity::Approval)
        .await;
    t.shows(id, "Do you want to proceed?").await;
    t.until("the options on screen", || {
        manager
            .dialog(id)
            .unwrap()
            .is_some_and(|dialog| dialog.options.len() == 2)
    })
    .await;
    let dialog = manager.dialog(id).unwrap().unwrap();
    assert!(
        dialog.text.iter().any(|line| line == "rm -r ./test-dir"),
        "{dialog:?}"
    );
    manager
        .choose(id, "1", "Yes", Some(&dialog.dialog_id))
        .unwrap();
    t.shows(id, "approved").await;
    t.until("idle after the approval", || {
        t.activity(id) == Activity::Idle
    })
    .await;

    // Esc stops a working turn, which runs no Stop hook.
    manager.send_message(id, "work".into()).await.unwrap();
    t.until("working", || t.activity(id) == Activity::Running)
        .await;
    t.shows(id, "Working").await;
    assert!(manager.busy());
    assert!(manager.interrupt(id, 1));
    t.shows(id, "Interrupted").await;
    t.until("idle after Esc", || t.activity(id) == Activity::Idle)
        .await;

    // A resize reaches the program, which Ctrl+L then draws again.
    manager.resize(id, 1, Size { cols: 90, rows: 25 }, true);
    t.until("the new size", || {
        let reply = manager
            .attach(id, Viewer::new(1, |_| {}), Size { cols: 90, rows: 25 })
            .unwrap();
        plain(reply["snapshot"].as_str().unwrap()).contains("size:90x25")
    })
    .await;
    manager.detach(id, 1);

    // A new model restarts the idle program on the same conversation.
    manager
        .configure(
            id,
            None,
            Some(Some("haiku".into())),
            Some(Some("low".into())),
            None,
        )
        .await
        .unwrap();
    t.shows(id, "mode: resumed").await;
    t.shows(id, "model: haiku").await;
    let starts = t.starts();
    assert_eq!(starts.len(), 2, "{starts:?}");
    let args = starts[1]["args"].as_array().unwrap();
    assert_eq!(args[0], "--resume");
    assert_eq!(args[1], task.session_id.as_str());
    assert!(args.contains(&json!("--effort")) && args.contains(&json!("low")));
    assert_eq!(starts[1]["env"]["TERM"], "xterm-256color");
    assert_eq!(starts[1]["env"]["AGENT_DESK_TERMINAL_ID"], id);

    // The program leaves by itself.
    t.until("SessionStart after the restart", || {
        manager.summary(id).unwrap().model_in_use.as_deref() == Some("haiku")
    })
    .await;
    manager.send_message(id, "/quit".into()).await.unwrap();
    t.until("the exit", || {
        manager.summary(id).unwrap().state == RunState::Exited
    })
    .await;
    assert_eq!(manager.summary(id).unwrap().exit_code, Some(0));
    t.shows(id, "bye").await;

    // Started again, then ended on request.
    manager.restart(id, None, None, None).unwrap();
    t.shows(id, "mode: resumed").await;
    manager.stop(id).unwrap();
    t.until("the stop", || {
        manager.summary(id).unwrap().state == RunState::Exited
    })
    .await;
    manager.shutdown().await;
}

struct Ended(std::sync::mpsc::Sender<()>);

impl PtySink for Ended {
    fn data(&mut self, _bytes: &[u8]) {}
    fn exited(&mut self, _code: i32) {
        let _ = self.0.send(());
    }
}

/// A program that stays a while.
const STAYS: [&str; 3] = ["-n", "20", "127.0.0.1"];

#[test]
fn the_end_is_reported_though_another_program_got_the_consoles_pipes() {
    let windows = std::env::var("SystemRoot").unwrap();
    let ping = PathBuf::from(windows).join(r"System32\PING.EXE");
    for _ in 0..3 {
        // Started with pipes while the console is made, as the app starts Codex or a
        // shell command: Windows hands some of them the console's end of the output.
        let program = ping.clone();
        let starting = std::thread::spawn(move || {
            let start = |_| {
                std::process::Command::new(&program)
                    .args(STAYS)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            };
            (0..6).map(start).collect::<Vec<_>>()
        });
        let command = PtyCommand {
            program: ping.clone(),
            args: STAYS.map(String::from).to_vec(),
            cwd: std::env::temp_dir(),
            env: std::env::vars_os().collect(),
            cols: 80,
            rows: 24,
        };
        let (sender, ended) = std::sync::mpsc::channel();
        let terminal = NativePty.spawn(command, Box::new(Ended(sender))).unwrap();
        let mut others = starting.join().unwrap();
        terminal.kill();
        let reported = ended.recv_timeout(Duration::from_secs(8));
        for other in &mut others {
            let _ = other.kill();
            let _ = other.wait();
        }
        reported.expect("the end of the program");
    }
}
