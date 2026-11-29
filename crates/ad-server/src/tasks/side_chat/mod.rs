//! Side chats: a read-only conversation beside an ordinary task, to ask about it while it
//! works, without adding to its conversation (the old side-chat.js).
//!
//! The side chat of an ordinary task is a hidden task of its own (`Thread::side_chat_of`): it
//! runs on the task's model and reasoning level, read-only, and is neither listed nor
//! notified of. It cannot copy the task's conversation, so its first question carries an
//! excerpt of the finished turns, and every question the task's activity since the last one
//! (log.rs). It lasts until it is reset or its task is deleted; the task is never changed.
//!
//! It gets no MCP servers (as in the old app), no goal, and no tool that writes outside the
//! task's folder, such as image generation. A request for a wider mode is refused.
//!
//! Side chats of GP and CL tasks are not here yet: those copy their conversation, which is
//! their runtimes' business.

mod log;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use self::log::Cursor;
use super::model::{Payload, SideChatOf, Thread, Turn, now_ms};
use super::{LiveTask, Origin, Tasks, blocking, lock, model};

const MAX_QUESTION: usize = 20_000;
/// The kind of an ordinary task, the only one with side chats so far.
const THREAD: &str = "thread";
const KINDS: [&str; 3] = [THREAD, "codex", "terminal"];
pub(super) const REFUSED: &str =
    "サイドチャットは読み取り専用のため、権限が必要な操作は拒否しました。";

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
}

