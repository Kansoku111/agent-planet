//! Carrying work over a usage limit between an ordinary task and a Claude Code one (the old
//! normal-fallback-handoff.js, and carryoverText of thread-utils.js).
//!
//! Neither side can read the other's history, so the new task gets an excerpt of the
//! conversation as text. It is made hidden and shown once the work was handed to it. The
//! source is marked as moved (`fallbackTo`) before anything is sent, and stays so even when
//! the send fails: the message may have arrived, so it is never sent twice.

use std::sync::Arc;

use ad_config::settings::FallbackRoute;
use ad_core::PermissionMode;
use anyhow::{Context as _, bail};
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::fallback::{self, Planned};
use super::model::{self, Payload, Thread, Transcript};
use super::{NOT_FOUND, Origin, Tasks, lock};
use crate::attachments;

/// On a switch's new task, until the work was handed to it: no window hears of it.
pub(super) const PENDING: &str = "usageFallbackPending";
/// On a task whose work is moving: `fallbackTo` is not shown yet.
pub(super) const PREPARING: &str = "usageFallbackPreparing";
/// On a task the app ended while handing work to it.
const INTERRUPTED: &str = "usageFallbackInterrupted";
/// On a switch's new task: the task it was made from. Their attachments are shared.
const FROM: &str = "usageFallbackFrom";
pub(super) const TO: &str = "fallbackTo";
pub(super) const NOT_YET: &str = "切り替え先を準備中です";

const NO_HISTORY: &str = "会話を引き継げないため切り替えを中止しました";
const CALLED_OFF: &str = "タスクの状態が変わったため切り替えを中止しました";
const TO_CLAUDE_PROMPT: &str = "[Agent Desk 利用上限フォールバック] モデルが切り替わりました。上記は会話の抜粋です。途中の依頼を続けてください。変更済みファイルを確認し、実行済みまたは完了が不明な外部操作を繰り返さないでください。";

/// How much of the earlier conversation is carried.
const BUDGET: usize = 24_000;

/// A conversation cannot show that a goal is over, so one that ever had a goal is not moved.
/// `turns`: the JSON the windows get, of either kind of task.
pub(crate) fn has_goal_history(turns: &[Value]) -> bool {
    let command = |text: &str| {
        let text = text.trim_start();
        text.get(..5)
            .is_some_and(|word| word.eq_ignore_ascii_case("/goal"))
            && text[5..].chars().next().is_none_or(char::is_whitespace)
    };
    // The old app's models could make goals themselves, also from PTC programs.
    let made = |item: &Value| {
        if item["type"] != "tool" {
            return false;
        }
        let name = item["name"].as_str().unwrap_or_default().to_lowercase();
        let named = name
            .strip_suffix("create_goal")
            .is_some_and(|before| before.is_empty() || before.ends_with(['.', '_', '/']));
        let code = item["input"]["code"].as_str().unwrap_or_default();
        named || (code.contains("tools") && code.contains("create_goal"))
    };
    turns.iter().any(|turn| {
        command(turn["user"]["text"].as_str().unwrap_or_default())
            || turn["items"]
                .as_array()
                .is_some_and(|items| items.iter().any(made))
    })
}

/// Run before anything is typed or sent to a switch's new task; a failure gives it up.
pub type Guard = Box<dyn FnOnce() -> anyhow::Result<()> + Send>;

/// The Claude Code task to make for a switch.
pub struct ClaudeTarget {
    pub workspace: String,
    pub title: String,
    /// What follows `claude:` in the route.
    pub model: String,
    /// `None`: Claude Code's own default.
    pub effort: Option<String>,
    /// `{kind, id, turnId}` of the task it is made from.
    pub from: Value,
}

