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
fn instruction_regression_masks_before_cutting_either_end() {
    let text = format!(
        "before https://discord.com/api/webhooks/123/{} after",
        "PrivatePart".repeat(100)
    );
    let quoted = input_quote(&classify(&text).unwrap(), 100);
    assert!(quoted.contains("before") && quoted.contains("after"));
    assert!(!quoted.contains("PrivatePart"));
    assert_eq!(quoted.matches("<REDACTED>").count(), 1);
    let auth = "Authorization: Bearer PrivatePart";
    assert_eq!(redact(&redact(auth)), redact(auth));
    for text in [
        "Authorization: Bearer PrivatePart.example",
        "{\"X-Api-Key\": \"PrivatePart\"}",
        "OPENAI_API_KEY=PrivatePart",
        "APIキー：PrivatePart",
        "password: PrivatePart",
        "Authorization: Basic PrivatePart==",
        "https://discordapp.com/api/v10/webhooks/123/PrivatePart",
        "?access_token=PrivatePart&foo=bar",
        "key sk-proj-PrivatePart1234567890",
        "https://hooks.slack.com/services/PrivatePart/abc",
    ] {
        assert!(!cut(text, 200).contains("PrivatePart"));
    }
    assert_eq!(
        cut("APIキーの設定・turn-1234・token count 80", 200),
        "APIキーの設定・turn-1234・token count 80"
    );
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

const REPORT: &str = "[Agent Desk チーム] #abcdef01 子「調査」から報告が届きました\n業務: 調査\n---\n/kfix を確認\n---";

fn pasted(text: &str) -> String {
    format!("<pasted_content id=\"ab12\">\n{text}\n</pasted_content id=\"ab12\">")
}

#[test]
fn app_messages_are_neither_user_requests_nor_skill_invocations() {
    use crate::presets::{model::Kind, model::tests::run, protocol};
    use crate::teams::prompts;

    let mut turns = vec![
        turn(
            0,
            "[Context from Agent Planet] This conversation continues in a new session (the user switched the leader to another model and runtime).\n<previous_conversation>\n/kfix\n</previous_conversation>\nContinue from here with the request below.\n\n[Agent Desk] ユーザーがリーダーをあなたに切り替えました。上記の会話は前のリーダーとの抜粋です。",
        ),
        turn(1, &prompts::child_task("子", "調査", "/kfix")),
        turn(2, &pasted(&prompts::cli_task("調査", "/kfix"))),
        turn(3, "[リーダーから]\n/kfix で続行"),
        turn(4, REPORT),
        turn(
            5,
            &format!("[Agent Desk チーム] 2 件がまとめて届きました。\n\n{REPORT}\n\n{REPORT}"),
        ),
        turn(
            6,
            &format!(
                "（Agent Planet の再起動の前に渡しかけた報告です。すでに受け取っていれば、この内容は無視してください。）\n{REPORT}"
            ),
        ),
        turn(
            7,
            "[Agent Desk] 一時的なエラーで作業が止まったため、自動で再開しました。止まったところから続けてください。",
        ),
        turn(8, crate::ops::update::resume::TEXT),
        turn(9, "[Agent Desk: 委託の指示]\n依頼:\n/kfix"),
        turn(
            10,
            "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n/kfix",
        ),
    ];
    for kind in [Kind::Review, Kind::Delegate] {
        let run = run(kind, None);
        turns.push(turn(11, &pasted(&protocol::prepare_prompt(&run))));
        turns.push(turn(
            12,
            &format!(
                "[Agent Desk: {}の結果 / {}]\n状態: completed\n検証: 未実行\n/kfix",
                kind.label(),
                run.id
            ),
        ));
    }
    let auto = session(TaskKind::Cl, turns);
    let (text, count) = agents_material("w", &[&auto], 0);
    assert_eq!(count, 0);
    assert!(!text.contains("## 会話"));
    assert!(counts(&[auto], &["kfix"].into(), 0).is_empty());
}

#[test]
fn only_additions_survive_the_preset_prompts_including_multiline_input() {
    use crate::presets::{model::Kind, model::tests::run, protocol};

    for (kind, mode) in [
        (Kind::Review, None),
        (Kind::Review, Some("opinion")),
        (Kind::Delegate, None),
    ] {
        let mut run = run(kind, mode);
        run.instruction = format!(
            "冒頭の指定\n\n{}\n/kfix で末尾の指定",
            "あ".repeat(LONG_TEXT + 1)
        );
        let request = protocol::prepare_prompt(&run).replace('\n', "\r\n");
        // On a retry the first worker message may also carry the user's reply (presets/actions).
        let reply = "[Agent Desk: 委託の指示]\n依頼:\n自動の要約 /other\n\nアプリが最後に実行する検証:\n[]\n未選択の場合は検証未実行です。自分で必要な確認は省略しないでください。\n\n追記の一行目\n二行目";
        let sessions = [session(
            TaskKind::Cl,
            vec![turn(1, &pasted(&request)), turn(2, reply)],
        )];
        let known = ["kfix", "other"].into();
        assert_eq!(
            counts(&sessions, &known, 0),
            BTreeMap::from([("kfix".into(), 1)])
        );
        let (agents, count) = agents_material("w", &[&sessions[0]], 0);
        assert_eq!(count, 2);
        let skill = skill_material("kfix", &scenes(&sessions, "kfix", &known, 0));
        for text in [agents, skill] {
            assert!(text.contains("追加指示"));
            assert!(text.contains("> 冒頭の指定"));
            assert!(text.contains("> /kfix で末尾の指定"));
            assert!(text.contains("> 追記の一行目\n> 二行目"));
            for absent in [
                "pasted_content",
                "Agent Desk",
                "自動の要約",
                "needs_input",
                "task-preset",
            ] {
                assert!(!text.contains(absent), "{absent}");
            }
        }
    }
}

#[test]
fn a_pasted_transcript_is_context_not_another_request_but_its_tail_matters() {
    let replay = pasted(&format!(
        "ここまでの記録:\n# 前の作業\n\n- 作業フォルダ: C:/work\n- モデル: m\n\n## ユーザー\n\n/kfix 古い要望\n\n## エージェント\n\n{}\n今回はこちらを実行して",
        "古い返答".repeat(5600)
    ));
    let direct = pasted("/kfix 普通の貼り付け。本文に [Agent Desk チーム] や独立レビューと書いた");
    let mut copied = turn(2, &replay);
    copied.id = Some("copy-turn".into());
    copied.loaded.push("kfix".into());
    let mut other = turn(3, &replay);
    other.steers.push("[リーダーから]\n/kfix".into());
    let sessions = [session(TaskKind::Cl, vec![turn(1, &direct), copied, other])];
    let known = ["kfix"].into();
    assert_eq!(counts(&sessions, &known, 0).get("kfix"), Some(&2));
    let (agents, count) = agents_material("w", &[&sessions[0]], 0);
    assert_eq!(count, 1);
    let skill = skill_material("kfix", &scenes(&sessions, "kfix", &known, 0));
    for text in [agents, skill] {
        assert!(text.contains("> /kfix 普通の貼り付け"));
        assert_eq!(text.matches("今回はこちらを実行して").count(), 2);
        assert!(text.contains("参考") && text.contains("中略"));
        assert!(text.contains("Cl:1") && text.contains("copy-turn"));
        assert!(!text.contains("pasted_content"));
        assert!(!text.contains("[リーダーから]"));
    }
}

#[test]
fn a_skill_call_before_a_copied_title_is_live_but_the_rest_is_reference_only() {
    for (kind, sigil) in [(TaskKind::Cl, '/'), (TaskKind::Gp, '$')] {
        let copy = format!(
            "# 作業の記録 {sigil}old\n\n- 作業フォルダ: C:/work\n- モデル: m\n\n## ユーザー\n\n{sigil}old\n\n## エージェント\n\n{}\n今回は表にして",
            "返答".repeat(LONG_TEXT)
        );
        let call = pasted(&format!("{sigil}table {copy}"));
        let note = format!("これが前回の記録です。\n{copy}");
        let sessions = [session(kind, vec![turn(1, &call), turn(2, &note)])];
        let known = ["table", "old"].into();
        assert_eq!(
            counts(&sessions, &known, 0),
            BTreeMap::from([("table".into(), 1)])
        );
        let (agents, count) = agents_material("w", &[&sessions[0]], 0);
        assert_eq!(count, 0);
        let skill = skill_material("table", &scenes(&sessions, "table", &known, 0));
        for text in [agents, skill] {
            assert!(text.contains(&format!("> {sigil}table # 作業の記録")));
            assert!(text.contains("> これが前回の記録です。"));
            assert_eq!(text.matches("参考・混在").count(), 2);
            assert_eq!(text.matches("今回は表にして").count(), 2);
        }
    }
}

#[test]
fn tool_use_survives_an_automatic_request_and_notices_do_not_use_up_the_five_turns() {
    let mut first = turn(1, REPORT);
    first.read.push("kfix".into());
    first.id = Some("turn-a".into());
    first.reply = "検証の結果".into();
    first.steers = vec!["[リーダーから]\n$other".into(), "実行中の訂正".into()];
    let mut turns = vec![first];
    turns.extend((2..10).map(|at| turn(at, "[リーダーから]\n$kfix を使って")));
    let mut next = turn(10, REPORT);
    next.id = Some("turn-b".into());
    next.steers = vec![pasted("後続の訂正")];
    turns.push(next);
    turns.extend((2..=6).map(|n| turn(n + 10, &format!("後続{n}"))));
    let sessions = [session(TaskKind::Gp, turns)];
    let found = scenes(&sessions, "kfix", &["kfix", "other"].into(), 0);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].later.len(), 5);
    let skill = skill_material("kfix", &found);
    assert!(skill.contains("自動") && skill.contains("> 検証の結果"));
    assert!(skill.contains("> 後続5") && !skill.contains("> 後続6"));
    let hidden = session(TaskKind::Cl, vec![turn(0, REPORT)]);
    let (agents, count) = agents_material("w", &[&hidden, &sessions[0]], 0);
    assert_eq!(count, 7);
    assert!(!agents.contains("Cl:1"));
    for text in [agents, skill] {
        for kept in ["Gp:1", "turn-a", "turn-b", "> 実行中の訂正", "> 後続の訂正"] {
            assert!(text.contains(kept), "{kept}");
        }
        assert!(!text.contains("リーダーから") && !text.contains("abcdef01"));
    }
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
fn audits_keep_cross_engine_evidence_but_not_other_workspaces_or_tool_contents() {
    let now = chrono::Utc::now().timestamp_millis();
    let home = data_folder(now);
    let history = HistoryStore::new(&home.0, "unused", Some(home.0.join("claude")));
    let improver = Improver::new(&home.0, history);
    let file = skill(&home.0, "yomiyasu").file;
    std::fs::write(file, "---\nname: yomiyasu\ndescription: test\n---\nbody").unwrap();
    let global = home.0.join("AGENTS.md");
    std::fs::write(&global, "rule").unwrap();
    write(
        home.0.join("agy-tasks/a2.json"),
        &json!({"id":"a2", "workspace": home.0.join("hidden"), "turns":[saved_turn(now,"非表示の会話",vec![])]}),
    );
    let tool = crate::skills::SkillTool {
        app_home: home.0.clone(),
        user: Default::default(),
    };
    let projects = [home.0.join("work").to_string_lossy().into_owned()];
    for target in [Audit::Skills(tool), Audit::Agents(vec![global])] {
        let skills = matches!(target, Audit::Skills(_));
        let prepared = improver.audit(target, &projects, now).unwrap();
        let text = std::fs::read_to_string(prepared.material).unwrap();
        assert_eq!(
            text.matches("使用: yomiyasu").count(),
            if skills { 4 } else { 0 }
        );
        assert_eq!(text.contains("共通・4回"), skills);
        for part in [
            "短くして",
            "語尾が硬い",
            "GP の答え",
            "CL の答え",
            "読んで",
            "turn ID:",
        ] {
            assert!(text.contains(part), "{part}");
        }
        for hidden in ["非表示の会話", "SECRET", "TOOL", "古い", "side"] {
            assert!(!text.contains(hidden), "{hidden}");
        }
    }
}

