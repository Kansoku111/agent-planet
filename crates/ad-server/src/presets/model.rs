//! A preset run as it is kept in `<data folder>/task-presets/state.json` (the old app's
//! file and names) and as the windows see it (`TaskPresetRun` in web/src/types.ts).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::protocol::{self, Outcome};
use super::verify::{Check, Verification};

/// How much of a report the list of runs carries; `preset.get` has all of it.
const SUMMARY_CHARS: usize = 1200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Delegate,
    Review,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Delegate => "delegate",
            Kind::Review => "review",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Delegate => "子に委託",
            Kind::Review => "独立レビュー",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Thread,
    Terminal,
    Codex,
    /// An AGY task (`agy`, as the runner and the notices name it).
    Agy,
}

/// The task a run was started from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub kind: SourceKind,
    pub id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// The parent writes the brief.
    Preparing,
    Running,
    Verifying,
    Stopping,
    NeedsAttention,
    Stopped,
    Completed,
}

impl Phase {
    pub fn active(self) -> bool {
        matches!(
            self,
            Phase::Preparing | Phase::Running | Phase::Verifying | Phase::Stopping
        )
    }

    pub fn name(self) -> &'static str {
        match self {
            Phase::Preparing => "preparing",
            Phase::Running => "running",
            Phase::Verifying => "verifying",
            Phase::Stopping => "stopping",
            Phase::NeedsAttention => "needs-attention",
            Phase::Stopped => "stopped",
            Phase::Completed => "completed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerKind {
    /// An ordinary task of this app.
    Thread,
    /// Claude Code without a terminal.
    Claude,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worker {
    pub kind: WorkerKind,
    pub id: String,
}

/// What the run was before the user's reply: a reply that changes nothing leaves it so.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Replying {
    pub phase: Phase,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub source_hash: Option<String>,
}

/// The folder as it was before the worker started.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Baseline {
    pub commit: String,
    #[serde(default)]
    pub omitted: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: String,
    #[serde(default)]
    pub request_id: String,
    /// Of the request, so that a retried `requestId` is recognised.
    #[serde(default)]
    pub fingerprint: String,
    pub source: Source,
    #[serde(default)]
    pub source_session: Option<String>,
    #[serde(default)]
    pub source_model: Option<String>,
    pub kind: Kind,
    #[serde(default)]
    pub title: String,
    pub workspace: String,
    pub model: String,
    #[serde(default)]
    pub effort: String,
    pub permission_mode: String,
    #[serde(default)]
    pub browser: bool,
    #[serde(default)]
    pub instruction: String,
    #[serde(default)]
    pub checks: Vec<Check>,
    /// `opinion` or `fix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_mode: Option<String>,
    pub phase: Phase,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub report: String,
    #[serde(default)]
    pub source_gone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_turn_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_report: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_unavailable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Baseline>,
    /// The worker's report as a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    /// The brief as a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<Worker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replying: Option<Replying>,
    /// The unfinished state the worker was last sent back for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_retry_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivery_attempted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_message_id: Option<String>,
    /// The parent was busy: the report goes out when its turn ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivery_waiting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    /// A parent in a Claude Code terminal: its UserPromptSubmit hook said it took the
    /// request. Without it no worker starts, whatever the conversation file shows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub submitted: bool,
    /// The worker may not have its first message, which carries the brief: a task worker
    /// until the message is handed over, a Claude Code or AGY worker until its conversation
    /// has begun. Going on then sends that message again. Runs saved before this was kept had
    /// theirs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unbriefed: bool,
    /// What an old record carries besides.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Run {
    /// An opinion review only reads: it neither collides with nor is collided by others
    /// in the same folder.
    pub fn reads_only(&self) -> bool {
        self.kind == Kind::Review && self.review_mode.as_deref() == Some("opinion")
    }

    /// Why the folder's changes are not recorded, as shown.
    pub fn recording_warning(&self) -> String {
        if let Some(reason) = &self.snapshot_unavailable {
            return format!(
                "フォルダー全体の変更確認・差分保存は上限のため省略します。担当自身の成果物と確認結果を参照してください。理由: {reason}"
            );
        }
        match &self.diff_unavailable {
            Some(reason) => format!(
                "フォルダー全体の差分保存は上限のため省略します。変更がないことを意味しません。理由: {reason}"
            ),
            None => String::new(),
        }
    }