/// What a switch to Claude Code needs of the CL tasks.
pub trait ClaudeTargets: Send + Sync + 'static {
    /// Makes a hidden task and starts its Claude Code. Refused without the user's consent
    /// to how Claude Code is paid, or for a model it does not offer.
    fn create(&self, new: ClaudeTarget) -> BoxFuture<'_, anyhow::Result<String>>;
    fn deliver<'a>(
        &'a self,
        id: &'a str,
        prompt: String,
        guard: Guard,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
    fn reveal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, anyhow::Result<()>>;
    fn discard(&self, id: &str);
    fn stop(&self, id: &str);
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// One turn (the JSON the windows get, of either kind of task) as the excerpt shows it.
fn entry_of(turn: &Value) -> String {
    let items = turn["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let of_type = |kind: &'static str| items.iter().filter(move |item| item["type"] == kind);
    let user = turn["user"]["text"].as_str().unwrap_or_default();
    let mut lines = vec![format!("User: {}", clip(user, 2000))];
    for steer in of_type("steer") {
        let said = clip(steer["text"].as_str().unwrap_or_default(), 1000);
        lines.push(format!("User (while the assistant worked): {said}"));
    }
    // What the assistant said after its last tool call is its reply.
    let after = items
        .iter()
        .rposition(|item| item["type"] == "tool")
        .map_or(0, |last| last + 1);
    let reply = items[after..]
        .iter()
        .filter(|item| item["type"] == "agent")
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let status = turn["status"].as_str().unwrap_or_default();
    lines.push(match reply.trim() {
        "" if status == "done" => "Assistant: (no reply text)".into(),
        "" => format!("Assistant: ({status})"),
        reply => format!("Assistant: {}", clip(reply, 3000)),
    });
    match of_type("tool").count() {
        0 => {}
        1 => lines.push("(the assistant used 1 tool call in this turn)".into()),
        n => lines.push(format!("(the assistant used {n} tool calls in this turn)")),
    }
    lines.join("\n")
}

/// The latest turns of a conversation as text for a session that cannot read it. Empty when
/// there is nothing to carry.
pub fn carryover_text(turns: &[Value]) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut used = 0;
    for turn in turns.iter().rev() {
        let entry = entry_of(turn);
        used += entry.chars().count();
        if used > BUDGET {
            break;
        }
        entries.push(entry);
    }
    if entries.is_empty() {
        return String::new();
    }
    entries.reverse();
    format!(
        "[Context from Agent Planet] This conversation continues in a new session (the model and runtime changed after a usage limit).\nEarlier turns, oldest first. Files in the workspace already reflect any changes made during them:\n<previous_conversation>\n{}\n</previous_conversation>\nContinue from here with the request below.",
        entries.join("\n\n")
    )
}

/// An ordinary conversation's turns as JSON.
fn as_values(transcript: &Transcript) -> anyhow::Result<Vec<Value>> {
    transcript
        .turns
        .iter()
        .map(|turn| Ok(serde_json::to_value(turn)?))
        .collect()
}

fn flag(thread: &Thread, key: &str) -> bool {
    thread.extra.get(key) == Some(&Value::Bool(true))
}

/// A switch's new task the windows do not know of yet.
pub(super) fn is_hidden(thread: &Thread) -> bool {
    flag(thread, PENDING)
}

/// Switches the app's end cut off are never carried on: their new task is shown as cut off.
/// Whether anything changed.
pub(super) fn close_cut_off(threads: &mut [Thread]) -> bool {
    let mut changed = false;
    for thread in threads {
        if thread.extra.remove(PENDING).is_some() {
            thread.extra.insert(INTERRUPTED.into(), true.into());
            changed = true;
        }
        changed |= thread.extra.remove(PREPARING).is_some();
    }
    changed
}

/// Takes the keys of a switch under way out of a task's summary.
pub(super) fn hide_switch(summary: &mut Value) {
    let Some(summary) = summary.as_object_mut() else {
        return;
    };
    summary.remove(PENDING);
    if summary.remove(PREPARING).is_some() {
        summary.remove(TO);
    }
}

