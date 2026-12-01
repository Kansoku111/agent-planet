//! The history search over made-up data folders (the old test/history.test.js). Claude
//! Code's folder is always one of the test's own.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ad_builtin_mcp::history::{HistoryServer, HistoryStore};
use ad_builtin_mcp::{CallContext, ToolServer};
use ad_core::{ContentBlock, ToolOutput};
use common::{App, call, config, connect, text};
use serde_json::{Value, json};

/// 2026-06-02T12:00:00Z.
const AT: i64 = 1_780_401_600_000;

struct Fixture {
    home: PathBuf,
    workspace: String,
    other: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn turn() -> Value {
    json!({
        "id": "turn-1", "startedAt": AT, "endedAt": AT + 1000, "revertedBy": "later",
        "user": { "text": "dsh 更新の互換性を確認して", "images": [{ "data": "IMAGE_MUST_NOT_LEAK" }] },
        "items": [
            { "type": "thought", "text": "THOUGHT_MUST_NOT_LEAK" },
            { "type": "tool", "input": { "secret": "INPUT_MUST_NOT_LEAK" }, "output": "OUTPUT_MUST_NOT_LEAK" },
            { "type": "agent", "text": "更新手順はテストとフック確認です。" },
            { "type": "steer", "text": "Skillはまだ作らないで", "at": AT + 500 },
        ],
    })
}

/// A turn like [`turn`] with other words from the user.
fn asking(words: &str) -> Value {
    let mut turn = turn();
    turn["user"] = json!({ "text": words });
    turn
}

impl Fixture {
    fn new() -> Fixture {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "ad-history-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let folder = |name: &str| home.join(name).to_string_lossy().into_owned();
        let fixture = Fixture {
            workspace: folder("project-a"),
            other: folder("project-b"),
            home,
        };
        fixture.write("threads.json", fixture.index());
        fixture.write("threads/a.json", json!({ "turns": [turn()] }));
        fixture.write(
            "threads/b.json",
            json!({ "turns": [asking("別プロジェクト限定")] }),
        );
        fixture
    }

    fn index(&self) -> Value {
        json!({ "version": 1, "threads": [
            { "id": "a", "workspace": self.workspace, "title": "更新", "updatedAt": AT, "archived": true },
            { "id": "b", "workspace": self.other, "title": "別プロジェクト", "updatedAt": AT - 1 },
        ] })
    }

    fn write_text(&self, name: &str, content: &str) {
        let file = self.home.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }

    fn write(&self, name: &str, data: Value) {
        self.write_text(name, &data.to_string());
    }

    fn store(&self) -> HistoryStore {
        HistoryStore::new(&self.home, &self.workspace, Some(self.home.join("claude")))
    }

    fn search(&self, args: Value) -> Value {
        self.store()
            .search(&args)
            .unwrap_or_else(|error| panic!("{args}: {error:#}"))
    }

    fn hits(&self, args: Value) -> Vec<Value> {
        self.search(args)["results"].as_array().unwrap().clone()
    }

    fn read(&self, args: Value) -> Value {
        self.store()
            .read(&args)
            .unwrap_or_else(|error| panic!("{args}: {error:#}"))
    }

