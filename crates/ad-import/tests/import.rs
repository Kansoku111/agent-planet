//! Importing from a made-up old data folder (the user's real data is never read): what is
//! converted, that running again makes nothing twice, that failures leave this app's data
//! usable, and that nothing in the old folder changes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::SystemTime;

use ad_config::settings::Theme;
use ad_config::{ApiKeyKind, CredentialFile, Settings, SettingsStore};
use ad_core::{ContentBlock, Message};
use ad_import::{
    ConvertedTask, ImportError, Monitor, OldHome, Options, Progress, Report, SettingsOutcome,
    SettingsState, Target, TaskSink, session_name,
};
use serde_json::{Value, json};

/// Obviously not real.
const FAKE_KEY: &str = "sk-fake-import-test-0000000000000000";
const ATTACHMENT: &str = "0a1b2c3d4e5f.png";

fn write(path: &Path, content: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn turn(id: &str, prompt: &str, answer: &str) -> Value {
    json!({
        "id": id, "startedAt": 1000, "endedAt": 2000, "status": "done", "stopReason": "stop",
        "error": null, "user": { "text": prompt, "images": [] },
        "items": [{ "type": "agent", "id": format!("a-{id}"), "text": answer }],
    })
}

fn entry(id: &str, title: &str, workspace: &Path) -> Value {
    json!({
        "id": id, "title": title, "workspace": text(workspace),
        "model": "[\"anthropic\",\"claude-haiku-4-5\"]", "effort": "low",
        "permissionMode": "workspace-write", "toolMode": "native", "sessionId": format!("old-{id}"),
        "createdAt": 1000, "updatedAt": 2000.7, "archived": false, "pinned": true,
        "usage": { "used": 10, "window": 100 }, "goal": { "objective": "x" },
    })
}

/// A data folder as the old app leaves it, with a project folder next to it.
struct Old {
    _root: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    new_home: PathBuf,
}

impl Old {
    fn new() -> Old {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("AgentDesk");
        let project = root.path().join("project");
        let new_home = root.path().join("new-home");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&new_home).unwrap();
        let my_pc = home.join("my-pc");

        write(&home.join("dsh-home/AGENTS.md"), "いつも日本語で。\n");
        write(
            &home.join("dsh-home/skills/review/SKILL.md"),
            "---\nname: review\ndescription: r\n---\n",
        );
        write(&home.join("dsh-home/skills/review/scripts/a.txt"), "a");
        write(&home.join("dsh-home/skills/.system/x/SKILL.md"), "system");
        write(
            &home.join("dsh-home/.credentials.yaml"),
            format!(
                "refs:\n  ANTHROPIC_API_KEY: {FAKE_KEY}\n  LOCAL_LLM_API_KEY: fake-local\nrecords:\n  agent-desk/chatgpt-siwc:\n    kind: fake\n"
            ),
        );
        write(
            &home.join("settings.json"),
            json!({
                "theme": "light",
                "workspaces": [text(&project), text(&my_pc), text(&home.join("runtime-cwd"))],
                "lastWorkspace": text(&my_pc.join("notes")),
                "projectNames": { text(&project): "仕事", text(&my_pc): "My PC" },
                "projectColors": { text(&project): 4 },
                "customInstructionItems": [{
                    "id": "legacy", "title": "口調", "body": "丁寧に", "enabled": true,
                    "targets": { "dsh": true, "claude": true },
                }],
                "remoteAccess": true,
                "localLlm": { "models": [] },
            })
            .to_string(),
        );

        write(&my_pc.join("notes.txt"), "my notes");
        write(&my_pc.join("notes/deep.txt"), "deep");
        write(&home.join("attachments").join(ATTACHMENT), b"\x89PNG fake");

        let mut inside = entry("inside", "旧データの中", &home.join("runtime-cwd"));
        inside["sessionId"] = Value::Null;
        let marked = |id: &str, title: &str, key: &str, value: Value| {
            let mut task = entry(id, title, &project);
            task[key] = value;
            task
        };
        write(
            &home.join("threads.json"),
            json!({ "version": 1, "threads": [
                entry("task-a", "メモの整理", &my_pc),
                entry("task-b", "プロジェクトの調査", &project),
                marked("team-1", "チームの仕事", "team", json!({ "teamId": "t" })),
                marked("ab-1", "ab", "ab", json!(true)),
                marked("preset-1", "レビュー役", "preset", json!({ "runId": "r" })),
                marked("side-1", "side", "sideChatOf", json!("task-a")),
                inside,
            ] })
            .to_string(),
        );
        let mut first = turn(
            "t1",
            &format!("{} を読んで", text(&my_pc.join("notes.txt"))),
            "読みました。",
        );
        first["user"]["images"] =
            json!([{ "file": ATTACHMENT, "mimeType": "image/png", "name": "shot.png" }]);
        write(
            &home.join("threads/task-a.json"),
            json!({ "version": 1, "turns": [first], "receipts": [], "revision": "r1" }).to_string(),
        );
        // A turn that was running when the old app stopped is only in the live file.
        let mut running = turn("t2", "続けて", "途中まで");
        running["status"] = "running".into();
        running["endedAt"] = Value::Null;
        write(
            &home.join("threads/task-b.json"),
            json!({ "version": 1, "revision": "r2",
                    "turns": [turn("t1", "調べて", "調べました。")] })
            .to_string(),
        );
        write(
            &home.join("threads/task-b.live.json"),
            json!({ "version": 1, "revision": "r2", "turn": running }).to_string(),
        );

        write(&home.join("codex-tasks.json"), r#"["gp-1","gp-gone"]"#);
        write(
            &home.join("codex-tasks/gp-1.json"),
            json!({ "id": "gp-1", "title": "GP の仕事", "workspace": text(&project),
                    "permissionMode": "read-only", "turns": [] })
            .to_string(),
        );
        write(
            &home.join("terminals.json"),
            json!({ "version": 1, "terminals": [{ "id": "c1", "title": "CL の仕事" }] })
                .to_string(),
        );
        write(&home.join("codex-home/auth.json"), r#"{"fake":true}"#);
        write(&home.join("usage-history.json"), "{}");
        write(&home.join("claude-instructions.md"), "old claude text");

        Old {
            _root: root,
            home,
            project,
            new_home,
        }
    }

    fn open(&self) -> OldHome {
        OldHome::open(&text(&self.home), &self.new_home).unwrap()
    }
}

/// Every file and folder under `root` with its content and time.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (Option<Vec<u8>>, SystemTime)> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let modified = std::fs::metadata(&folder).unwrap().modified().unwrap();
        found.insert(folder.clone(), (None, modified));
        for entry in std::fs::read_dir(&folder).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                let modified = entry.metadata().unwrap().modified().unwrap();
                let content = std::fs::read(entry.path()).unwrap();
                found.insert(entry.path(), (Some(content), modified));
            }
        }
    }
    found
}

