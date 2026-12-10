//! The leader's usage-limit fallback and the user's change of leader (the old teams.js
//! `#startLeaderFallback`, `#replaceLeader` and `changeLeader`).
//!
//! Within one runtime the leader keeps its conversation: an ordinary leader takes another
//! model, a Claude Code leader is started again on it, an AGY leader's next agy opens on it.
//! Moving between runtimes (an ordinary task, Claude Code, AGY), or on a usage limit of a
//! Claude Code or AGY leader, makes a new leader, given an excerpt of the old one's
//! conversation; the old one stays, archived, and does not run the team again. Codex leaders
//! are not moved, as in the old app. A fallback goes only to a model the user chose, and never
//! to AGY (`crate::agy`).

use std::sync::Arc;
use std::time::Duration;

use ad_claude::auth::Confirmation;
use ad_claude::hooks::Activity;
use ad_claude::manager::{NewTask as TerminalTask, RunState};
use ad_config::model_value::parse_model_value;
use ad_core::PermissionMode;
use anyhow::{Context as _, anyhow, bail};
use futures::FutureExt as _;
use serde_json::{Value, json};

use super::model::{LeaderKind, RetiredLeader, Route, Team};
use super::{Teams, tools};
use crate::presets::{validate_model, worker_levels};
use crate::tasks::owner::{OwnedTask, TurnEnded};
use crate::tasks::{Changes, carryover_text};

const RESELECTED: &str = "実行中にモデルまたは推論レベルが変更されたため、自動切り替えしません。選択と作業状態を確認してください。";
const RECOVERY: &str = "[Agent Desk] 利用上限のため指定されたモデルへ切り替えました。途中の作業を続けてください。変更済みのファイルや実行済み・完了が不明な外部操作を確認し、重複実行しないでください。\n\n直前の入力:\n";
const AFTER_USER_CHANGE: &str = "[Agent Desk] ユーザーがリーダーをあなたに切り替えました。上記の会話は前のリーダーとの抜粋です。チームの状態を確認し、終わっていない依頼があれば続け、なければ次の報告や指示を待ってください。変更済みファイルを確認し、実行済みまたは完了が不明な外部操作を繰り返さないでください。過去の画像は自動では引き継がれません。";
const AFTER_LIMIT: &str = "[Agent Desk] 利用上限のためリーダーが切り替わりました。上記の会話は抜粋です。チームの状態を確認して途中の依頼を続けてください。変更済みファイルを確認し、実行済みまたは完了が不明な外部操作を繰り返さないでください。過去の画像は自動では引き継がれません。";
/// Why the excerpt says the conversation moved (see `carryover_text`).
const CARRIED_FOR: &str = "the model and runtime changed after a usage limit";
const CHANGED_MEANWHILE: &str = "リーダーの状態が変わったため切り替えを中止しました";
const NO_HISTORY: &str = "会話を引き継げないため切り替えを中止しました";
const STOPPED_MEANWHILE: &str = "切り替え中にチームが停止しました";
const SWITCHED_TITLE: &str = "リーダー（切り替え後）";
pub(super) const SWITCHING: &str = "リーダーの切り替え中です";
/// How long the old terminal leader has to end.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// Reasoning levels from the lowest (web/shared/workflow-effort.js).
const ORDER: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(super) fn is_usage_limit(text: &str) -> bool {
    crate::tasks::fallback::is_limit_text(text)
}

/// Whether a leader of `kind` failed on a usage limit: AGY's own words for an AGY leader, the
/// ordinary tasks' for the others (as a task of their own would read it).
fn leader_limit(kind: LeaderKind, text: &str) -> bool {
    match kind {
        LeaderKind::Agy => crate::agy::is_limit_text(text),
        _ => is_usage_limit(text),
    }
}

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

/// Who answers, and is paid for, a model: Claude Code and the Anthropic API are separate
/// sign-in and billing routes.
fn provider_of(model: &str) -> Option<String> {
    if model.starts_with("claude:") {
        return Some("claude-code".into());
    }
    if model.starts_with(crate::agy::PREFIX) {
        return Some("agy".into());
    }
    parse_model_value(model).map(|(provider, _)| provider)
}

/// The first of the team's routes at another provider than the leader's.
pub(super) fn choose_route<'a>(routes: &'a [Route], current: &str) -> Option<&'a Route> {
    let current = provider_of(current)?;
    routes
        .iter()
        .find(|route| provider_of(&route.model).is_some_and(|provider| provider != current))
}

