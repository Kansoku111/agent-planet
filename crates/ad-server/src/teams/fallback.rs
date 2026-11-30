//! The leader's usage-limit fallback and the user's change of leader (the old teams.js
//! `#startLeaderFallback`, `changeLeader`).
//!
//! The leader keeps its conversation: only an ordinary leader can move, to another model of
//! this app's own agent. Moving to or from Claude Code or Codex needs a new leader in
//! another runtime, which is not here yet.

use std::sync::Arc;

use ad_config::model_value::parse_model_value;
use anyhow::{Context as _, bail};
use futures::FutureExt as _;

use super::model::{LeaderKind, Route, Team};
use super::{Teams, tools};
use crate::tasks::Changes;
use crate::tasks::owner::TurnEnded;

const RESELECTED: &str = "実行中にモデルまたは推論レベルが変更されたため、自動切り替えしません。選択と作業状態を確認してください。";
const RECOVERY: &str = "[Agent Desk] 利用上限のため指定されたモデルへ切り替えました。途中の作業を続けてください。変更済みのファイルや実行済み・完了が不明な外部操作を確認し、重複実行しないでください。\n\n直前の入力:\n";
const NO_CLAUDE_LEADER: &str = "Claude Code のリーダーにはまだ対応していません";
const CHANGED_MEANWHILE: &str = "リーダーの状態が変わったため切り替えを中止しました";

/// Reasoning levels from the lowest (web/shared/workflow-effort.js).
const ORDER: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(super) fn is_usage_limit(text: &str) -> bool {
    crate::tasks::fallback::is_limit_text(text)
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
    parse_model_value(model).map(|(provider, _)| provider)
}

/// The first of the team's routes at another provider than the leader's.
pub(super) fn choose_route<'a>(routes: &'a [Route], current: &str) -> Option<&'a Route> {
    let current = provider_of(current)?;
    routes
        .iter()
        .find(|route| provider_of(&route.model).is_some_and(|provider| provider != current))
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
        // A Claude Code target is taken as chosen; switching to it is not possible yet,
        // and the switch says so when it comes to that.
        if target.starts_with("claude:") {
            return Ok(effort.to_string());
        }
        let app = self.app()?;
        if !app.setup.offers(target) {
            bail!("フォールバック先のモデルを選び直してください");
        }
        let catalog = app.catalog();
        let levels = tools::levels_in(&catalog, target);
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
        team.leader_fallback_error = Some(match is_usage_limit(error) {
            true => "切り替え先も利用上限に達しました".into(),
            false => shown
                .unwrap_or("切り替え先でエラーが発生しました")
                .to_string(),
        });
    }

    /// As [`Teams::start_fallback`] for a Claude Code leader's failed turn.
    pub(super) fn start_terminal_fallback(self: &Arc<Self>, _team_id: &str, _error: &str) -> bool {
        false
    }

    /// Whether a leader's failed turn leads to the fallback the user chose.
    pub(super) fn start_fallback(self: &Arc<Self>, team_id: &str, ended: &TurnEnded) -> bool {
        let Some(team) = self.team(team_id) else {
            return false;
        };
        let error = ended
            .raw_error
            .as_deref()
            .or(ended.error.as_deref())
            .unwrap_or_default();
        let settings = team.settings();
        let routes = team
            .usage_fallback_routes
            .as_ref()
            .filter(|routes| !routes.is_empty());
        if team.leader_fallback_used
            || team.stopped
            || self.closing()
            || !is_usage_limit(error)
            || (settings.leader_fallback.is_empty() && routes.is_none())
            || self.lock().switching.contains(team_id)
        {
            return false;
        }
        let Ok(app) = self.app() else { return false };
        let source = app.tasks.model_of(&team.leader_id).unwrap_or_default();
        if ended.reselected || source != ended.model {
            if let Some(team) = self.lock().team_mut(team_id) {
                team.leader_fallback_error = Some(RESELECTED.into());
            }
            return false;
        }
        let mut target = (settings.leader_fallback, settings.fallback_effort);
        if let Some(routes) = &team.usage_fallback_routes {
            let Some(route) = choose_route(routes, &source) else {
                return false;
            };
            target = (route.model.clone(), route.effort.clone());
        }
        if target.0.is_empty() {
            return false;
        }
        {
            let mut state = self.lock();
            if !state.switching.insert(team_id.to_string()) {
                return false;
            }
        }
        let teams = self.clone();
        let (id, ended) = (team_id.to_string(), ended.clone());
        tokio::spawn(
            async move {
                if let Err(error) = teams.switch_leader(&id, &ended, &source, target).await {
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

    /// The team as long as its leader, and what the leader runs on, are as they were.
    fn still(&self, before: &Team, model: &str) -> anyhow::Result<Team> {
        let app = self.app()?;
        let team = self.require(&before.id)?;
        let same = team.leader_id == before.leader_id
            && team.stop_version == before.stop_version
            && !self.closing()
            && !app.tasks.running(&team.leader_id)
            && app.tasks.model_of(&team.leader_id).as_deref() == Some(model);
        if !same {
            bail!(CHANGED_MEANWHILE);
        }
        Ok(team)
    }

    async fn switch_leader(
        self: &Arc<Self>,
        team_id: &str,
        ended: &TurnEnded,
        source: &str,
        (target, effort): (String, String),
    ) -> anyhow::Result<()> {
        let team = self.require(team_id)?;
        self.still(&team, source)?;
        let effort = self.check_fallback(team.leader_kind, &target, &effort)?;
        if target.starts_with("claude:") {
            bail!(NO_CLAUDE_LEADER);
        }
        {
            let mut state = self.lock();
            let entry = state.team_mut(team_id).context(super::NOT_FOUND)?;
            if !entry.config.is_object() {
                entry.config = serde_json::json!({});
            }
            entry.config["leaderFallback"] = target.as_str().into();
            entry.config["fallbackEffort"] = effort.as_str().into();
            entry.leader_fallback_pending = true;
            // Spent as soon as it starts: a switch cut off is never made a second time.
            entry.leader_fallback_used = true;
        }
        self.changed(team_id).await;
        self.still(&team, source)?;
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
        app.tasks
            .send_from_app(
                &team.leader_id,
                format!("{RECOVERY}{}", ended.user_text),
                ended.user_images.clone(),
            )
            .await?;
        {
            let mut state = self.lock();
            state.working_leaders.remove(team_id);
            if let Some(entry) = state.team_mut(team_id) {
                entry.leader_fallback_pending = false;
            }
        }
        Ok(())
    }

    /// The user picked another leader in the team's panel.
    pub(super) async fn change_leader_model(
        self: &Arc<Self>,
        team_id: &str,
        model: &str,
        effort: Option<&str>,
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
        if team.leader_kind == LeaderKind::Terminal || model.starts_with("claude:") {
            bail!(NO_CLAUDE_LEADER);
        }
        let app = self.app()?;
        if !app.setup.offers(model) {
            bail!("リーダーのモデルを選び直してください");
        }
        let catalog = app.catalog();
        if !effort.is_empty()
            && let Some(levels) = tools::levels_in(&catalog, model)
            && !levels.iter().any(|level| level == effort)
        {
            bail!("リーダーの推論レベルを選び直してください");
        }
        {
            let state = self.lock();
            if state.switching.contains(team_id) || team.leader_fallback_pending {
                bail!("リーダーの切り替え中です");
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
        app.tasks
            .update(
                &team.leader_id,
                Changes {
                    model: Some(model.to_string()),
                    effort: Some(effort.to_string()),
                    ..Changes::default()
                },
            )
            .await?;
        Ok(())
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
}