#[derive(Default)]
struct Sink {
    tasks: Mutex<Vec<ConvertedTask>>,
    /// Files left without a task in the list.
    files: Mutex<HashSet<String>>,
    /// Adding these fails after their files are written.
    failing: Mutex<HashSet<String>>,
}

impl Sink {
    fn ids(&self) -> Vec<String> {
        let tasks = self.tasks.lock().unwrap();
        tasks.iter().map(|task| task.id.clone()).collect()
    }

    fn task(&self, id: &str) -> ConvertedTask {
        let tasks = self.tasks.lock().unwrap();
        tasks.iter().find(|task| task.id == id).unwrap().clone()
    }

    fn delete(&self, id: &str) {
        self.tasks.lock().unwrap().retain(|task| task.id != id);
        self.files.lock().unwrap().remove(id);
    }
}

impl TaskSink for Sink {
    fn contains(&self, id: &str) -> bool {
        self.ids().iter().any(|known| known == id)
    }

    fn has_files(&self, id: &str, session: &str) -> bool {
        assert_eq!(session, session_name(id));
        self.files.lock().unwrap().contains(id)
    }

    fn add(&self, task: &ConvertedTask) -> Result<(), String> {
        self.files.lock().unwrap().insert(task.id.clone());
        if self.failing.lock().unwrap().contains(&task.id) {
            return Err("ディスクに書けません".into());
        }
        let mut tasks = self.tasks.lock().unwrap();
        assert!(
            !tasks.iter().any(|known| known.id == task.id),
            "added twice"
        );
        tasks.push(task.clone());
        Ok(())
    }
}

#[derive(Default)]
struct Watch {
    cancel_after_tasks: Option<usize>,
    task_steps: AtomicUsize,
    cancelled: AtomicBool,
}

