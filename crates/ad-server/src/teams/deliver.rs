//! Reports to the leader: what a member reports is queued, gathered and handed to the leader
//! when it can take them (the old teams.js from `#report` on). What the teams hear from
//! their members' tasks is in `events`, approvals in `approvals`, the automatic resume in
//! `resume`.

use std::collections::HashSet;
use std::sync::Arc;

use ad_builtin_mcp::team::SERVER_NAME;
use ad_codex::runner::Patch;
use anyhow::bail;
use futures::FutureExt as _;
use serde_json::Map;

use super::model::{LeaderKind, QueueItem, Report, Team};
use super::prompts;
use super::{Delivery, Teams, now_ms, report, tools};
use crate::gp;

/// How much of a report goes to the leader at once; the rest waits for `read_report`.
const REPORT_PREVIEW: usize = 1000;
/// How much reports handed over together hold.
const BATCH_CHARS: usize = 6000;
const REPORT_KEEP: usize = 40_000;
const REPORTS_KEPT: usize = 6;

/// A CLI leader's call to the team may start a child, which takes a while.
pub(super) const TOOL_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// The leader started a turn of its own, or its settings are being changed, between the idle
/// check and the hand-over: the reports wait for it to end instead of counting as
/// undeliverable.
/// AGY names an MCP server's tools its own way.
const AGY_TOOLS: &str = "In Antigravity, the team tools named `mcp__agent-team__<tool>` above are the tools of your MCP server `agent-team`, under the names Antigravity gives them.";

fn is_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<crate::tasks::Busy>()
            || cause.is::<ad_codex::runner::Busy>()
            || cause.is::<ad_claude::agy_tasks::Busy>()
    })
}

/// What a queued report carries besides its text.
#[derive(Clone, Debug, Default)]
pub(super) struct Extra {
    pub unasked: bool,
    pub by_user: bool,
    pub no_task: bool,
    pub approval_id: Option<String>,
}

impl Extra {
    pub fn no_task() -> Extra {
        Extra {
            no_task: true,
            ..Extra::default()
        }
    }
}

/// How much longer the waiting reports hold for those of children still working.
fn gather_wait(team: &Team, gather: std::time::Duration, now: u64) -> std::time::Duration {
    let zero = std::time::Duration::ZERO;
    // A child held up on an approval, or word from Agent Planet itself, goes at once.
    if gather.is_zero()
        || team
            .queue
            .iter()
            .any(|item| item.kind == "approval" || item.child_id.is_none())
    {
        return zero;
    }
    if size_of(&team.queue) >= BATCH_CHARS {
        return zero;
    }
    let queued: HashSet<&str> = team
        .queue
        .iter()
        .filter_map(|item| item.child_id.as_deref())
        .collect();
    let working = team
        .children
        .iter()
        .any(|child| !child.closed && !queued.contains(child.id.as_str()) && child.awaiting);
    let Some(oldest) = team
        .queue
        .iter()
        .map(|item| item.at)
        .min()
        .filter(|_| working)
    else {
        return zero;
    };
    let until = oldest.saturating_add(gather.as_millis() as u64);
    std::time::Duration::from_millis(until.saturating_sub(now))
}

fn size_of(items: &[QueueItem]) -> usize {
    items.iter().map(|item| item.text.chars().count()).sum()
}

/// What goes to the leader next: the first item waiting, and with batched reports those
/// after it that fit one message.
fn take(queue: &mut Vec<QueueItem>, batch: bool) -> Vec<QueueItem> {
    if queue.is_empty() {
        return Vec::new();
    }
    let mut items = vec![queue.remove(0)];
    let mut size = size_of(&items);
    while batch && !queue.is_empty() {
        let next = size + queue[0].text.chars().count();
        if next > BATCH_CHARS {
            break;
        }
        size = next;
        items.push(queue.remove(0));
    }
    items
}

impl Teams {
    // ------------------------------------------------------------- reports

