use super::*;
use serde_json::json;
use std::path::PathBuf;

struct Folder(PathBuf);
impl Folder {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("ad-history-{}", uuid::Uuid::new_v4())))
    }
    fn store(&self) -> Store {
        Store::new(&self.0)
    }
    fn history(&self, session: &str) -> History {
        History {
            ptc: false,
            aggressive: false,
            files: Files::new(self.store().tool_history_path(session).unwrap()),
        }
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn result(tool: &str, text: impl Into<String>) -> ToolResultMessage {
    ToolResultMessage {
        archive: None,
        tool_call_id: "call_0".into(),
        tool_name: tool.into(),
        content: vec![ContentBlock::text(text)],
        is_error: false,
        timestamp: 1,
    }
}

#[tokio::test]
async fn durable_before_reference_isolated_by_session_and_removed_with_owner() {
    let folder = Folder::new();
    let history = folder.history("one");
    let mut first = result("bash", "first log");
    let mut next = result("bash", "second log");
    history.record(&mut first, &Value::Null, None).await;
    history.record(&mut next, &Value::Null, None).await;
    let id = first.archive.unwrap().id;
    assert_ne!(id, next.archive.unwrap().id);
    let restored = folder.history("one");
    assert_eq!(restored.files.load(&id).unwrap().text, "first log");
    assert!(folder.history("two").files.load(&id).is_err());
    assert!(restored.files.load("../other").is_err());
    assert!(folder.store().has_files("thread", "one"));
    folder.store().delete("thread", Some("one")).unwrap();
    assert!(!folder.store().has_files("thread", "one"));
    assert!(restored.markers(vec![id]).await.is_empty());
}

#[tokio::test]
async fn no_archive_on_failed_write_known_secrets_or_recall() {
    let folder = Folder::new();
    let history = folder.history("one");
    for (name, text, info) in [
        (
            "bash",
            "Authorization: Bearer test-value".into(),
            Value::Null,
        ),
        (
            "pwsh",
            "EXAMPLE_API_KEY = not-a-real-key".into(),
            Value::Null,
        ),
        ("read", "x".repeat(5000), Value::Null),
        ("recall", "r".repeat(5000), Value::Null),
        ("js", "x".repeat(5000), json!({"ops":{"recall":1}})),
        ("js", "x".repeat(5000), json!({"archiveIncomplete":true})),
        ("bash", "x".repeat(MAX_TEXT + 1), Value::Null),
    ] {
        let mut r = result(name, text);
        history
            .record(&mut r, &json!({"file_path":".env.local"}), Some(info))
            .await;
        assert!(r.archive.is_none(), "{name}");
    }
    assert!(!folder.0.exists());
    std::fs::create_dir_all(&folder.0).unwrap();
    std::fs::write(folder.0.join("tool-history"), "not a directory").unwrap();
    let mut r = result("pwsh", "x".repeat(20_000));
    let expected = r.clone();
    history.record(&mut r, &Value::Null, None).await;
    assert_eq!(r, expected);
}

fn text_of(output: &ad_core::ToolOutput) -> &str {
    match &output.content[0] {
        ContentBlock::Text { text } => text,
        _ => panic!("not text"),
    }
}

#[tokio::test]
async fn bounded_lookup_across_a_restart_and_planes() {
    let folder = Folder::new();
    let h = folder.history("task");
    let line = "😀".repeat(9000);
    let mut r = result("pwsh", format!("header\n{line}Needle\n日本語\n"));
    r.content.push(ContentBlock::Image {
        media_type: "image/png".into(),
        data: "AA==".into(),
    });
    h.record(&mut r, &Value::Null, Some(json!({"exitCode":2})))
        .await;
    let id = r.archive.unwrap().id;
    let h = folder.history("task");
    for query in [
        json!({"action":"search","query":"needle"}),
        json!({"action":"errors"}),
    ] {
        let out = h.recall(query).await.unwrap();
        assert!(text_of(&out).contains(&id));
        assert!(text_of(&out).contains("exit=2"));
    }
    let read = json!({"action":"read", "id": id});
    assert!(text_of(&h.recall(read.clone()).await.unwrap()).contains("offset=6000"));
    let hit = h
        .recall(json!({"action":"read", "id":id, "from":2, "count":1, "offset":9000}))
        .await
        .unwrap();
    assert_eq!(text_of(&hit), "Needle\n");
    let image = h.recall(json!({"action":"image", "id": id})).await.unwrap();
    assert_eq!(image.content[1], r.content[1]);
    assert!(
        h.recall(json!({"action":"image","id":id,"index":2}))
            .await
            .is_err()
    );
    assert!(
        h.recall(json!({"action":"read","id":id,"from":0}))
            .await
            .is_err()
    );
    assert!(
        h.recall(json!({"action":"read","id":id,"session":"other"}))
            .await
            .is_err()
    );
    assert!(
        folder
            .history("foreign")
            .recall(read.clone())
            .await
            .is_err()
    );
    let mut js = folder.history("task");
    js.ptc = true;
    let all = js.recall(read).await.unwrap();
    assert_eq!(text_of(&all), format!("header\n{line}Needle\n日本語\n"));
    assert_eq!(all.content[0], r.content[0]);
}

#[test]
fn preview_hint_follows_the_active_policy() {
    let folder = Folder::new();
    let mut h = folder.history("limits");
    h.aggressive = true;
    let hint = h.preview_hint().unwrap();
    assert!(hint.contains("over 2048 Unicode characters"));
    assert!(hint.contains("first 1024 and last 512"));
    h.aggressive = false;
    assert!(h.preview_hint().is_none());
}

#[tokio::test]
async fn preview_points_to_the_gap_in_archived_output_not_source_lines() {
    let folder = Folder::new();
    let mut h = folder.history("native");
    h.aggressive = true;
    let prefix = format!("{}\r\n🌏あ", "頭".repeat(1020));
    let gap = format!("続き\r\n{}\n", "中".repeat(2200));
    let mut r = result("read", format!("{prefix}{gap}{}", "尾".repeat(512)));
    h.record(&mut r, &json!({"file_path":"a.rs", "offset":81}), None)
        .await;
    let id = &r.archive.as_ref().unwrap().id;
    let ContentBlock::Text { text } = &r.content[0] else {
        panic!()
    };
    assert!(text.contains("omitted chars 1025-3229 of 3741; output lines 2-3"));
    assert!(text.contains(&format!(
        "recall action=read id={id} from=2 count=2 offset=2"
    )));
    let page = h
        .recall(json!({"action":"read","id":id,"from":2,"count":2,"offset":2}))
        .await
        .unwrap();
    assert_eq!(text_of(&page), gap);
    let marker = h.markers(vec![id.clone()]).await.remove(id).unwrap();
    assert!(marker.contains(&format!("recall action=read id={id}")));
    assert!(
        !marker.contains("offset="),
        "eviction must still point to the whole result"
    );
}

#[tokio::test]
async fn preview_handles_one_long_line_and_a_gap_at_line_start() {
    let folder = Folder::new();
    let mut h = folder.history("ptc");
    h.ptc = true;
    for (head, line, offset) in [("🌏".repeat(9000), 1, 9000), ("値\n".repeat(9000), 9001, 0)] {
        let mut r = result("js", "worker clip");
        let full = format!("{head}needle{}", "x".repeat(12000));
        h.record(&mut r, &json!({}), Some(json!({"archiveText":full})))
            .await;
        let id = &r.archive.as_ref().unwrap().id;
        let ContentBlock::Text { text } = &r.content[0] else {
            panic!()
        };
        assert!(text.contains(&format!("output lines {line}-{line}")));
        assert!(text.contains(&format!("await recall.read('{id}', {line}, 1, {offset})")));
        let page = h
            .recall(json!({"action":"read","id":id,"from":line,"count":1,"offset":offset}))
            .await
            .unwrap();
        assert!(text_of(&page).starts_with("needle"));
    }
}

#[tokio::test]
async fn previews_only_replace_stored_text_and_keep_diagnostics_and_instructions() {
    let folder = Folder::new();
    let mut h = folder.history("task");
    h.aggressive = true;
    let full = format!(
        "header {}\nerror: useful\n{} footer",
        "字".repeat(5000),
        "😺".repeat(6000)
    );
    let mut r = result("bash", "old tail");
    let rules = ContentBlock::text("<system-reminder>project rules</system-reminder>");
    r.content.push(rules.clone());
    h.record(
        &mut r,
        &Value::Null,
        Some(json!({"exitCode":1,"archiveText":full})),
    )
    .await;
    let id = &r.archive.unwrap().id;
    let ContentBlock::Text { text } = &r.content[0] else {
        panic!()
    };
    assert!(text.chars().count() < 8000);
    for required in ["header", "footer", "error: useful", "exit 1", id] {
        assert!(text.contains(required));
    }
    assert_eq!(r.content[1], rules);
    assert_eq!(h.files.load(id).unwrap().text, full);
}

#[tokio::test]
async fn small_window_preview_and_failed_commands_are_not_evicted() {
    let folder = Folder::new();
    let mut h = folder.history("task");
    h.aggressive = true;
    let mut log = result("bash", "a".repeat(3500));
    h.record(&mut log, &Value::Null, None).await;
    assert!(
        matches!(&log.content[0],ContentBlock::Text {text} if text.contains("archived:") && text.len()<2048)
    );
    let mut failed = result("bash", "b".repeat(6500));
    h.record(&mut failed, &Value::Null, Some(json!({"exitCode": 1})))
        .await;
    let ids = vec![failed.archive.unwrap().id, log.archive.unwrap().id];
    let markers = h.markers(ids.clone()).await;
    assert!(!markers.contains_key(&ids[0]));
    assert!(markers.contains_key(&ids[1]));
}

#[tokio::test]
async fn a_full_archive_preserves_both_existing_references_and_future_output() {
    let folder = Folder::new();
    let h = folder.history("one");
    let mut first = result("bash", "kept");
    h.record(&mut first, &Value::Null, None).await;
    let id = first.archive.unwrap().id;
    let dir = folder.store().tool_history_path("one").unwrap();
    std::fs::File::create(dir.join("other"))
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let h = folder.history("one");
    let mut log = result("bash", "x".repeat(12000));
    let before = log.clone();
    h.record(&mut log, &Value::Null, None).await;
    assert_eq!(log, before);
    assert_eq!(h.files.load(&id).unwrap().text, "kept");
}

#[tokio::test]
async fn ptc_sources_are_ordered_across_restarts_and_only_label_evicted_results() {
    let folder = Folder::new();
    let mut ids = Vec::new();
    for i in 1..=2 {
        let mut h = folder.history("task");
        h.ptc = true;
        let text = format!("edition {i}\n{}", "x".repeat(9000));
        let mut r = result("js", &text);
        let details =
            json!({"archiveSources":[{"op":"read","path":"src/settings.rs","from":8,"to":9}]});
        h.record(
            &mut r,
            &json!({"code":"await read(paths[1],8,2)"}),
            Some(details),
        )
        .await;
        let id = r.archive.unwrap().id;
        let ContentBlock::Text { text: preview } = &r.content[0] else {
            panic!()
        };
        assert_eq!(
            preview, &text,
            "ordinary results keep their full first view"
        );
        assert!(!preview.contains("settings.rs"));
        let read = h.recall(json!({"action":"read","id":id})).await.unwrap();
        assert_eq!(text_of(&read), text);
        ids.push(id);
    }
    let mut h = folder.history("task");
    h.ptc = true;
    let markers = h.markers(ids.clone()).await;
    for (i, id) in ids.iter().enumerate() {
        assert!(markers[id].contains(&format!(
            "snapshot #{} inputs: read src/settings.rs:8-9",
            i + 1
        )));
        assert!(markers[id].contains(&format!("await recall.read('{id}')")));
    }
    let found = h
        .recall(json!({"action":"search", "query":"src/settings.rs"}))
        .await
        .unwrap();
    assert!(text_of(&found).contains("snapshot=#2 inputs: read src/settings.rs:8-9"));
}

#[test]
fn ptc_labels_are_bounded_and_do_not_introduce_secrets_or_unprinted_arguments() {
    let inputs = json!([
        {"op":"node","path":"check.mjs","exit":1,"target":"oak","command":"do not copy"},
        {"op":"python","path":"ci/run.py","exit":0,"target":"hidden"},
        {"op":"view","path":"src/日本語.rs","from":5,"to":7},
        {"op":"read","path":"fourth","from":1,"to":2}
    ]);
    assert_eq!(
        sources::label(&inputs, "pipeline oak\nnot_hidden").unwrap(),
        "node check.mjs oak exit=1, python ci/run.py exit=0, view src/日本語.rs:5-7, …"
    );
    for path in [
        ".env.local",
        "cfg/auth.json",
        "../x",
        "/abs",
        "C:/Users/x",
        "src\nx",
        "x]",
        "ghp_example",
        "x.key",
    ] {
        let src = json!([{"op":"read","path":path,"from":1,"to":5}]);
        assert_eq!(sources::label(&src, ""), None, "{path}");
    }
    assert_eq!(sources::label(&Value::Null, ""), None);
}
