//! Changing a team's leader at the user's request (`team.changeLeader`).
//!
//! Within one runtime the leader keeps its conversation: an ordinary leader takes another
//! model, a Claude Code leader is started again on it, an AGY leader's next agy opens on it.
//! Moving between runtimes (an ordinary task, Claude Code, AGY) makes a new leader, given an
//! excerpt of the old one's conversation; the old one stays, archived, and does not run the
//! team again. Codex leaders are not moved.

use std::sync::Arc;
use std::time::Duration;

use ad_claude::auth::Confirmation;
use ad_claude::hooks::Activity;
use ad_claude::manager::{NewTask as TerminalTask, RunState};
use ad_core::PermissionMode;
use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};

use super::Teams;
use super::model::{LeaderKind, RetiredLeader, Team};
use crate::presets::{validate_model, worker_levels};
use crate::tasks::Changes;
use crate::tasks::owner::OwnedTask;

const AFTER_USER_CHANGE: &str = "[Agent Desk] ユーザーがリーダーをあなたに切り替えました。上記の会話は前のリーダーとの抜粋です。チームの状態を確認し、終わっていない依頼があれば続け、なければ次の報告や指示を待ってください。変更済みファイルを確認し、実行済みまたは完了が不明な外部操作を繰り返さないでください。過去の画像は自動では引き継がれません。";
const CHANGED_MEANWHILE: &str = "リーダーの状態が変わったため切り替えを中止しました";
const STOPPED_MEANWHILE: &str = "切り替え中にチームが停止しました";
const SWITCHED_TITLE: &str = "リーダー（切り替え後）";
pub(super) const SWITCHING: &str = "リーダーの切り替え中です";
/// How long the old terminal leader has to end.
const STOP_LIMIT: Duration = Duration::from_secs(5);
/// How much of the earlier conversation is carried.
const BUDGET: usize = 24_000;

/// Reasoning levels from the lowest (web/shared/workflow-effort.js).
const ORDER: [&str; 8] = [
    "off",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
];

/// A chosen level stays as it is; without one, medium or the nearest level the model has.
pub(crate) fn workflow_effort(wanted: &str, levels: Option<&[String]>) -> String {
    if !wanted.is_empty() {
        return wanted.to_string();
    }
    let Some(levels) = levels else {
        return "medium".into();
    };
    if levels.is_empty() {
        return String::new();
    }
    if levels.iter().any(|level| level == "medium") {
        return "medium".into();
    }
    let rank = |level: &str| ORDER.iter().position(|entry| *entry == level);
    let medium = rank("medium").unwrap_or_default();
    levels
        .iter()
        .filter(|level| rank(level).is_some_and(|at| at < medium))
        .max_by_key(|level| rank(level))
        .or_else(|| levels.iter().min_by_key(|level| rank(level)))
        .cloned()
        .unwrap_or_default()
}

/// A part of a Claude Code choice; empty is Claude Code's own default.
fn chosen(value: &str) -> Option<String> {
    Some(value.to_string()).filter(|value| !value.is_empty())
}

/// One turn (the JSON the windows get, of either kind of task) as the excerpt shows it.
fn entry_of(turn: &Value) -> String {
    let items = turn["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let of_type = |kind: &'static str| items.iter().filter(move |item| item["type"] == kind);
    let user = turn["user"]["text"].as_str().unwrap_or_default();
    let mut lines = vec![format!("User: {}", ad_core::clip(user, 2000))];
    for steer in of_type("steer") {
        let said = ad_core::clip(steer["text"].as_str().unwrap_or_default(), 1000);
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
        reply => format!("Assistant: {}", ad_core::clip(reply, 3000)),
    });
    match of_type("tool").count() {
        0 => {}
        1 => lines.push("(the assistant used 1 tool call in this turn)".into()),
        n => lines.push(format!("(the assistant used {n} tool calls in this turn)")),
    }
    lines.join("\n")
}