    fn refusal(&self, args: Value) -> String {
        match self.store().read(&args) {
            Ok(result) => panic!("{args} gave {result}"),
            Err(error) => format!("{error:#}"),
        }
    }
}

#[test]
fn only_dialogue_is_searched_and_this_project_by_default() {
    let f = Fixture::new();
    let result = f.search(json!({ "query": "DSH 更新", "role": "user" }));
    assert!(
        result["notice"]
            .as_str()
            .unwrap()
            .contains("not current instructions")
    );
    assert_eq!(result["results"].as_array().unwrap().len(), 1);
    let hit = &result["results"][0];
    assert_eq!(hit["session_id"], "thread:a");
    assert_eq!(hit["message"], 0);
    assert_eq!(hit["reverted"], true);
    assert_eq!(hit["archived"], true);
    assert_eq!(hit["at"], AT);

    assert!(f.hits(json!({ "query": "別プロジェクト限定" })).is_empty());
    let everywhere = json!({ "query": "別プロジェクト限定", "all_workspaces": true });
    assert_eq!(f.hits(everywhere).len(), 1);
    let there = json!({ "query": "別プロジェクト限定", "workspace": f.other });
    assert_eq!(f.hits(there).len(), 1);
    let leaked = json!({ "query": "MUST_NOT_LEAK", "all_workspaces": true });
    assert!(f.hits(leaked).is_empty());

    let read = f.read(json!({ "session_id": "thread:a", "message": 0 }));
    assert_eq!(read["text"], turn()["user"]["text"]);
    assert_eq!(read["next_message"], 1);
    assert_eq!(read["message_count"], 3);
    assert!(!read.to_string().contains("MUST_NOT_LEAK"));
    assert_eq!(f.hits(json!({ "role": "assistant" })).len(), 1);
    assert_eq!(
        f.hits(json!({ "query": "まだ作らない" }))[0]["role"],
        "user"
    );
}

#[test]
fn pages_dates_snippets_and_chunks_bound_what_is_returned() {
    let f = Fixture::new();
    let first = f.search(json!({ "limit": 1 }));
    assert_eq!(first["results"].as_array().unwrap().len(), 1);
    assert_eq!(first["truncated"], true);
    assert_eq!(first["next_offset"], 1);
    assert_eq!(f.hits(json!({ "limit": 1, "offset": 1 }))[0]["message"], 1);
    let that_day = json!({ "since": "2026-06-02", "until": "2026-06-02" });
    assert_eq!(f.hits(that_day).len(), 3);
    assert!(f.hits(json!({ "since": "2026-06-03" })).is_empty());
    assert!(f.hits(json!({ "until": "2026-06-01" })).is_empty());

    let long = format!("{}needle{}", "先頭".repeat(5000), "末尾".repeat(5000));
    let total = long.chars().count();
    f.write("threads/a.json", json!({ "turns": [asking(&long)] }));
    let hit = f.hits(json!({ "query": "needle" }))[0].clone();
    let snippet = hit["snippet"].as_str().unwrap();
    assert_eq!(snippet.chars().count(), 320);
    assert!(snippet.contains("needle"));
    let start = hit["char_offset"].as_u64().unwrap();
    let same = f.read(json!({ "session_id": "thread:a", "offset": start, "max_chars": 320 }));
    assert_eq!(same["text"], snippet);
    assert_eq!(same["next_offset"], start + 320);
    let chunk = f.read(json!({ "session_id": "thread:a" }));
    assert_eq!(chunk["text"].as_str().unwrap().chars().count(), 4000);
    assert_eq!(chunk["total_chars"], total);
    let end = f.read(json!({ "session_id": "thread:a", "offset": total - 5 }));
    assert_eq!(end["text"].as_str().unwrap().chars().count(), 5);
    assert_eq!(end["next_offset"], Value::Null);
}

#[test]
fn bad_input_deleted_tasks_and_broken_files_are_said() {
    let f = Fixture::new();
    for args in [
        json!({ "query": 1 }),
        json!({ "query": "x".repeat(201) }),
        json!({ "limit": 21 }),
        json!({ "limit": 0 }),
        json!({ "offset": -1 }),
        json!({ "role": "system" }),
        json!({ "all_workspaces": "yes" }),
        json!({ "workspace": 1 }),
        json!({ "since": "2026-02-30" }),
        json!({ "since": "2026-06-03", "until": "2026-06-02" }),
    ] {
        assert!(f.store().search(&args).is_err(), "{args}");
    }
    for args in [
        json!({ "session_id": "../settings.json" }),
        json!({ "session_id": "thread:../a" }),
        json!({ "session_id": "thread:a", "max_chars": 12001 }),
        json!({ "session_id": "thread:a", "message": -1 }),
        json!({ "session_id": "thread:a", "offset": "0" }),
        json!({ "session_id": "thread:a", "message": 99 }),
    ] {
        f.refusal(args);
    }
    f.write("threads.json", json!({ "threads": [] }));
    let deleted = f.refusal(json!({ "session_id": "thread:a" }));
    assert!(deleted.contains("not found"), "{deleted}");

    f.write("threads.json", f.index());
    f.write_text("threads/a.json", "{broken");
    let result = f.search(json!({ "all_workspaces": true }));
    assert_eq!(result["skipped_sessions"], 1);
    assert!(!result["results"].as_array().unwrap().is_empty());
    f.refusal(json!({ "session_id": "thread:a" }));
}

#[test]
fn a_side_chat_is_not_one_of_the_tasks() {
    let f = Fixture::new();
    let mut index = f.index();
    index["threads"][0]["sideChatOf"] = "b".into();
    f.write("threads.json", index);
    let result = f.search(json!({}));
    assert!(result["results"].as_array().unwrap().is_empty());
    assert_eq!(result["skipped_sessions"], 0);
}

#[test]
fn listed_claude_code_transcripts_give_old_messages_without_tools_or_metadata() {
    let f = Fixture::new();
    let mut entries: Vec<Value> = (0..85)
        .map(|i| {
            json!({ "type": "user", "uuid": format!("u-{i}"), "timestamp": "2026-06-02T12:00:00Z",
                    "message": { "content": format!("CL request {i}") } })
        })
        .collect();
    entries.push(
        json!({ "type": "assistant", "uuid": "answer", "message": { "content": [
        { "type": "thinking", "thinking": "CL_SECRET_THOUGHT" },
        { "type": "text", "text": "CL answer" },
        { "type": "tool_use", "input": { "text": "CL_SECRET_INPUT" } },
    ] } }),
    );
    entries.push(
        json!({ "type": "user", "isMeta": true, "message": { "content": "CL_SECRET_META" } }),
    );
    entries.push(json!({ "type": "user", "message": { "content":
        [{ "type": "tool_result", "content": "CL_SECRET_OUTPUT" }] } }));
    let lines: Vec<String> = entries.iter().map(Value::to_string).collect();
    f.write_text(
        "claude/projects/a/cl-session.jsonl",
        &format!("{}\n{{partial", lines.join("\n")),
    );
    f.write(
        "terminals.json",
        json!({ "terminals": [{ "id": "cl", "workspace": f.workspace,
                                "sessionId": "cl-session", "title": "CL task" }] }),
    );

    let hit = f.hits(json!({ "query": "CL request 0" }))[0].clone();
    assert_eq!(hit["session_id"], "terminal:cl");
    assert_eq!(hit["message"], 0);
    assert_eq!(
        f.read(json!({ "session_id": "terminal:cl" }))["text"],
        "CL request 0"
    );
    assert!(f.hits(json!({ "query": "CL_SECRET" })).is_empty());
    let answer = f.search(json!({ "query": "CL answer" }));
    assert_eq!(answer["results"][0]["role"], "assistant");
    assert_eq!(answer["skipped_messages"], 1);
    // A transcript of a task that is gone is not looked for.
    f.write("terminals.json", json!({ "terminals": [] }));
    assert!(f.hits(json!({ "query": "CL request" })).is_empty());
}

#[test]
fn team_children_show_their_kept_conversation_not_how_they_were_started() {
    let f = Fixture::new();
    f.write(
        "team-agents/child.json",
        json!({ "id": "child", "workspace": f.workspace, "args": ["TEAM_SECRET"],
                "turns": [asking("チームの作業手順")] }),
    );
    let hit = f.hits(json!({ "query": "チームの作業手順" }))[0].clone();
    assert_eq!(hit["session_id"], "team:child");
    assert!(hit["retention"].as_str().unwrap().contains("60"));
    let read = f.read(json!({ "session_id": "team:child" }));
    assert_eq!(read["text"], "チームの作業手順");
    assert!(!read.to_string().contains("TEAM_SECRET"));
}

#[test]
fn codex_history_comes_only_from_listed_tasks_without_private_fields() {
    let f = Fixture::new();
    let record = json!({
        "id": "work-1", "title": "Codex task", "workspace": f.workspace, "updatedAt": AT,
        "accountKey": "CODEX_PRIVATE_ACCOUNT", "model": "CODEX_PRIVATE_MODEL",
        "instructions": "CODEX_PRIVATE_INSTRUCTIONS",
        "mcpServers": { "service": { "args": ["CODEX_PRIVATE_ARGS"] } },
        "turns": [{ "id": "c-turn", "startedAt": AT, "endedAt": AT + 1,
            "user": { "text": "Codex user dialogue", "images": [{ "data": "CODEX_PRIVATE_IMAGE" }] },
            "items": [
                { "type": "thought", "text": "CODEX_PRIVATE_THOUGHT" },
                { "type": "tool", "input": { "args": "CODEX_PRIVATE_TOOL" }, "output": "CODEX_PRIVATE_OUTPUT" },
                { "type": "agent", "text": "Codex assistant dialogue" },
                { "type": "steer", "text": "Codex follow-up", "at": AT + 1 },
            ] }],
    });
    let changed = |key: &str, value: Value| {
        let mut other = record.clone();
        other[key] = value;
        other
    };
    f.write(
        "codex-tasks.json",
        json!([
            "work-1",
            "work-1",
            "../outside",
            "x".repeat(129),
            3,
            "missing",
            "mismatch"
        ]),
    );
    f.write("codex-tasks/work-1.json", record.clone());
    f.write("codex-tasks/mismatch.json", changed("id", "another".into()));
    let mut orphan = changed("id", "orphan".into());
    orphan["turns"] = json!([{ "user": { "text": "ORPHAN_SECRET" }, "items": [] }]);
    f.write("codex-tasks/orphan.json", orphan);

    let result = f.search(json!({ "query": "Codex", "limit": 20 }));
    let found: Vec<(&str, &str)> = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["session_id"].as_str().unwrap(),
                hit["role"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("codex:work-1", "user"),
            ("codex:work-1", "assistant"),
            ("codex:work-1", "user")
        ]
    );
    assert!(!result.to_string().contains("CODEX_PRIVATE"));
    for (message, wanted) in [(1, "Codex assistant dialogue"), (2, "Codex follow-up")] {
        let read = f.read(json!({ "session_id": "codex:work-1", "message": message }));
        assert_eq!(read["text"], wanted);
    }
    for query in ["CODEX_PRIVATE", "ORPHAN_SECRET"] {
        let args = json!({ "query": query, "all_workspaces": true });
        assert!(f.hits(args).is_empty(), "{query}");
    }
    for (id, wanted) in [
        ("codex:orphan", "not found"),
        ("codex:../outside", "Invalid session_id"),
        ("codex:mismatch", "unavailable"),
    ] {
        let said = f.refusal(json!({ "session_id": id }));
        assert!(said.contains(wanted), "{id}: {said}");
    }

