//! Side chats: a read-only conversation beside a task or an agent team, to ask about it while
//! it works, without adding to its conversation (the old side-chat.js). Each runs on the task's
//! own kind of runtime, and starts on the task's model and reasoning level unless the user
//! picks others for it ([`SideChoice`]). A pick changes only the side chat, whose own
//! conversation keeps it; it stays on that runtime and goes on where it was.
//!
//! The side chat of an ordinary task or a team is a hidden ordinary task of its own
//! (`Thread::side_chat_of`): it is read-only, and is neither listed nor notified of. It cannot
//! copy the task's conversation, so its first question carries an
//! excerpt of the finished turns, and every question the task's activity since the last one
//! (log.rs). It lasts until it is reset or its task is deleted; the task is never changed.
//!
//! It gets no MCP servers (as in the old app), no goal, and no tool that writes outside the
//! task's folder, such as image generation. A request for a wider mode is refused.
//!
//! A team side chat (`kind: "team"`, `id`: the team's ID) always runs on this app's own agent,
//! whichever runtime leads the team. Its context is the team's current status (the leader,
//! each child's work, progress and reports) and the leader's new conversation; a child's full
//! conversation is never passed with every question. A read-only `team_conversation` tool,
//! offered only to a team's hidden side-chat task, reads the leader or one child on demand.
//! The team's own tasks and conversations are never changed by it.
//!
//! Those of GP and CL tasks copy their conversation, which is their runtimes' business
//! ([`SideEngines`], crate::side_copies). What each has seen of its task is kept here for all
//! kinds. AG side chats start on a separate read-only conversation with an excerpt (no ACP fork).

mod log;
mod team;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context as _, bail};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use self::log::{Cursor, Given};
pub use self::team::{TeamChatMember, TeamChatSource, TeamChatState};
use super::model::{Payload, SideChatOf, Thread, Turn, now_ms};
use super::{Changes, LiveTask, Origin, Tasks, blocking, lock, model};

const MAX_QUESTION: usize = 20_000;
/// The kinds of task, as the windows and `side-chats.json` name them. `team` stands beside an
/// agent team (whose id is the team's, not a task's).
pub(super) const THREAD: &str = "thread";
pub const CODEX: &str = "codex";
pub const TERMINAL: &str = "terminal";
pub const AGY: &str = "agy";
pub const TEAM: &str = "team";
const KINDS: [&str; 5] = [THREAD, CODEX, TERMINAL, AGY, TEAM];
pub(super) const REFUSED: &str =
    "サイドチャットは読み取り専用のため、権限が必要な操作は拒否しました。";
const ORDINARY_ONLY: &str = "サイドチャットは通常のタスクでだけ使えます";
const TEAM_GONE: &str = "チームが見つかりません";
const UNAVAILABLE: &str = "この種類のタスクのサイドチャットは使えません";
const NO_MODEL: &str = "モデルを選択してください";

