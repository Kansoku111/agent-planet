//! `skills.translate` through the WebSocket, with the fake claude and a scripted Codex: no
//! model is called and nothing of the user's Claude Code or Codex is read.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ad_codex::Program;
use ad_server::backend::BackendOptions;
use ad_server::server::{self, Running, ServerConfig};
use common::{Folder, Opened, TOKEN, Window, claude_options, services_at};
use serde_json::{Value, json};

const AUTH_REQUIRED: &str = "Claude Code の認証方法の確認が必要です。";
const FAKE_CODEX: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fake/translate-app-server.mjs"
);

/// Cargo builds the example beside the tests' folder.
fn fake_claude() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let fake = test
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("examples")
        .join(format!(
            "fake-claude-server{}",
            std::env::consts::EXE_SUFFIX
        ));
    assert!(
        fake.is_file(),
        "{} is missing: run `cargo test -p ad-server` (it builds the examples)",
        fake.display()
    );
    fake
}

fn codex(folder: &Folder) -> BackendOptions {
    let program = Program {
        path: "node".into(),
        args: [
            FAKE_CODEX.to_string(),
            "--log".into(),
            folder.0.join("codex.jsonl").to_string_lossy().into_owned(),
            "--control".into(),
            folder
                .0
                .join("codex-control.json")
                .to_string_lossy()
                .into_owned(),
        ]
        .to_vec(),
    };
    let mut backend = services_at("http://127.0.0.1:9", Opened::default());
    backend.codex = Some(Arc::new(move || Ok(program.clone())));
    backend
}

async fn start(folder: &Folder) -> (Running, Window) {
    let log = folder.0.join("claude.jsonl").to_string_lossy().into_owned();
    let config = ServerConfig {
        paths: folder.paths(),
        web_dist: folder.0.join("ui"),
        dev: false,
        code_stamp: "stamp".into(),
        token: TOKEN.into(),
        backend: codex(folder),
        setup: None,
        desktop: Arc::new(common::FakeDesktop::default()),
        user: ad_server::config::UserFolders {
            home: Some(folder.0.join("user")),
            agents: Some(folder.0.join("user").join(".agents")),
        },
        claude: claude_options(folder, Some(fake_claude()), &[("FAKE_CLAUDE_LOG", &log)]),
        ops: ad_server::ops::OpsOptions::offline(),
    };
    let running = server::start(config, server::bind(0, 1).await.unwrap()).unwrap();
    let window = Window::open(&running).await;
    (running, window)
}

fn lines(file: &Path) -> Vec<Value> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The fake claude's translating runs.
fn claude_runs(folder: &Folder) -> Vec<Value> {
    lines(&folder.0.join("claude.jsonl"))
        .into_iter()
        .filter(|line| line["translate"].is_string())
        .collect()
}

/// The parameters of the requests of `method` the fake Codex got.
fn codex_requests(folder: &Folder, method: &str) -> Vec<Value> {
    lines(&folder.0.join("codex.jsonl"))
        .into_iter()
        .filter(|line| line["method"] == method)
        .map(|line| line["params"].clone())
        .collect()
}