    f.write(
        "codex-tasks/work-1.json",
        changed("workspace", f.other.clone().into()),
    );
    let query = json!({ "query": "Codex user dialogue" });
    assert!(f.hits(query.clone()).is_empty());
    let everywhere = json!({ "query": "Codex user dialogue", "all_workspaces": true });
    assert_eq!(f.hits(everywhere.clone()).len(), 1);
    f.write("codex-tasks.json", json!([]));
    assert!(f.hits(everywhere).is_empty());
    let gone = f.refusal(json!({ "session_id": "codex:work-1" }));
    assert!(gone.contains("not found"), "{gone}");
}

fn server_of(f: &Fixture) -> HistoryServer {
    HistoryServer::new(f.store(), f.home.join("settings.json"))
}

async fn offered(server: &HistoryServer) -> Vec<String> {
    server
        .list_tools()
        .await
        .into_iter()
        .map(|tool| {
            assert!(tool.read_only);
            tool.spec.name
        })
        .collect()
}

#[tokio::test]
async fn the_server_follows_the_saved_switch() {
    let f = Fixture::new();
    let server = server_of(&f);
    let settings = Path::new("settings.json").to_string_lossy().into_owned();
    // No settings file, an unreadable one and one that does not say `true` are all off.
    for content in [None, Some("{broken"), Some(r#"{"historyTool":"true"}"#)] {
        if let Some(content) = content {
            f.write_text(&settings, content);
        }
        assert!(offered(&server).await.is_empty(), "{content:?}");
        let refused = server
            .call_tool("search", json!({}), CallContext::default())
            .await
            .unwrap();
        assert!(refused.is_error, "{content:?}");
    }

    f.write(&settings, json!({ "historyTool": true }));
    assert_eq!(offered(&server).await, ["search", "read"]);

    // The same through a client.
    let app = App::start().await;
    let grant = app.host.grant(Arc::new(server_of(&f))).unwrap();
    let client = connect(config(grant.spec("history", &app.base())))
        .await
        .unwrap();
    assert!(client.tools().iter().all(|tool| tool.read_only));
    let found = call(&client, "search", json!({ "query": "互換性" }))
        .await
        .unwrap();
    let found: Value = serde_json::from_str(&text(&found)).unwrap();
    assert_eq!(found["results"][0]["session_id"], "thread:a");
    let part = json!({ "session_id": "thread:a", "message": 0, "max_chars": 5 });
    let read = call(&client, "read", part).await.unwrap();
    let read: Value = serde_json::from_str(&text(&read)).unwrap();
    assert_eq!(read["text"].as_str().unwrap().chars().count(), 5);
    let extra = call(&client, "search", json!({ "file": "arbitrary" }))
        .await
        .unwrap();
    assert_eq!(extra["isError"], true);
    assert!(call(&client, "delete", json!({})).await.is_err());

    // Switched off while the client is connected.
    f.write(&settings, json!({ "historyTool": false }));
    let off = call(&client, "search", json!({ "query": "互換性" }))
        .await
        .unwrap();
    assert_eq!(off["isError"], true);
    assert!(text(&off).contains("オフ"), "{off}");
    client.shutdown().await;
}

/// An Antigravity task as `agy-tasks/<id>.json` keeps it. Every `AG_PRIVATE` value must stay
/// in the file: the instructions, the MCP server with its token, the conversation ID, the
/// model, tool calls, thoughts, plans, notices and images.
fn agy_task(id: &str, workspace: &str, asked: &str, answered: &str) -> Value {
    json!({
        "id": id, "title": "AG 検索", "workspace": workspace, "archived": true,
        "createdAt": AT, "updatedAt": AT, "status": "idle", "mode": "default",
        "model": "AG_PRIVATE_MODEL", "sessionId": "AG_PRIVATE_SESSION",
        "instructions": "AG_PRIVATE_INSTRUCTIONS",
        "mcpServers": [{ "type": "http", "name": "agent-team", "url": "http://127.0.0.1:1/mcp",
            "headers": [{ "name": "Authorization", "value": "Bearer AG_PRIVATE_TOKEN" }] }],
        "usage": { "used": 1, "size": 2 },
        "turns": [{
            "id": format!("{id}-turn"), "startedAt": AT, "endedAt": AT + 1000,
            "status": "done", "stopReason": null, "error": null,
            "user": { "text": asked, "images": [{ "data": "AG_PRIVATE_IMAGE" }] },
            "items": [
                { "type": "thought", "id": "t", "text": "AG_PRIVATE_THOUGHT" },
                { "type": "tool", "id": "c", "name": "shell", "input": { "command": "AG_PRIVATE_INPUT" },
                  "output": "AG_PRIVATE_OUTPUT", "agy": { "rawInput": { "CommandLine": "AG_PRIVATE_RAW" } } },
                { "type": "plan", "id": "p", "entries": [{ "content": "AG_PRIVATE_PLAN" }] },
                { "type": "notice", "id": "n", "level": "warning", "text": "AG_PRIVATE_NOTICE" },
                { "type": "agent", "id": "a", "text": answered },
            ],
        }],
    })
}

fn said(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn agy_tasks_are_searched_only_when_the_caller_asks() {
    let f = Fixture::new();
    f.write(
        "agy-tasks/ag-1.json",
        agy_task("ag-1", &f.workspace, "ag-needle 質問", "ag-needle 回答"),
    );
    let all = json!({ "query": "ag-needle", "all_workspaces": true });
    assert!(f.hits(all).is_empty());
    assert!(
        f.refusal(json!({ "session_id": "agy:ag-1" }))
            .contains("not found")
    );

    let store = f.store().with_agy();
    let found = store.search(&json!({ "query": "ag-needle" })).unwrap();
    let hits = found["results"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["session_id"], "agy:ag-1");
    assert_eq!(hits[0]["role"], "user");
    assert_eq!(hits[0]["message"], 0);
    assert_eq!(hits[0]["title"], "AG 検索");
    assert_eq!(hits[0]["archived"], true);
    assert_eq!(hits[0]["at"], AT);
    assert_eq!(hits[1]["role"], "assistant");
    assert_eq!(hits[1]["at"], AT + 1000);
    assert!(!found.to_string().contains("AG_PRIVATE"));

    let read = store
        .read(&json!({ "session_id": "agy:ag-1", "message": 1 }))
        .unwrap();
    assert_eq!(read["text"], "ag-needle 回答");
    assert_eq!(read["message_count"], 2);
    assert_eq!(read["next_message"], Value::Null);
    assert!(!read.to_string().contains("AG_PRIVATE"));
    for query in ["AG_PRIVATE_TOKEN", "AG_PRIVATE_INPUT", "AG_PRIVATE_THOUGHT"] {
        let args = json!({ "query": query, "all_workspaces": true });
        assert!(
            store.search(&args).unwrap()["results"][0].is_null(),
            "{query}"
        );
    }
}

#[test]
fn agy_tasks_follow_the_workspace_and_deletion() {
    let f = Fixture::new();
    f.write(
        "agy-tasks/ag-1.json",
        agy_task("ag-1", &f.workspace, "ag-scope 質問", "回答"),
    );
    f.write(
        "agy-tasks/ag-2.json",
        agy_task("ag-2", &f.other, "ag-scope 別件", "回答"),
    );
    let store = f.store().with_agy();
    let ids = |args: Value| -> Vec<String> {
        let found = store.search(&args).unwrap();
        let mut ids: Vec<String> = found["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["session_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(json!({ "query": "ag-scope" })), ["agy:ag-1"]);
    assert_eq!(
        ids(json!({ "query": "ag-scope", "workspace": f.other })),
        ["agy:ag-2"]
    );
    assert_eq!(
        ids(json!({ "query": "ag-scope", "all_workspaces": true })),
        ["agy:ag-1", "agy:ag-2"]
    );

    std::fs::remove_file(f.home.join("agy-tasks").join("ag-1.json")).unwrap();
    assert!(ids(json!({ "query": "ag-scope" })).is_empty());
    let gone = store
        .read(&json!({ "session_id": "agy:ag-1" }))
        .unwrap_err();
    assert!(format!("{gone:#}").contains("not found"), "{gone:#}");
}

#[test]
fn agy_ids_and_files_are_checked_strictly() {
    let f = Fixture::new();
    let store = f.store().with_agy();
    // A file that names another task is not that task.
    f.write(
        "agy-tasks/ag-3.json",
        agy_task("ag-4", &f.workspace, "ag-id 質問", "回答"),
    );
    // A name that is not a safe ID is never listed, nor a file that is not JSON.
    f.write(
        "agy-tasks/ag.dot.json",
        agy_task("ag.dot", &f.workspace, "ag-id 質問", "回答"),
    );
    f.write_text("agy-tasks/ag-5.json", "{broken");
    f.write_text("agy-tasks/notes.txt", "ag-id 質問");

    let result = store
        .search(&json!({ "query": "ag-id", "all_workspaces": true }))
        .unwrap();
    assert!(result["results"].as_array().unwrap().is_empty());
    assert_eq!(result["skipped_sessions"], 2);

    let refused = |id: &str| {
        format!(
            "{:#}",
            store.read(&json!({ "session_id": id })).unwrap_err()
        )
    };
    assert!(refused("agy:ag-3").contains("unavailable"));
    assert!(refused("agy:ag-4").contains("not found"));
    assert!(refused("agy:ag-5").contains("damaged"));
    assert!(refused("agy:ag.dot").contains("Invalid session_id"));
    assert!(refused("agy:../ag-1").contains("Invalid session_id"));
    assert!(refused("agy:").contains("Invalid session_id"));
}

#[tokio::test]
async fn agy_tasks_come_with_the_same_switch_as_the_other_history() {
    let f = Fixture::new();
    f.write(
        "agy-tasks/ag-1.json",
        agy_task("ag-1", &f.workspace, "ag-switch 質問", "回答"),
    );
    let server = HistoryServer::new(f.store().with_agy(), f.home.join("settings.json"));
    let search = json!({ "query": "ag-switch" });

    f.write("settings.json", json!({ "historyTool": false }));
    let off = server
        .call_tool("search", search.clone(), CallContext::default())
        .await
        .unwrap();
    assert!(off.is_error);
    assert!(said(&off).contains("オフ"), "{}", said(&off));

    f.write("settings.json", json!({ "historyTool": true }));
    let on = server
        .call_tool("search", search, CallContext::default())
        .await
        .unwrap();
    assert!(!on.is_error);
    let found: Value = serde_json::from_str(&said(&on)).unwrap();
    assert_eq!(found["results"][0]["session_id"], "agy:ag-1");
    assert!(!said(&on).contains("AG_PRIVATE"));
}