/// Whether a task shares its attachments with another one, which keeps them.
pub(super) fn shares_attachments(thread: &Thread) -> bool {
    [FROM, TO].iter().any(|key| thread.extra.contains_key(*key))
}

impl Tasks {
    /// Lets a usage limit move a task to Claude Code. Once, before the first turn.
    pub fn claude_targets(&self, targets: Arc<dyn ClaudeTargets>) {
        let _ = self.claude_targets.set(targets);
    }

    pub(super) fn is_pending(&self, id: &str) -> bool {
        lock(&self.index)
            .threads
            .iter()
            .any(|thread| thread.id == id && is_hidden(thread))
    }

    /// Refused as for a switch from Claude Code, before anything changes.
    pub fn check_fallback_model(&self, route: &FallbackRoute) -> anyhow::Result<()> {
        if !self.setup.offers(&route.model) {
            bail!("モデルを選び直してください");
        }
        self.setup.select(&route.model, &route.effort)?;
        Ok(())
    }

    /// The hidden task a switch from Claude Code goes on in. It is read-only: Claude
    /// Code's permissions have no sure equivalent here.
    pub async fn create_fallback(
        self: &Arc<Self>,
        workspace: &str,
        route: &FallbackRoute,
        from: Value,
    ) -> anyhow::Result<String> {
        let _creating = self.creating.lock().await;
        if self.closing.is_cancelled() {
            bail!(super::CLOSING);
        }
        let workspace = super::resolve_workspace(workspace).await?;
        let now = model::now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let mut extra = Map::new();
        extra.insert(FROM.into(), from);
        extra.insert(PENDING.into(), true.into());
        let thread = Thread {
            id: id.clone(),
            title: model::NEW_TITLE.into(),
            workspace: workspace.to_string_lossy().into_owned(),
            model: Some(route.model.clone()),
            effort: route.effort.clone(),
            permission_mode: PermissionMode::ReadOnly,
            tool_mode: model::TOOL_MODE.into(),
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
        lock(&self.index).threads.push(thread);
        if let Err(error) = self.save_index().await {
            self.forget_creation(&id);
            return Err(error.context("タスクを保存できませんでした"));
        }
        Ok(id)
    }

    /// Sends the work carried over from the Claude Code task `source` to its hidden task.
    pub async fn deliver_fallback(
        self: &Arc<Self>,
        id: &str,
        text: String,
        source: &str,
        guard: Guard,
    ) -> anyhow::Result<()> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        guard()?;
        let thread = self.check_open(id)?;
        let origin = Origin::Takeover {
            from: json!({ "sourceTerminalId": source, "model": thread.model,
                "effort": thread.effort }),
        };
        let payload = Payload {
            text,
            images: Vec::new(),
        };
        let message_id = uuid::Uuid::new_v4().to_string();
        self.send_locked(id, payload, message_id, origin).await?;
        Ok(())
    }

    /// Shows a switch's hidden task: from now on it is a task like any other.
    pub async fn reveal_fallback(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let removed = self
            .edit(id, |thread| thread.extra.remove(PENDING))
            .context(NOT_FOUND)?;
        let Some(removed) = removed else {
            return Ok(());
        };
        if let Err(error) = self.save_index().await {
            self.edit(id, |thread| thread.extra.insert(PENDING.into(), removed));
            return Err(error.context("切り替えを保存できませんでした"));
        }
        self.publish_thread(id);
        Ok(())
    }

    /// Deletes the hidden task of a switch that did not happen.
    pub async fn discard_fallback(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let Some(thread) = self.thread(id).filter(is_hidden) else {
            return Ok(());
        };
        if self.closing.is_cancelled() {
            bail!(super::CLOSING);
        }
        lock(&self.removing).insert(id.to_string());
        let result = self.delete(&thread).await;
        lock(&self.removing).remove(id);
        result
    }

