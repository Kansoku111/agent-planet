//! The parent of a run, which may be an ordinary task, a Codex task or a Claude Code task
//! in its terminal: how it is now, what it answered, and how a message reaches it.
//!
//! For a Claude Code parent two things must agree before a worker starts: its
//! UserPromptSubmit hook named the run's mark, and the conversation it wrote ends with
//! the request, word for word, and an answer to it.

use ad_claude::manager::RunState;
use anyhow::{Context as _, bail};
use serde_json::Value;

use super::model::{Source, SourceKind};
use super::{ACTING, Presets};
use crate::app::App;
use crate::tasks::model::Payload;

pub(super) const BAD_SOURCE: &str = "元タスクが不正です";
const NOT_ORDINARY: &str = "通常タスクからのみ使えます";
const BUSY: &str = "元タスクが待機中になってから操作してください（作業中・承認待ち）";
const NOT_READY: &str = "元のClaude Codeが起動して入力できる状態になってから操作してください";
/// ad-claude's words for a message that may have reached Claude Code's input box.
const TERMINAL_UNKNOWN: &str =
    "Claude Code への送信状態が不明です。再起動してから送信してください。";

/// The parent cannot take a message because it is working or asking: it will be able to.
#[derive(Debug)]
pub(super) struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(BUSY)
    }
}

impl std::error::Error for Busy {}

/// A failed delivery after which sending again cannot repeat anything: nothing arrived.
#[derive(Debug)]
pub(super) struct Unsent(pub anyhow::Error);

impl std::fmt::Display for Unsent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for Unsent {}

/// The parent as it is now.
pub(super) struct Parent {
    pub workspace: String,
    pub title: String,
    pub model: Option<String>,
    pub model_in_use: Option<String>,
    pub session: Option<String>,
    busy: bool,
    /// A Claude Code that is not at its prompt.
    unready: bool,
}

impl Parent {
    /// Whether it can take a message. Commands and agents left in the background of a
    /// Claude Code task do not stop it from taking one.
    pub fn assert_free(&self) -> anyhow::Result<()> {
        if self.busy {
            return Err(Busy.into());
        }
        if self.unready {
            bail!(NOT_READY);
        }
        Ok(())
    }
}

/// A turn of the parent's conversation.
pub(super) struct ParentTurn {
    pub id: String,
    pub message_id: Option<String>,
    pub text: String,
    pub done: bool,
    pub running: bool,
    /// The last reply of the turn.
    pub answer: String,
}

impl ParentTurn {
    /// All three kinds of task give turns in the shape the windows read.
    fn read(turn: &Value) -> ParentTurn {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        let answer = turn["items"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .find(|item| item["type"] == "agent")
            .map(|item| text(&item["text"]));
        ParentTurn {
            id: text(&turn["id"]),
            message_id: turn["user"]["messageId"].as_str().map(str::to_string),
            text: text(&turn["user"]["text"]),
            done: turn["status"] == "done",
            running: turn["status"] == "running",
            answer: answer.unwrap_or_default(),
        }
    }
}

impl Presets {
    /// The parent, which must be a task of its own.
    pub(super) fn parent(&self, source: &Source) -> anyhow::Result<Parent> {
        let app = self.app()?;
        if source.id.is_empty() {
            bail!(BAD_SOURCE);
        }
        if app.teams.team_led_by(&source.id).is_some() {
            bail!(NOT_ORDINARY);
        }
        Ok(match source.kind {
            SourceKind::Thread => {
                let record = app.tasks.record(&source.id).context(NOT_ORDINARY)?;
                if record.side_chat_of.is_some() || !crate::tasks::side_chat::ordinary(&record) {
                    bail!(NOT_ORDINARY);
                }
                Parent {
                    busy: app.tasks.running(&source.id),
                    unready: false,
                    workspace: record.workspace,
                    title: record.title,
                    model: record.model,
                    model_in_use: None,
                    session: record.session_id,
                }
            }
            SourceKind::Codex => {
                let meta = app.gp.runner.meta(&source.id).context(NOT_ORDINARY)?;
                if meta.is_subagent()
                    || meta.is_side_chat()
                    || meta.is_team_child()
                    || app.teams.is_codex_child(&source.id)
                {
                    bail!(NOT_ORDINARY);
                }
                Parent {
                    busy: app.gp.runner.running(&source.id)
                        || !app.gp.runner.pending_permissions(&source.id).is_empty(),
                    unready: false,
                    workspace: meta.workspace,
                    title: meta.title,
                    model: meta.model,
                    model_in_use: None,
                    session: meta.session_id,
                }
            }
            SourceKind::Terminal => {
                let task = app
                    .claude
                    .summary(&source.id)
                    .map_err(|_| anyhow::anyhow!(NOT_ORDINARY))?;
                if !task.team.is_null() {
                    bail!(NOT_ORDINARY);
                }
                let running = task.state == RunState::Running;
                Parent {
                    busy: running && task.activity != ad_claude::hooks::Activity::Idle,
                    unready: !running || task.workspace_trust_required,
                    workspace: task.workspace,
                    title: task.title,
                    model: task.model,
                    model_in_use: task.model_in_use,
                    session: Some(task.session_id),
                }
            }
            SourceKind::Agy => {
                let meta = app.agy_tasks.meta(&source.id).context(NOT_ORDINARY)?;
                if meta.team.is_some() {
                    bail!(NOT_ORDINARY);
                }
                Parent {
                    busy: app.agy_tasks.running(&source.id),
                    unready: false,
                    workspace: meta.workspace,
                    title: meta.title,
                    model: meta.model,
                    model_in_use: None,
                    session: meta.session_id,
                }
            }
        })
    }