/// A part of a Claude Code choice; empty is Claude Code's own default.
fn chosen(value: &str) -> Option<String> {
    Some(value.to_string()).filter(|value| !value.is_empty())
}

impl Teams {
    /// Checks a fallback target before it is chosen or taken; the reasoning level to use.
    pub(super) fn check_fallback(
        &self,
        leader_kind: LeaderKind,
        target: &str,
        effort: &str,
    ) -> anyhow::Result<String> {
        if leader_kind == LeaderKind::Codex || target.starts_with("codex:") {
            bail!("Codexリーダーのフォールバックはまだ利用できません");
        }
        // An AGY leader may leave on a usage limit; nothing is moved to AGY (`crate::agy`).
        if target.starts_with(crate::agy::PREFIX) {
            bail!("Antigravity はフォールバック先にできません");
        }
        let app = self.app()?;
        if validate_model(&app, target).is_err() {
            bail!("フォールバック先のモデルを選び直してください");
        }
        let levels = worker_levels(&app.team_catalog(), target);
        let effort = workflow_effort(effort, levels.as_deref());
        if !tools::effort_supported(&effort, levels.as_deref()) {
            bail!("フォールバック先の推論レベルを選び直してください");
        }
        Ok(effort)
    }

    /// The leader's model as a fallback names it.
    pub(super) fn leader_model(&self, team: &Team) -> Option<String> {
        let app = self.app().ok()?;
        match team.leader_kind {
            LeaderKind::Terminal => {
                let task = app.claude.summary(&team.leader_id).ok()?;
                Some(format!("claude:{}", task.model.unwrap_or_default()))
            }
            LeaderKind::Codex => {
                let model = app.gp.runner.meta(&team.leader_id)?.model?;
                Some(format!("codex:{model}"))
            }
            LeaderKind::Thread => app.tasks.model_of(&team.leader_id),
            LeaderKind::Agy => {
                let model = app.agy_tasks.meta(&team.leader_id)?.model;
                Some(format!(
                    "{}{}",
                    crate::agy::PREFIX,
                    model.unwrap_or_default()
                ))
            }
        }
    }

    /// A leader that moved once failed again: the user is told why.
    pub(super) fn note_fallback_failed(&self, team_id: &str, error: &str, shown: Option<&str>) {
        let mut state = self.lock();
        let Some(team) = state
            .team_mut(team_id)
            .filter(|team| team.leader_fallback_used)
        else {
            return;
        };
        team.leader_fallback_error = Some(match leader_limit(team.leader_kind, error) {
            true => "切り替え先も利用上限に達しました".into(),
            false => shown
                .unwrap_or("切り替え先でエラーが発生しました")
                .to_string(),
        });
    }

    /// The team, when its leader's failure on `error` may move it: once, on a usage limit,
    /// to a fallback the user chose.
    fn fallback_due(&self, team_id: &str, error: &str) -> Option<Team> {
        let team = self.team(team_id)?;
        let chosen = !team.settings().leader_fallback.is_empty()
            || team
                .usage_fallback_routes
                .as_ref()
                .is_some_and(|routes| !routes.is_empty());
        let due = chosen
            && !team.leader_fallback_used
            && !team.stopped
            && !self.closing()
            && leader_limit(team.leader_kind, error)
            && !self.lock().switching.contains(team_id);
        due.then_some(team)
    }

    /// Whether an ordinary leader's failed turn leads to the fallback the user chose.
    pub(super) fn start_fallback(self: &Arc<Self>, team_id: &str, ended: &TurnEnded) -> bool {
        let error = ended
            .raw_error
            .as_deref()
            .or(ended.error.as_deref())
            .unwrap_or_default();
        let Some(team) = self.fallback_due(team_id, error) else {
            return false;
        };
        let source = self.leader_model(&team).unwrap_or_default();
        if ended.reselected || source != ended.model {
            if let Some(team) = self.lock().team_mut(team_id) {
                team.leader_fallback_error = Some(RESELECTED.into());
            }
            return false;
        }
        self.begin_fallback(team, source, Some(ended.clone()))
    }

    /// As [`Teams::start_fallback`] for a Claude Code or AGY leader's failed turn: one that
    /// gives way to a new leader.
    pub(super) fn start_replacing_fallback(self: &Arc<Self>, team_id: &str, error: &str) -> bool {
        let Some(team) = self.fallback_due(team_id, error) else {
            return false;
        };
        let Some(source) = self.leader_model(&team) else {
            return false;
        };
        self.begin_fallback(team, source, None)
    }

