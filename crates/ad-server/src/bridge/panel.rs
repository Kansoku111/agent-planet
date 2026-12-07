//! What the panel beside a task shows of its bridged subagents (`SubagentInfo` in
//! web/src/types.ts). Kept in memory only, as in the old app, until the task is removed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use serde_json::{Value, json};

use crate::hub::Hub;

/// Children kept per task, the oldest dropping off: a task that lives for days must not grow
/// without bound (the old app's limits, with the items of one child).
const MAX_VIEWS: usize = 30;
const MAX_ITEMS: usize = 400;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub id: String,
    /// Bridged children cannot start children, so every one is the task's own.
    pub parent_id: Option<String>,
    pub depth: u32,
    pub call_id: Option<String>,
    pub label: Option<String>,
    pub mode: &'static str,
    pub title: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub model_name: String,
    pub effort: Option<String>,
    /// `running`, `done`, `cancelled` or `error`.
    pub status: &'static str,
    pub started_at: i64,
    pub updated_at: i64,
    pub ended_at: Option<i64>,
    pub prompt: String,
    pub items: Vec<Value>,
    /// A Claude child's turn that has answered: what it waits for (`Turn.background`).
    #[serde(skip_serializing_if = "Value::is_null")]
    pub background: Value,
    pub usage: Value,
}

pub fn now_ms() -> i64 {
    ad_core::now_ms()
}

/// Usage as the panel shows it, from a turn's `usage`.
pub fn usage_of(usage: &Value) -> Value {
    let count = |name: &str| usage[name].as_u64().unwrap_or(0);
    json!({
        "requests": count("requests"), "input": count("input"), "output": count("output"),
        "cacheRead": count("cacheRead"), "cacheWrite": count("cacheWrite"),
        "cost": usage["cost"],
    })
}

/// The latest items of a turn.
pub fn items_of(turn: &Value) -> Vec<Value> {
    let items = turn["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    items[items.len().saturating_sub(MAX_ITEMS)..].to_vec()
}

pub struct Panel {
    hub: Arc<Hub>,
    /// Each task's children, oldest first. Frames are sent while it is held, so that an older
    /// state of a child never arrives after a newer one.
    views: Mutex<HashMap<String, Vec<View>>>,
}

impl Panel {
    pub fn new(hub: Arc<Hub>) -> Panel {
        Panel {
            hub,
            views: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Vec<View>>> {
        self.views.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, task: &str, view: &View) {
        self.hub
            .broadcast("subagent", json!({ "threadId": task, "subagent": view }));
    }

    pub fn open(&self, task: &str, view: View) {
        let mut views = self.lock();
        self.send(task, &view);
        let kept = views.entry(task.to_string()).or_default();
        kept.push(view);
        let over = kept.len().saturating_sub(MAX_VIEWS);
        kept.drain(..over);
    }

    /// Changes a child and shows it. Nothing happens for a removed task.
    pub fn change(&self, task: &str, id: &str, change: impl FnOnce(&mut View)) {
        let mut views = self.lock();
        let Some(view) = views
            .get_mut(task)
            .and_then(|kept| kept.iter_mut().find(|view| view.id == id))
        else {
            return;
        };
        change(view);
        view.updated_at = now_ms();
        self.send(task, view);
    }

    pub fn list(&self, task: &str) -> Vec<Value> {
        self.lock()
            .get(task)
            .into_iter()
            .flatten()
            .map(|view| json!(view))
            .collect()
    }

    /// Drops what was kept for a removed task.
    pub fn forget(&self, task: &str) {
        self.lock().remove(task);
    }
}