/// The model and reasoning level the user picked for a side chat, as one pair. What `None`
/// means is the runtime's: Claude Code's own default (CL), the model's usual level (GP). An
/// ordinary task's side chat and GP's need a model: one is never chosen for them.
#[derive(Clone, Debug, Deserialize)]
pub struct SideChoice {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl SideChoice {
    /// The model, for a runtime that needs one.
    pub fn named_model(&self) -> anyhow::Result<&str> {
        self.model
            .as_deref()
            .filter(|model| !model.is_empty())
            .context(NO_MODEL)
    }
}

/// The runtimes behind side chats of ordinary tasks, and the team reader behind a team's.
pub trait SideEngines: Send + Sync {
    /// The title of the task, if a side chat may stand beside it: one of its own, not part of
    /// something else.
    fn source(&self, kind: &str, id: &str) -> Option<String>;
    /// The team's title and starting choice, if the team exists.
    fn team_source(&self, id: &str) -> Option<TeamChatSource>;
    /// The team's current status and leader conversation, if the team exists.
    fn team_state<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<TeamChatState>>>;
    /// One team member's conversation (`"leader"`, a child id, or a unique child name).
    fn team_member<'a>(
        &'a self,
        id: &'a str,
        member: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<TeamChatMember>>>;
    /// The task's turns, and whether it is working.
    fn conversation<'a>(
        &'a self,
        kind: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<(Vec<Value>, bool)>>;
    /// Makes a side chat of the task, whose conversation was `turns` just before. It runs on
    /// `choice`, or without one on what the task runs on.
    fn create<'a>(
        &'a self,
        kind: &'a str,
        id: &'a str,
        turns: &'a [Value],
        choice: Option<&'a SideChoice>,
    ) -> BoxFuture<'a, anyhow::Result<SideCopy>>;
    /// Changes what the later questions of an idle side chat run on. A refusal changes
    /// nothing.
    fn configure<'a>(
        &'a self,
        kind: &'a str,
        target: &'a str,
        choice: &'a SideChoice,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
    /// The side chat's own conversation; None when `target` is not one.
    fn target(&self, kind: &str, target: &str) -> Option<SideTarget>;
    fn turns(&self, kind: &str, target: &str) -> anyhow::Result<Vec<Value>>;
    /// Asks `text`, with `context` before it. Returns once it was taken.
    fn ask<'a>(
        &'a self,
        kind: &'a str,
        target: &'a str,
        text: &'a str,
        context: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
    fn stop<'a>(&'a self, kind: &'a str, target: &'a str) -> BoxFuture<'a, anyhow::Result<()>>;
    fn remove<'a>(&'a self, kind: &'a str, target: &'a str) -> BoxFuture<'a, anyhow::Result<()>>;
    /// Every conversation kept for a side chat, as (kind, target).
    fn kept(&self) -> Vec<(&'static str, String)>;
    /// Whether every saved record of this kind could be read: nothing is deleted otherwise.
    fn complete(&self, kind: &str) -> bool;
}

/// A side chat's new conversation.
#[derive(Debug)]
pub struct SideCopy {
    pub target: String,
    /// It starts from a copy of the task's conversation. Without one the first question
    /// carries an excerpt.
    pub copy: bool,
    pub seen: SideSeen,
}

/// What a new side chat has seen of its task.
#[derive(Debug)]
pub enum SideSeen {
    /// These turns entirely: its copy ends with them, or the excerpt stands for them.
    Turns(Vec<String>),
    /// The whole conversation as it is, the running turn included.
    Everything,
}

/// A side chat's own conversation, as its summary shows it.
#[derive(Debug)]
pub struct SideTarget {
    pub running: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// One side chat as `side-chats.json` keeps it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub kind: String,
    pub id: String,
    /// The hidden task that is the side chat.
    pub target_id: String,
    /// How far the side chat has seen its task.
    #[serde(default)]
    pub cursor: Cursor,
    #[serde(default)]
    pub copy: bool,
    /// Whether a question has reached the model.
    #[serde(default)]
    pub asked: bool,
    /// The copy was made while the task worked, its unfinished turn included: the first
    /// question says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copied_while_running: bool,
    #[serde(default)]
    pub created_at: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `side-chats.json`.
#[derive(Default, Serialize, Deserialize)]
pub struct File {
    #[serde(default)]
    pub chats: BTreeMap<String, Entry>,
}

#[derive(Default)]
pub(super) struct SideChats {
    entries: Mutex<BTreeMap<String, Entry>>,
    /// Orders the writes of `side-chats.json`.
    writing: Mutex<()>,
    engines: OnceLock<Arc<dyn SideEngines>>,
    /// `side-chats.json` could not be read: what it named is unknown, so no copy is deleted.
    unread: AtomicBool,
}

fn key_of(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

/// `SideChatSummary.engine`.
fn engine_of(kind: &str) -> &'static str {
    match kind {
        CODEX => "codex",
        TERMINAL => "claude",
        AGY => "agy",
        // A team side chat always runs on this app's own agent.
        _ => "rpi",
    }
}

fn json_turns(turns: &[Turn]) -> anyhow::Result<Vec<Value>> {
    Ok(turns
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()?)
}

fn check_kind(kind: &str) -> anyhow::Result<()> {
    if !KINDS.contains(&kind) {
        bail!("サイドチャットの対象が不正です");
    }
    Ok(())
}

/// Whether a task can have a side chat: not one that is part of something else.
pub(crate) fn ordinary(thread: &Thread) -> bool {
    thread.side_chat_of.is_none()
        && ["team", "ab", "preset"]
            .iter()
            .all(|name| thread.extra.get(*name).is_none_or(Value::is_null))
}

/// Whether `thread` is the hidden task of this entry. Anything else is never deleted for a
/// side chat, whatever the file says.
fn belongs(thread: &Thread, entry: &Entry) -> bool {
    thread
        .side_chat_of
        .as_ref()
        .is_some_and(|of| of.kind == entry.kind && of.id == entry.id)
}

impl SideChats {
    fn get(&self, key: &str) -> Option<Entry> {
        lock(&self.entries).get(key).cloned()
    }

