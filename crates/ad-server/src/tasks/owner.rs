//! What owns some ordinary tasks: agent teams, whose leader and children are tasks too, and
//! task presets, whose workers are (and whose parents they watch). Tasks asks the owners how
//! such a task's turn runs and tells them what happens; an owner never calls Tasks back from
//! inside these calls ([`Owner::heard`] only queues).
//!
//! A team's task carries `team` in its saved record (`{id, childId}` of a child,
//! `{id, role: "leader"}` of a leader), which the windows read to place it.

use std::sync::Arc;

use ad_core::Tool;
use anyhow::Context as _;
use serde_json::{Map, Value, json};

use super::Tasks;
use super::model::{self, FileRef, Payload, Thread, TurnStatus};

/// How a turn of an owned task runs, besides what every task gets.
pub struct TurnPolicy {
    /// The leader's team tools.
    pub tools: Vec<Arc<dyn Tool>>,
    /// Added to the system prompt where MCP servers' instructions go.
    pub prompt: Option<String>,
    /// The user's custom instructions apply.
    pub personalize: bool,
    /// Goals: a leader may have one, a child never.
    pub goals: bool,
    /// The built-in MCP servers and image generation; a lean child goes without them.
    pub builtin_tools: bool,
    /// Web search, which a lean child keeps: it adds one small tool, not a server's worth.
    pub web_search: bool,
    /// Which MCP servers the turn gets.
    pub mcp: McpScope,
    /// Calls may ask to go beyond the task's permissions; nobody watches a preset's worker.
    pub escalation: bool,
    /// Compaction starts no later than at this many tokens.
    pub compaction_cap: Option<u64>,
    /// A custom model's orchestrator gets its worker: a team's child may run as one, its leader
    /// hands work to children instead.
    pub custom_worker: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpScope {
    /// The user's servers, and the built-in ones as [`TurnPolicy::builtin_tools`] says.
    All,
    /// None of the user's; of the built-in ones the browser alone, when asked for.
    Browser(bool),
}

/// A turn that closed.
#[derive(Clone, Debug)]
pub struct TurnEnded {
    pub thread_id: String,
    pub status: TurnStatus,
    /// Why it failed, as shown.
    pub error: Option<String>,
    /// The raw failure text, for telling passing failures from lasting ones.
    pub raw_error: Option<String>,
    /// The last reply of the turn.
    pub answer: String,
    /// The app wrote the turn's message (a team's report, say), not the user.
    pub from_app: bool,
    pub user_text: String,
    pub user_images: Vec<FileRef>,
    /// The model the turn started with, and whether another was chosen while it ran.
    pub model: String,
    pub reselected: bool,
    /// The turn's usage score, if it was priced.
    pub score: Option<Value>,
    /// The app is stopping, which cut the turn off.
    pub closing: bool,
}

#[derive(Clone, Debug)]
pub enum Heard {
    /// The user sent a message or an instruction to the task.
    UserWrote {
        thread_id: String,
    },
    Finished(Box<TurnEnded>),
    /// A call waits for the user's approval.
    ApprovalOpened {
        thread_id: String,
        request_id: String,
        tool: String,
        input: Option<Value>,
    },
    /// The approvals still waiting after one was answered or the turn ended.
    ApprovalsChanged {
        thread_id: String,
        open: Vec<String>,
    },
    Removed {
        thread_id: String,
    },
}

pub trait Owner: Send + Sync + 'static {
    /// Refuses a message to a task that must not run (a switched-away leader).
    fn guard(&self, thread: &Thread) -> anyhow::Result<()>;
    /// None for a task of its own.
    fn policy(&self, thread: &Thread) -> Option<TurnPolicy>;
    /// A leader waiting for reports takes no automatic goal round.
    fn goal_parked(&self, thread_id: &str) -> bool;
    /// Must not block and must not call back into Tasks.
    fn heard(&self, heard: Heard);
}

/// `{id, childId?, role?}` of a task an agent team owns.
pub fn team_of(thread: &Thread) -> Option<&Value> {
    thread.extra.get("team").filter(|team| team.is_object())
}

/// A team's child: its endings and questions go to its leader, not to the user.
pub fn is_team_child(thread: &Thread) -> bool {
    team_of(thread).is_some_and(|team| team["childId"].is_string())
}

/// A task the app makes for an owner, which gets its first message later.
pub struct OwnedTask {
    pub workspace: String,
    pub model: String,
    pub effort: String,
    pub mode: ad_core::PermissionMode,
    /// `native` or `ptc`: a team's tasks follow the team's setting (as in the old app), a
    /// preset's worker is native. PTC is checked to be available by whoever asks for it.
    pub tool_mode: &'static str,
    /// Whose it is, in the saved record: `team` of an agent team, `preset` of a run.
    pub mark: (&'static str, Value),
}

/// Both owners of ordinary tasks as one.
pub struct Owners(pub Vec<Arc<dyn Owner>>);

impl Owner for Owners {
    fn guard(&self, thread: &Thread) -> anyhow::Result<()> {
        self.0.iter().try_for_each(|owner| owner.guard(thread))
    }

    fn policy(&self, thread: &Thread) -> Option<TurnPolicy> {
        self.0.iter().find_map(|owner| owner.policy(thread))
    }

    fn goal_parked(&self, thread_id: &str) -> bool {
        self.0.iter().any(|owner| owner.goal_parked(thread_id))
    }