    /// Keeps a child's report and queues it for the leader.
    pub(super) fn report(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        kind: &str,
        text: &str,
        extra: Extra,
    ) {
        let body = match text.trim() {
            "" => "（返答の本文はありませんでした）",
            body => body,
        };
        let at = now_ms();
        let length = body.chars().count();
        {
            let mut state = self.lock();
            let Some(team) = state.team_mut(team_id) else {
                return;
            };
            let Some(child) = team.child_mut(child_id) else {
                return;
            };
            if kind != "approval" {
                child.reports.push(Report {
                    at,
                    kind: kind.to_string(),
                    text: prompts::clip(body, REPORT_KEEP),
                    truncated: Some(length > REPORT_KEEP),
                    extra: Map::new(),
                });
                let old = child.reports.len().saturating_sub(REPORTS_KEPT);
                child.reports.drain(..old);
            }
            child.updated_at = at;
            // An approval's call is already cut to what the leader is shown, with a note.
            let preview = kind != "approval" && length > REPORT_PREVIEW;
            let text = match preview {
                true => prompts::clip(body, REPORT_PREVIEW),
                false => body.to_string(),
            };
            let mut item = QueueItem::new(Some(child_id), kind, at, text);
            item.truncated = Some(length > REPORT_KEEP);
            item.preview = Some(preview);
            item.unasked = extra.unasked;
            item.by_user = extra.by_user;
            item.no_task = extra.no_task;
            item.approval_id = extra.approval_id;
            team.queue.push(item);
            team.updated_at = at;
        }
        self.save_soon();
        self.emit(team_id);
        self.pump(team_id);
    }

    /// Word from Agent Planet itself to the leader.
    pub(super) fn notice(self: &Arc<Self>, team_id: &str, text: String) {
        if let Some(team) = self.lock().team_mut(team_id) {
            team.queue
                .push(QueueItem::new(None, "notice", now_ms(), text));
        }
        self.save_soon();
        self.emit(team_id);
        self.pump(team_id);
    }

    /// Whether the leader could take a message now.
    fn leader_idle(&self, team: &Team) -> bool {
        let Ok(app) = self.app() else { return false };
        match team.leader_kind {
            LeaderKind::Thread => {
                app.tasks.exists(&team.leader_id) && !app.tasks.running(&team.leader_id)
            }
            LeaderKind::Codex => {
                app.gp.runner.get(&team.leader_id).is_some()
                    && !app.gp.runner.running(&team.leader_id)
            }
            LeaderKind::Agy => {
                app.agy_tasks.get(&team.leader_id).is_some()
                    && !app.agy_tasks.running(&team.leader_id)
            }
            // Pumped apart: what it takes depends on how its terminal is.
            LeaderKind::Terminal => false,
        }
    }

    /// Hands the next reports to the leader when it can take them.
    pub(super) fn pump(self: &Arc<Self>, team_id: &str) {
        if self.closing() {
            return;
        }
        let Some(team) = self.team(team_id) else {
            return;
        };
        if team.is_retired_eco() || team.delivery_failed || team.leader_switch_error.is_some() {
            return;
        }
        if team.leader_kind == LeaderKind::Terminal {
            return self.pump_terminal(team_id);
        }
        if !self.leader_idle(&team) || !self.reports_ready(team_id) {
            return;
        }
        let Some((items, _, version)) = self.take_delivery(team_id) else {
            return;
        };
        self.emit(team_id);
        tokio::spawn(self.clone().deliver(team_id.to_string(), items, version));
    }

    fn batches_reports(&self) -> bool {
        self.app()
            .is_ok_and(|app| app.backend.settings.get().agent_teams.batch_reports)
    }

