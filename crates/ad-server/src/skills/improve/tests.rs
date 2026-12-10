use std::sync::Arc;

use serde_json::{Value, json};

use super::*;

const DAY: i64 = 24 * 60 * 60 * 1000;

fn turn(at: i64, request: &str) -> TurnRecord {
    TurnRecord {
        at: Some(at),
        request: request.into(),
        ..TurnRecord::default()
    }
}

fn session(kind: TaskKind, turns: Vec<TurnRecord>) -> SessionTurns {
    SessionTurns {
        id: format!("{kind:?}:1"),
        kind,
        title: "t".into(),
        workspace: "C:/work".into(),
        turns: Arc::new(turns),
    }
}

#[test]
fn each_kind_counts_its_own_way_of_using_a_skill_and_only_real_names() {
    let known: HashSet<&str> = ["kfix", "yomiyasu", "hodomia", "forma"].into();
    let now = 100 * DAY;
    let since = now - WINDOW_MS;
    let loaded = |at, request: &str, name: &str| TurnRecord {
        loaded: vec![name.into()],
        ..turn(at, request)
    };
    let read = |at, request: &str, name: &str| TurnRecord {
        read: vec![name.into()],
        ..turn(at, request)
    };
    let sessions = [
        session(
            TaskKind::Rpi,
            vec![
                loaded(now, "直して", "kfix"),
                turn(now, "/yomiyasu 推敲"),
                // Read by hand in an ordinary task, or named with another kind's sigil.
                read(now, "$hodomia", "forma"),
                loaded(now, "unknown", "not-listed"),
            ],
        ),
        session(
            TaskKind::Cl,
            vec![
                loaded(now, "/kfix 直して", "kfix"),
                turn(now, "dir /XJ /MT:16 /usr/bin"),
            ],
        ),
        session(
            TaskKind::Gp,
            vec![
                turn(now, "$hodomia で解析 /kfix"),
                read(now, "解析", "hodomia"),
            ],
        ),
        session(
            TaskKind::Ag,
            vec![
                turn(now, "/forma で作る"),
                read(now, "続き", "forma"),
                // The edge of the window: a turn exactly 30 days old counts, an older one not.
                turn(since, "/kfix"),
                turn(since - 1, "/kfix"),
            ],
        ),
    ];
    let counts = counts(&sessions, &known, since);
    let expected: BTreeMap<String, usize> =
        [("kfix", 3), ("yomiyasu", 1), ("hodomia", 2), ("forma", 2)]
            .into_iter()
            .map(|(name, count)| (name.to_string(), count))
            .collect();
    assert_eq!(counts, expected);
}

#[test]
fn a_scene_runs_until_the_next_use_of_the_same_skill() {
    let known: HashSet<&str> = ["kfix"].into();
    let sessions = [session(
        TaskKind::Rpi,
        vec![
            turn(10, "/kfix 一回目"),
            turn(11, "違う"),
            turn(12, "/kfix 二回目"),
            turn(13, "よし"),
        ],
    )];
    let scenes = scenes(&sessions, "kfix", &known, 0);
    let later: Vec<Vec<&str>> = scenes
        .iter()
        .map(|scene| {
            scene
                .later
                .iter()
                .map(|turn| turn.request.as_str())
                .collect()
        })
        .collect();
    assert_eq!(later, [vec!["違う"], vec!["よし"]]);
}

/// A data folder with one task of each kind, in the shapes the app saves.
struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: PathBuf, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, value.to_string()).unwrap();
}

fn tool(name: &str, kind: &str, status: &str, input: Value) -> Value {
    json!({ "type": "tool", "id": name, "name": name, "kind": kind, "status": status,
            "input": input, "output": "TOOL OUTPUT" })
}

fn saved_turn(at: i64, request: &str, items: Vec<Value>) -> Value {
    json!({ "id": format!("t{at}"), "startedAt": at, "endedAt": at + 1, "status": "done",
            "stopReason": "end_turn", "user": { "text": request, "images": [] }, "items": items })
}