    /// The side chat whose own conversation `target` is.
    fn of_target(&self, kind: &str, target: &str) -> Option<Entry> {
        lock(&self.entries)
            .values()
            .find(|entry| entry.kind == kind && entry.target_id == target)
            .cloned()
    }

    fn engines(&self) -> anyhow::Result<&Arc<dyn SideEngines>> {
        self.engines.get().context(UNAVAILABLE)
    }
}

impl Tasks {
    /// Reads the side chats as the app starts. One whose task is gone is removed, with the
    /// hidden tasks no side chat names. Nothing is removed when either list was damaged.
    pub(super) fn load_side_chats(&self) {
        let (file, damaged) = match self.store.load_side_chats() {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!("cannot read the side chats: {error:#}");
                self.side.unread.store(true, Ordering::Relaxed);
                return;
            }
        };
        *lock(&self.side.entries) = file.chats;
        self.side.unread.store(damaged, Ordering::Relaxed);
        if damaged || self.recovery.is_some() {
            return;
        }
        let removed = {
            let mut index = lock(&self.index);
            let mut entries = lock(&self.side.entries);
            let threads = &index.threads;
            // Those of other kinds of task are not this module's to judge.
            entries.retain(|_, entry| {
                entry.kind != THREAD
                    || (threads
                        .iter()
                        .any(|thread| thread.id == entry.id && ordinary(thread))
                        && threads
                            .iter()
                            .any(|thread| thread.id == entry.target_id && belongs(thread, entry)))
            });
            let orphan = |thread: &Thread| {
                thread.side_chat_of.as_ref().is_some_and(|of| {
                    (of.kind == THREAD || of.kind == TEAM)
                        && entries
                            .get(&key_of(&of.kind, &of.id))
                            .is_none_or(|entry| entry.target_id != thread.id)
                })
            };
            let removed: Vec<Thread> = threads.iter().filter(|t| orphan(t)).cloned().collect();
            index
                .threads
                .retain(|thread| !removed.iter().any(|gone| gone.id == thread.id));
            removed
        };
        if !removed.is_empty() {
            if let Err(error) = self.store.save_index(&lock(&self.index).clone()) {
                tracing::warn!("cannot save the task list: {error:#}");
                return;
            }
            for thread in &removed {
                let deleted = super::subagents::record::delete(&self.store, &thread.id)
                    .and_then(|()| self.store.delete(&thread.id, thread.session_id.as_deref()));
                if let Err(error) = deleted {
                    tracing::warn!("cannot delete the files of a side chat: {error:#}");
                }
            }
        }
        if let Err(error) = self.write_side_chats() {
            tracing::warn!("cannot save the side chats: {error:#}");
        }
    }

