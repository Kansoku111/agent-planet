//! GP tasks in the data folder, in the old app's format so that its tasks can be brought over:
//! `codex-tasks.json` (the IDs in the order of creation) and `codex-tasks/<id>.json`.
//!
//! The turns of an idle task are not kept in memory: long conversations made the old app run
//! out of memory.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::home::write_atomic;
use crate::usage::Score;

/// The permission modes of a GP task.
pub const MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

/// One GP task, without its turns. Fields this app does not know are kept in `extra`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub workspace: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The custom model (`custom:<id>`) the task runs as; `model` is its orchestrator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    /// Names the account the conversation belongs to. Derived from personal data: never
    /// logged or sent to the windows.
    #[serde(default)]
    pub account_key: Option<String>,
    pub permission_mode: String,
    #[serde(default)]
    pub instructions: String,
    /// The `mcp_servers` of the task's Codex config. Request headers are not saved: they carry
    /// the token of a server the app grants anew each time it runs.
    #[serde(default, serialize_with = "without_headers")]
    pub mcp_servers: Map<String, Value>,
    /// `ask`, or `deny` for a task nobody watches.
    #[serde(default = "ask")]
    pub permission_policy: String,
    /// Codex's thread ID.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<Score>,
    /// The thread's token total, the next turn's baseline.
    #[serde(default)]
    pub token_total: Value,
    /// The context the last response used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// Set on the old app's team, subagent, side chat and two-model tasks, which this app
    /// does not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_chat: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ab: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn ask() -> String {
    "ask".into()
}

fn without_headers<S: serde::Serializer>(
    servers: &Map<String, Value>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut saved = servers.clone();
    for server in saved.values_mut().filter_map(Value::as_object_mut) {
        server.remove("http_headers");
    }
    saved.serialize(serializer)
}

/// A truthy JavaScript value, as the old app tested these markers.
fn set(value: &Option<Value>) -> bool {
    value
        .as_ref()
        .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
}

impl Meta {
    pub fn is_team(&self) -> bool {
        set(&self.team)
    }

    pub fn is_team_child(&self) -> bool {
        self.team
            .as_ref()
            .is_some_and(|team| team["childId"].as_str().is_some_and(|id| !id.is_empty()))
    }

    pub fn team_role(&self) -> Option<&str> {
        self.team.as_ref().and_then(|team| team["role"].as_str())
    }

    pub fn is_subagent(&self) -> bool {
        set(&self.subagent)
    }

    pub fn is_side_chat(&self) -> bool {
        set(&self.side_chat)
    }

    pub fn is_ab(&self) -> bool {
        set(&self.ab)
    }

    /// `CodexTaskSummary` in web/src/types.ts: without the conversation and what only the
    /// server needs.
    pub fn summary(&self, running: bool, pending_approval: bool) -> Value {
        let mut summary = serde_json::to_value(self).unwrap_or_default();
        ad_core::handoff::Handoff::summarize(&mut summary);
        if let Some(object) = summary.as_object_mut() {
            for private in [
                "turns",
                "instructions",
                "mcpServers",
                "tokenTotal",
                "permissionPolicy",
                "accountKey",
            ] {
                object.remove(private);
            }
        }
        summary["state"] = if running { "running" } else { "idle" }.into();
        summary["pendingApproval"] = pending_approval.into();
        summary
    }
}

/// A record as saved: the task and its turns.
#[derive(Serialize)]
struct Saved<'a> {
    #[serde(flatten)]
    meta: &'a Meta,
    turns: &'a [Value],
}

pub fn encode(meta: &Meta, turns: &[Value]) -> anyhow::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Saved { meta, turns })?)
}

/// An ID as part of a file name: only what this app or the old one made.
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Clone, Debug)]
pub struct Files {
    home: PathBuf,
    /// What to tell the user about files that were set aside.
    damaged: Arc<Mutex<Vec<String>>>,
}

impl Files {
    pub fn new(home: &Path) -> Self {
        Files {
            home: home.to_path_buf(),
            damaged: Arc::default(),
        }
    }