fn skill(work: &Path, name: &str, description: &str) {
    let dir = work.join(".claude").join("skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let text = format!("---\nname: {name}\ndescription: {description}\n---\nDo it.\n");
    std::fs::write(dir.join("SKILL.md"), text).unwrap();
}

/// The listed row of each skill, by name.
async fn rows(window: &mut Window, work: &Path) -> Value {
    let place = json!({ "workspace": work.to_string_lossy() });
    let listed = window.ok("skills.overview", place).await;
    let rows = listed["skills"].as_array().unwrap();
    rows.iter()
        .map(|row| (row["name"].as_str().unwrap().to_string(), row.clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn translate(work: &Path, engine: &str) -> Value {
    json!({ "workspace": work.to_string_lossy(), "engine": engine })
}

#[tokio::test]
async fn haiku_translates_only_with_a_confirmed_sign_in() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    for number in 0..12 {
        let name = format!("skill-{number:02}");
        skill(&work, &name, &format!("Does thing number {number}"));
    }
    skill(&work, "japanese", "日本語の説明");
    let (running, mut window) = start(&folder).await;

    let listed = rows(&mut window, &work).await;
    assert_eq!(listed["skill-00"]["translatable"], true);
    assert_eq!(listed["japanese"]["translatable"], false);

    // Nothing is sent before the user confirmed how Claude Code is paid.
    let refused = window
        .request("skills.translate", translate(&work, "haiku"))
        .await
        .unwrap_err();
    assert!(refused.starts_with(AUTH_REQUIRED), "{refused}");
    assert_eq!(claude_runs(&folder).len(), 0);

    // The dialog shows it, and the consent given there is saved with the request.
    let shown = window.ok("skills.claudeAuth", json!({})).await;
    assert_eq!(shown["confirmed"], false, "{shown}");
    let mut agreed = translate(&work, "haiku");
    agreed["authConfirmation"] = json!({ "challenge": "never shown" });
    let refused = window
        .request("skills.translate", agreed.clone())
        .await
        .unwrap_err();
    assert!(refused.starts_with(AUTH_REQUIRED), "{refused}");
    assert_eq!(claude_runs(&folder).len(), 0);
    agreed["authConfirmation"] = json!({ "challenge": shown["challenge"] });

    let done = window.ok("skills.translate", agreed).await;
    assert_eq!(done, json!({ "translated": 12 }));
    let shown = window.ok("skills.claudeAuth", json!({})).await;
    assert_eq!(shown["confirmed"], true, "{shown}");
    let runs = claude_runs(&folder);
    assert_eq!(runs.len(), 2, "ten at a time");
    let args: Vec<&str> = runs[0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for pair in [["--model", "haiku"], ["--effort", "low"], ["--tools", ""]] {
        assert!(
            args.windows(2).any(|two| two == pair),
            "{pair:?} in {args:?}"
        );
    }
    assert!(args.contains(&"--no-session-persistence"), "{args:?}");
    let sent = runs[0]["translate"].as_str().unwrap();
    assert!(sent.contains("Does thing number 0"), "{sent}");
    assert!(!sent.contains("日本語の説明"), "{sent}");

    let listed = rows(&mut window, &work).await;
    assert_eq!(
        listed["skill-11"]["descriptionJa"],
        "訳: Does thing number 11"
    );
    assert_eq!(listed["skill-11"]["translatable"], false);
    assert_eq!(listed["skill-11"]["description"], "Does thing number 11");
    assert!(listed["japanese"]["descriptionJa"].is_null());

    // Saved: nothing is sent again, also after a restart.
    let again = window
        .ok("skills.translate", translate(&work, "haiku"))
        .await;
    assert_eq!(again, json!({ "translated": 0 }));
    running.stop().await.unwrap();
    let (running, mut window) = start(&folder).await;
    let listed = rows(&mut window, &work).await;
    assert_eq!(
        listed["skill-00"]["descriptionJa"],
        "訳: Does thing number 0"
    );
    assert_eq!(claude_runs(&folder).len(), 2);

    // A reply of the wrong shape is asked for once more; a failed run is not.
    skill(&work, "odd", "Please garble this");
    let error = window
        .request("skills.translate", translate(&work, "haiku"))
        .await
        .unwrap_err();
    assert_eq!(error, "翻訳結果の形式が正しくありません");
    assert_eq!(claude_runs(&folder).len(), 4);
    skill(&work, "odd", "Please explode now");
    let error = window
        .request("skills.translate", translate(&work, "haiku"))
        .await
        .unwrap_err();
    assert_eq!(error, "翻訳に失敗しました: exploded");
    assert_eq!(claude_runs(&folder).len(), 5);

    let error = window
        .request("skills.translate", translate(&work, "opus"))
        .await
        .unwrap_err();
    assert_eq!(error, "翻訳に使うモデルが正しくありません");
    // Neither run went to Codex.
    assert_eq!(codex_requests(&folder, "turn/start").len(), 0);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn luna_translates_on_the_codex_sign_in() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    skill(&work, "review", "Reviews the code");
    let control = folder.0.join("codex-control.json");
    std::fs::write(&control, json!({ "signedIn": false }).to_string()).unwrap();
    let (running, mut window) = start(&folder).await;

    let error = window
        .request("skills.translate", translate(&work, "luna"))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Codex にサインインしていません。設定 → アカウントでサインインしてください。"
    );
    std::fs::write(&control, json!({ "models": ["gpt-other"] }).to_string()).unwrap();
    let error = window
        .request("skills.translate", translate(&work, "luna"))
        .await
        .unwrap_err();
    assert_eq!(error, "Codex でモデル gpt-6-luna を使えません");
    assert_eq!(codex_requests(&folder, "thread/start").len(), 0);

    std::fs::write(&control, "{}").unwrap();
    let done = window
        .ok("skills.translate", translate(&work, "luna"))
        .await;
    assert_eq!(done, json!({ "translated": 1 }));
    let listed = rows(&mut window, &work).await;
    assert_eq!(listed["review"]["descriptionJa"], "訳: Reviews the code");

    let thread = &codex_requests(&folder, "thread/start")[0];
    assert_eq!(thread["model"], "gpt-6-luna");
    assert_eq!(thread["ephemeral"], true);
    assert_eq!(thread["sandbox"], "read-only");
    assert_eq!(thread["approvalPolicy"], "never");
    let turn = &codex_requests(&folder, "turn/start")[0];
    assert_eq!(turn["effort"], "low");
    assert!(turn["outputSchema"]["properties"]["translations"].is_object());
    assert_eq!(codex_requests(&folder, "thread/unsubscribe").len(), 1);

    skill(&work, "other", "Please refuse this");
    let error = window
        .request("skills.translate", translate(&work, "luna"))
        .await
        .unwrap_err();
    assert_eq!(error, "翻訳に失敗しました: refused");
    assert_eq!(codex_requests(&folder, "thread/unsubscribe").len(), 2);
    // None of it went to Claude Code.
    assert_eq!(claude_runs(&folder).len(), 0);
    running.stop().await.unwrap();
}