    /// Gives the side chats of GP, CL and AG tasks their runtimes, and removes what an earlier
    /// run of the app left of them. Called before any window can ask, so that only what was
    /// left is removed.
    pub fn side_chat_engines(self: &Arc<Self>, engines: Arc<dyn SideEngines>) {
        if self.side.engines.set(engines.clone()).is_err() {
            return;
        }
        let (dropped, left) = self.leftover_copies(engines.as_ref());
        // A team side chat is a hidden ordinary task too; its team may have been deleted
        // (or its record damaged) before this start, so the team engines judge it now that
        // the app is built.
        let team_entries: Vec<String> = lock(&self.side.entries)
            .values()
            .filter(|entry| entry.kind == TEAM)
            .map(|entry| entry.id.clone())
            .collect();
        let stale_teams: Vec<String> = team_entries
            .into_iter()
            .filter(|id| engines.team_source(id).is_none())
            .collect();
        if !dropped && left.is_empty() && stale_teams.is_empty() {
            return;
        }
        let tasks = self.clone();
        tokio::spawn(async move {
            for id in stale_teams {
                tasks.side_chat_source_removed(TEAM, &id).await;
            }
            for (kind, target) in left {
                if let Err(error) = engines.remove(&kind, &target).await {
                    tracing::warn!("cannot remove an old side chat: {error:#}");
                }
            }
            if let Err(error) = tasks.save_side_chats().await {
                tracing::warn!("cannot save the side chats: {error:#}");
            }
        });
    }

    /// Forgets the side chats of foreign runtimes whose task or conversation is gone (the
    /// first value: any was), and names the conversations to delete: a deleted task's, and
    /// those no side chat names.
    fn leftover_copies(&self, engines: &dyn SideEngines) -> (bool, Vec<(String, String)>) {
        if self.side.unread.load(Ordering::Relaxed) {
            return (false, Vec::new());
        }
        let mut entries = lock(&self.side.entries);
        let before = entries.len();
        let mut left = Vec::new();
        entries.retain(|_, entry| {
            if entry.kind == THREAD || entry.kind == TEAM || !engines.complete(&entry.kind) {
                return true;
            }
            if engines.target(&entry.kind, &entry.target_id).is_none() {
                return false;
            }
            let beside = engines.source(&entry.kind, &entry.id).is_some();
            if !beside {
                left.push((entry.kind.clone(), entry.target_id.clone()));
            }
            beside
        });
        let dropped = entries.len() != before;
        for (kind, target) in engines.kept() {
            let named = entries
                .values()
                .any(|entry| entry.kind == kind && entry.target_id == target);
            let listed = left.iter().any(|(k, t)| k == kind && *t == target);
            if !named && !listed && engines.complete(kind) {
                left.push((kind.to_string(), target));
            }
        }
        (dropped, left)
    }

    fn write_side_chats(&self) -> anyhow::Result<()> {
        let _order = lock(&self.side.writing);
        let chats = lock(&self.side.entries).clone();
        self.store.save_side_chats(&File { chats })
    }

    async fn save_side_chats(self: &Arc<Self>) -> anyhow::Result<()> {
        let tasks = self.clone();
        blocking(move || tasks.write_side_chats())
            .await
            .context("サイドチャットを保存できませんでした")
    }

    /// The title of the task or team a side chat stands beside.
    fn side_source(&self, kind: &str, id: &str) -> anyhow::Result<String> {
        check_kind(kind)?;
        let title = match kind {
            TEAM => self
                .side
                .engines()?
                .team_source(id)
                .map(|source| source.title)
                .context(TEAM_GONE)?,
            THREAD => self
                .thread(id)
                .filter(|thread| ordinary(thread) && !lock(&self.removing).contains(id))
                .map(|thread| thread.title)
                .context(ORDINARY_ONLY)?,
            _ => self
                .side
                .engines()?
                .source(kind, id)
                .context(ORDINARY_ONLY)?,
        };
        Ok(title)
    }

    /// The team's current status, for a question that starts now.
    async fn team_state(&self, id: &str) -> anyhow::Result<TeamChatState> {
        self.side
            .engines()?
            .team_state(id)
            .await?
            .context(TEAM_GONE)
    }

    /// The hidden task that is a side chat, offered the team tool only when it is a team's.
    pub(super) fn side_chat_tool(&self, thread: &Thread) -> Option<Arc<dyn ad_core::Tool>> {
        let of = thread.side_chat_of.as_ref().filter(|of| of.kind == TEAM)?;
        let engines = self.side.engines.get()?.clone();
        Some(team::conversation_tool(engines, of.id.clone()))
    }