    /// Damaged files set aside so far, for the app's notices.
    pub fn damaged(&self) -> Vec<String> {
        self.damaged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn index(&self) -> PathBuf {
        self.home.join("codex-tasks.json")
    }

    pub fn record(&self, id: &str) -> anyhow::Result<PathBuf> {
        if !is_safe_id(id) {
            bail!("Codex タスクIDが不正です");
        }
        Ok(self.home.join("codex-tasks").join(format!("{id}.json")))
    }

    /// `None` when the file does not exist. A damaged file is set aside (like the old app) and
    /// counts as missing; if it cannot be, the load fails, so that it is never overwritten.
    fn read(&self, file: &Path) -> anyhow::Result<Option<Value>> {
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", file.display()));
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                self.set_aside(file, &error.to_string())?;
                Ok(None)
            }
        }
    }

    /// Renames a file that cannot be used to `<name>.corrupt-<time>` and tells the user. A
    /// file of the wrong shape (one an older or newer app, or a hand edit, left) goes the same
    /// way as broken JSON: one record must not keep the whole app from starting.
    fn set_aside(&self, file: &Path, why: &str) -> anyhow::Result<()> {
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file");
        let time = chrono::Utc::now().timestamp_millis();
        // Never onto one set aside before (renaming replaces it on Windows).
        let aside = (0..)
            .map(|n| match n {
                0 => file.with_file_name(format!("{name}.corrupt-{time}")),
                n => file.with_file_name(format!("{name}.corrupt-{time}-{n}")),
            })
            .find(|aside| !aside.exists())
            .expect("an unused name");
        std::fs::rename(file, &aside)
            .with_context(|| format!("{} is damaged and cannot be set aside", file.display()))?;
        tracing::warn!(
            "{} is damaged ({why}); kept as {}",
            file.display(),
            aside.display()
        );
        self.damaged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!(
                "GP の記録 {name} が壊れていたため、{} に退避しました。",
                aside.display()
            ));
        Ok(())
    }

    pub fn load_index(&self) -> anyhow::Result<Vec<String>> {
        let index = self.index();
        let ids = match self.read(&index)? {
            None => return Ok(Vec::new()),
            Some(Value::Array(ids)) => ids,
            Some(_) => {
                self.set_aside(&index, "not a list")?;
                return Ok(Vec::new());
            }
        };
        let safe: Vec<String> = ids
            .iter()
            .filter_map(|id| id.as_str().filter(|id| is_safe_id(id)))
            .map(str::to_string)
            .collect();
        if safe.len() < ids.len() {
            // The rest of the list is kept: the original goes aside, the usable ids stay.
            self.set_aside(&index, "an id that is not one")?;
            self.save_index(&safe)?;
        }
        Ok(safe)
    }

    pub fn save_index(&self, ids: &[String]) -> anyhow::Result<()> {
        write_atomic(&self.index(), &serde_json::to_vec(ids)?)
    }

    pub fn load_record(&self, id: &str) -> anyhow::Result<Option<(Meta, Vec<Value>)>> {
        let file = self.record(id)?;
        let Some(mut value) = self.read(&file)? else {
            return Ok(None);
        };
        let turns = match value
            .as_object_mut()
            .and_then(|object| object.remove("turns"))
        {
            Some(Value::Array(turns)) => turns,
            _ => {
                self.set_aside(&file, "no list of turns")?;
                return Ok(None);
            }
        };
        let meta = match serde_json::from_value::<Meta>(value) {
            Ok(meta) if meta.id == id && MODES.contains(&meta.permission_mode.as_str()) => meta,
            Ok(_) => {
                self.set_aside(&file, "another id or an unknown permission mode")?;
                return Ok(None);
            }
            Err(error) => {
                self.set_aside(&file, &error.to_string())?;
                return Ok(None);
            }
        };
        Ok(Some((meta, turns)))
    }

    /// The turns on disk; empty when the record is gone.
    pub fn load_turns(&self, id: &str) -> anyhow::Result<Vec<Value>> {
        Ok(self
            .load_record(id)?
            .map(|(_, turns)| turns)
            .unwrap_or_default())
    }

    pub fn save_record(&self, id: &str, bytes: &[u8]) -> anyhow::Result<()> {
        write_atomic(&self.record(id)?, bytes)
    }

    pub fn delete_record(&self, id: &str) -> anyhow::Result<()> {
        match std::fs::remove_file(self.record(id)?) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn folder() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ad-codex-store-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn old_records_keep_their_unknown_fields_and_hide_private_ones() {
        let dir = folder();
        let files = Files::new(&dir);
        let old = json!({
            "id": "t1", "title": "x", "workspace": "C:\\w", "model": "gpt-6-luna", "effort": "low",
            "accountKey": "secret", "permissionMode": "workspace-write", "instructions": "i",
            "mcpServers": {}, "permissionPolicy": "ask", "sessionId": "th", "status": "done",
            "createdAt": 1, "updatedAt": 2, "archived": false, "pinned": true,
            "score": { "points": 1.5, "priced": 1, "unpriced": 0 }, "tokenTotal": null,
            "fast": true, "turns": [{ "id": "u" }],
        });
        std::fs::create_dir_all(dir.join("codex-tasks")).unwrap();
        std::fs::write(dir.join("codex-tasks/t1.json"), old.to_string()).unwrap();
        std::fs::write(dir.join("codex-tasks.json"), r#"["t1","gone"]"#).unwrap();
        assert_eq!(files.load_index().unwrap(), ["t1", "gone"]);
        assert!(files.load_record("gone").unwrap().is_none());
        let (meta, turns) = files.load_record("t1").unwrap().unwrap();
        let saved: Value = serde_json::from_slice(&encode(&meta, &turns).unwrap()).unwrap();
        assert_eq!(saved["fast"], true);
        assert_eq!(saved["turns"], old["turns"]);
        assert_eq!(saved["accountKey"], "secret");
        let summary = meta.summary(false, true);
        assert!(summary.get("accountKey").is_none() && summary.get("instructions").is_none());
        assert_eq!(summary["state"], "idle");
        assert_eq!(summary["pendingApproval"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_headers_of_mcp_servers_are_not_saved() {
        let meta: Meta = serde_json::from_value(json!({
            "id": "t1", "workspace": "w", "permissionMode": "read-only",
            "mcpServers": {
                "app": { "url": "http://127.0.0.1:1/mcp/x",
                         "http_headers": { "authorization": "Bearer secret" } },
                "local": { "command": "c", "args": [] },
            },
        }))
        .unwrap();
        let saved: Value = serde_json::from_slice(&encode(&meta, &[]).unwrap()).unwrap();
        assert_eq!(
            saved["mcpServers"],
            json!({ "app": { "url": "http://127.0.0.1:1/mcp/x" },
                    "local": { "command": "c", "args": [] } })
        );
        // The task in memory keeps them for its Codex config.
        assert_eq!(
            meta.mcp_servers["app"]["http_headers"]["authorization"],
            "Bearer secret"
        );
    }

    #[test]
    fn damaged_files_and_bad_shapes_are_set_aside() {
        let dir = folder();
        let files = Files::new(&dir);
        let aside = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".corrupt-")
                })
                .count()
        };
        std::fs::write(dir.join("codex-tasks.json"), "{oops").unwrap();
        assert!(files.load_index().unwrap().is_empty());
        assert_eq!(aside(&dir), 1);
        assert!(
            files.damaged()[0].contains("退避しました"),
            "{:?}",
            files.damaged()
        );
        std::fs::write(dir.join("codex-tasks.json"), r#"{"t1":1}"#).unwrap();
        assert!(files.load_index().unwrap().is_empty());
        assert!(!dir.join("codex-tasks.json").exists());
        // The usable ids of a list stay listed.
        std::fs::write(dir.join("codex-tasks.json"), r#"["t1","../x",2]"#).unwrap();
        assert_eq!(files.load_index().unwrap(), ["t1"]);
        assert_eq!(files.load_index().unwrap(), ["t1"]);
        assert_eq!(aside(&dir), 3);

        let records = dir.join("codex-tasks");
        files
            .save_record(
                "t2",
                br#"{"id":"other","workspace":"w","permissionMode":"read-only","turns":[]}"#,
            )
            .unwrap();
        assert!(files.load_record("t2").unwrap().is_none());
        files
            .save_record(
                "t2",
                br#"{"id":"t2","workspace":"w","permissionMode":"anything","turns":[]}"#,
            )
            .unwrap();
        assert!(files.load_record("t2").unwrap().is_none());
        files
            .save_record("t2", br#"{"id":"t2","workspace":1,"turns":[]}"#)
            .unwrap();
        assert!(files.load_record("t2").unwrap().is_none());
        files
            .save_record(
                "t2",
                br#"{"id":"t2","workspace":"w","permissionMode":"read-only","turns":{}}"#,
            )
            .unwrap();
        assert!(files.load_record("t2").unwrap().is_none());
        assert_eq!(aside(&records), 4);
        assert_eq!(files.damaged().len(), 7);
        assert!(files.record("a/b").is_err());
        files.delete_record("t2").unwrap();
        files.delete_record("t2").unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