    /// Whether reports wait that can go now: nothing is being handed over or switched,
    /// and with batched reports no more are gathered first (then it is pumped again).
    pub(super) fn reports_ready(self: &Arc<Self>, team_id: &str) -> bool {
        let gather = match self.batches_reports() {
            true => self.timing().gather,
            false => std::time::Duration::ZERO,
        };
        let wait = {
            let mut state = self.lock();
            if state.delivering.contains_key(team_id) || state.switching.contains(team_id) {
                return false;
            }
            let open: HashSet<String> = state
                .approvals
                .iter()
                .map(|approval| approval.id.clone())
                .collect();
            let Some(team) = state.team_mut(team_id) else {
                return false;
            };
            // An approval decided while it waited needs no message any more.
            team.queue.retain(|item| {
                item.kind != "approval"
                    || item
                        .approval_id
                        .as_ref()
                        .is_some_and(|id| open.contains(id))
            });
            if team.queue.is_empty() {
                return false;
            }
            gather_wait(team, gather, now_ms())
        };
        if !wait.is_zero() {
            self.pump_later(team_id, wait);
        }
        wait.is_zero()
    }

    /// Takes the next reports off the queue, marked as being handed over: the reports,
    /// the delivery's number and the team's stop version.
    pub(super) fn take_delivery(&self, team_id: &str) -> Option<(Vec<QueueItem>, u64, u64)> {
        let batch = self.batches_reports();
        let mut state = self.lock();
        if state.delivering.contains_key(team_id) || state.switching.contains(team_id) {
            return None;
        }
        state.next_delivery += 1;
        let number = state.next_delivery;
        let team = state.team_mut(team_id)?;
        let items = take(&mut team.queue, batch);
        if items.is_empty() {
            return None;
        }
        let version = team.stop_version;
        let delivery = Delivery {
            items: items.clone(),
            number,
            since: now_ms() as i64,
            sent: false,
            entered: false,
        };
        state.delivering.insert(team_id.to_string(), delivery);
        Some((items, number, version))
    }