    /// That task's turns, and whether it is working.
    async fn source_conversation(
        &self,
        kind: &str,
        id: &str,
    ) -> anyhow::Result<(Vec<Value>, bool)> {
        if kind == THREAD {
            let turns = json_turns(&self.turns_of(id).await?)?;
            return Ok((turns, self.live_task(id).is_some()));
        }
        self.side.engines()?.conversation(kind, id).await
    }

    /// The side chat's own conversation; None when it is gone.
    fn target_state(&self, entry: &Entry) -> Option<SideTarget> {
        if entry.kind != THREAD && entry.kind != TEAM {
            let engines = self.side.engines.get()?;
            return engines.target(&entry.kind, &entry.target_id);
        }
        let thread = self.thread(&entry.target_id)?;
        Some(SideTarget {
            running: self.live_task(&entry.target_id).is_some(),
            model: thread.model,
            effort: Some(thread.effort),
        })
    }

    /// The side chat beside a task, while its conversation is there.
    fn side_entry(&self, key: &str) -> Option<(Entry, SideTarget)> {
        let entry = self.side.get(key)?;
        let target = self.target_state(&entry)?;
        Some((entry, target))
    }

    /// `SideChatSummary` in web/src/types.ts.
    fn side_summary(&self, entry: &Entry) -> Value {
        let target = self.target_state(entry);
        json!({
            "kind": entry.kind, "id": entry.id, "engine": engine_of(&entry.kind),
            "running": target.as_ref().is_some_and(|target| target.running),
            "model": target.as_ref().and_then(|target| target.model.clone()),
            "effort": target.and_then(|target| target.effort),
        })
    }

    /// Tells every window the side chat as it is. Called under `publishing`.
    fn broadcast_chat(&self, entry: &Entry) {
        let chat = self.side_summary(entry);
        self.hub.broadcast(
            "sideChat",
            json!({ "kind": entry.kind, "id": entry.id, "chat": chat }),
        );
    }

    /// The conversation `target` of a GP or CL task's side chat changed.
    pub fn side_copy_changed(&self, kind: &str, target: &str) {
        if let Some(entry) = self.side.of_target(kind, target) {
            let _order = lock(&self.publishing);
            self.broadcast_chat(&entry);
        }
    }

    /// A turn of it did.
    pub fn side_copy_turn(&self, kind: &str, target: &str, turn: &Value) {
        if let Some(entry) = self
            .side
            .of_target(kind, target)
            .filter(|entry| self.hub.watched(&entry.id))
        {
            let _order = lock(&self.publishing);
            self.hub.broadcast(
                "sideChatTurn",
                json!({ "kind": entry.kind, "id": entry.id, "turn": turn }),
            );
        }
    }

    /// The windows hear of a hidden task as its side chat. Called under `publishing`.
    pub(super) fn broadcast_side_chat(&self, of: &SideChatOf, target: &str) {
        let entry = self.side.get(&key_of(&of.kind, &of.id));
        if let Some(entry) = entry.filter(|entry| entry.target_id == target) {
            self.broadcast_chat(&entry);
        }
    }

    /// Called under `publishing`.
    pub(super) fn broadcast_side_turn(&self, of: &SideChatOf, turn: &Turn) {
        if !self.hub.watched(&of.id) {
            return;
        }
        self.hub.broadcast(
            "sideChatTurn",
            json!({ "kind": of.kind, "id": of.id, "turn": turn }),
        );
    }

    /// A call in a side chat asked for a wider mode.
    pub(super) fn refuse_in_side_chat(&self, live: &LiveTask) {
        live.notice("warning", REFUSED);
    }

    async fn turns_of(&self, id: &str) -> anyhow::Result<Vec<Turn>> {
        Ok(match self.live_task(id) {
            Some(live) => live.lock().transcript.turns.clone(),
            None => self.transcript_of(id).await?.turns,
        })
    }