    /// Whether the task a switch is made from is still as the limit left it. The caller
    /// holds its operation lock, so no new turn can have begun.
    fn still_the_source(&self, id: &str, model: &str, cancel: &CancellationToken) -> bool {
        !cancel.is_cancelled()
            && !self.closing.is_cancelled()
            && self.live_task(id).is_none()
            && self
                .thread(id)
                .is_some_and(|thread| !thread.archived && thread.model.as_deref() == Some(model))
    }

    /// Moves an ordinary task's work to a new Claude Code task. `Ok` without `fallbackTo`
    /// on the source: the switch was called off. The caller holds the source's operation
    /// lock.
    pub(super) async fn hand_to_claude(
        self: &Arc<Self>,
        planned: &Planned,
        thread: &Thread,
        transcript: &Transcript,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let id = &thread.id;
        let targets = self
            .claude_targets
            .get()
            .context("Claude Codeへの切り替えを利用できません")?
            .clone();
        // Claude Code runs with the user's own permissions, which are as wide as this.
        if thread.permission_mode != PermissionMode::FullAccess {
            bail!(
                "Claude Codeへは元のサンドボックス権限を引き継げないため、自動切り替えできません"
            );
        }
        let pictured = transcript.turns.iter().any(|turn| {
            turn.user
                .images
                .iter()
                .any(|image| attachments::is_image_file(&image.file))
        });
        if pictured {
            bail!("画像を含む会話をClaude Codeへ自動で引き継げません");
        }
        let history = carryover_text(&as_values(transcript)?);
        if history.is_empty() {
            bail!(NO_HISTORY);
        }
        let to = &planned.to;
        self.note_pending(id, planned).await?;
        let (tasks, source, from) = (self.clone(), id.clone(), planned.from.clone());
        let stop = cancel.clone();
        let current = move || tasks.still_the_source(&source, &from, &stop);
        if !current() {
            return Ok(());
        }
        let target = targets
            .create(ClaudeTarget {
                workspace: thread.workspace.clone(),
                title: format!("{}（切り替え後）", thread.title),
                model: to.model.trim_start_matches("claude:").to_string(),
                effort: Some(to.effort.clone()).filter(|effort| !effort.is_empty()),
                from: json!({ "kind": "thread", "id": id, "turnId": planned.turn_id }),
            })
            .await?;
        let mut committing = false;
        let handed: anyhow::Result<bool> = async {
            if !current() {
                return Ok(false);
            }
            // From here the target is kept whatever fails.
            committing = true;
            self.mark_handed_over(id, &target).await?;
            if !current() {
                return Ok(false);
            }
            let still = current.clone();
            let guard: Guard = Box::new(move || {
                if !still() {
                    bail!(CALLED_OFF);
                }
                Ok(())
            });
            let prompt = format!("{history}\n\n{TO_CLAUDE_PROMPT}");
            targets.deliver(&target, prompt, guard).await?;
            targets.reveal(&target).await?;
            Ok(true)
        }
        .await;
        if !matches!(handed, Ok(true)) {
            if committing {
                targets.stop(&target);
                if let Err(error) = targets.reveal(&target).await {
                    tracing::warn!("cannot show the switch's Claude Code task: {error:#}");
                }
            } else {
                targets.discard(&target);
            }
        }
        if committing {
            self.edit(id, |entry| entry.extra.remove(PREPARING));
            let saved = self.save_index().await;
            self.publish_thread(id);
            if matches!(handed, Ok(true)) {
                saved.context("切り替えを保存できませんでした")?;
            }
        }
        if handed? {
            self.amend(id, &planned.turn_id, |turn| {
                turn.extra
                    .insert(fallback::STATE.into(), fallback::state("started", to));
                true
            })
            .await?;
        }
        Ok(())
    }

