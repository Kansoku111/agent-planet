//! Tasks and their conversations, as the UI reads them (web/src/types.ts) and as they are
//! saved. Field names follow the old app's files (docs/spec/data-formats.md), so that its data
//! can be imported later; fields this app does not know are kept in `extra`.

use ad_core::{PermissionMode, TurnTiming};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use super::goal::Goal;

pub const NEW_TITLE: &str = "新しいタスク";

/// The built-in tools (`toolMode`).
pub const NATIVE: &str = "native";
/// The `js` tool instead (crates/ad-ptc, docs/ptc.md).
pub const PTC: &str = "ptc";
/// The `toolMode` of tasks the app makes itself (side chats, takeovers; a team's follow the team):
/// native until PTC has been compared on real models (docs/ptc.md).
pub const TOOL_MODE: &str = NATIVE;

/// The mode a task runs in. Tasks saved before PTC existed here have `native` or nothing.
pub fn tool_mode_of(thread: &Thread) -> &'static str {
    if thread.tool_mode == PTC { PTC } else { NATIVE }
}

/// A mode this app does not have (the old `chat-web`) becomes read-only, never wider.
fn saved_mode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PermissionMode, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    Ok(match text.as_deref() {
        Some("workspace-write") => PermissionMode::WorkspaceWrite,
        Some("danger-full-access") => PermissionMode::FullAccess,
        _ => PermissionMode::ReadOnly,
    })
}

fn read_only() -> PermissionMode {
    PermissionMode::ReadOnly
}

/// The UI's name of a mode.
pub fn mode_name(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::FullAccess => "danger-full-access",
    }
}

pub fn parse_mode(name: &str) -> Option<PermissionMode> {
    Some(match name {
        "read-only" => PermissionMode::ReadOnly,
        "workspace-write" => PermissionMode::WorkspaceWrite,
        "danger-full-access" => PermissionMode::FullAccess,
        _ => return None,
    })
}

/// The context the last request used, against the model's window.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct ContextUsage {
    pub used: u64,
    pub size: u64,
}

/// One task as `threads.json` keeps it. `status` and `pendingApproval` are not saved: they
/// come from the running turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub workspace: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: String,
    #[serde(default = "read_only", deserialize_with = "saved_mode")]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub tool_mode: String,
    /// Names the saved model history (`sessions/<id>.jsonl`).
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub usage: Option<ContextUsage>,
    /// The goal started with `/goal`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "saved_goal"
    )]
    pub goal: Option<Goal>,
    /// The last turn ended with an error (the task shows it until the next turn). Not saved:
    /// like the old app, a restarted server shows every task as idle.
    #[serde(skip)]
    pub failed: bool,
    /// The task this hidden one is the side chat of. Such a task is not in the task list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_chat_of: Option<SideChatOf>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A task or team a side chat stands beside: `kind` is `thread`, `codex`, `terminal`, `agy` or
/// `team`. A team's hidden side chat also uses this record, with the team's ID.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SideChatOf {
    pub kind: String,
    pub id: String,
}

/// A goal this version cannot read is dropped rather than losing the whole task list.
fn saved_goal<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Goal>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// A follow-up the server keeps while a turn runs: it starts as the next turn when that one
/// ends, whether or not a window is open. Saved in the task's `queued` list (`threads.json`)
/// and sent to the UI in `ThreadSummary`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedMessage {
    pub id: String,
    #[serde(flatten)]
    pub payload: Payload,
    /// Why the turn could not be started; it stays until the user drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub at: u64,
}

impl Thread {
    /// Follow-ups waiting for the running turn to end, in order (the `queued` field the UI reads).
    pub fn queued(&self) -> Vec<QueuedMessage> {
        self.extra
            .get("queued")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default()
    }

    pub fn set_queued(&mut self, queued: &[QueuedMessage]) {
        if queued.is_empty() {
            self.extra.remove("queued");
        } else if let Ok(value) = serde_json::to_value(queued) {
            self.extra.insert("queued".into(), value);
        }
    }
}