    /// The turns of a side chat's own conversation.
    async fn side_turns(&self, entry: &Entry) -> anyhow::Result<Vec<Value>> {
        if entry.kind == THREAD || entry.kind == TEAM {
            return json_turns(&self.turns_of(&entry.target_id).await?);
        }
        self.side.engines()?.turns(&entry.kind, &entry.target_id)
    }

    /// `sideChat.get`.
    pub async fn side_chat(&self, kind: &str, id: &str) -> anyhow::Result<Value> {
        self.side_source(kind, id)?;
        let Some((entry, _)) = self.side_entry(&key_of(kind, id)) else {
            return Ok(json!({ "chat": null, "turns": [] }));
        };
        let turns = self.side_turns(&entry).await?;
        Ok(json!({ "chat": self.side_summary(&entry), "turns": turns }))
    }

    /// `sideChat.send`: asks one question, making the side chat with the first one. It runs
    /// on `choice` from this question on.
    pub async fn side_chat_send(
        self: &Arc<Self>,
        kind: &str,
        id: &str,
        text: &str,
        choice: Option<SideChoice>,
    ) -> anyhow::Result<Value> {
        if text.trim().is_empty() {
            bail!("メッセージが空です");
        }
        if text.chars().count() > MAX_QUESTION {
            bail!("メッセージが長すぎます");
        }
        check_kind(kind)?;
        let key = key_of(kind, id);
        // One request at a time per side chat.
        let operation = self.operation(&format!("side:{key}"));
        let _operation = operation.lock().await;
        let title = self.side_source(kind, id)?;
        let existing = self.side_entry(&key);
        if existing.as_ref().is_some_and(|(_, target)| target.running) {
            bail!("サイドチャットが回答中です");
        }
        // A team's status is read fresh for every question, including the team's current
        // reports; only the leader's conversation is followed by the cursor.
        let team = match kind {
            TEAM => Some(self.team_state(id).await?),
            _ => None,
        };
        let (turns, running) = match &team {
            Some(team) => (team.leader_turns.clone(), team.running),
            None => self.source_conversation(kind, id).await?,
        };
        let created = existing.is_none();
        // A task takes any model it is given and only its turn fails on a bad one, so an
        // ordinary pick is checked first: a refused one changes and makes nothing. The
        // other runtimes check their own.
        if (kind == THREAD || kind == TEAM)
            && let Some(choice) = &choice
        {
            let effort = choice.effort.as_deref().unwrap_or_default();
            self.setup.select(choice.named_model()?, effort)?;
        }
        let mut entry = match existing {
            Some((entry, _)) => {
                if let Some(choice) = &choice {
                    self.choose_side(&entry, choice).await?;
                }
                entry
            }
            None => {
                self.create_side_chat(&key, kind, id, &turns, choice.as_ref())
                    .await?
            }
        };
        let excerpt = match entry.asked || entry.copy {
            true => String::new(),
            false => log::excerpt(&turns),
        };
        let given = match (entry.asked, entry.copy) {
            (true, _) => Given::Earlier,
            (false, true) => Given::Copy {
                while_working: entry.copied_while_running,
            },
            (false, false) => Given::Excerpt(&excerpt),
        };
        let (activity, cursor) = log::activity(&turns, &entry.cursor);
        let context = match &team {
            Some(team) => team::context(team, &activity, given),
            None => log::context(&title, running, &activity, given),
        };
        if let Err(error) = self.ask_side(&entry, text.trim(), context).await {
            if created && let Err(error) = self.drop_side_chat(&key).await {
                tracing::warn!("cannot remove the side chat: {error:#}");
            }
            return Err(error);
        }
        entry.cursor = cursor;
        entry.asked = true;
        entry.copied_while_running = false;
        lock(&self.side.entries).insert(key, entry.clone());
        self.save_side_chats().await?;
        let chat = self.side_summary(&entry);
        {
            let _order = lock(&self.publishing);
            self.broadcast_chat(&entry);
        }
        Ok(json!({ "chat": chat }))
    }