fn data_folder(now: i64) -> Home {
    let home = std::env::temp_dir().join(format!("ad-improve-home-{}", uuid::Uuid::new_v4()));
    let work = home.join("work").to_string_lossy().into_owned();
    let thought = json!({ "type": "thought", "id": "th", "text": "SECRET THOUGHT" });
    write(
        home.join("threads.json"),
        &json!({ "version": 1, "threads": [
            { "id": "r1", "title": "通常の会話", "workspace": work, "updatedAt": now },
            { "id": "side", "title": "side", "workspace": work, "updatedAt": now, "sideChatOf": { "kind": "thread", "id": "r1" } },
        ] }),
    );
    write(
        home.join("threads/r1.json"),
        &json!({ "version": 1, "turns": [
            saved_turn(now - DAY, "記事を直して", vec![
                thought.clone(),
                tool("skill", "other", "completed", json!({ "name": "yomiyasu" })),
                tool("sh", "execute", "failed", json!({ "command": "TOOL INPUT" })),
                json!({ "type": "steer", "id": "s", "text": "短くして", "at": now - DAY }),
                json!({ "type": "agent", "id": "a", "text": "直しました。" }),
            ]),
            saved_turn(now - DAY + 5, "語尾が硬い", vec![]),
        ], "receipts": [] }),
    );
    write(
        home.join("threads/side.json"),
        &json!({ "turns": [saved_turn(now, "/yomiyasu side", vec![])] }),
    );
    write(home.join("codex-tasks.json"), &json!(["g1"]));
    write(
        home.join("codex-tasks/g1.json"),
        &json!({ "id": "g1", "title": "GP", "workspace": work, "turns": [
            saved_turn(now - 2 * DAY, "$yomiyasu で推敲", vec![thought.clone(), json!({ "type": "agent", "id": "a", "text": "GP の答え" })]),
        ] }),
    );
    write(
        home.join("agy-tasks/a1.json"),
        &json!({ "id": "a1", "title": "AG", "workspace": work, "instructions": "SECRET INSTRUCTIONS", "turns": [
            saved_turn(now - 3 * DAY, "読んで", vec![
                tool("read", "read", "completed", json!({ "path": "C:\\u\\.codex\\skills\\yomiyasu\\SKILL.md" })),
            ]),
            saved_turn(now - 40 * DAY, "/yomiyasu 古い", vec![]),
        ] }),
    );
    let transcript = home.join("claude/projects/p/s1.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let time = |at: i64| {
        chrono::DateTime::from_timestamp_millis(at)
            .unwrap()
            .to_rfc3339()
    };
    let lines = [
        json!({ "type": "user", "timestamp": time(now - 4 * DAY), "message": { "content": "/yomiyasu これを" } }),
        json!({ "type": "assistant", "message": { "stop_reason": "end_turn", "content": [
            { "type": "thinking", "thinking": "SECRET THOUGHT" }, { "type": "text", "text": "CL の答え" }] } }),
        json!({ "type": "user", "timestamp": time(now - 4 * DAY + 5), "message": { "content": "/XJ はスキルではない" } }),
    ];
    let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
    std::fs::write(&transcript, lines.join("\n")).unwrap();
    write(
        home.join("terminals.json"),
        &json!({ "terminals": [{ "id": "c1", "title": "CL", "workspace": work, "sessionId": "s1",
                                 "transcriptPath": transcript, "updatedAt": now }] }),
    );
    Home(home)
}

fn skill(home: &Path, name: &str) -> Skill {
    let folder = home.join("skills").join(name);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("SKILL.md"),
        "---\nname: x\ndescription: y\n---\nbody",
    )
    .unwrap();
    Skill {
        name: name.into(),
        description: String::new(),
        model_invocable: true,
        user_invocable: true,
        scope: crate::skills::Scope::User,
        file: folder.join("SKILL.md"),
        target: folder.clone(),
        base: folder,
        root: ".codex/skills".into(),
        body: String::new(),
    }
}