fn key_of(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

fn check_kind(kind: &str) -> anyhow::Result<()> {
    if !KINDS.contains(&kind) {
        bail!("サイドチャットの対象が不正です");
    }
    Ok(())
}

/// Whether a task can have a side chat: not one that is part of something else.
pub(super) fn ordinary(thread: &Thread) -> bool {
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
}

impl Tasks {
    /// Reads the side chats as the app starts. One whose task is gone is removed, with the
    /// hidden tasks no side chat names. Nothing is removed when either list was damaged.
    pub(super) fn load_side_chats(&self) {
        let (file, damaged) = match self.store.load_side_chats() {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!("cannot read the side chats: {error:#}");
                return;
            }
        };
        *lock(&self.side.entries) = file.chats;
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
                    of.kind == THREAD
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

    /// The task a side chat stands beside.
    fn side_source(&self, kind: &str, id: &str) -> anyhow::Result<Thread> {
        check_kind(kind)?;
        if kind != THREAD {
            bail!("この種類のタスクのサイドチャットは、まだ使えません");
        }
        self.thread(id)
            .filter(|thread| ordinary(thread) && !lock(&self.removing).contains(id))
            .context("サイドチャットは通常のタスクでだけ使えます")
    }

    /// `SideChatSummary` in web/src/types.ts.
    fn side_summary(&self, entry: &Entry) -> Value {
        let target = self.thread(&entry.target_id);
        json!({
            "kind": entry.kind, "id": entry.id, "engine": "dsh",
            "running": self.live_task(&entry.target_id).is_some(),
            "model": target.as_ref().and_then(|thread| thread.model.clone()),
            "effort": target.map(|thread| thread.effort),
        })
    }

    /// The windows hear of a hidden task as its side chat. Called under `publishing`.
    pub(super) fn broadcast_side_chat(&self, of: &SideChatOf, target: &str) {
        let entry = self.side.get(&key_of(&of.kind, &of.id));
        if let Some(entry) = entry.filter(|entry| entry.target_id == target) {
            let chat = self.side_summary(&entry);
            self.hub.broadcast(
                "sideChat",
                json!({ "kind": of.kind, "id": of.id, "chat": chat }),
            );
        }
    }

    /// Called under `publishing`.
    pub(super) fn broadcast_side_turn(&self, of: &SideChatOf, turn: &Turn) {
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

    /// `sideChat.get`.
    pub async fn side_chat(&self, kind: &str, id: &str) -> anyhow::Result<Value> {
        check_kind(kind)?;
        // Other kinds of task show an empty panel until their side chats exist.
        if kind != THREAD {
            return Ok(json!({ "chat": null, "turns": [] }));
        }
        self.side_source(kind, id)?;
        let Some(entry) = self.side.get(&key_of(kind, id)) else {
            return Ok(json!({ "chat": null, "turns": [] }));
        };
        let turns = self.turns_of(&entry.target_id).await?;
        Ok(json!({ "chat": self.side_summary(&entry), "turns": turns }))
    }

    /// `sideChat.send`: asks one question, making the side chat with the first one.
    pub async fn side_chat_send(
        self: &Arc<Self>,
        kind: &str,
        id: &str,
        text: &str,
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
        let source = self.side_source(kind, id)?;
        let existing = self
            .side
            .get(&key)
            .filter(|entry| self.thread(&entry.target_id).is_some());
        if let Some(entry) = &existing
            && self.live_task(&entry.target_id).is_some()
        {
            bail!("サイドチャットが回答中です");
        }
        let turns = self.turns_of(id).await?;
        let running = self.live_task(id).is_some();
        let created = existing.is_none();
        let mut entry = match existing {
            Some(entry) => entry,
            None => self.create_side_chat(&key, &source, &turns).await?,
        };
        let excerpt = (!entry.asked).then(|| log::excerpt(&turns));
        let (activity, cursor) = log::activity(&turns, &entry.cursor);
        let context = log::context(&source.title, running, &activity, excerpt.as_deref());
        let question = Payload {
            text: text.trim().to_string(),
            images: Vec::new(),
        };
        let message_id = uuid::Uuid::new_v4().to_string();
        let sent = self
            .send_with(
                &entry.target_id,
                question,
                message_id,
                Origin::SideChat { context },
            )
            .await;
        if let Err(error) = sent {
            if created && let Err(error) = self.drop_side_chat(&key).await {
                tracing::warn!("cannot remove the side chat: {error:#}");
            }
            return Err(error);
        }
        entry.cursor = cursor;
        entry.asked = true;
        lock(&self.side.entries).insert(key, entry.clone());
        self.save_side_chats().await?;
        let chat = self.side_summary(&entry);
        {
            let _order = lock(&self.publishing);
            self.broadcast_side_chat(
                &SideChatOf {
                    kind: kind.into(),
                    id: id.into(),
                },
                &entry.target_id,
            );
        }
        Ok(json!({ "chat": chat }))
    }

    /// The hidden task of a new side chat, and its entry.
    async fn create_side_chat(
        self: &Arc<Self>,
        key: &str,
        source: &Thread,
        turns: &[Turn],
    ) -> anyhow::Result<Entry> {
        let now = now_ms();
        let target = uuid::Uuid::new_v4().to_string();
        let of = SideChatOf {
            kind: THREAD.into(),
            id: source.id.clone(),
        };
        let thread = Thread {
            id: target.clone(),
            title: "サイドチャット".into(),
            workspace: source.workspace.clone(),
            model: source.model.clone(),
            effort: source.effort.clone(),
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
        let entry = Entry {
            kind: of.kind,
            id: of.id,
            target_id: target.clone(),
            // The excerpt stands in for the finished turns: they are not told again.
            cursor: Cursor::after_finished(turns),
            copy: false,
            asked: false,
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
    pub fn side_chat_stop(&self, kind: &str, id: &str) -> anyhow::Result<Value> {
        check_kind(kind)?;
        if kind != THREAD {
            return Ok(json!({ "chat": null }));
        }
        self.side_source(kind, id)?;
        let chat = self.side.get(&key_of(kind, id)).map(|entry| {
            self.cancel(&entry.target_id);
            self.side_summary(&entry)
        });
        Ok(json!({ "chat": chat }))
    }

    /// `sideChat.reset`: ends the side chat; the next question starts a new one.
    pub async fn side_chat_reset(self: &Arc<Self>, kind: &str, id: &str) -> anyhow::Result<Value> {
        check_kind(kind)?;
        if kind == THREAD {
            self.side_source(kind, id)?;
            let key = key_of(kind, id);
            let operation = self.operation(&format!("side:{key}"));
            let _operation = operation.lock().await;
            self.drop_side_chat(&key).await?;
            let _order = lock(&self.publishing);
            self.hub
                .broadcast("sideChat", json!({ "kind": kind, "id": id, "chat": null }));
        }
        Ok(json!({ "reset": true }))
    }

    /// A task was deleted: its side chat goes with it.
    pub(super) async fn side_chat_source_removed(self: &Arc<Self>, id: &str) {
        let key = key_of(THREAD, id);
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

    /// Removes a side chat and its hidden task. The caller holds the side chat's lock.
    async fn drop_side_chat(self: &Arc<Self>, key: &str) -> anyhow::Result<()> {
        let Some(entry) = self.side.get(key) else {
            return Ok(());
        };
        let target = &entry.target_id;
        if self
            .thread(target)
            .is_some_and(|thread| belongs(&thread, &entry))
        {
            self.remove_hidden(target).await?;
        }
        lock(&self.side.entries).remove(key);
        self.save_side_chats().await
    }
}