    async fn ask_side(
        self: &Arc<Self>,
        entry: &Entry,
        text: &str,
        context: String,
    ) -> anyhow::Result<()> {
        if entry.kind != THREAD && entry.kind != TEAM {
            let engines = self.side.engines()?;
            return engines
                .ask(&entry.kind, &entry.target_id, text, &context)
                .await;
        }
        let question = Payload {
            text: text.to_string(),
            images: Vec::new(),
        };
        let message_id = uuid::Uuid::new_v4().to_string();
        let origin = Origin::SideChat { context };
        self.send_with(&entry.target_id, question, message_id, origin)
            .await?;
        Ok(())
    }

    /// Puts an idle side chat on the user's pick. Its conversation stays.
    async fn choose_side(
        self: &Arc<Self>,
        entry: &Entry,
        choice: &SideChoice,
    ) -> anyhow::Result<()> {
        if entry.kind != THREAD && entry.kind != TEAM {
            let engines = self.side.engines()?;
            return engines
                .configure(&entry.kind, &entry.target_id, choice)
                .await;
        }
        let changes = Changes {
            model: choice.model.clone(),
            effort: choice.effort.clone(),
            ..Changes::default()
        };
        self.update(&entry.target_id, changes).await.map(drop)
    }

    /// The conversation of a new side chat, and its entry.
    async fn create_side_chat(
        self: &Arc<Self>,
        key: &str,
        kind: &str,
        id: &str,
        turns: &[Value],
        choice: Option<&SideChoice>,
    ) -> anyhow::Result<Entry> {
        if kind == THREAD {
            let source = self.thread(id).context(ORDINARY_ONLY)?;
            return self
                .create_hidden_task(
                    key,
                    THREAD,
                    id,
                    source.workspace,
                    source.model,
                    Some(source.effort),
                    turns,
                    choice,
                )
                .await;
        }
        if kind == TEAM {
            let source = self.side.engines()?.team_source(id).context(TEAM_GONE)?;
            return self
                .create_hidden_task(
                    key,
                    TEAM,
                    id,
                    source.workspace,
                    source.model,
                    source.effort,
                    turns,
                    choice,
                )
                .await;
        }
        let engines = self.side.engines()?;
        let made = engines.create(kind, id, turns, choice).await?;
        let (cursor, copied_while_running) = match &made.seen {
            SideSeen::Turns(seen) => (Cursor::seeing(seen.iter().map(String::as_str)), false),
            SideSeen::Everything => (
                Cursor::everything(turns),
                turns.last().is_some_and(log::is_running),
            ),
        };
        let entry = Entry {
            kind: kind.into(),
            id: id.into(),
            target_id: made.target,
            cursor,
            copy: made.copy,
            asked: false,
            copied_while_running,
            created_at: now_ms(),
            extra: Map::new(),
        };
        lock(&self.side.entries).insert(key.to_string(), entry.clone());
        if let Err(error) = self.save_side_chats().await {
            lock(&self.side.entries).remove(key);
            if let Err(error) = engines.remove(kind, &entry.target_id).await {
                tracing::warn!("cannot remove the side chat: {error:#}");
            }
            return Err(error.context("サイドチャットを作れませんでした"));
        }
        Ok(entry)
    }