    fn heard(&self, heard: Heard) {
        for owner in &self.0 {
            owner.heard(heard.clone());
        }
    }
}

impl Tasks {
    /// Once, before the first turn.
    pub fn owned_by(&self, owner: Arc<dyn Owner>) {
        let _ = self.owner.set(owner);
    }

    pub(super) fn owner(&self) -> Option<&Arc<dyn Owner>> {
        self.owner.get()
    }

    pub(super) fn tell_owner(&self, heard: Heard) {
        if let Some(owner) = self.owner() {
            owner.heard(heard);
        }
    }

    /// Whether a turn runs, or the task is being switched to another model.
    pub fn running(&self, id: &str) -> bool {
        super::lock(&self.live).contains_key(id) || super::lock(&self.switching).contains_key(id)
    }

    pub fn exists(&self, id: &str) -> bool {
        self.thread(id).is_some()
    }

    /// `ThreadSummary` of one task.
    pub fn summary_of(&self, id: &str) -> Option<Value> {
        self.summary(id)
    }

    /// The saved model value of a task.
    pub fn model_of(&self, id: &str) -> Option<String> {
        self.thread(id)?.model
    }

    pub fn closing(&self) -> bool {
        self.closing.is_cancelled()
    }

    /// Sets the `toolMode` of an owner's tasks (a team's, when the team's changes); the
    /// owner has checked that none of them runs. The next turn uses it.
    pub async fn set_tool_mode(
        self: &Arc<Self>,
        ids: &[String],
        tool_mode: &'static str,
    ) -> anyhow::Result<()> {
        let mut changed = Vec::new();
        for id in ids {
            let before = self.edit(id, |thread| {
                std::mem::replace(&mut thread.tool_mode, tool_mode.into())
            });
            if before.is_some_and(|before| before != tool_mode) {
                changed.push(id);
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        self.save_index()
            .await
            .context("変更を保存できませんでした")?;
        for id in changed {
            if tool_mode == model::NATIVE {
                self.ptc.close(id);
            }
            self.publish_thread(id);
        }
        Ok(())
    }

    /// Makes a task without a message; returns its ID.
    pub async fn create_owned(
        self: &Arc<Self>,
        new: OwnedTask,
        title: &str,
    ) -> anyhow::Result<String> {
        let _creating = self.creating.lock().await;
        if self.closing.is_cancelled() {
            anyhow::bail!(super::CLOSING);
        }
        let workspace = super::resolve_workspace(&new.workspace).await?;
        let now = model::now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let mut extra = Map::new();
        extra.insert(new.mark.0.into(), new.mark.1);
        let thread = Thread {
            id: id.clone(),
            title: title.to_string(),
            workspace: workspace.to_string_lossy().into_owned(),
            model: Some(new.model),
            effort: new.effort,
            permission_mode: new.mode,
            tool_mode: new.tool_mode.into(),
            session_id: None,
            created_at: now,
            updated_at: now,
            archived: false,
            pinned: None,
            usage: None,
            goal: None,
            failed: false,
            side_chat_of: None,
            extra,
        };
        super::lock(&self.index).threads.push(thread);
        if let Err(error) = self.save_index().await {
            self.forget_creation(&id);
            return Err(error.context("タスクを保存できませんでした"));
        }
        self.publish_thread(&id);
        Ok(id)
    }

    /// A message the app writes to a task: it takes no command, starts no goal and is not
    /// the user's, so that the turn it starts may end the task's goal but not change, pause or
    /// resume it (goal.rs).
    pub async fn send_from_app(
        self: &Arc<Self>,
        id: &str,
        text: String,
        images: Vec<FileRef>,
    ) -> anyhow::Result<Value> {
        let message_id = uuid::Uuid::new_v4().to_string();
        self.send_from_app_as(id, text, images, message_id).await
    }

    /// [`Tasks::send_from_app`] with a chosen message ID, which the turn keeps.
    pub async fn send_from_app_as(
        self: &Arc<Self>,
        id: &str,
        text: String,
        images: Vec<FileRef>,
        message_id: String,
    ) -> anyhow::Result<Value> {
        let payload = Payload { text, images };
        self.send_with(id, payload, message_id, super::Origin::App { users: false })
            .await
    }

    /// [`Tasks::send_from_app`] with the user's own message again, after the app moved the
    /// task to another model: the turn is the user's for the goal, as the first one was.
    pub async fn send_again_for_user(
        self: &Arc<Self>,
        id: &str,
        text: String,
        images: Vec<FileRef>,
    ) -> anyhow::Result<Value> {
        let payload = Payload { text, images };
        let message_id = uuid::Uuid::new_v4().to_string();
        self.send_with(id, payload, message_id, super::Origin::App { users: true })
            .await
    }

    /// The saved record of a task.
    pub fn record(&self, id: &str) -> Option<Thread> {
        self.thread(id)
    }

    /// An instruction the app adds to a running turn; false when there is none to add it to.
    pub async fn steer_from_app(&self, id: &str, text: String) -> anyhow::Result<bool> {
        let payload = Payload {
            text,
            ..Payload::default()
        };
        let message_id = uuid::Uuid::new_v4().to_string();
        let reply = self.steer_with(id, payload, message_id, false).await?;
        Ok(reply != json!({ "steered": false }))
    }
}
