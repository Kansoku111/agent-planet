//! What is kept of a task's subagents: `subagents/<threadId>.json`, one record per child with
//! what the panel shows, and each child's model history in `sessions/<id>.jsonl` as for a
//! task. A child keeps its record after its run, so that the parent can continue it later.

use std::path::PathBuf;

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tasks::model::Item;
use crate::tasks::store::{Store, write_atomic};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Done,
    Cancelled,
    Error,
    /// The app stopped while it ran.
    Stopped,
}

/// What a child's model requests used, as the panel shows it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChildUsage {
    pub requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The bill, on a per-token route only (as on a turn's usage line).
    pub cost: Option<f64>,
}

/// One subagent. `id` also names its model history.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub id: String,
    /// What the agents call it (`send_message`), unique in the task.
    pub name: String,
    /// The short description it was started with.
    pub label: String,
    /// The parent's tool item that started it.
    pub call_id: Option<String>,
    /// `["provider","id"]`: a child is always continued on this model.
    pub model_value: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The folder it works in.
    pub cwd: String,
    pub status: Status,
    pub started_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub ended_at: Option<u64>,
    /// The task it was given.
    pub prompt: String,
    #[serde(default)]
    pub items: Vec<Item>,
    #[serde(default)]
    pub usage: ChildUsage,
}

impl Record {
    /// `SubagentInfo` in web/src/types.ts.
    pub fn view(&self, items: &[Item]) -> Value {
        json!({
            "id": self.id,
            // Children cannot start children, so every one is the task's own.
            "parentId": null,
            "depth": 1,
            "callId": self.call_id,
            "label": self.label,
            "mode": "continuable",
            "title": self.name,
            "provider": self.provider,
            "model": self.model,
            "modelName": self.model_name,
            "effort": self.effort,
            "status": self.status,
            "startedAt": self.started_at,
            "updatedAt": self.updated_at,
            "endedAt": self.ended_at,
            "prompt": self.prompt,
            "items": items,
            "usage": self.usage,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(default)]
    subagents: Vec<Record>,
}

fn path(store: &Store, thread_id: &str) -> anyhow::Result<PathBuf> {
    store.subagents_path(thread_id)
}

/// The saved children, oldest first. One left running by a process that stopped is shown as
/// cut off. A damaged file is an error: it is neither moved nor overwritten.
pub fn load(store: &Store, thread_id: &str) -> anyhow::Result<Vec<Record>> {
    let path = path(store, thread_id)?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", path.display()));
        }
    };
    let file: File = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} が壊れています", path.display()))?;
    if file.version > 1 {
        bail!("このタスクのサブエージェントの記録は新しい形式です。");
    }
    let mut records = file.subagents;
    for record in &mut records {
        if record.status == Status::Running {
            record.status = Status::Stopped;
            record.ended_at = Some(record.updated_at);
        }
    }
    Ok(records)
}

pub fn save(store: &Store, thread_id: &str, subagents: Vec<Record>) -> anyhow::Result<()> {
    let file = File {
        version: 1,
        subagents,
    };
    write_atomic(&path(store, thread_id)?, &serde_json::to_vec(&file)?)
}

/// Deletes a task's children with their histories. A damaged record file is deleted too; its
/// histories then stay.
pub fn delete(store: &Store, thread_id: &str) -> anyhow::Result<()> {
    let records = load(store, thread_id).unwrap_or_else(|error| {
        tracing::warn!("cannot read the subagents to delete: {error:#}");
        Vec::new()
    });
    for record in records {
        store.delete_session(&record.id)?;
    }
    store.delete_file(&path(store, thread_id)?)
}