    fn begin_fallback(
        self: &Arc<Self>,
        team: Team,
        source: String,
        ended: Option<TurnEnded>,
    ) -> bool {
        let settings = team.settings();
        let mut target = (settings.leader_fallback, settings.fallback_effort);
        if let Some(routes) = &team.usage_fallback_routes {
            let Some(route) = choose_route(routes, &source) else {
                return false;
            };
            target = (route.model.clone(), route.effort.clone());
        }
        if target.0.is_empty() || !self.lock().switching.insert(team.id.clone()) {
            return false;
        }
        let teams = self.clone();
        let id = team.id;
        tokio::spawn(
            async move {
                if let Err(error) = teams.switch_leader(&id, &source, ended, target).await {
                    tracing::warn!("team {id}: the leader's fallback failed: {error:#}");
                    if let Some(team) = teams.lock().team_mut(&id) {
                        team.leader_fallback_pending = false;
                        team.leader_fallback_error = Some(format!("{error:#}"));
                    }
                }
                teams.lock().switching.remove(&id);
                teams.changed(&id).await;
                teams.pump(&id);
            }
            .boxed(),
        );
        true
    }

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

    /// As [`Teams::same_leader`], and an ordinary or AGY leader still waits, on `model`.
    fn still(&self, before: &Team, model: &str) -> anyhow::Result<Team> {
        let team = self.same_leader(before)?;
        let app = self.app()?;
        let busy = match team.leader_kind {
            LeaderKind::Thread => app.tasks.running(&team.leader_id),
            LeaderKind::Agy => app.agy_tasks.running(&team.leader_id),
            LeaderKind::Terminal | LeaderKind::Codex => return Ok(team),
        };
        if busy || self.leader_model(&team).as_deref() != Some(model) {
            bail!(CHANGED_MEANWHILE);
        }
        Ok(team)
    }

    async fn switch_leader(
        self: &Arc<Self>,
        team_id: &str,
        source: &str,
        ended: Option<TurnEnded>,
        (target, effort): (String, String),
    ) -> anyhow::Result<()> {
        let team = self.require(team_id)?;
        self.still(&team, source)?;
        let effort = self.check_fallback(team.leader_kind, &target, &effort)?;
        // A runtime that keeps its own conversation gives way to a new leader.
        let replaced = matches!(team.leader_kind, LeaderKind::Terminal | LeaderKind::Agy)
            || target.starts_with("claude:");
        {
            let mut state = self.lock();
            let entry = state.team_mut(team_id).context(super::NOT_FOUND)?;
            if !entry.config.is_object() {
                entry.config = json!({});
            }
            entry.config["leaderFallback"] = target.as_str().into();
            entry.config["fallbackEffort"] = effort.as_str().into();
            entry.leader_fallback_pending = true;
            // Spent as soon as the model changes: a switch cut off is never made a second
            // time. A new leader spends it once it took over.
            entry.leader_fallback_used |= !replaced;
        }
        self.changed(team_id).await;
        self.still(&team, source)?;
        if replaced {
            return self.replace_leader(&team, &target, &effort, false).await;
        }
        let ended = ended.context(CHANGED_MEANWHILE)?;
        let app = self.app()?;
        app.tasks
            .update(
                &team.leader_id,
                Changes {
                    model: Some(target.clone()),
                    effort: Some(effort),
                    ..Changes::default()
                },
            )
            .await?;
        self.still(&team, &target)?;
        // The user's own message stays theirs for the goal; a report stays the app's.
        let (text, images) = (format!("{RECOVERY}{}", ended.user_text), ended.user_images);
        match ended.from_app {
            true => {
                app.tasks
                    .send_from_app(&team.leader_id, text, images)
                    .await?
            }
            false => {
                app.tasks
                    .send_again_for_user(&team.leader_id, text, images)
                    .await?
            }
        };
        {
            let mut state = self.lock();
            state.working_leaders.remove(team_id);
            if let Some(entry) = state.team_mut(team_id) {
                entry.leader_fallback_pending = false;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------- a new leader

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

    /// A new leader, for the user's choice of another runtime (`manual`) or after a usage
    /// limit. The team is marked as switching meanwhile.
    async fn replace_leader(
        self: &Arc<Self>,
        before: &Team,
        target: &str,
        effort: &str,
        manual: bool,
    ) -> anyhow::Result<()> {
        let app = self.app()?;
        let team_id = before.id.as_str();
        let (old, old_kind) = (before.leader_id.as_str(), before.leader_kind);
        let typed = app.claude.status(old).map(|status| status.user_input_ms);
        let turns = self.leader_turns(old_kind, old).await?;
        self.same_leader(before)?;
        let why = match manual {
            true => "the user switched the leader to another model and runtime",
            false => "the leader model and runtime changed after a usage limit",
        };
        let history = carryover_text(&turns).replace(CARRIED_FOR, why);
        // Only a usage limit needs the interrupted work carried over; the user may switch
        // a leader asked nothing yet.
        if history.is_empty() && !manual {
            bail!(NO_HISTORY);
        }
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
                    let kept = (
                        team.leader_fallback_used,
                        team.leader_fallback_error.clone(),
                    );
                    team.retired_leaders.push(RetiredLeader {
                        id: old.to_string(),
                        kind: old_kind,
                    });
                    team.leader_id = new.clone();
                    team.leader_kind = kind;
                    // The user's new leader settles a fallback that failed, and leaves
                    // the fallback itself for later.
                    match manual {
                        true => team.leader_fallback_error = None,
                        // A fallback cut off before kept its error; this one took over.
                        false => {
                            team.leader_fallback_used = true;
                            team.leader_fallback_error = None;
                        }
                    }
                    kept
                })
        };
        let Some((used, failed)) = kept else {
            self.drop_leader(kind, &new).await;
            bail!(CHANGED_MEANWHILE);
        };
        if let Err(error) = self.write().await {
            if let Some(team) = self.lock().team_mut(team_id) {
                team.leader_id = old.to_string();
                team.leader_kind = old_kind;
                team.retired_leaders.retain(|entry| entry.id != old);
                team.leader_fallback_used = used;
                team.leader_fallback_error = failed;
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
            let note = match manual {
                true => AFTER_USER_CHANGE,
                false => AFTER_LIMIT,
            };
            let prompt = format!("{history}\n\n{note}");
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
                team.leader_fallback_pending = false;
            }
        }
        self.save().await;
        self.emit(team_id);
        Ok(())
    }