    /// The hidden task that is the new side chat of an ordinary task or a team, and its entry.
    #[allow(clippy::too_many_arguments)]
    async fn create_hidden_task(
        self: &Arc<Self>,
        key: &str,
        kind: &str,
        id: &str,
        workspace: String,
        source_model: Option<String>,
        source_effort: Option<String>,
        turns: &[Value],
        choice: Option<&SideChoice>,
    ) -> anyhow::Result<Entry> {
        let model = match choice {
            Some(choice) => choice.model.clone(),
            None => source_model,
        };
        // A task takes any model it is given and only its turn would fail on a bad one: a
        // missing model is refused before anything is made or saved.
        let Some(model) = model.filter(|model| !model.is_empty()) else {
            bail!(NO_MODEL);
        };
        let effort = choice
            .and_then(|choice| choice.effort.clone())
            .or(source_effort)
            .unwrap_or_default();
        let now = now_ms();
        let target = uuid::Uuid::new_v4().to_string();
        let of = SideChatOf {
            kind: kind.into(),
            id: id.into(),
        };
        let thread = Thread {
            id: target.clone(),
            title: "サイドチャット".into(),
            workspace,
            model: Some(model),
            effort,
            permission_mode: ad_core::PermissionMode::ReadOnly,
            tool_mode: model::TOOL_MODE.into(),
            session_id: None,
            created_at: now,
            updated_at: now,
            archived: false,
            pinned: None,
            usage: None,
            goal: None,
            failed: false,
            side_chat_of: Some(of.clone()),
            extra: Map::new(),
        };
        lock(&self.index).threads.push(thread);
        // The excerpt stands in for the finished turns: they are not told again.
        let finished = log::finished_ids(turns);
        let entry = Entry {
            kind: of.kind,
            id: of.id,
            target_id: target.clone(),
            cursor: Cursor::seeing(finished.iter().map(String::as_str)),
            copy: false,
            asked: false,
            copied_while_running: false,
            created_at: now,
            extra: Map::new(),
        };
        lock(&self.side.entries).insert(key.to_string(), entry.clone());
        // The side chat is named first: a stop in between leaves nothing the next start
        // cannot remove.
        let saved = match self.save_side_chats().await {
            Ok(()) => self.save_index().await,
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            lock(&self.index)
                .threads
                .retain(|thread| thread.id != target);
            lock(&self.side.entries).remove(key);
            return Err(error.context("サイドチャットを作れませんでした"));
        }
        Ok(entry)
    }

    /// `sideChat.stop`.
    pub async fn side_chat_stop(&self, kind: &str, id: &str) -> anyhow::Result<Value> {
        self.side_source(kind, id)?;
        let Some((entry, _)) = self.side_entry(&key_of(kind, id)) else {
            return Ok(json!({ "chat": null }));
        };
        match kind {
            THREAD | TEAM => {
                self.cancel(&entry.target_id);
            }
            _ => self.side.engines()?.stop(kind, &entry.target_id).await?,
        }
        Ok(json!({ "chat": self.side_summary(&entry) }))
    }

    /// `sideChat.reset`: ends the side chat; the next question starts a new one.
    pub async fn side_chat_reset(self: &Arc<Self>, kind: &str, id: &str) -> anyhow::Result<Value> {
        self.side_source(kind, id)?;
        let key = key_of(kind, id);
        let operation = self.operation(&format!("side:{key}"));
        let _operation = operation.lock().await;
        self.drop_side_chat(&key).await?;
        let _order = lock(&self.publishing);
        self.hub
            .broadcast("sideChat", json!({ "kind": kind, "id": id, "chat": null }));
        Ok(json!({ "reset": true }))
    }

    /// A task, or a team, was deleted: its side chat goes with it.
    pub async fn side_chat_source_removed(self: &Arc<Self>, kind: &str, id: &str) {
        let key = key_of(kind, id);
        let name = format!("side:{key}");
        let operation = self.operation(&name);
        {
            let _operation = operation.lock().await;
            if let Err(error) = self.drop_side_chat(&key).await {
                tracing::warn!("cannot remove the side chat: {error:#}");
            }
        }
        lock(&self.operations).remove(&name);
    }

    /// Removes a side chat and its conversation. The caller holds the side chat's lock.
    async fn drop_side_chat(self: &Arc<Self>, key: &str) -> anyhow::Result<()> {
        let Some(entry) = self.side.get(key) else {
            return Ok(());
        };
        let target = &entry.target_id;
        // Only a side chat's own conversation is deleted, whatever the file says.
        if entry.kind == THREAD || entry.kind == TEAM {
            if self
                .thread(target)
                .is_some_and(|thread| belongs(&thread, &entry))
            {
                self.remove_hidden(target).await?;
            }
        } else {
            let engines = self.side.engines()?;
            if engines.target(&entry.kind, target).is_some() {
                engines.remove(&entry.kind, target).await?;
            }
        }
        lock(&self.side.entries).remove(key);
        self.save_side_chats().await
    }
}
