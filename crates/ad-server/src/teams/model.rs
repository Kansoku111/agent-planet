//! `teams.json` (data-formats.md §3.8), with the old app's field names so that imported
//! teams keep their records. Fields this app does not know stay in `extra`: eco's
//! `execution` and the observer of old teams are kept as they are.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use ad_config::settings::TeamSettings;

/// Who leads: an ordinary task (`thread`), a Codex task, a Claude Code terminal or an AGY
/// task (Antigravity over ACP).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaderKind {
    Terminal,
    Thread,
    Codex,
    Agy,
}

/// What runs a child: an ordinary task, Claude Code without a terminal, or Codex.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildKind {
    Thread,
    Agent,
    Codex,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Followup {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub at: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A child's report as kept for `read_report`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub at: u64,
    pub kind: String,
    pub text: String,
    /// Cut at the storage limit; unknown (None) in older saves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Child {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub title: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    /// The role (`TeamModel::tag`) the leader started the child as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub kind: ChildKind,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub closed: bool,
    /// Working on something the leader sent; its report goes to the leader.
    #[serde(default)]
    pub awaiting: bool,
    /// The leader's messages waiting for the child to be free.
    #[serde(default)]
    pub pending: Vec<String>,
    /// What the user wrote to a Claude child while it worked.
    #[serde(default)]
    pub followups: Vec<Followup>,
    #[serde(default)]
    pub reports: Vec<Report>,
    /// The working folder (cwd) of the child, when the leader named one instead of the
    /// team's. It isolates nothing: a child keeps the full access of its kind. Older saves
    /// have none, and their children work in the team's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Asked for the browser, desktop and image tools in a lean team.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tools: bool,
    /// Went on once by itself after a passing failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Child {
    /// The folder the child works in: its own when the leader gave it one, and the team's
    /// when it did not.
    pub fn work_folder<'a>(&'a self, team: &'a Team) -> &'a str {
        self.folder.as_deref().unwrap_or(&team.workspace)
    }
}