    pub(super) async fn parent_turns(&self, source: &Source) -> anyhow::Result<Vec<ParentTurn>> {
        let app = self.app()?;
        let turns: Vec<Value> = match source.kind {
            SourceKind::Thread => {
                let mut found = app.tasks.get(&source.id).await?;
                serde_json::from_value(found["turns"].take())?
            }
            SourceKind::Codex => app.gp.runner.turns(&source.id)?,
            SourceKind::Terminal => {
                let (read, _) = app.claude.conversation(&source.id, None, 0, None).await?;
                read.turns
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<_, _>>()?
            }
            SourceKind::Agy => app.agy_tasks.turns(&source.id)?,
        };
        Ok(turns.iter().map(ParentTurn::read).collect())
    }

    /// The guards a message to the parent passes, as one the user writes does.
    pub(super) fn guard_parent(&self, source: &Source) -> anyhow::Result<()> {
        let app = self.app()?;
        match source.kind {
            SourceKind::Thread => {
                let record = app.tasks.record(&source.id).context(NOT_ORDINARY)?;
                self.guard_thread(&record)
            }
            SourceKind::Codex => {
                let meta = app.gp.runner.meta(&source.id).context(NOT_ORDINARY)?;
                self.guard_codex(&meta, false)
            }
            SourceKind::Terminal => {
                let task = app.claude.summary(&source.id)?;
                self.guard_terminal(&source.id, &task.workspace, false)
            }
            SourceKind::Agy => {
                let meta = app.agy_tasks.meta(&source.id).context(NOT_ORDINARY)?;
                self.guard_agy(&meta)
            }
        }
    }

    /// Asks the parent for the brief. The turn's ID, where it is known at once.
    pub(super) async fn ask_parent(
        &self,
        run_id: &str,
        source: &Source,
        prompt: &str,
        handoff: bool,
    ) -> anyhow::Result<Option<String>> {
        let app = self.app()?;
        match source.kind {
            SourceKind::Thread => {
                let sent = app.tasks.send_preset_request(
                    &source.id,
                    prompt.to_string(),
                    // The turn is found again by it.
                    run_id.to_string(),
                    handoff,
                );
                let reply = ACTING.scope(run_id.to_string(), sent).await?;
                Ok(reply["turnId"].as_str().map(str::to_string))
            }
            SourceKind::Codex => {
                if handoff {
                    app.gp.runner.request_handoff(&source.id, prompt)?;
                } else {
                    app.gp.runner.run(&source.id, prompt, Vec::new(), "")?;
                }
                let turns = app.gp.runner.turns(&source.id)?;
                let turn = turns.last().and_then(|turn| turn["id"].as_str());
                Ok(turn.map(str::to_string))
            }
            SourceKind::Terminal => {
                app.claude.send_app_message(&source.id, prompt).await?;
                Ok(None)
            }
            SourceKind::Agy => {
                send_to_agy(&app, &source.id, prompt, handoff)?;
                // The turn just taken is the last one: a message sent meanwhile is refused as busy.
                let turns = app.agy_tasks.turns(&source.id)?;
                let turn = turns.last().and_then(|turn| turn["id"].as_str());
                Ok(turn.map(str::to_string))
            }
        }
    }