    /// A new result can be delivered once more.
    pub fn forget_delivery(&mut self) {
        self.delivered_at = None;
        self.delivery_attempted = false;
        self.delivery_message_id = None;
        self.delivery_waiting = false;
        self.delivery_error = None;
    }

    /// The `TaskPresetRun` of the list: without the long texts and what only the app uses.
    pub fn summary(&self) -> Value {
        let mut view = serde_json::to_value(self).unwrap_or_default();
        if let Some(view) = view.as_object_mut() {
            for private in [
                "preparePrompt",
                "brief",
                "parentReport",
                "parentBefore",
                "parentTurnIds",
                "fingerprint",
                "reviewEvidence",
                "lastRetryKey",
                "checks",
                "result",
                "verification",
                "baseline",
                "replying",
                "submitted",
                "unbriefed",
            ] {
                view.remove(private);
            }
            view.insert("report".into(), clipped(&self.report).into());
            if let Some(result) = &self.result {
                let mut result = serde_json::to_value(result).unwrap_or_default();
                let summary = result["summary"].as_str().unwrap_or_default();
                result["summary"] = clipped(summary).into();
                view.insert("result".into(), result);
            }
            if let Some(verification) = &self.verification {
                let checks: Vec<Value> = verification
                    .checks
                    .iter()
                    .map(|check| {
                        json!({ "id": check.check.id, "status": check.status, "log": check.log })
                    })
                    .collect();
                view.insert(
                    "verification".into(),
                    json!({ "status": verification.status, "record": verification.record,
                        "checks": checks }),
                );
            }
        }
        view
    }

    /// The run of `preset.get`: the summary with the long texts.
    pub fn full(&self) -> Value {
        let mut view = self.summary();
        view["report"] = self.report.clone().into();
        view["brief"] = json!(self.brief);
        // Once the brief is read, its block would only repeat it as raw JSON.
        view["parentReport"] = json!(self.parent_report.as_ref().map(|report| {
            match self.brief {
                Some(_) => protocol::strip_blocks(report).trim().to_string(),
                None => report.clone(),
            }
        }));
        view["result"] = json!(self.result);
        view
    }
}

fn clipped(text: &str) -> String {
    text.chars().take(SUMMARY_CHARS).collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn the_parents_answer_is_shown_without_the_block_the_brief_came_from() {
        let mut run = run(Kind::Review, Some("opinion"));
        let block = "```task-preset\n{\"version\":1}\n```";
        // Not read as a brief: the answer as it is tells what went wrong.
        run.parent_report = Some(block.into());
        assert_eq!(run.full()["parentReport"], block);
        run.brief = Some("指示".into());
        assert_eq!(run.full()["parentReport"], "");
        run.parent_report = Some(format!("まとめました。\n\n{block}"));
        assert_eq!(run.full()["parentReport"], "まとめました。");
        // The stored answer stays whole.
        assert!(run.parent_report.unwrap().contains(block));
    }

    pub fn run(kind: Kind, review_mode: Option<&str>) -> Run {
        serde_json::from_value(json!({
            "id": "b1f9c2de-0000-4000-8000-000000000001",
            "source": { "kind": "thread", "id": "parent" },
            "kind": kind, "workspace": "w", "model": "m",
            "permissionMode": "workspace-write", "reviewMode": review_mode,
            "phase": "running",
        }))
        .unwrap()
    }

    #[test]
    fn the_list_leaves_out_the_long_texts() {
        let mut run = run(Kind::Delegate, None);
        run.report = "あ".repeat(2000);
        run.brief = Some("brief".into());
        run.fingerprint = "f".into();
        let view = run.summary();
        assert_eq!(view["report"].as_str().unwrap().chars().count(), 1200);
        assert!(view.get("brief").is_none() && view.get("fingerprint").is_none());
        assert_eq!(view["phase"], "running");
        assert_eq!(run.full()["brief"], "brief");
    }

    #[test]
    fn an_old_record_keeps_what_this_app_does_not_know() {
        let saved = json!({ "id": "x", "source": { "kind": "codex", "id": "c" },
            "kind": "review", "workspace": "w", "model": "m", "permissionMode": "read-only",
            "phase": "needs-attention", "originalPatch": "p.patch" });
        let run: Run = serde_json::from_value(saved).unwrap();
        assert_eq!(run.extra["originalPatch"], "p.patch");
        assert_eq!(
            serde_json::to_value(&run).unwrap()["originalPatch"],
            "p.patch"
        );
    }
}
