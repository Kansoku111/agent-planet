//! AGY tasks in the data folder: `agy-tasks/<id>.json`, the task and its turns.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::store::write_atomic;

/// The app's own mode: nothing asks. agy has no session mode for it, so its agy is started with
/// `--dangerously-skip-permissions`.
pub const FULL_ACCESS: &str = "full-access";

/// AGY's own modes (`session/set_mode`) and [`FULL_ACCESS`]. `default` asks as the user's AGY
/// permissions say.
pub const MODES: [&str; 5] = ["default", "accept-edits", "auto", "plan", FULL_ACCESS];

/// One AGY task, without its turns. Fields this app does not know are kept in `extra`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub workspace: String,
    /// A model of the user's plan (`agy models`); None leaves AGY's own choice.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Added to AGY's system prompt: a team's word to its leader.
    #[serde(default)]
    pub instructions: String,
    /// ACP's `mcpServers`. Request headers are not saved: they carry the token of a server the
    /// app grants anew each time it runs.
    #[serde(default, serialize_with = "without_headers")]
    pub mcp_servers: Vec<Value>,
    /// The custom model (`custom:<id>`) the task runs as; `model` is its orchestrator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    /// AGY's session (conversation) ID.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub pinned: bool,
    /// The context the last response used: `{used, size}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// `{id, role: "leader"}` of a task a team leads with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_mode() -> String {
    "default".into()
}

fn without_headers<S: serde::Serializer>(
    servers: &[Value],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut saved = servers.to_vec();
    for server in saved.iter_mut().filter_map(Value::as_object_mut) {
        // An HTTP server's headers and a stdio server's environment both carry secrets.
        for secret in ["headers", "env"] {
            if server.contains_key(secret) {
                server.insert(secret.into(), Value::Array(Vec::new()));
            }
        }
    }
    saved.serialize(serializer)
}

impl Meta {
    /// `AgyTaskSummary` in web/src/types.ts: without the conversation and what only the server
    /// needs.
    pub fn summary(&self, running: bool, pending_approval: bool) -> Value {
        let mut summary = serde_json::to_value(self).unwrap_or_default();
        ad_core::handoff::Handoff::summarize(&mut summary);
        if let Some(object) = summary.as_object_mut() {
            for private in ["instructions", "mcpServers"] {
                object.remove(private);
            }
        }
        summary["state"] = if running { "running" } else { "idle" }.into();
        summary["pendingApproval"] = pending_approval.into();
        summary
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    #[serde(flatten)]
    meta: Meta,
    #[serde(default)]
    turns: Vec<Value>,
}

/// An ID as part of a file name: only what this app made.
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Clone, Debug)]
pub struct Files {
    dir: PathBuf,
}

impl Files {
    pub fn new(home: &Path) -> Self {
        Files {
            dir: home.join("agy-tasks"),
        }
    }

    fn record(&self, id: &str) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(is_safe_id(id), "AGY タスクの ID が不正です");
        Ok(self.dir.join(format!("{id}.json")))
    }

    /// Every saved task, oldest first. A file that cannot be read is left where it is.
    pub fn load_all(&self) -> Vec<(Meta, Vec<Value>)> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut found: Vec<(Meta, Vec<Value>)> = entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|entry| {
                let bytes = std::fs::read(entry.path()).ok()?;
                match serde_json::from_slice::<Saved>(&bytes) {
                    Ok(saved) if is_safe_id(&saved.meta.id) => Some((saved.meta, saved.turns)),
                    Ok(_) => None,
                    Err(error) => {
                        tracing::warn!("cannot read an AGY task: {error}");
                        None
                    }
                }
            })
            .collect();
        found.sort_by_key(|(meta, _)| meta.created_at);
        found
    }

    pub fn save(&self, meta: &Meta, turns: &[Value]) -> anyhow::Result<()> {
        #[derive(Serialize)]
        struct Saving<'a> {
            #[serde(flatten)]
            meta: &'a Meta,
            turns: &'a [Value],
        }
        let bytes = serde_json::to_vec(&Saving { meta, turns })?;
        write_atomic(&self.record(&meta.id)?, &bytes).context("AGY タスクを保存できませんでした")
    }

    pub fn delete(&self, id: &str) -> anyhow::Result<()> {
        match std::fs::remove_file(self.record(id)?) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).context("AGY タスクを削除できませんでした")
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_task_comes_back_without_its_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path());
        let meta: Meta = serde_json::from_value(json!({
            "id": "a", "workspace": "w", "createdAt": 2, "future": 1,
            "mcpServers": [{ "type": "http", "name": "agent-team", "url": "http://127.0.0.1:1/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer secret" }] },
                { "name": "local", "command": "x", "args": [],
                  "env": [{ "name": "TOKEN", "value": "env-secret" }] }],
        }))
        .unwrap();
        assert_eq!(meta.mode, "default");
        files.save(&meta, &[json!({ "id": "t" })]).unwrap();
        let older: Meta =
            serde_json::from_value(json!({ "id": "b", "workspace": "w", "createdAt": 1 })).unwrap();
        files.save(&older, &[]).unwrap();
        let text = std::fs::read_to_string(dir.path().join("agy-tasks").join("a.json")).unwrap();
        assert!(!text.contains("secret"));
        let saved: Value = serde_json::from_str(&text).unwrap();
        // Only what a server has is blanked: a stdio server gets no headers.
        assert!(saved["mcpServers"][1].get("headers").is_none());
        assert_eq!(saved["mcpServers"][1]["env"], json!([]));
        let loaded = files.load_all();
        assert_eq!(loaded[0].0.id, "b");
        assert_eq!(loaded[1].0.extra["future"], 1);
        assert_eq!(loaded[1].1.len(), 1);
        assert!(files.record("../x").is_err());
        files.delete("a").unwrap();
        files.delete("a").unwrap();
        assert_eq!(files.load_all().len(), 1);
    }
}