    /// Returns a report to the parent. `automatic`: the app does it by itself, which does
    /// not set the parent's goal going again; the user's own button does.
    pub(super) async fn send_report(
        &self,
        source: &Source,
        text: String,
        message_id: &str,
        automatic: bool,
    ) -> anyhow::Result<()> {
        let app = self.app()?;
        match source.kind {
            SourceKind::Thread => {
                // The task keeps the message ID, so a repeated send adds nothing.
                if automatic {
                    app.tasks
                        .send_from_app_as(&source.id, text, Vec::new(), message_id.to_string())
                        .await?;
                } else {
                    let payload = Payload {
                        text,
                        ..Payload::default()
                    };
                    app.tasks
                        .send(&source.id, payload, message_id.to_string())
                        .await?;
                }
            }
            SourceKind::Codex => {
                let count = || app.gp.runner.turns(&source.id).map(|turns| turns.len());
                let before = count()?;
                if let Err(error) = app.gp.runner.send(&source.id, &text, Vec::new()).await {
                    // A turn that never began has sent nothing.
                    return Err(match count().is_ok_and(|now| now == before) {
                        true => Unsent(error).into(),
                        false => error,
                    });
                }
            }
            SourceKind::Terminal => {
                if let Err(error) = app.claude.send_app_message(&source.id, &text).await {
                    return Err(match error.to_string() == TERMINAL_UNKNOWN {
                        true => error,
                        false => Unsent(error).into(),
                    });
                }
            }
            SourceKind::Agy => {
                if let Err(error) = send_to_agy(&app, &source.id, &text, false) {
                    return Err(Unsent(error).into());
                }
            }
        }
        Ok(())
    }

    /// Stops the parent's turn: the run it was writing the brief for is stopped.
    pub(super) async fn stop_parent(&self, source: &Source) -> anyhow::Result<()> {
        let app = self.app()?;
        match source.kind {
            SourceKind::Thread => {
                self.stop_thread(&source.id).await;
            }
            SourceKind::Codex => {
                app.gp.runner.stop(&source.id).await?;
            }
            // No window's own: 0 is not a window's number.
            SourceKind::Terminal => {
                app.claude.interrupt(&source.id, 0);
            }
            SourceKind::Agy => {
                app.agy_tasks.stop(&source.id).await?;
            }
        }
        Ok(())
    }
}

/// A message to an AGY task as the user's own reaches it: a model the plan no longer offers is
/// refused, as the task's own sends do, and so is a team's old or switching leader. Fails
/// before anything is taken, so nothing was sent.
fn send_to_agy(app: &App, id: &str, text: &str, handoff: bool) -> anyhow::Result<()> {
    app.teams.guard_agy_send(id)?;
    let model = app
        .agy_tasks
        .meta(id)
        .and_then(|meta| meta.model)
        .filter(|model| !model.is_empty());
    if let Some(model) = model
        && let Some(why) = app.agy.unusable(&model)
    {
        bail!(why);
    }
    if handoff {
        app.agy_tasks.request_handoff(id, text)
    } else {
        app.agy_tasks.send(id, text, Vec::new(), "")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_last_reply_of_a_turn_is_the_answer() {
        let turn = ParentTurn::read(&json!({
            "id": "t", "status": "done", "user": { "text": "q", "messageId": "m" },
            "items": [{ "type": "agent", "text": "first" }, { "type": "tool" },
                { "type": "agent", "text": "last" }, { "type": "notice", "text": "n" }],
        }));
        assert_eq!(
            (turn.answer.as_str(), turn.done, turn.running),
            ("last", true, false)
        );
        assert_eq!(turn.message_id.as_deref(), Some("m"));
        let open = ParentTurn::read(&json!({ "id": "u", "status": "running" }));
        assert!(open.running && !open.done && open.answer.is_empty());
    }
}