impl Thread {
    /// `ThreadSummary` in web/src/types.ts.
    pub fn summary(&self, running: bool, pending_approval: bool) -> Value {
        let mut summary = serde_json::to_value(self).unwrap_or_default();
        ad_core::handoff::Handoff::summarize(&mut summary);
        let status = if running {
            "running"
        } else if self.failed {
            "error"
        } else {
            "idle"
        };
        summary["status"] = status.into();
        summary["pendingApproval"] = pending_approval.into();
        summary["toolMode"] = tool_mode_of(self).into();
        summary
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreateReceipt {
    pub create_id: String,
    pub payload_hash: String,
    pub thread_id: String,
    #[serde(default)]
    pub deleted: bool,
}

/// `threads.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Index {
    pub version: u32,
    #[serde(default)]
    pub threads: Vec<Thread>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub create_receipts: Vec<CreateReceipt>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Index {
    fn default() -> Self {
        Index {
            version: 1,
            threads: Vec::new(),
            create_receipts: Vec::new(),
            extra: Map::new(),
        }
    }
}

/// An attached file as the UI names it (`ImageRef`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileRef {
    pub file: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub name: String,
}

/// What one message holds. Two sends of the same message ID must match in this.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Payload {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub images: Vec<FileRef>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SendKind {
    Send,
    Steer,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptStatus {
    Accepted,
    /// Saved before it was handed to the agent: whether it arrived is not known.
    Pending,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub message_id: String,
    pub payload: Payload,
    pub status: ReceiptStatus,
    pub kind: SendKind,
    pub turn_id: String,
}

impl Receipt {
    /// The reply to `thread.send`, `thread.steer` and `thread.messageStatus`.
    pub fn reply(&self) -> Value {
        match self.status {
            ReceiptStatus::Accepted => {
                json!({ "status": "accepted", "turnId": self.turn_id, "kind": self.kind })
            }
            ReceiptStatus::Pending => json!({ "status": "uncertain" }),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TurnStatus {
    Running,
    Done,
    Cancelled,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TurnError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInput {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub images: Vec<FileRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub id: String,
    pub started_at: u64,
    #[serde(default)]
    pub ended_at: Option<u64>,
    pub status: TurnStatus,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub error: Option<TurnError>,
    pub user: UserInput,
    #[serde(default)]
    pub items: Vec<Item>,
    /// `TurnUsage` in web/src/types.ts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// `OutputSpeed` in web/src/types.ts: kept with the turn once settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_speed: Option<Value>,
    /// Time breakdown (Rpi). Absent on turns no engine measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TurnTiming>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Turn {
    /// A live rate is not kept once the turn is over.
    pub fn drop_unsettled_speed(&mut self) {
        let settled = self
            .output_speed
            .as_ref()
            .is_some_and(|speed| speed["state"] == "done");
        if !settled {
            self.output_speed = None;
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TextItem {
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Permission {
    pub request_id: String,
    pub options: Vec<PermissionOption>,
}

/// What a choice on the approval card does (`PermissionOption.kind` in web/src/types.ts).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

/// `PermissionOption` in web/src/types.ts: one choice on the approval card.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    /// What `permission.respond` names.
    pub option_id: String,
    /// The card's own button labels come from `kind`; this is for other readers.
    pub name: String,
    pub kind: PermissionKind,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Allowed,
    Rejected,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolItem {
    /// The model's call ID (made unique within the turn).
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: String,
    pub status: ToolStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<Permission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteerItem {
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub images: Vec<FileRef>,
    #[serde(default)]
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// `uncertain`: handed to the agent, but the record of that could not be saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoticeItem {
    pub id: String,
    pub level: String,
    pub text: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Item {
    Agent(TextItem),
    Thought(TextItem),
    Tool(Box<ToolItem>),
    Steer(SteerItem),
    Notice(NoticeItem),
    /// Item types only the old app wrote, kept as they are.
    #[serde(untagged)]
    Other(Value),
}

impl Item {
    pub fn notice(level: &str, text: impl Into<String>) -> Self {
        Item::Notice(NoticeItem {
            id: format!("notice-{}", uuid::Uuid::new_v4()),
            level: level.into(),
            text: text.into(),
            extra: Map::new(),
        })
    }
}

/// `threads/<id>.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Transcript {
    pub version: u32,
    #[serde(default)]
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub receipts: Vec<Receipt>,
    /// Bumped by every full write; a live file counts only for the revision it extends.
    #[serde(default)]
    pub revision: u64,
}

impl Transcript {
    pub fn new() -> Self {
        Transcript {
            version: 1,
            ..Transcript::default()
        }
    }

    pub fn receipt(&self, message_id: &str) -> Option<&Receipt> {
        self.receipts
            .iter()
            .find(|receipt| receipt.message_id == message_id)
    }
}

/// `threads/<id>.live.json`: the running turn alone, so that a long conversation is not
/// rewritten on every change.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveTurn {
    pub version: u32,
    pub revision: u64,
    pub turn: Turn,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_round_trips_and_old_turns_load_without_it() {
        let old: Turn = serde_json::from_value(json!({
            "id": "t", "startedAt": 1, "status": "done", "user": { "text": "hi" },
        }))
        .unwrap();
        assert!(old.timing.is_none());
        assert!(serde_json::to_value(&old).unwrap().get("timing").is_none());

        let timed: Turn = serde_json::from_value(json!({
            "id": "t", "startedAt": 1, "status": "done", "user": { "text": "hi" },
            "timing": {
                "ttftMs": 120, "generationMs": 340, "toolsMs": 560,
                "retryMs": 78, "requests": 3, "retries": 1,
            },
        }))
        .unwrap();
        let value = serde_json::to_value(&timed).unwrap();
        assert_eq!(value["timing"]["ttftMs"], 120);
        assert_eq!(value["timing"]["toolsMs"], 560);
        assert_eq!(
            timed.timing.unwrap(),
            ad_core::TurnTiming {
                ttft_ms: 120,
                generation_ms: 340,
                tools_ms: 560,
                retry_ms: 78,
                requests: 3,
                retries: 1,
            }
        );
    }

    #[test]
    fn old_data_loads_and_keeps_unknown_fields() {
        let thread: Thread = serde_json::from_value(json!({
            "id": "t1", "title": "旧", "workspace": "C:\\w", "model": null,
            "permissionMode": "chat-web", "toolMode": "ptc", "score": { "points": 1 },
            "sessionId": "s", "createdAt": 1, "updatedAt": 2, "usage": null,
        }))
        .unwrap();
        assert_eq!(thread.permission_mode, PermissionMode::ReadOnly);
        let summary = thread.summary(false, false);
        assert_eq!(summary["score"], json!({ "points": 1 }));
        // The saved mode is reported as it is (the importer saves old tasks as native).
        assert_eq!(summary["toolMode"], "ptc");
        assert_eq!(summary["status"], "idle");
        let unmarked: Thread =
            serde_json::from_value(json!({ "id": "t2", "title": "", "workspace": "w" })).unwrap();
        assert_eq!(unmarked.summary(false, false)["toolMode"], "native");

        let items = json!([
            { "type": "agent", "id": "a", "text": "hi", "claudeLoginRequired": true },
            { "type": "plan", "id": "plan", "entries": [] },
            { "type": "tool", "id": "c", "name": "read", "kind": "read", "status": "in_progress",
              "parentCallId": "p" },
        ]);
        let parsed: Vec<Item> = serde_json::from_value(items.clone()).unwrap();
        assert!(matches!(parsed[1], Item::Other(_)));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), items);
    }
}