    /// Marks the source as moved to the Claude Code task `target`, and saves it.
    async fn mark_handed_over(self: &Arc<Self>, id: &str, target: &str) -> anyhow::Result<()> {
        self.edit(id, |entry| {
            let to = json!({ "kind": "terminal", "id": target });
            entry.extra.insert(TO.into(), to);
            entry.extra.insert(PREPARING.into(), true.into());
        })
        .context(NOT_FOUND)?;
        self.save_index()
            .await
            .context("切り替えを保存できませんでした")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(user: &str, status: &str, items: Value) -> Value {
        json!({ "id": "t", "status": status, "user": { "text": user }, "items": items })
    }

    #[test]
    fn the_excerpt_shows_each_turns_request_and_final_reply() {
        let text = carryover_text(&[
            turn(
                "直して",
                "done",
                json!([
                    { "type": "agent", "text": "調べます" },
                    { "type": "tool", "name": "read" },
                    { "type": "steer", "text": "急いで" },
                    { "type": "agent", "text": "直しました" },
                    { "type": "agent", "text": "確認もしました" },
                ]),
            ),
            turn("次", "error", json!([])),
        ]);
        let expected = "<previous_conversation>\nUser: 直して\n\
            User (while the assistant worked): 急いで\n\
            Assistant: 直しました\n\n確認もしました\n\
            (the assistant used 1 tool call in this turn)\n\n\
            User: 次\nAssistant: (error)\n</previous_conversation>";
        assert!(text.contains(expected), "{text}");
        assert!(text.starts_with("[Context from Agent Planet]"));
        assert!(text.ends_with("Continue from here with the request below."));
        assert_eq!(carryover_text(&[]), "");
    }

    #[test]
    fn only_the_latest_turns_that_fit_are_carried() {
        let turns: Vec<Value> = (0..20)
            .map(|n| {
                let reply = json!([{ "type": "agent", "text": "a".repeat(5000) }]);
                turn(&format!("request {n} {}", "u".repeat(3000)), "done", reply)
            })
            .collect();
        let text = carryover_text(&turns);
        assert!(text.contains("request 19 ") && !text.contains("request 0 "));
        assert!(text.contains("…\nAssistant: "));
        assert!(text.chars().count() < BUDGET + 600, "{}", text.len());
    }

    #[test]
    fn a_goal_anywhere_in_the_conversation_counts() {
        let tool = |name: &str, input: Value| json!([{ "type": "tool", "id": "c", "name": name, "input": input }]);
        for yes in [
            turn("  /Goal 直して", "done", json!([])),
            turn("x", "done", tool("mcp__a__create_goal", json!({}))),
            turn(
                "x",
                "done",
                tool("code", json!({ "code": "await tools.create_goal({})" })),
            ),
        ] {
            assert!(has_goal_history(&[yes]));
        }
        for no in [
            turn("/goals", "done", json!([])),
            turn("about /goal", "done", tool("recreate_goal", json!({}))),
            turn("あ", "done", tool("get_goal", json!({}))),
        ] {
            assert!(!has_goal_history(&[no]));
        }
    }

    #[test]
    fn switches_the_app_cut_off_are_closed() {
        let thread = |extra: Value| -> Thread {
            let mut value = json!({ "id": "t", "title": "t", "workspace": "w" });
            for (key, entry) in extra.as_object().unwrap() {
                value[key] = entry.clone();
            }
            serde_json::from_value(value).unwrap()
        };
        let mut threads = [
            thread(json!({ PENDING: true })),
            thread(json!({ PREPARING: true, TO: { "kind": "thread", "id": "x" } })),
            thread(json!({})),
        ];
        assert!(close_cut_off(&mut threads));
        assert_eq!(threads[0].extra[INTERRUPTED], true);
        assert!(!threads[0].extra.contains_key(PENDING));
        assert!(!threads[1].extra.contains_key(PREPARING));
        assert!(threads[1].extra.contains_key(TO));
        assert!(!close_cut_off(&mut threads));
        let mut summary = json!({ PENDING: true, PREPARING: true, TO: {}, "id": "t" });
        hide_switch(&mut summary);
        assert_eq!(summary, json!({ "id": "t" }));
    }
}