/// The latest turns of a conversation as text for a new leader on another runtime. Empty when
/// there is nothing to carry.
fn carryover_text(turns: &[Value]) -> String {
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
        "[Context from Agent Planet] This conversation continues in a new session (the user switched the leader to another model and runtime).\nEarlier turns, oldest first. Files in the workspace already reflect any changes made during them:\n<previous_conversation>\n{}\n</previous_conversation>\nContinue from here with the request below.",
        entries.join("\n\n")
    )
}

impl Teams {
    /// The team, as long as its leader is the same and nobody stopped it meanwhile.
    fn same_leader(&self, before: &Team) -> anyhow::Result<Team> {
        let team = self.require(&before.id)?;
        let same = team.leader_id == before.leader_id
            && team.stop_version == before.stop_version
            && !self.closing();
        if !same {
            bail!(CHANGED_MEANWHILE);
        }
        Ok(team)
    }

    /// The old leader's conversation, as the windows read it.
    async fn leader_turns(&self, kind: LeaderKind, task: &str) -> anyhow::Result<Vec<Value>> {
        let app = self.app()?;
        Ok(match kind {
            LeaderKind::Terminal => {
                let (read, _) = app.claude.conversation(task, None, 0, None).await?;
                read.turns
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<_, _>>()?
            }
            LeaderKind::Thread => {
                let mut found = app.tasks.get(task).await?;
                serde_json::from_value(found["turns"].take())?
            }
            LeaderKind::Codex => app.gp.runner.turns(task)?,
            LeaderKind::Agy => app.agy_tasks.turns(task)?,
        })
    }