impl Monitor for Watch {
    fn step(&self, progress: Progress) {
        if progress.phase == "tasks" {
            let steps = self.task_steps.fetch_add(1, Ordering::SeqCst) + 1;
            if self.cancel_after_tasks.is_some_and(|after| steps > after) {
                self.cancelled.store(true, Ordering::SeqCst);
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// This app's side of an import.
struct New {
    home: PathBuf,
    my_pc: PathBuf,
    attachments: PathBuf,
    settings: SettingsStore,
    credentials: CredentialFile,
    sink: Sink,
}

impl New {
    fn of(old: &Old) -> New {
        let home = old.new_home.clone();
        let my_pc = home.join("my-pc");
        let (settings, _) = SettingsStore::open(&home, Settings::for_new_install(&my_pc)).unwrap();
        New {
            attachments: home.join("attachments"),
            credentials: CredentialFile::new(&home),
            settings,
            my_pc,
            home,
            sink: Sink::default(),
        }
    }

    fn target(&self) -> Target<'_> {
        Target {
            home: &self.home,
            my_pc: &self.my_pc,
            attachments: &self.attachments,
            settings: &self.settings,
            credentials: &self.credentials,
            tasks: &self.sink,
        }
    }

    fn run(&self, old: &Old) -> Report {
        self.run_with(old, Options::default(), &Watch::default())
    }

    fn run_with(&self, old: &Old, options: Options, watch: &Watch) -> Report {
        ad_import::run(&old.open(), &self.target(), options, watch).unwrap()
    }
}

fn history_text(task: &ConvertedTask) -> String {
    match task.history.as_slice() {
        [Message::User(user)] => match user.content.as_slice() {
            [ContentBlock::Text { text, .. }] => text.clone(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

fn labels(report: &Report) -> Vec<(&str, usize)> {
    report
        .excluded
        .iter()
        .map(|group| (group.label.as_str(), group.count))
        .collect()
}

fn files<'a>(report: &'a Report, label: &str) -> &'a ad_import::CopyReport {
    report
        .files
        .iter()
        .find(|part| part.label.starts_with(label))
        .unwrap_or_else(|| panic!("no {label}: {:?}", report.files))
}

#[test]
fn an_import_converts_the_old_data_and_leaves_it_unchanged() {
    let old = Old::new();
    let new = New::of(&old);
    let before = snapshot(&old.home);

    let preview = ad_import::preview(&old.open(), &new.target()).unwrap();
    assert_eq!(preview.tasks.to_import, 2, "{preview:?}");
    assert_eq!(preview.settings, SettingsState::Ready);
    assert_eq!(preview.my_pc.files, 2);
    assert_eq!(preview.skills, ["review"]);
    assert!(preview.instructions && preview.credentials);
    assert!(preview.problems.is_empty(), "{:?}", preview.problems);
    // A preview writes nothing.
    assert!(new.sink.ids().is_empty());
    assert!(!new.my_pc.exists() && !new.home.join("import-state.json").exists());

    let report = new.run(&old);
    assert_eq!(new.sink.ids(), ["task-a", "task-b"]);
    assert_eq!(report.tasks.imported, 2);
    assert!(report.tasks.failed.is_empty(), "{:?}", report.tasks.failed);
    assert!(
        report.tasks.warnings.is_empty(),
        "{:?}",
        report.tasks.warnings
    );
    assert!(!report.cancelled);

    // The "My PC" task moves into this app's "My PC", and so does what the model is told.
    let a = new.sink.task("task-a");
    assert_eq!(a.thread["workspace"], text(&new.my_pc));
    assert_eq!(a.thread["sessionId"], session_name("task-a"));
    assert_eq!(a.thread["updatedAt"], 2001);
    assert_eq!(a.thread["usage"], Value::Null);
    assert!(a.thread.get("goal").is_none());
    assert_eq!(a.attachments, [ATTACHMENT]);
    let told = history_text(&a);
    assert!(told.contains("読みました。"), "{told}");
    assert!(told.contains(&text(&new.my_pc.join("notes.txt"))), "{told}");
    assert!(!told.contains(&text(&old.home)), "{told}");
    // What the user typed is shown as it was.
    let shown = a.transcript["turns"][0]["user"]["text"].as_str().unwrap();
    assert!(shown.contains(&text(&old.home.join("my-pc"))));
    let notice = a.transcript["turns"][0]["items"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(notice["id"], "imported-notice");

    // The live turn is merged and closed as cut off.
    let b = new.sink.task("task-b");
    assert_eq!(b.thread["workspace"], text(&old.project));
    let turns = b.transcript["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1]["status"], "error");
    assert_eq!(turns[1]["items"][0]["text"], "途中まで");

    // Files.
    assert_eq!(
        std::fs::read(new.my_pc.join("notes.txt")).unwrap(),
        b"my notes"
    );
    assert_eq!(
        std::fs::read(new.my_pc.join("notes/deep.txt")).unwrap(),
        b"deep"
    );
    assert!(new.home.join("skills/review/scripts/a.txt").is_file());
    assert!(!new.home.join("skills/.system").exists());
    assert!(new.home.join("AGENTS.md").is_file());
    assert!(new.attachments.join(ATTACHMENT).is_file());
    assert_eq!(files(&report, "My PC").copied, 2);
    assert_eq!(files(&report, "添付").copied, 1);
    // The new app refuses a folder that holds one of these as old data.
    assert!(!new.home.join("dsh-home").exists());
    assert!(!new.home.join("import-staging").exists());

    // Settings.
    let settings = new.settings.get();
    assert_eq!(report.settings.status, SettingsOutcome::Imported);
    assert_eq!(settings.theme, Theme::Light);
    assert_eq!(settings.workspaces, [text(&old.project)]);
    assert_eq!(
        settings.last_workspace,
        Some(text(&new.my_pc.join("notes")))
    );
    assert_eq!(settings.project_names[&text(&old.project)], "仕事");
    assert_eq!(settings.project_colors[&text(&old.project)], 4);
    assert_eq!(settings.custom_instruction_items[0].title, "口調");
    assert!(!settings.remote_access);
    assert!(
        report
            .settings
            .notes
            .iter()
            .any(|note| note.contains("runtime-cwd")),
        "{:?}",
        report.settings.notes
    );
    let saved = serde_json::to_string(&*settings).unwrap();
    assert!(
        !saved.contains(&text(&old.home).replace('\\', "\\\\")),
        "{saved}"
    );
    // The settings hold instructions: the old Claude Code file is not offered.
    assert_eq!(report.claude_instructions, None);

    // No credential or sign-in was copied or quoted.
    assert!(!new.credentials.path().exists());
    assert!(!new.home.join("codex-home").exists());
    assert!(!report.credentials.requested);
    let lines = report.credentials.lines.join("\n");
    assert!(
        lines.contains("入れ直し") && lines.contains("ログインし直し"),
        "{lines}"
    );
    assert!(!serde_json::to_string(&report).unwrap().contains(FAKE_KEY));

    // What is not taken is listed.
    let listed = labels(&report);
    for (label, count) in [
        ("GP（Codex）のタスク", 1),
        ("CL（Claude Code）のタスク", 1),
        ("エージェントチーム（TM）のタスク", 1),
        ("委託・独立レビュー", 1),
        ("サイドチャット", 1),
        ("作業フォルダが旧版のデータの中にあるタスク", 1),
        ("AB（2 モデル相談）の作業用タスク", 1),
        ("過去の使用量の記録", 1),
        ("Codex のサインインと会話の記録", 1),
    ] {
        assert!(listed.contains(&(label, count)), "{label}: {listed:?}");
    }
    let gp = &report.excluded[0];
    assert_eq!(gp.titles, ["GP の仕事"]);

    assert!(snapshot(&old.home) == before, "the old data changed");
}

#[test]
fn running_it_again_makes_nothing_twice_and_brings_nothing_back() {
    let old = Old::new();
    let new = New::of(&old);
    new.run(&old);
    let before = snapshot(&old.home);

    let again = new.run(&old);
    assert_eq!(again.tasks.imported, 0);
    assert_eq!(again.tasks.already_present, 2);
    assert_eq!(again.settings.status, SettingsOutcome::Earlier);
    assert_eq!(files(&again, "My PC").copied, 0);
    assert_eq!(files(&again, "My PC").same, 2);
    assert_eq!(files(&again, "スキル").same, 1);
    assert_eq!(new.sink.ids().len(), 2);

    // What the user deleted or changed here since stays so.
    new.sink.delete("task-a");
    std::fs::remove_file(new.my_pc.join("notes.txt")).unwrap();
    std::fs::write(new.my_pc.join("notes/deep.txt"), "changed here").unwrap();
    std::fs::remove_dir_all(new.home.join("skills/review")).unwrap();
    std::fs::remove_file(new.home.join("AGENTS.md")).unwrap();
    new.settings
        .mutate(|settings| {
            settings.theme = Theme::Dark;
            settings.workspaces.clear();
            Ok(())
        })
        .unwrap();
    let preview = ad_import::preview(&old.open(), &new.target()).unwrap();
    assert_eq!(preview.tasks.deleted, 1);
    assert_eq!(preview.settings, SettingsState::Earlier);
    let third = new.run(&old);
    assert_eq!(third.tasks.deleted, 1);
    assert_eq!(new.sink.ids(), ["task-b"]);
    assert!(!new.my_pc.join("notes.txt").exists());
    assert_eq!(files(&third, "My PC").not_restored, 1);
    assert_eq!(files(&third, "My PC").conflicts.names, ["notes/deep.txt"]);
    assert_eq!(
        std::fs::read(new.my_pc.join("notes/deep.txt")).unwrap(),
        b"changed here"
    );
    assert!(!new.home.join("skills/review").exists());
    assert!(!new.home.join("AGENTS.md").exists());
    assert_eq!(new.settings.get().theme, Theme::Dark);
    assert!(new.settings.get().workspaces.is_empty());

    // A task made in the old app since then is added, with its project's name and tint.
    let index = old.home.join("threads.json");
    let other = old.home.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    let mut later = entry("task-c", "あとの仕事", &other);
    later["sessionId"] = Value::Null;
    saved["threads"].as_array_mut().unwrap().push(later);
    std::fs::write(&index, saved.to_string()).unwrap();
    let settings = old.home.join("settings.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    saved["projectNames"][text(&other)] = "別の仕事".into();
    std::fs::write(&settings, saved.to_string()).unwrap();
    let fourth = new.run(&old);
    assert_eq!(fourth.tasks.imported, 1);
    let c = new.sink.task("task-c");
    assert!(c.history.is_empty());
    assert_eq!(c.thread["sessionId"], Value::Null);
    assert_eq!(new.settings.get().project_names[&text(&other)], "別の仕事");
    assert!(new.settings.get().workspaces.is_empty());

    // Apart from the two files this test changed.
    let after = snapshot(&old.home);
    for (path, content) in &before {
        if path != &index && path != &settings && content.0.is_some() {
            assert!(after.get(path) == Some(content), "{path:?} changed");
        }
    }
    assert_eq!(after.len(), before.len());
}

#[test]
fn what_is_here_already_is_not_replaced() {
    let old = Old::new();
    let new = New::of(&old);
    write(&new.my_pc.join("notes.txt"), "mine");
    write(&new.home.join("AGENTS.md"), "mine");
    write(&new.home.join("skills/review/SKILL.md"), "mine");
    write(&new.attachments.join(ATTACHMENT), "mine");
    new.sink.files.lock().unwrap().insert("task-b".into());
    // Not the default of a new installation: this app's choice.
    new.settings
        .mutate(|settings| {
            settings.theme = Theme::System;
            Ok(())
        })
        .unwrap();

    let report = new.run(&old);
    for path in [
        new.my_pc.join("notes.txt"),
        new.home.join("AGENTS.md"),
        new.home.join("skills/review/SKILL.md"),
        new.attachments.join(ATTACHMENT),
    ] {
        assert_eq!(std::fs::read(&path).unwrap(), b"mine", "{path:?}");
    }
    assert!(!new.home.join("skills/review/scripts").exists());
    assert_eq!(files(&report, "My PC").conflicts.names, ["notes.txt"]);
    assert_eq!(files(&report, "全体向け").conflicts.count, 1);
    assert_eq!(files(&report, "スキル").conflicts.names, ["review"]);
    assert_eq!(files(&report, "添付").conflicts.count, 1);
    assert_eq!(new.settings.get().theme, Theme::System);
    assert_eq!(report.settings.kept, ["テーマ"]);
    // Files of an unknown task are not the import's to overwrite.
    assert_eq!(new.sink.ids(), ["task-a"]);
    assert_eq!(report.tasks.failed.len(), 1);
    assert!(report.tasks.failed[0].reason.contains("上書きしません"));
    assert!(
        report
            .tasks
            .warnings
            .iter()
            .any(|w| w.reason.contains("添付ファイル 1 件")),
        "{:?}",
        report.tasks.warnings
    );
}

#[test]
fn a_failed_or_stopped_import_goes_on_the_next_time() {
    let old = Old::new();
    let new = New::of(&old);
    new.sink.failing.lock().unwrap().insert("task-a".into());
    let report = new.run(&old);
    assert_eq!(report.tasks.imported, 1);
    assert_eq!(report.tasks.failed[0].title, "メモの整理");
    assert_eq!(new.sink.ids(), ["task-b"]);

    // The files it left are its own to write again.
    new.sink.failing.lock().unwrap().clear();
    let again = new.run(&old);
    assert_eq!(again.tasks.imported, 1);
    assert!(again.tasks.failed.is_empty(), "{:?}", again.tasks.failed);
    assert_eq!(new.sink.ids().len(), 2);

    let old = Old::new();
    let new = New::of(&old);
    let watch = Watch {
        cancel_after_tasks: Some(0),
        ..Watch::default()
    };
    let stopped = new.run_with(&old, Options::default(), &watch);
    assert!(stopped.cancelled);
    assert_eq!(new.sink.ids(), ["task-a"]);
    let finished = new.run(&old);
    assert!(!finished.cancelled);
    assert_eq!(new.sink.ids(), ["task-a", "task-b"]);
}

#[test]
fn damaged_old_files_are_reported_and_left_as_they_are() {
    let old = Old::new();
    let new = New::of(&old);
    write(&old.home.join("settings.json"), "{broken");
    write(&old.home.join("threads/task-a.json"), "{broken");
    write(&old.home.join("threads/task-b.live.json"), "{broken");
    write(&old.home.join("teams.json"), "{broken");
    let before = snapshot(&old.home);

    let preview = ad_import::preview(&old.open(), &new.target()).unwrap();
    assert_eq!(preview.settings, SettingsState::Unreadable);
    assert_eq!(preview.problems.len(), 2, "{:?}", preview.problems);
    let report = new.run(&old);
    assert_eq!(new.sink.ids(), ["task-b"]);
    assert_eq!(report.tasks.failed[0].title, "メモの整理");
    assert!(report.tasks.failed[0].reason.contains("壊れています"));
    assert!(
        report.tasks.warnings[0]
            .reason
            .contains("実行中だったターン")
    );
    assert_eq!(report.settings.status, SettingsOutcome::Failed);
    assert_eq!(new.settings.get().theme, Theme::Dark);
    // With the settings lost, the old Claude Code instructions are offered to the user.
    assert_eq!(
        report.claude_instructions.as_deref(),
        Some("old claude text")
    );
    assert!(snapshot(&old.home) == before, "the old data changed");

    // The settings come over once they can be read.
    write(&old.home.join("settings.json"), r#"{"theme":"light"}"#);
    let again = new.run(&old);
    assert_eq!(again.settings.status, SettingsOutcome::Imported);
    assert_eq!(new.settings.get().theme, Theme::Light);

    // A broken task list: the rest still comes over.
    let old = Old::new();
    let new = New::of(&old);
    write(&old.home.join("threads.json"), "[");
    let report = new.run(&old);
    assert!(new.sink.ids().is_empty());
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("threads.json")),
        "{:?}",
        report.notes
    );
    assert!(new.my_pc.join("notes.txt").is_file());
}

#[test]
fn a_damaged_record_of_earlier_imports_stops_before_anything_is_done() {
    let old = Old::new();
    let new = New::of(&old);
    write(&new.home.join("import-state.json"), "{broken");
    let error = ad_import::run(
        &old.open(),
        &new.target(),
        Options::default(),
        &Watch::default(),
    )
    .unwrap_err();
    assert!(matches!(error, ImportError::Record(_)), "{error}");
    assert!(new.sink.ids().is_empty());
    assert!(!new.my_pc.exists());
    assert_eq!(
        std::fs::read(new.home.join("import-state.json")).unwrap(),
        b"{broken"
    );
    assert!(ad_import::preview(&old.open(), &new.target()).is_err());
}

#[test]
fn api_keys_are_copied_only_when_the_user_asks() {
    let old = Old::new();
    let new = New::of(&old);
    let before = snapshot(&old.home);
    let report = new.run_with(&old, Options { api_keys: true }, &Watch::default());
    assert_eq!(
        new.credentials
            .api_key(ApiKeyKind::Anthropic)
            .unwrap()
            .as_deref(),
        Some(FAKE_KEY)
    );
    assert_eq!(report.copied_keys, [ApiKeyKind::Anthropic]);
    let lines = report.credentials.lines.join("\n");
    assert!(lines.contains("API キーを取り込みました"), "{lines}");
    // The old settings name no local server, so its key goes nowhere.
    assert!(lines.contains("接続先がわからない"), "{lines}");
    assert!(
        lines.contains("ChatGPT のログインは取り込みません"),
        "{lines}"
    );
    assert!(
        lines.contains("Codex（GP）と Claude Code のログイン"),
        "{lines}"
    );
    assert!(!serde_json::to_string(&report).unwrap().contains(FAKE_KEY));
    assert!(!new.home.join("codex-home").exists());
    assert!(snapshot(&old.home) == before, "the old data changed");
}

#[test]
fn links_are_not_followed() {
    let old = Old::new();
    let new = New::of(&old);
    let outside = old.home.parent().unwrap().join("outside");
    write(&outside.join("private.txt"), "not part of the old data");
    // Joined part by part: `mklink` does not take `/`.
    let skills = old.home.join("dsh-home").join("skills");
    for link in [
        old.home.join("my-pc").join("link"),
        skills.join("linked"),
        skills.join("review").join("link"),
    ] {
        make_folder_link(&link, &outside);
    }
    let report = new.run(&old);
    assert!(!new.my_pc.join("link").exists());
    assert!(!new.home.join("skills/linked").exists());
    assert!(!new.home.join("skills/review/link").exists());
    assert!(new.home.join("skills/review/SKILL.md").is_file());
    assert_eq!(files(&report, "My PC").skipped.count, 1);
    assert_eq!(files(&report, "スキル").skipped.count, 1);
}

#[cfg(windows)]
fn make_folder_link(link: &Path, target: &Path) {
    // A junction needs no privilege, unlike a symbolic link.
    let made = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([link, target])
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
}

#[cfg(unix)]
fn make_folder_link(link: &Path, target: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

/// An import while the old app writes could copy half-written data.
#[cfg(windows)]
#[tokio::test]
async fn nothing_is_imported_while_the_old_app_runs() {
    use sha2::{Digest as _, Sha256};
    use tokio::net::windows::named_pipe::ServerOptions;

    let old = Old::new();
    let new = New::of(&old);
    // The old app's lock (server/data-lock.js).
    let real = std::fs::canonicalize(&old.home).unwrap();
    let real = text(&real).trim_start_matches(r"\\?\").to_lowercase();
    let hash: String = Sha256::digest(real.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let lock = ServerOptions::new()
        .create(format!(r"\\.\pipe\agent-desk-data-{hash}"))
        .unwrap();
    let error = ad_import::run(
        &old.open(),
        &new.target(),
        Options::default(),
        &Watch::default(),
    )
    .unwrap_err();
    assert!(matches!(error, ImportError::OldAppRunning), "{error}");
    assert!(new.sink.ids().is_empty() && !new.my_pc.exists());
    drop(lock);
}

#[test]
fn the_keys_of_the_report_are_those_the_window_reads() {
    let old = Old::new();
    let new = New::of(&old);
    let preview = ad_import::preview(&old.open(), &new.target()).unwrap();
    let preview = serde_json::to_value(preview).unwrap();
    let keys: HashMap<&str, Value> =
        [("oldApp", json!("stopped")), ("settings", json!("ready"))].into();
    for (key, value) in keys {
        if cfg!(any(windows, target_os = "linux")) {
            assert_eq!(preview[key], value, "{preview}");
        }
    }
    assert_eq!(preview["tasks"]["toImport"], 2);
    assert!(preview["myPc"]["bytes"].as_u64().unwrap() > 0);
    let report = serde_json::to_value(new.run(&old)).unwrap();
    assert_eq!(report["tasks"]["alreadyPresent"], 0);
    assert_eq!(report["settings"]["status"], "imported");
    assert!(report["finishedAt"].as_i64().unwrap() > 0);
    assert!(report["files"][0]["notRestored"].is_number());
    assert!(report["credentials"]["lines"].is_array());
    assert!(report.get("claudeInstructions").is_some());
    assert!(report.get("copiedKeys").is_none());
}