#[test]
fn the_material_has_the_chosen_parts_of_every_kind_and_nothing_else() {
    let now = chrono::Utc::now().timestamp_millis();
    let home = data_folder(now);
    let history = HistoryStore::new(&home.0, "unused", Some(home.0.join("claude")));
    let improver = Improver::new(&home.0, history);
    let yomiyasu = skill(&home.0, "yomiyasu");
    let known: HashSet<&str> = ["yomiyasu", "xj"].into();

    let sessions = improver.sessions(now - WINDOW_MS).unwrap();
    let counted = counts(&sessions, &known, now - WINDOW_MS);
    assert_eq!(counted.get("yomiyasu"), Some(&4), "{counted:?}");
    assert_eq!(counted.get("xj"), None);

    let prepared = improver.skill(&yomiyasu, &known, now).unwrap();
    assert_eq!(prepared.count, 4);
    let material = std::fs::read_to_string(&prepared.material).unwrap();
    assert!(prepared.material.starts_with(home.0.join("improve")));
    for part in [
        "場面 1 · CL",
        "> /yomiyasu これを",
        "> CL の答え",
        "場面 2 · AG",
        "> 読んで",
        "場面 3 · GP",
        "> $yomiyasu で推敲",
        "> GP の答え",
        "場面 4 · 通常",
        "> 記事を直して",
        "（実行中に）\n> 短くして",
        "> 語尾が硬い",
        "> 直しました。",
        "失敗したツール: sh",
        "終わり方: 完了",
    ] {
        assert!(material.contains(part), "{part}\n{material}");
    }
    for hidden in [
        "SECRET THOUGHT",
        "TOOL OUTPUT",
        "TOOL INPUT",
        "SECRET INSTRUCTIONS",
        "古い",
        "side",
    ] {
        assert!(!material.contains(hidden), "{hidden}\n{material}");
    }
    assert!(
        prepared
            .prompt
            .contains(&prepared.material.display().to_string())
    );
    assert!(
        prepared
            .prompt
            .contains(&yomiyasu.file.display().to_string())
    );
    assert!(
        prepared
            .prompt
            .contains("2回以上起きたことだけをルールにする")
    );

    // The improvement task's own request names the material: it is not a use.
    let mut threads: Value =
        serde_json::from_slice(&std::fs::read(home.0.join("threads.json")).unwrap()).unwrap();
    threads["threads"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "id": "own", "title": "改善", "workspace": "C:/w", "updatedAt": now }));
    write(home.0.join("threads.json"), &threads);
    write(
        home.0.join("threads/own.json"),
        &json!({ "turns": [saved_turn(now, &prepared.prompt, vec![tool("skill", "other", "completed", json!({ "name": "yomiyasu" }))])] }),
    );
    let sessions = improver.sessions(now - WINDOW_MS).unwrap();
    assert_eq!(
        counts(&sessions, &known, now - WINDOW_MS).get("yomiyasu"),
        Some(&4)
    );

    // The copy taken before the improvement puts the skill back whole.
    std::fs::write(&yomiyasu.file, "edited").unwrap();
    assert!(
        improver
            .snapshots
            .changed(&skill_key(&yomiyasu), &yomiyasu.target)
    );
    improver
        .snapshots
        .restore(&skill_key(&yomiyasu), &yomiyasu.target)
        .unwrap();
    assert!(
        std::fs::read_to_string(&yomiyasu.file)
            .unwrap()
            .ends_with("body")
    );

    let unused = skill(&home.0, "forma");
    let error = improver
        .skill(&unused, &["forma"].into(), now)
        .err()
        .unwrap();
    assert!(error.to_string().contains("使われていません"));
}

#[test]
fn agents_md_gets_what_the_user_said_in_that_project() {
    let now = chrono::Utc::now().timestamp_millis();
    let home = data_folder(now);
    let work = home.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let history = HistoryStore::new(&home.0, "unused", Some(home.0.join("claude")));
    let improver = Improver::new(&home.0, history);

    let prepared = improver.agents(&work, now).unwrap();
    let material = std::fs::read_to_string(&prepared.material).unwrap();
    for part in [
        "> 記事を直して",
        "> 短くして",
        "> 語尾が硬い",
        "> $yomiyasu で推敲",
        "> 読んで",
        "> /yomiyasu これを",
    ] {
        assert!(material.contains(part), "{part}\n{material}");
    }
    for hidden in [
        "直しました",
        "GP の答え",
        "CL の答え",
        "SECRET",
        "TOOL",
        "古い",
    ] {
        assert!(!material.contains(hidden), "{hidden}\n{material}");
    }
    assert_eq!(prepared.count, 7);
    let file = work.join("AGENTS.md");
    assert!(prepared.prompt.contains(&file.display().to_string()));
    assert_eq!(improver.agents_target(&work), file);

    // The file did not exist: putting back removes the one the task wrote.
    std::fs::write(&file, "new rules").unwrap();
    let key = agents_key(&work);
    assert!(improver.snapshots.changed(&key, &file));
    improver.snapshots.restore(&key, &file).unwrap();
    assert!(!file.exists());

    let elsewhere = home.0.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    assert!(improver.agents(&elsewhere, now).is_err());
}