    /// Ends the old terminal leader, which must be at rest: nothing of it still works,
    /// and the user typed nothing since `typed`.
    async fn end_terminal_leader(&self, task: &str, typed: Option<i64>) -> anyhow::Result<()> {
        let app = self.app()?;
        let at_rest = app.claude.status(task).filter(|status| {
            status.activity == Activity::Idle
                && Some(status.user_input_ms) == typed
                && status.background == 0
        });
        let Some(status) = at_rest else {
            bail!("元のリーダーがまだ作業中か入力中です");
        };
        if status.state != RunState::Running {
            return Ok(());
        }
        app.claude.stop(task)?;
        let running = || {
            let status = app.claude.status(task);
            status.is_some_and(|status| status.state == RunState::Running)
        };
        let deadline = tokio::time::Instant::now() + STOP_LIMIT;
        while running() {
            if tokio::time::Instant::now() >= deadline {
                bail!("元のリーダーの終了を確認できません");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// Makes the new leader of `target`; nothing is sent to it yet.
    async fn make_leader(
        &self,
        before: &Team,
        target: &str,
        effort: &str,
    ) -> anyhow::Result<(String, LeaderKind)> {
        let app = self.app()?;
        let team = self.same_leader(before)?;
        let mark = json!({ "id": team.id, "role": "leader" });
        if let Some(model) = target.strip_prefix("claude:") {
            let cleared = app.claude.clear_leader(&team.workspace).await?;
            self.same_leader(before)?;
            let made = app.claude.create(TerminalTask {
                workspace: team.workspace.clone(),
                model: Some(chosen(model)),
                effort: Some(chosen(effort)),
                team: Some((mark, cleared)),
                ..TerminalTask::default()
            })?;
            let title = Some(SWITCHED_TITLE);
            if let Err(error) = app.claude.update(&made.id, title, None, None) {
                tracing::warn!("cannot name the new leader: {error:#}");
            }
            return Ok((made.id, LeaderKind::Terminal));
        }
        if let Some(model) = target.strip_prefix(crate::agy::PREFIX) {
            if let Some(reason) = app
                .agy
                .unusable(model)
                .or_else(|| app.agy.credits_refusal())
            {
                bail!(reason);
            }
            // As the team's first AGY leader (`lead_with_agy`); its tools are given before
            // it is first sent anything.
            let mode = match team.settings().leader_bypass {
                true => ad_claude::agy_tasks::FULL_ACCESS,
                false => "default",
            };
            let made = app.agy_tasks.create(ad_claude::agy_tasks::NewTask {
                workspace: team.workspace.clone(),
                model: Some(model.to_string()),
                mode: Some(mode.into()),
                team: Some(mark),
                ..Default::default()
            })?;
            let id = made["id"]
                .as_str()
                .context("AGY タスクを作れませんでした")?
                .to_string();
            let title = ad_claude::agy_tasks::Patch {
                title: Some(SWITCHED_TITLE.into()),
                ..Default::default()
            };
            if let Err(error) = app.agy_tasks.update(&id, title).await {
                tracing::warn!("cannot name the new leader: {error:#}");
            }
            return Ok((id, LeaderKind::Agy));
        }
        let mode = match team.settings().leader_bypass {
            true => PermissionMode::FullAccess,
            false => PermissionMode::WorkspaceWrite,
        };
        let task = OwnedTask {
            workspace: team.workspace.clone(),
            model: target.to_string(),
            effort: effort.to_string(),
            mode,
            tool_mode: team.tool_mode(),
            mark: ("team", mark),
        };
        let made = app.tasks.create_owned(task, SWITCHED_TITLE).await?;
        Ok((made, LeaderKind::Thread))
    }

    async fn drop_leader(&self, kind: LeaderKind, task: &str) {
        let Ok(app) = self.app() else { return };
        let removed = match kind {
            LeaderKind::Terminal => app.claude.remove(task).map(|_| ()),
            LeaderKind::Agy => app.agy_tasks.remove(task).await,
            _ => app.tasks.remove(task).await,
        };
        if let Err(error) = removed {
            tracing::warn!("cannot remove the leader that did not take over: {error:#}");
        }
    }

    async fn archive_leader(&self, kind: LeaderKind, task: &str) -> anyhow::Result<()> {
        let app = self.app()?;
        match kind {
            LeaderKind::Terminal => {
                app.claude.update(task, None, Some(true), None)?;
            }
            LeaderKind::Agy => {
                let archive = ad_claude::agy_tasks::Patch {
                    archived: Some(true),
                    ..Default::default()
                };
                app.agy_tasks.update(task, archive).await?;
                // Without the team's server its agy closes now, and a new one could not
                // reach the team's tools even before their grant is gone.
                let unmounted = ad_claude::agy_tasks::Patch {
                    mcp_servers: Some(Vec::new()),
                    ..Default::default()
                };
                if let Err(error) = app.agy_tasks.update(task, unmounted).await {
                    tracing::warn!("cannot take the team's tools from the old leader: {error:#}");
                }
            }
            _ => {
                let archive = Changes {
                    archived: Some(true),
                    ..Changes::default()
                };
                app.tasks.update(task, archive).await?;
            }
        }
        Ok(())
    }

    /// A new leader on another runtime. The team is marked as switching meanwhile.
    async fn replace_leader(
        self: &Arc<Self>,
        before: &Team,
        target: &str,
        effort: &str,
    ) -> anyhow::Result<()> {
        let app = self.app()?;
        let team_id = before.id.as_str();
        let (old, old_kind) = (before.leader_id.as_str(), before.leader_kind);
        let typed = app.claude.status(old).map(|status| status.user_input_ms);
        let turns = self.leader_turns(old_kind, old).await?;
        self.same_leader(before)?;
        let history = carryover_text(&turns);
        // Two leaders never run the team at once.
        match old_kind {
            LeaderKind::Terminal => self.end_terminal_leader(old, typed).await?,
            LeaderKind::Agy if app.agy_tasks.running(old) => bail!("リーダーはまだ作業中です"),
            _ if app.tasks.running(old) => bail!("リーダーはまだ作業中です"),
            _ => {}
        }
        let (new, kind) = self.make_leader(before, target, effort).await?;
        // Asked again: a message sent just before the switch began may have started a turn.
        let working = match old_kind {
            LeaderKind::Agy => app.agy_tasks.running(old),
            LeaderKind::Thread => app.tasks.running(old),
            LeaderKind::Terminal | LeaderKind::Codex => false,
        };
        if working {
            self.drop_leader(kind, &new).await;
            bail!("リーダーはまだ作業中です");
        }
        let kept = {
            let mut state = self.lock();
            state
                .team_mut(team_id)
                .filter(|team| team.leader_id == old && team.stop_version == before.stop_version)
                .map(|team| {
                    let prev_error = team.leader_switch_error.take();
                    team.retired_leaders.push(RetiredLeader {
                        id: old.to_string(),
                        kind: old_kind,
                    });
                    team.leader_id = new.clone();
                    team.leader_kind = kind;
                    prev_error
                })
        };
        let Some(prev_error) = kept else {
            self.drop_leader(kind, &new).await;
            bail!(CHANGED_MEANWHILE);
        };
        if let Err(error) = self.write().await {
            if let Some(team) = self.lock().team_mut(team_id) {
                team.leader_id = old.to_string();
                team.leader_kind = old_kind;
                team.retired_leaders.retain(|entry| entry.id != old);
                team.leader_switch_error = prev_error;
            }
            self.drop_leader(kind, &new).await;
            return Err(error.context("切り替えを保存できませんでした"));
        }
        self.emit(team_id);
        // The old AGY leader's task stays, without the team's tools.
        let grant = match old_kind {
            LeaderKind::Agy => self.lock().codex_mounts.remove(old),
            _ => None,
        };
        if let Some(grant) = grant {
            app.builtin_mcp.http.revoke(&grant);
        }
        // Made before it led: the windows learn now whose leader it is.
        if kind == LeaderKind::Agy
            && let Some(mut task) = app.agy_tasks.get(&new)
        {
            self.decorate_agy(&mut task);
            app.hub.broadcast("agyTask", json!({ "task": task }));
        }
        self.archive_leader(old_kind, old).await?;
        let current = || {
            let same = self.team(team_id).is_some_and(|team| {
                team.leader_id == new && team.stop_version == before.stop_version
            });
            match same && !self.closing() {
                true => Ok(()),
                false => Err(anyhow!(STOPPED_MEANWHILE)),
            }
        };
        current()?;
        if !history.is_empty() {
            let prompt = format!("{history}\n\n{AFTER_USER_CHANGE}");
            self.preset_guard(&before.workspace, Some(&new))?;
            match kind {
                LeaderKind::Terminal => app.claude.send_app_message(&new, &prompt).await?,
                LeaderKind::Agy => {
                    self.mount_agy_leader(&self.require(team_id)?).await?;
                    current()?;
                    app.agy_tasks.send(&new, &prompt, Vec::new(), "")?;
                }
                _ => {
                    app.tasks.send_from_app(&new, prompt, Vec::new()).await?;
                    // A task takes its title from its first message.
                    let title = Changes {
                        title: Some(SWITCHED_TITLE.into()),
                        ..Changes::default()
                    };
                    app.tasks.update(&new, title).await?;
                }
            }
        }
        {
            let mut state = self.lock();
            state.working_leaders.remove(team_id);
            if let Some(team) = state.team_mut(team_id) {
                team.leader_switch_pending = false;
            }
        }
        self.save().await;
        self.emit(team_id);
        Ok(())
    }

    /// The user picked another leader in the team's panel.
    pub(super) async fn change_leader_model(
        self: &Arc<Self>,
        team_id: &str,
        model: &str,
        effort: Option<&str>,
        auth: Option<&Confirmation>,
    ) -> anyhow::Result<()> {
        let team = self.require(team_id)?;
        let effort = effort.unwrap_or_default();
        if model.is_empty() || model.len() > 1000 || effort.len() > 100 {
            bail!("リーダーのモデルが不正です");
        }
        if team.is_retired_eco() {
            bail!(super::RETIRED_ECO);
        }
        if team.leader_kind == LeaderKind::Codex || model.starts_with("codex:") {
            bail!("Codexのリーダーはまだ変更できません");
        }
        let app = self.app()?;
        let agy_model = model.strip_prefix(crate::agy::PREFIX);
        let effort = match agy_model {
            // AGY's reasoning level is part of its model's ID.
            Some(id) => {
                if let Some(reason) = app.agy.unusable(id).or_else(|| app.agy.credits_refusal()) {
                    bail!(reason);
                }
                ""
            }
            None => {
                // `claude:` is Claude Code's own default model.
                if model != "claude:" && validate_model(&app, model).is_err() {
                    bail!("リーダーのモデルを選び直してください");
                }
                if !effort.is_empty()
                    && let Some(levels) = worker_levels(&app.team_catalog(), model)
                    && !levels.iter().any(|level| level == effort)
                {
                    bail!("リーダーの推論レベルを選び直してください");
                }
                effort
            }
        };
        {
            let state = self.lock();
            if state.switching.contains(team_id) || team.leader_switch_pending {
                bail!(SWITCHING);
            }
            if state.delivering.contains_key(team_id) {
                bail!("リーダーへ報告を渡している途中です。終わってから変更してください");
            }
        }
        let claude_model = model.strip_prefix("claude:");
        if claude_model.is_some()
            && let Some(confirmation) = auth
        {
            let folder = std::path::Path::new(&team.workspace);
            self.confirm_claude(folder, confirmation, Some(team_id))
                .await?;
        }
        match (team.leader_kind, claude_model, agy_model) {
            (LeaderKind::Terminal, Some(model), _) => {
                let (model, effort) = (Some(chosen(model)), Some(chosen(effort)));
                app.claude
                    .configure(&team.leader_id, None, model, effort, None)
                    .await?;
                return Ok(());
            }
            // Its next agy opens on the model and goes on with the conversation.
            (LeaderKind::Agy, _, Some(model)) => {
                if app.agy_tasks.running(&team.leader_id) {
                    bail!("リーダーが作業中です。終わってから変更してください");
                }
                let patch = ad_claude::agy_tasks::Patch {
                    model: Some(model.to_string()),
                    ..Default::default()
                };
                app.agy_tasks.update(&team.leader_id, patch).await?;
                return Ok(());
            }
            (LeaderKind::Thread, None, None) => {
                let changes = Changes {
                    model: Some(model.to_string()),
                    effort: Some(effort.to_string()),
                    ..Changes::default()
                };
                app.tasks.update(&team.leader_id, changes).await?;
                return Ok(());
            }
            _ => {}
        }
        let team = self.require(team_id)?;
        if !self.lock().switching.insert(team_id.to_string()) {
            bail!(SWITCHING);
        }
        if let Some(entry) = self.lock().team_mut(team_id) {
            entry.leader_switch_pending = true;
        }
        self.save().await;
        let replaced = self.replace_leader(&team, model, effort).await;
        if let Err(error) = &replaced
            && let Some(entry) = self.lock().team_mut(team_id)
        {
            entry.leader_switch_pending = false;
            // If the new leader was already saved before failing (e.g. excerpt delivery failed),
            // hold queued reports until the user checks the leader's state.
            if entry.leader_id != team.leader_id {
                entry.leader_switch_error = Some(error.to_string());
            }
        }
        self.lock().switching.remove(team_id);
        self.save().await;
        self.emit(team_id);
        self.pump(team_id);
        replaced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(user: &str, status: &str, items: Value) -> Value {
        json!({ "id": "t", "status": status, "user": { "text": user }, "items": items })
    }

    #[test]
    fn a_missing_level_falls_to_medium_or_below() {
        let levels = |list: &[&str]| list.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(workflow_effort("high", None), "high");
        assert_eq!(workflow_effort("", None), "medium");
        assert_eq!(workflow_effort("", Some(&[])), "");
        assert_eq!(workflow_effort("", Some(&levels(&["low", "high"]))), "low");
        assert_eq!(
            workflow_effort("", Some(&levels(&["xhigh", "high", "persistent"]))),
            "high"
        );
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
}