/// What waits for the leader.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    pub id: String,
    /// None: word from Agent Planet itself.
    #[serde(default)]
    pub child_id: Option<String>,
    /// `report`, `error`, `cancelled`, `approval` or `notice`.
    pub kind: String,
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// Only the head of the report is here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<bool>,
    /// A turn the leader did not ask for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unasked: bool,
    /// Stopped by the user's "stop all".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_user: bool,
    /// The child had no task yet when the app stopped.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_task: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    /// Was being handed over when the app stopped.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resent: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl QueueItem {
    pub fn new(child_id: Option<&str>, kind: &str, at: u64, text: String) -> Self {
        QueueItem {
            id: uuid::Uuid::new_v4().to_string(),
            child_id: child_id.map(str::to_string),
            kind: kind.to_string(),
            at,
            text,
            truncated: None,
            preview: None,
            unasked: false,
            by_user: false,
            no_task: false,
            approval_id: None,
            resent: false,
            extra: Map::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ask {
    pub id: String,
    #[serde(default)]
    pub at: u64,
    pub text: String,
    #[serde(default)]
    pub child_id: Option<String>,
    #[serde(default)]
    pub done: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Route {
    pub model: String,
    #[serde(default)]
    pub effort: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetiredLeader {
    pub id: String,
    pub kind: LeaderKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Team {
    pub id: String,
    /// The old stdio server's key. Kept so that an older app can still read the team.
    pub secret: String,
    pub workspace: String,
    pub leader_id: String,
    /// Older saves have none: their leader was a terminal.
    #[serde(default = "terminal")]
    pub leader_kind: LeaderKind,
    /// The team's own settings (`TeamSettings`), chosen when it started.
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    /// The number of the last child named by default.
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub children: Vec<Child>,
    #[serde(default)]
    pub queue: Vec<QueueItem>,
    #[serde(default)]
    pub asks: Vec<Ask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_fallback_routes: Option<Vec<Route>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_fallback_policy: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub leader_fallback_used: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub leader_fallback_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader_fallback_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_leaders: Vec<RetiredLeader>,
    /// What each member's task has cost, kept when the task is removed.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub score_members: Map<String, Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// Counts the user's stops: work started before one is not finished after it.
    #[serde(default)]
    pub stop_version: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    /// A report did not reach the leader (never saved).
    #[serde(skip)]
    pub delivery_failed: bool,
}

fn terminal() -> LeaderKind {
    LeaderKind::Terminal
}

impl Team {
    /// A team of eco (removed 2026-11-28): shown and deleted only.
    pub fn is_retired_eco(&self) -> bool {
        self.extra
            .get("execution")
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
    }

    /// The team's settings with every field filled in.
    pub fn settings(&self) -> TeamSettings {
        TeamSettings::from_saved(&self.config)
    }

    /// The `toolMode` of the team's own tasks.
    pub fn tool_mode(&self) -> &'static str {
        tool_mode(&self.settings())
    }

    pub fn child(&self, child_id: &str) -> Option<&Child> {
        self.children.iter().find(|child| child.id == child_id)
    }

    pub fn child_mut(&mut self, child_id: &str) -> Option<&mut Child> {
        self.children.iter_mut().find(|child| child.id == child_id)
    }
}

/// The teams a saved file holds. A team this version cannot read is left out of memory but
/// kept in `unread`, so that saving does not lose it.
/// The `toolMode` of a team's own tasks under these settings.
pub fn tool_mode(settings: &TeamSettings) -> &'static str {
    use crate::tasks::model::{NATIVE, PTC};
    if settings.tool_mode == PTC {
        PTC
    } else {
        NATIVE
    }
}

pub fn restore(saved: &Value) -> (Vec<Team>, Vec<Value>) {
    let mut teams = Vec::new();
    let mut unread = Vec::new();
    for original in saved["teams"].as_array().into_iter().flatten() {
        let mut entry = original.clone();
        if let Some(fields) = entry.as_object_mut() {
            // A save cut short, or one brought over from the old app, may lack a list or
            // have null for it: none of it is then read as empty.
            for list in ["children", "queue", "asks"] {
                if fields.get(list).is_some_and(Value::is_null) {
                    fields.remove(list);
                }
            }
        }
        // Claude children used to be terminal tasks; those are plain Claude Code tasks now.
        // (`get_mut`: indexing for writing would add a missing key as null.)
        if let Some(children) = entry.get_mut("children").and_then(Value::as_array_mut) {
            children.retain(|child| {
                matches!(child["kind"].as_str(), Some("thread" | "agent" | "codex"))
            });
        }
        // An approval waits on a running turn, which a restart ended.
        if let Some(queue) = entry.get_mut("queue").and_then(Value::as_array_mut) {
            queue.retain(|item| item["kind"] != json!("approval"));
        }
        match serde_json::from_value::<Team>(entry) {
            Ok(team) if !team.leader_id.is_empty() => teams.push(team),
            // As it was saved.
            _ => unread.push(original.clone()),
        }
    }
    (teams, unread)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_teams_are_read_without_their_pending_approvals_and_keep_what_is_unknown() {
        let saved = json!({ "version": 1, "teams": [
            {
                "id": "t1", "secret": "s", "workspace": "C:/w", "leaderId": "lead",
                "config": { "leaderProvider": "gpt" }, "createdAt": 5, "seq": 2,
                "children": [
                    { "id": "c1", "name": "子1", "provider": "gpt", "model": "gpt-6-luna", "kind": "thread",
                      "taskId": "x", "pending": ["a"], "reports": [{ "at": 1, "kind": "report", "text": "ok" }] },
                    { "id": "c2", "name": "子2", "provider": "claude", "model": "haiku", "kind": "terminal" },
                ],
                "queue": [
                    { "id": "q1", "childId": "c1", "kind": "approval", "text": "shell" },
                    { "id": "q2", "childId": null, "kind": "notice", "text": "hi" },
                ],
                "observer": { "id": "o" }, "execution": { "mode": "eco" },
            },
            { "id": "bad", "leaderId": "" },
        ] });
        let (teams, unread) = restore(&saved);
        assert_eq!((teams.len(), unread.len()), (1, 1));
        let team = &teams[0];
        assert_eq!(team.leader_kind, LeaderKind::Terminal);
        assert!(team.is_retired_eco());
        assert_eq!(team.children.len(), 1);
        assert_eq!(team.children[0].reports[0].truncated, None);
        assert_eq!(team.queue.len(), 1);
        let again = serde_json::to_value(team).unwrap();
        assert_eq!(again["observer"]["id"], "o");
        assert_eq!(again["children"][0]["pending"], json!(["a"]));
        assert_eq!(again["leaderKind"], "terminal");
        assert!(again.get("deliveryFailed").is_none());
    }

    #[test]
    fn a_team_without_its_lists_is_read_with_empty_ones() {
        let bare = json!({ "id": "t1", "secret": "s", "workspace": "w", "leaderId": "lead" });
        let mut nulled = bare.clone();
        nulled["id"] = "t2".into();
        for list in ["children", "queue", "asks"] {
            nulled[list] = Value::Null;
        }
        let broken = json!({ "id": "t3", "leaderId": "" });
        let saved = json!({ "teams": [bare, nulled, broken, "not a team"] });
        let (teams, unread) = restore(&saved);
        let ids: Vec<&str> = teams.iter().map(|team| team.id.as_str()).collect();
        assert_eq!(ids, ["t1", "t2"]);
        assert!(teams.iter().all(|team| {
            team.children.is_empty() && team.queue.is_empty() && team.asks.is_empty()
        }));
        // What cannot be read is kept exactly as it was.
        assert_eq!(unread, [broken, json!("not a team")]);
    }

    #[test]
    fn a_childs_folder_is_kept_and_an_old_child_works_in_the_teams() {
        let saved = json!({ "teams": [{ "id": "t1", "secret": "s", "workspace": "C:/w",
            "leaderId": "lead", "children": [
                { "id": "c1", "name": "a", "provider": "gpt", "model": "m", "kind": "thread",
                  "folder": "C:/w/task-1" },
                { "id": "c2", "name": "b", "provider": "gpt", "model": "m", "kind": "thread" },
            ] }] });
        let (teams, unread) = restore(&saved);
        assert!(unread.is_empty());
        let team = &teams[0];
        assert_eq!(team.child("c1").unwrap().work_folder(team), "C:/w/task-1");
        // A child saved before children had folders.
        assert_eq!(team.child("c2").unwrap().folder, None);
        assert_eq!(team.child("c2").unwrap().work_folder(team), "C:/w");
        let again = serde_json::to_value(team).unwrap();
        assert_eq!(again["children"][0]["folder"], "C:/w/task-1");
        assert!(again["children"][1].get("folder").is_none());
    }
}
