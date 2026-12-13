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
    assert_ne!(all.content[0], r.content[0], "only the model saw a preview");
}

#[tokio::test]
async fn previews_only_replace_stored_text_and_keep_diagnostics_and_instructions() {
    let folder = Folder::new();
    let h = folder.history("task");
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
