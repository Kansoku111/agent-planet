//! Reading an agent team for its side chat: a bounded status with every member's work,
//! progress and reports, the leader's conversation, and one member's conversation on demand.
//!
//! Nothing here sends anything to the team or changes its tasks. The status is built from a
//! copy of the team and read-only views of its tasks, so a side chat can ask while any member
//! works.

use ad_claude::hooks::Activity;
use ad_core::clip;
use anyhow::{Context as _, bail};
use serde_json::Value;

use super::Teams;
use super::model::{Child, ChildKind, LeaderKind, Team};
use crate::app::App;
use crate::tasks::{TeamChatMember, TeamChatSource, TeamChatState};

/// The longest team status one question carries.
const OVERVIEW_BUDGET: usize = 16_000;
/// How much of one report the status carries; the full conversation is read on demand.
const REPORT_CLIP: usize = 800;
const REPORT_COUNT: usize = 2;
const FALLBACK_TITLE: &str = "エージェントチーム";

fn kind_name(kind: ChildKind) -> &'static str {
    match kind {
        ChildKind::Thread => "thread",
        ChildKind::Agent => "agent",
        ChildKind::Codex => "codex",
    }
}

impl Teams {
    /// The team's leader title, or a fallback while the leader's record is unavailable.
    fn leader_title(&self, app: &App, team: &Team) -> String {
        let title = match team.leader_kind {
            LeaderKind::Thread => app.tasks.record(&team.leader_id).map(|leader| leader.title),
            LeaderKind::Codex => app
                .gp
                .runner
                .meta(&team.leader_id)
                .map(|leader| leader.title),
            LeaderKind::Agy => app
                .agy_tasks
                .meta(&team.leader_id)
                .map(|leader| leader.title),
            LeaderKind::Terminal => app
                .claude
                .summary(&team.leader_id)
                .ok()
                .map(|leader| leader.title),
        };
        title
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| FALLBACK_TITLE.to_string())
    }

    fn leader_model_text(&self, app: &App, team: &Team) -> String {
        match team.leader_kind {
            LeaderKind::Thread => app.tasks.record(&team.leader_id).map_or_else(
                || "model: (leader not loaded)".into(),
                |leader| {
                    let model = leader.model.unwrap_or_else(|| "(not set)".into());
                    let effort = match leader.effort.trim() {
                        "" => "default",
                        effort => effort,
                    };
                    format!("model: {model}; effort: {effort}")
                },
            ),
            LeaderKind::Codex => app.gp.runner.meta(&team.leader_id).map_or_else(
                || "model: (leader not loaded)".into(),
                |leader| {
                    format!(
                        "model: {}; effort: {}",
                        leader.model.as_deref().unwrap_or("(default)"),
                        leader.effort.as_deref().unwrap_or("default")
                    )
                },
            ),
            LeaderKind::Agy => app.agy_tasks.meta(&team.leader_id).map_or_else(
                || "model: (leader not loaded)".into(),
                |leader| {
                    format!(
                        "model: {}",
                        leader.model.as_deref().unwrap_or("AGY default")
                    )
                },
            ),
            LeaderKind::Terminal => app.claude.summary(&team.leader_id).map_or_else(
                |_| "model: (leader not loaded)".into(),
                |leader| {
                    let model = leader
                        .model_in_use
                        .or(leader.model)
                        .unwrap_or_else(|| "Claude Code default".into());
                    format!("model: {model}")
                },
            ),
        }
    }

    /// The team's title, workspace and starting model for a new side chat.
    pub fn side_chat_source(&self, id: &str) -> Option<TeamChatSource> {
        let team = self.team(id)?;
        let app = self.app().ok()?;
        let settings = app.backend.settings.get();
        let title = self.leader_title(&app, &team);
        let (model, effort) = match team.leader_kind {
            LeaderKind::Thread => match app.tasks.record(&team.leader_id) {
                Some(leader) => (
                    leader
                        .model
                        .filter(|model| !model.is_empty())
                        .or_else(|| settings.default_model.clone()),
                    Some(leader.effort.clone())
                        .filter(|effort| !effort.is_empty())
                        .or_else(|| Some(settings.default_effort.clone())),
                ),
                None => (
                    settings.default_model.clone(),
                    Some(settings.default_effort.clone()),
                ),
            },
            // A team side chat runs on this app's own agent whichever runtime leads the
            // team, so another runtime's leader model cannot be its starting model.
            _ => (
                settings.default_model.clone(),
                Some(settings.default_effort.clone()),
            ),
        };
        Some(TeamChatSource {
            title,
            workspace: team.workspace,
            model,
            effort: effort.filter(|effort| !effort.is_empty()),
        })
    }

    async fn side_chat_leader_turns(
        &self,
        app: &App,
        team: &Team,
    ) -> anyhow::Result<(Vec<Value>, bool)> {
        let leader = &team.leader_id;
        match team.leader_kind {
            LeaderKind::Thread => {
                let found = app.tasks.get(leader).await?;
                let turns = serde_json::from_value(found["turns"].clone())?;
                Ok((turns, app.tasks.running(leader)))
            }
            LeaderKind::Codex => Ok((app.gp.runner.turns(leader)?, app.gp.runner.running(leader))),
            LeaderKind::Agy => Ok((app.agy_tasks.turns(leader)?, app.agy_tasks.running(leader))),
            LeaderKind::Terminal => {
                let (snapshot, _) = app.claude.conversation(leader, None, 0, None).await?;
                let turns = snapshot
                    .turns
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<Result<_, _>>()?;
                let running = app
                    .claude
                    .status(leader)
                    .is_some_and(|status| status.activity == Activity::Running);
                Ok((turns, running))
            }
        }
    }

    /// The bounded status of the team, and whether any child is working or waiting.
    fn side_chat_overview(
        &self,
        app: &App,
        team: &Team,
        title: &str,
        leader_running: bool,
    ) -> (String, bool) {
        let (approvals, delivering) = {
            let state = self.lock();
            (
                state
                    .approvals
                    .iter()
                    .filter(|approval| approval.team_id == team.id)
                    .count(),
                state.delivering.contains_key(&team.id),
            )
        };
        let leader_state = if leader_running { "running" } else { "idle" };
        let mut lines = vec![
            format!("Team: \"{title}\" (workspace: {})", team.workspace),
            format!(
                "Leader (member id \"leader\"): \"{title}\" — state: {leader_state}; {}",
                self.leader_model_text(app, team)
            ),
        ];
        let mut busy = leader_running || delivering;
        let child_lines: Vec<(String, bool)> = team
            .children
            .iter()
            .map(|child| self.side_chat_child_lines(child))
            .collect();
        let working = child_lines.iter().filter(|(_, active)| *active).count();
        busy |= working > 0;
        lines.push(format!(
            "Children: {} ({} working or waiting)",
            child_lines.len(),
            working
        ));
        let mut used = lines.join("\n").chars().count();
        let mut omitted = 0;
        for (index, (text, active)) in child_lines.iter().enumerate() {
            let length = text.chars().count();
            if used + length > OVERVIEW_BUDGET {
                omitted = child_lines.len() - index;
                break;
            }
            used += length;
            busy |= *active;
            lines.push(text.clone());
        }
        if omitted > 0 {
            lines.push(format!(
                "- ({omitted} more children omitted here; their ids are in the team's tasks)"
            ));
        }
        let delivery = if delivering {
            "delivering"
        } else if team.delivery_failed {
            "failed"
        } else if !team.queue.is_empty() {
            "waiting"
        } else {
            "idle"
        };
        let pending_asks = team.asks.iter().filter(|ask| !ask.done).count();
        lines.push(format!(
            "Reports to leader: {delivery}; queued reports: {}; approvals waiting: {approvals}; open questions: {pending_asks}",
            team.queue.len()
        ));
        (lines.join("\n"), busy)
    }

    fn side_chat_child_lines(&self, child: &Child) -> (String, bool) {
        let state = self.child_state(child);
        let active = matches!(state, "running" | "approval" | "resuming");
        let tag = child
            .tag
            .as_ref()
            .map(|tag| format!("; role (tag): \"{tag}\""))
            .unwrap_or_default();
        let mut extra = Vec::new();
        if child.awaiting {
            extra.push("awaiting report: yes".to_string());
        }
        if child.closed {
            extra.push("closed: yes".to_string());
        }
        if !child.pending.is_empty() {
            extra.push(format!("pending leader messages: {}", child.pending.len()));
        }
        if !child.followups.is_empty() {
            extra.push(format!("queued user follow-ups: {}", child.followups.len()));
        }
        extra.push(format!("reports: {}", child.reports.len()));
        let mut text = format!(
            "- child id \"{}\", name \"{}\", title \"{}\"{} — kind: {}; state: {state}; provider: {}; model: {}; effort: {}; {}",
            child.id,
            child.name,
            child.title,
            tag,
            kind_name(child.kind),
            child.provider,
            child.model,
            child.effort.as_deref().unwrap_or("default"),
            extra.join("; ")
        );
        for report in child.reports.iter().rev().take(REPORT_COUNT).rev() {
            let body = clip(&report.text, REPORT_CLIP);
            text.push_str(&format!("\n  report [{}]: {}", report.kind, body));
        }
        (text, active)
    }

    /// The team's current status and leader conversation.
    pub async fn side_chat_state(&self, id: &str) -> anyhow::Result<Option<TeamChatState>> {
        let Some(source) = self.side_chat_source(id) else {
            return Ok(None);
        };
        let Some(team) = self.team(id) else {
            return Ok(None);
        };
        let app = self.app()?;
        let (leader_turns, leader_running) = match self.side_chat_leader_turns(&app, &team).await {
            Ok(found) => found,
            Err(error) => {
                // The overview still describes the team while a leader's transcript is
                // unavailable (for example, just after its task was switched).
                tracing::warn!(
                    "cannot read a team leader's conversation for its side chat: {error:#}"
                );
                (Vec::new(), false)
            }
        };
        let (overview, busy) = self.side_chat_overview(&app, &team, &source.title, leader_running);
        Ok(Some(TeamChatState {
            title: source.title,
            workspace: source.workspace,
            model: source.model,
            effort: source.effort,
            overview,
            leader_turns,
            running: busy || leader_running,
        }))
    }

    /// One member's conversation for `team_conversation`.
    pub async fn side_chat_member(
        &self,
        team_id: &str,
        member: &str,
    ) -> anyhow::Result<Option<TeamChatMember>> {
        let Some(team) = self.team(team_id) else {
            return Ok(None);
        };
        let app = self.app()?;
        let wanted = member.trim();
        if wanted.eq_ignore_ascii_case("leader") || wanted == "リーダー" || wanted == team.leader_id
        {
            let (turns, _) = self.side_chat_leader_turns(&app, &team).await?;
            let title = self.leader_title(&app, &team);
            return Ok(Some(TeamChatMember {
                label: format!("the team leader (\"{title}\")"),
                turns,
            }));
        }
        let by_id = team
            .children
            .iter()
            .find(|child| child.id == wanted || child.task_id.as_deref() == Some(wanted));
        let by_name: Vec<&Child> = team
            .children
            .iter()
            .filter(|child| child.name.eq_ignore_ascii_case(wanted))
            .collect();
        let child = match by_id {
            Some(child) => child,
            None => match by_name.as_slice() {
                [child] => child,
                [] => {
                    let known: Vec<String> = team
                        .children
                        .iter()
                        .map(|child| format!("\"{}\" ({})", child.id, child.name))
                        .collect();
                    bail!(
                        "unknown team member \"{wanted}\": use \"leader\" or a child id ({})",
                        if known.is_empty() {
                            "the team has no children".into()
                        } else {
                            known.join(", ")
                        }
                    );
                }
                many => {
                    let ids: Vec<&str> = many.iter().map(|child| child.id.as_str()).collect();
                    bail!(
                        "more than one child is named \"{wanted}\": use a child id ({})",
                        ids.join(", ")
                    );
                }
            },
        };
        let task = child
            .task_id
            .as_deref()
            .with_context(|| format!("child \"{}\" has no conversation yet", child.name))?;
        let turns = match child.kind {
            ChildKind::Thread => {
                let found = app.tasks.get(task).await?;
                serde_json::from_value(found["turns"].clone())?
            }
            ChildKind::Codex => app.gp.runner.turns(task)?,
            ChildKind::Agent => self
                .claude
                .turns(task)
                .with_context(|| format!("child \"{}\" has no conversation yet", child.name))?,
        };
        let role = child
            .tag
            .as_ref()
            .map(|tag| format!(", role \"{tag}\""))
            .unwrap_or_default();
        Ok(Some(TeamChatMember {
            label: format!(
                "child \"{}\" (id \"{}\", title \"{}\"{})",
                child.name, child.id, child.title, role
            ),
            turns,
        }))
    }
}