    // ------------------------------------------------------------- the user's choice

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
            if state.switching.contains(team_id) || team.leader_fallback_pending {
                bail!(SWITCHING);
            }
            if state.delivering.contains_key(team_id) {
                bail!("リーダーへ報告を渡している途中です。終わってから変更してください");
            }
        }
        if !team.shared_fallback_policy
            && !team.leader_fallback_used
            && team.settings().leader_fallback == model
        {
            bail!("フォールバック先と同じモデルはリーダーにできません");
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
        if let Some(team) = self.lock().team_mut(team_id) {
            team.leader_fallback_pending = true;
        }
        self.save().await;
        let replaced = self.replace_leader(&team, model, effort, true).await;
        if replaced.is_err()
            && let Some(team) = self.lock().team_mut(team_id)
        {
            team.leader_fallback_pending = false;
        }
        self.lock().switching.remove(team_id);
        self.save().await;
        self.pump(team_id);
        replaced
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_level_falls_to_medium_or_below() {
        let levels = |list: &[&str]| list.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(workflow_effort("high", None), "high");
        assert_eq!(workflow_effort("", None), "medium");
        assert_eq!(workflow_effort("", Some(&[])), "");
        assert_eq!(workflow_effort("", Some(&levels(&["low", "high"]))), "low");
        assert_eq!(
            workflow_effort("", Some(&levels(&["xhigh", "high"]))),
            "high"
        );
    }

    #[test]
    fn each_leader_reads_a_usage_limit_in_its_own_words() {
        let agy = "You've reached your quota limit. Resets 3h.";
        let ordinary = "You've hit your usage limit.";
        assert!(leader_limit(LeaderKind::Agy, agy));
        assert!(!leader_limit(LeaderKind::Agy, ordinary));
        assert!(leader_limit(LeaderKind::Thread, ordinary));
        assert!(!leader_limit(LeaderKind::Thread, agy));
        assert!(!leader_limit(
            LeaderKind::Thread,
            "Monthly usage limit reached"
        ));
    }

    #[test]
    fn the_excerpt_names_why_the_leader_moved() {
        let turns = [json!({ "user": { "text": "q" }, "status": "done", "items": [] })];
        assert!(carryover_text(&turns).contains(CARRIED_FOR));
    }
}