#[test]
fn only_references_can_be_checked_but_notifications_alone_make_no_material() {
    let now = chrono::Utc::now().timestamp_millis();
    let home = data_folder(now);
    let work = home.0.join("another");
    std::fs::create_dir_all(&work).unwrap();
    let history = HistoryStore::new(&home.0, "unused", Some(home.0.join("claude")));
    let improver = Improver::new(&home.0, history);
    let save = |turns: Vec<Value>| {
        write(
            home.0.join("agy-tasks/a2.json"),
            &json!({"id": "a2", "workspace": work, "turns": turns}),
        );
    };
    let notice = saved_turn(now - 2, REPORT, vec![]);
    save(vec![notice.clone()]);
    assert!(improver.agents(&work, now).is_err());

    // Even a copy of the improvement request itself isn't the improvement task.
    let earlier = agents_prompt(
        &improver.dir.join("agents-test.md"),
        &work.join("AGENTS.md"),
        1,
    );
    let copied = format!(
        "# 転載\n\n- 作業フォルダ: C:/work\n\n## ユーザー\n\n{earlier}\n\n実際はこっちを確認して"
    );
    let unclear = "[Agent Desk: 独立レビュー / 不明]\n不完全な文でも末尾を残す";
    save(vec![
        notice,
        saved_turn(now - 1, &copied, vec![]),
        saved_turn(now, unclear, vec![]),
    ]);
    let prepared = improver.agents(&work, now).unwrap();
    assert_eq!(prepared.count, 0);
    assert!(prepared.prompt.contains("反例") && prepared.prompt.contains("二重に数えない"));
    let material = std::fs::read_to_string(prepared.material).unwrap();
    assert!(material.contains("会話ID: agy:a2"));
    assert!(material.contains(&format!("turn ID: t{now}")));
    assert!(material.contains("実際はこっちを確認して") && material.contains("不完全な文"));
    assert!(!material.contains("abcdef01"));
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