    fn deliver(
        self: Arc<Self>,
        team_id: String,
        items: Vec<QueueItem>,
        version: u64,
    ) -> futures::future::BoxFuture<'static, ()> {
        async move {
            // Saved first, with what is being handed over at the head of the queue. A failed
            // save is logged and the hand-over goes on: holding the reports back would not
            // keep them any safer, and the leader would not get them.
            self.save().await;
            let result = self.hand_to_leader(&team_id, &items, version).await;
            let mut busy = false;
            {
                let mut state = self.lock();
                let handing = state.delivering.remove(&team_id);
                if let Some(team) = state.team_mut(&team_id) {
                    match &result {
                        Ok(()) => team.delivery_failed = false,
                        Err(error) => {
                            if let Some(mut delivery) = handing {
                                delivery.items.append(&mut team.queue);
                                team.queue = delivery.items;
                            }
                            // The user got there first: it goes once the leader is idle.
                            busy = is_busy(error);
                            if !busy {
                                team.delivery_failed = true;
                                tracing::warn!(
                                    "team {team_id}: could not hand the leader a report: {error:#}"
                                );
                            }
                        }
                    }
                }
            }
            self.changed(&team_id).await;
            if busy {
                self.pump_later(&team_id, self.timing().retry);
            } else if result.is_ok() {
                self.pump(&team_id);
            }
        }
        .boxed()
    }

    async fn hand_to_leader(
        self: &Arc<Self>,
        team_id: &str,
        items: &[QueueItem],
        version: u64,
    ) -> anyhow::Result<()> {
        let guard = super::children::Guard {
            team_id: team_id.to_string(),
            version,
        };
        guard.check(self)?;
        let team = self.require(team_id)?;
        let app = self.app()?;
        let catalog = app.team_catalog();
        let message = report::reports_message(&team, items, &|child| self.label(child, &catalog));
        match team.leader_kind {
            LeaderKind::Thread => {
                app.tasks
                    .send_from_app(&team.leader_id, message, Vec::new())
                    .await?;
            }
            LeaderKind::Codex => {
                self.mount_codex_leader(&team).await?;
                guard.check(self)?;
                self.preset_guard(&team.workspace, Some(&team.leader_id))?;
                // Not `send`: a turn the user started in the meantime would take the reports as
                // more instructions. Started as a turn of their own, they wait for it instead.
                app.gp
                    .runner
                    .run_to_start(&team.leader_id, &message, Vec::new(), "")
                    .await?;
            }
            LeaderKind::Agy => {
                self.mount_agy_leader(&team).await?;
                guard.check(self)?;
                self.preset_guard(&team.workspace, Some(&team.leader_id))?;
                // A turn of its own: one the user started meanwhile refuses it as busy, and it
                // goes once that one ends.
                app.agy_tasks
                    .send(&team.leader_id, &message, Vec::new(), "")?;
            }
            LeaderKind::Terminal => bail!("端末のリーダーには入力欄から渡します"),
        }
        Ok(())
    }

    /// Gives an AGY leader the team's tools, as an MCP server of its ACP session, and the
    /// leader's instructions. As for a Codex leader, the grant ends with the app.
    pub(super) async fn mount_agy_leader(self: &Arc<Self>, team: &Team) -> anyhow::Result<()> {
        let _mounting = self.mounting.lock().await;
        if !self.leads(team) {
            bail!(super::SWITCHED_AWAY);
        }
        if self.lock().codex_mounts.contains_key(&team.leader_id) {
            return Ok(());
        }
        let app = self.app()?;
        let server = tools::server(self.weak(), &team.id, None);
        let (grant, spec) = app.builtin_mcp.grant(SERVER_NAME, server)?;
        let instructions = format!("{}\n\n{AGY_TOOLS}", self.leader_prompt(team, false));
        let updated = app
            .agy_tasks
            .update(
                &team.leader_id,
                ad_claude::agy_tasks::Patch {
                    instructions: Some(instructions),
                    mcp_servers: Some(vec![crate::agy_tasks::mcp_entry(&spec)]),
                    ..Default::default()
                },
            )
            .await;
        if let Err(error) = updated {
            app.builtin_mcp.http.revoke(&grant.id);
            return Err(error);
        }
        let mut state = self.lock();
        // The leader moved on while this was given: the grant would outlive its leader.
        if !state
            .team(&team.id)
            .is_some_and(|now| now.leader_id == team.leader_id)
        {
            drop(state);
            app.builtin_mcp.http.revoke(&grant.id);
            bail!(super::SWITCHED_AWAY);
        }
        if let Some(old) = state.codex_mounts.insert(team.leader_id.clone(), grant.id) {
            app.builtin_mcp.http.revoke(&old);
        }
        Ok(())
    }

    /// Whether `team`'s leader is still the team's.
    fn leads(&self, team: &Team) -> bool {
        self.team(&team.id)
            .is_some_and(|now| now.leader_id == team.leader_id)
    }

    /// Refuses a message to an AGY task that led a team and leads it no more, and to a team's
    /// leader while the team switches leaders: two leaders never run a team at once.
    pub fn guard_agy_send(&self, task_id: &str) -> anyhow::Result<()> {
        let mark = self
            .app()?
            .agy_tasks
            .meta(task_id)
            .and_then(|meta| meta.team);
        let Some(mark) = mark.filter(|mark| mark["role"] == "leader") else {
            return Ok(());
        };
        let state = self.lock();
        let Some(team) = mark["id"].as_str().and_then(|id| state.team(id)) else {
            return Ok(());
        };
        if team.retired_leaders.iter().any(|entry| entry.id == task_id) {
            bail!(super::SWITCHED_AWAY);
        }
        if state.switching.contains(&team.id) {
            bail!(super::leader_switch::SWITCHING);
        }
        if team.leader_id != task_id {
            bail!(super::SWITCHED_AWAY);
        }
        Ok(())
    }

    /// Before the user's own message to an AGY task: a leader needs its tools first, and a
    /// leader the team moved away from does not run it again.
    pub async fn prepare_agy(self: &Arc<Self>, task_id: &str) -> anyhow::Result<()> {
        self.guard_agy_send(task_id)?;
        let team = {
            let state = self.lock();
            match state.by_task(task_id) {
                Some((id, None)) => state.team(&id).cloned(),
                _ => None,
            }
        };
        let Some(team) = team.filter(|team| team.leader_kind == LeaderKind::Agy) else {
            return Ok(());
        };
        self.mount_agy_leader(&team).await
    }

    /// Gives a Codex leader the team's tools. Their grant ends with the app, and a task's
    /// record keeps no request header, so they are set again after a restart.
    pub(super) async fn mount_codex_leader(self: &Arc<Self>, team: &Team) -> anyhow::Result<()> {
        let _mounting = self.mounting.lock().await;
        if self.lock().codex_mounts.contains_key(&team.leader_id) {
            return Ok(());
        }
        let app = self.app()?;
        let server = tools::server(self.weak(), &team.id, None);
        let (grant, spec) = app.builtin_mcp.grant(SERVER_NAME, server)?;
        let mut servers = Map::new();
        servers.insert(
            SERVER_NAME.to_string(),
            gp::codex_mcp_entry(&spec.with_tool_timeout(TOOL_LIMIT)),
        );
        let images =
            gp::grant_image_server(&app, team.workspace.clone().into()).unwrap_or_else(|error| {
                tracing::warn!("a Codex leader starts without image generation: {error:#}");
                None
            });
        let mut image_grant = None;
        if let Some((grant, spec)) = images {
            servers.insert(spec.name.clone(), gp::codex_mcp_entry(&spec));
            image_grant = Some(grant.id);
        }
        let updated = app
            .gp
            .runner
            .update(
                &team.leader_id,
                Patch {
                    instructions: Some(self.leader_prompt(team, true)),
                    mcp_servers: Some(servers),
                    ..Patch::default()
                },
            )
            .await;
        if let Err(error) = updated {
            app.builtin_mcp.http.revoke(&grant.id);
            if let Some(id) = image_grant {
                app.builtin_mcp.http.revoke(&id);
            }
            return Err(error);
        }
        let mut state = self.lock();
        if let Some(old) = state.codex_mounts.insert(team.leader_id.clone(), grant.id) {
            app.builtin_mcp.http.revoke(&old);
        }
        if let Some(id) = image_grant
            && let Some(old) = state.child_grants.insert(team.leader_id.clone(), id)
        {
            app.builtin_mcp.http.revoke(&old);
        }
        Ok(())
    }

    /// Before the user's own message to a Codex task: a leader needs its tools first.
    pub async fn prepare_codex(self: &Arc<Self>, task_id: &str) -> anyhow::Result<()> {
        let team = {
            let state = self.lock();
            match state.by_task(task_id) {
                Some((id, None)) => state.team(&id).cloned(),
                _ => None,
            }
        };
        let Some(team) = team.filter(|team| team.leader_kind == LeaderKind::Codex) else {
            return Ok(());
        };
        if team.is_retired_eco() {
            bail!(super::RETIRED_ECO);
        }
        self.mount_codex_leader(&team).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_leader_is_told_by_type_whatever_the_text() {
        assert!(is_busy(&anyhow::Error::new(crate::tasks::Busy)));
        assert!(is_busy(
            &anyhow::Error::new(ad_codex::runner::Busy::Settings).context("送れません")
        ));
        assert!(is_busy(
            &anyhow::Error::new(ad_claude::agy_tasks::Busy).context("送れません")
        ));
        assert!(!is_busy(&anyhow::anyhow!("このタスクはまだ作業中です")));
    }

    #[test]
    fn reports_batch_up_to_the_limit() {
        let item = |size: usize| QueueItem::new(Some("c"), "report", 0, "x".repeat(size));
        let mut queue = vec![item(5000), item(900), item(200)];
        assert_eq!(take(&mut queue, true).len(), 2);
        assert_eq!(queue.len(), 1);
        let mut queue = vec![item(1), item(1)];
        assert_eq!(take(&mut queue, false).len(), 1);
    }
}
