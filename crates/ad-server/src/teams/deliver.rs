//! Reports to the leader, what the teams hear from their members' tasks, approvals passed to
//! the leader, and the one automatic resume after a passing failure (the old teams.js from
//! `#report` on).

use std::collections::HashSet;
use std::sync::Arc;

use ad_builtin_mcp::team::SERVER_NAME;
use ad_claude::headless::RunnerEvent;
use ad_claude::transcript::TurnStatus as ClaudeStatus;
use ad_codex::runner::{Event as CodexEvent, Patch};
use anyhow::{Context as _, bail};
use futures::FutureExt as _;
use serde_json::{Map, json};

use super::children::resume_key;
use super::model::{ChildKind, LeaderKind, QueueItem, Report, Team};
use super::prompts::{self, describe_tool, question_text};
use super::{
    Approval, Asked, Delivery, RETIRED, Teams, Verdict, add_member_score, fallback, now_ms, report,
    retired_message, tools,
};
use crate::gp;
use crate::tasks::model::TurnStatus;
use crate::tasks::owner::{Heard, TurnEnded};

/// How much of a report goes to the leader at once; the rest waits for `read_report`.
const REPORT_PREVIEW: usize = 1000;
/// How much reports handed over together hold.
const BATCH_CHARS: usize = 6000;
const REPORT_KEEP: usize = 40_000;
const REPORTS_KEPT: usize = 6;

pub const RESUME_TEXT: &str = "[Agent Desk] 一時的なエラーで作業が止まったため、自動で再開しました。止まったところから続けてください。";
const BUSY: &str = "このタスクはまだ作業中です";
/// A CLI leader's call to the team may start a child, which takes a while.
pub(super) const TOOL_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// What a queued report carries besides its text.
#[derive(Clone, Debug, Default)]
pub(super) struct Extra {
    pub unasked: bool,
    pub by_user: bool,
    pub no_task: bool,
    pub approval_id: Option<String>,
    pub question: bool,
}

impl Extra {
    pub fn no_task() -> Extra {
        Extra {
            no_task: true,
            ..Extra::default()
        }
    }
}

/// Failures that pass by themselves, which one automatic resume may get past.
const PASSING: [&str; 33] = [
    "overloaded",
    "internal server error",
    "bad gateway",
    "service unavailable",
    "gateway timeout",
    "gateway time-out",
    "timed out",
    "timeout",
    "econnreset",
    "econnrefused",
    "etimedout",
    "eai_again",
    "enotfound",
    "socket hang up",
    "fetch failed",
    "network",
    "connection error",
    "connection reset",
    "connection closed",
    "connection refused",
    "connection lost",
    "stream did not complete",
    "stream interrupted",
    "stream disconnected",
    "stream ended",
    "websocket closed",
    "server_error",
    "error occurred while processing",
    "high demand",
    "at capacity",
    "premature close",
    "other side closed",
    "did not get a response",
];
/// Failures a resume cannot get past, even when they also sound passing.
const LASTING: [&str; 14] = [
    "rate limit",
    "rate_limit",
    "rate-limit",
    "ratelimit",
    "usage limit",
    "usage_limit",
    "limit reached",
    "quota",
    "上限",
    "credit",
    "billing",
    "insufficient",
    "invalid",
    "context",
];
const LASTING_MORE: [&str; 6] = [
    "unauthorized",
    "forbidden",
    "auth",
    "too long",
    "too large",
    "too big",
];

fn has_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == word)
}

/// Whether a failure is likely to be gone on a second try.
pub(super) fn transient(message: &str) -> bool {
    let text = message.to_lowercase();
    let passing = PASSING.iter().any(|sign| text.contains(sign))
        || [
            "500",
            "502",
            "503",
            "504",
            "529",
            "520",
            "521",
            "522",
            "523",
            "524",
            "terminated",
        ]
        .iter()
        .any(|word| has_word(&text, word));
    let lasting = LASTING
        .iter()
        .chain(LASTING_MORE.iter())
        .any(|sign| text.contains(sign))
        || ["429", "400", "401", "402", "403", "404"]
            .iter()
            .any(|word| has_word(&text, word));
    passing && !lasting
}

/// How much longer the waiting reports hold for those of children still working.
fn gather_wait(team: &Team, gather: std::time::Duration, now: u64) -> std::time::Duration {
    let zero = std::time::Duration::ZERO;
    // A child held up on an approval, or word from Agent Desk itself, goes at once.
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
            let mut item = QueueItem::new(
                Some(child_id),
                kind,
                at,
                prompts::clip(body, REPORT_PREVIEW),
            );
            item.truncated = Some(length > REPORT_KEEP);
            item.preview = Some(length > REPORT_PREVIEW);
            item.unasked = extra.unasked;
            item.by_user = extra.by_user;
            item.no_task = extra.no_task;
            item.approval_id = extra.approval_id;
            item.question = extra.question;
            team.queue.push(item);
            team.updated_at = at;
        }
        self.save_soon();
        self.emit(team_id);
        self.pump(team_id);
    }

    /// Word from Agent Desk itself to the leader.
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
        if team.is_retired_eco() || team.delivery_failed || team.leader_fallback_error.is_some() {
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
            // Saved first, with what is being handed over at the head of the queue.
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
                            busy = error.to_string() == BUSY;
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
        let catalog = app.catalog();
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
                app.gp
                    .runner
                    .send(&team.leader_id, &message, Vec::new())
                    .await?;
            }
            LeaderKind::Terminal => bail!("端末のリーダーには入力欄から渡します"),
        }
        Ok(())
    }

    /// Gives a Codex leader the team's tools. Their grant ends with the app, and a task's
    /// record keeps no request header, so they are set again after a restart.
    pub(super) async fn mount_codex_leader(self: &Arc<Self>, team: &Team) -> anyhow::Result<()> {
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

    // ------------------------------------------------------------- what the tasks report

    pub(super) async fn on_task(self: &Arc<Self>, heard: Heard) {
        match heard {
            Heard::UserWrote { thread_id } => self.user_wrote(&thread_id).await,
            Heard::Finished(ended) => self.on_thread_finished(*ended).await,
            Heard::ApprovalOpened {
                thread_id,
                request_id,
                tool,
                input,
            } => {
                let what = describe_tool(&tool, input.as_ref());
                self.open_approval(&thread_id, request_id, what.clone(), what, Asked::Call);
            }
            Heard::ApprovalsChanged { thread_id, open } => {
                self.drop_approvals(&thread_id, &open).await;
            }
            Heard::Removed { thread_id } => self.on_task_removed(&thread_id).await,
        }
    }

    /// The user's own message to a leader answers its questions.
    pub(crate) async fn user_wrote(self: &Arc<Self>, task_id: &str) {
        let team_id = {
            let mut state = self.lock();
            let Some((team_id, None)) = state.by_task(task_id) else {
                return;
            };
            state.working_leaders.remove(&team_id);
            if let Some(team) = state.team_mut(&team_id) {
                team.leader_fallback_error = None;
                for ask in &mut team.asks {
                    ask.done = true;
                }
            }
            team_id
        };
        self.changed(&team_id).await;
    }

    async fn on_thread_finished(self: &Arc<Self>, ended: TurnEnded) {
        let found = {
            let mut state = self.lock();
            let found = state.by_task(&ended.thread_id);
            if let Some((team_id, _)) = &found
                && let Some(score) = &ended.score
                && let Some(team) = state.team_mut(team_id)
            {
                add_member_score(
                    &mut team.score_members,
                    &ended.thread_id,
                    Some(score.clone()),
                );
            }
            found
        };
        let Some((team_id, child_id)) = found else {
            return;
        };
        let error_text = ended.raw_error.clone().or_else(|| ended.error.clone());
        let Some(child_id) = child_id else {
            let Some(team) = self.team(&team_id) else {
                return;
            };
            if team.leader_kind != LeaderKind::Thread {
                return;
            }
            if ended.status == TurnStatus::Error {
                if self.start_fallback(&team_id, &ended) {
                    self.lock().working_leaders.remove(&team_id);
                    self.save().await;
                    return;
                }
                let text = error_text.as_deref().unwrap_or_default();
                self.note_fallback_failed(&team_id, text, ended.error.as_deref());
            }
            self.on_leader_finished(&team_id).await;
            return;
        };
        let by_user = self.lock().user_stopped.remove(&child_id);
        // A task being removed reports nothing: its removal takes the child away. A turn
        // the app's end cut off stays awaited, so the restart reports it.
        if self.lock().removing_children.contains(&child_id)
            || (ended.status == TurnStatus::Cancelled && ended.closing)
        {
            return;
        }
        let status = match ended.status {
            TurnStatus::Error => "error",
            TurnStatus::Cancelled => "cancelled",
            _ => "done",
        };
        let failure = Failure {
            transient_text: error_text,
            shown: ended.error.clone(),
        };
        self.on_child_finished(
            &team_id,
            &child_id,
            status,
            &ended.answer,
            failure,
            "",
            by_user,
        )
        .await;
    }

    /// A child's finished turn goes to the leader: the work the leader sent, and also a
    /// turn the child started on its own while open or one the user asked for in it. A
    /// closed child's turns stay its own.
    #[allow(clippy::too_many_arguments)]
    async fn on_child_finished(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        status: &str,
        answer: &str,
        failure: Failure,
        note: &str,
        by_user: bool,
    ) {
        let Some(child) = self
            .team(team_id)
            .and_then(|team| team.child(child_id).cloned())
        else {
            return;
        };
        if child.awaiting || !child.closed {
            if status == "error"
                && self.resume_later(
                    team_id,
                    child_id,
                    failure.transient_text.as_deref().unwrap_or_default(),
                )
            {
                self.changed(team_id).await;
                return;
            }
            let mut extra = Extra {
                unasked: !child.awaiting,
                ..Extra::default()
            };
            let resumed = {
                let mut state = self.lock();
                match state.child_mut(team_id, child_id) {
                    Some(child) => {
                        child.awaiting = false;
                        std::mem::take(&mut child.resumed)
                    }
                    None => false,
                }
            };
            let resumed = if resumed && status == "error" {
                "（一時的なエラーのあと、Agent Desk が自動で 1 回再開しましたが、また止まりました）"
            } else {
                ""
            };
            let join = |parts: &[&str]| {
                parts
                    .iter()
                    .filter(|part| !part.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join("\n\n")
            };
            let shown = failure.shown.unwrap_or_default();
            match status {
                "error" => {
                    let text = join(&[resumed, &shown, answer, note]);
                    self.report(team_id, child_id, "error", &text, extra);
                }
                "cancelled" => {
                    extra.by_user = by_user;
                    self.report(team_id, child_id, "cancelled", answer, extra);
                }
                _ => {
                    let text = join(&[answer, note]);
                    self.report(team_id, child_id, "report", &text, extra);
                }
            }
        }
        self.flush_child(team_id, child_id).await;
        self.changed(team_id).await;
    }

    /// A leader's turn ended: the next report goes.
    pub(super) async fn on_leader_finished(self: &Arc<Self>, team_id: &str) {
        self.lock().working_leaders.remove(team_id);
        self.changed(team_id).await;
        self.pump(team_id);
    }

    // ------------------------------------------------------------- the one resume

    /// The leader's work stopped on a passing failure: the child goes on by itself once,
    /// and the leader hears nothing unless that fails too. False when this is not such a
    /// case.
    fn resume_later(self: &Arc<Self>, team_id: &str, child_id: &str, message: &str) -> bool {
        {
            let mut state = self.lock();
            let Some(child) = state.child_mut(team_id, child_id) else {
                return false;
            };
            if !child.awaiting
                || child.resumed
                || !child.pending.is_empty()
                || !child.followups.is_empty()
                || !transient(message)
            {
                return false;
            }
            child.resumed = true;
        }
        let delay = self.timing().resume_delay;
        tracing::info!(
            "team {team_id}: a child stopped on a passing error; going on in {} s",
            delay.as_secs()
        );
        let (team_id, child_id) = (team_id.to_string(), child_id.to_string());
        self.later(resume_key(&child_id), delay, move |teams| {
            async move { teams.resume(&team_id, &child_id).await }.boxed()
        });
        self.save_soon();
        true
    }

    async fn resume(self: Arc<Self>, team_id: &str, child_id: &str) {
        let Some(team) = self.team(team_id) else {
            return;
        };
        // Closed, removed, sent something else or restarted meanwhile: that stands.
        let Some(child) = team
            .child(child_id)
            .filter(|child| !child.closed && child.awaiting)
        else {
            return;
        };
        // A turn running now is the child's own: it is no automatic resume, so a later
        // passing failure gets one.
        if self.child_busy(child) {
            if let Some(child) = self.lock().child_mut(team_id, child_id) {
                child.resumed = false;
            }
            return;
        }
        let guard = self.guard_of(&team);
        let result = async {
            if RETIRED.contains(&child.provider.as_str()) {
                bail!(retired_message(&child.provider));
            }
            let task = child.task_id.clone().context("子のタスクがありません")?;
            let app = self.app()?;
            guard.check(&self)?;
            match child.kind {
                ChildKind::Thread => {
                    app.tasks
                        .send_from_app(&task, RESUME_TEXT.into(), Vec::new())
                        .await?;
                }
                ChildKind::Codex => {
                    self.preset_guard(&team.workspace, Some(&task))?;
                    app.gp.runner.send(&task, RESUME_TEXT, Vec::new()).await?;
                }
                ChildKind::Agent => self.run_agent(&team, child_id, RESUME_TEXT)?,
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(error) = result {
            if let Some(child) = self.lock().child_mut(team_id, child_id) {
                child.awaiting = false;
                child.resumed = false;
            }
            self.report(
                team_id,
                child_id,
                "error",
                &format!("一時的なエラーのあと、自動で再開できませんでした: {error:#}"),
                Extra::default(),
            );
        }
        self.emit(team_id);
    }

    // ------------------------------------------------------------- approvals

    /// A child asks for approval, or asks a question: the leader answers it with
    /// `approve`. `what` names it in one line; `body` is what the leader is told.
    fn open_approval(
        self: &Arc<Self>,
        task_id: &str,
        request_id: String,
        what: String,
        body: String,
        asked: Asked,
    ) {
        let question = matches!(asked, Asked::Question(_));
        let secret = asked.wants_secret();
        let (team_id, child_id, approval_id, name) =
            {
                let mut state = self.lock();
                let Some((team_id, Some(child_id))) = state.by_task(task_id) else {
                    return;
                };
                // Codex numbers its requests anew in each process: the task tells them apart.
                if state.approvals.iter().any(|approval| {
                    approval.task_id == task_id && approval.request_id == request_id
                }) {
                    return;
                }
                let id = uuid::Uuid::new_v4().to_string();
                state.approvals.push(Approval {
                    id: id.clone(),
                    team_id: team_id.clone(),
                    child_id: child_id.clone(),
                    task_id: task_id.to_string(),
                    request_id,
                    tool: what.clone(),
                    at: now_ms(),
                    asked,
                });
                let name = state
                    .team(&team_id)
                    .and_then(|team| team.child(&child_id))
                    .map(|child| child.name.clone())
                    .unwrap_or_default();
                (team_id, child_id, id, name)
            };
        // Only the user may answer for a secret value: they hear of it at once.
        if secret {
            let title = format!("子「{name}」が秘密の値を尋ねています: {what}");
            self.tell_user(&team_id, "approval-needed", &title);
        }
        // The task waits for an answer for good: when the leader does not give one in
        // time, the user hears of it.
        let wait = self.timing().approval_wait;
        let stuck = approval_id.clone();
        self.later(format!("approval:{approval_id}"), wait, move |teams| {
            async move { teams.stuck(&stuck) }.boxed()
        });
        self.report(
            &team_id,
            &child_id,
            "approval",
            &body,
            Extra {
                approval_id: Some(approval_id),
                question,
                ..Extra::default()
            },
        );
    }

    fn stuck(&self, approval_id: &str) {
        let (team_id, title) = {
            let state = self.lock();
            let Some(approval) = state.approvals.iter().find(|a| a.id == approval_id) else {
                return;
            };
            let name = state
                .team(&approval.team_id)
                .and_then(|team| team.child(&approval.child_id))
                .map(|child| child.name.clone())
                .unwrap_or_default();
            (
                approval.team_id.clone(),
                format!("子「{name}」: {}", approval.tool),
            )
        };
        self.tell_user(&team_id, "approval-needed", &title);
    }

    /// Answers a child's approval or question, for the leader or the user. An answer
    /// Codex does not take leaves the request waiting.
    pub(super) async fn settle(&self, approval_id: &str, verdict: Verdict) -> anyhow::Result<()> {
        let found = self
            .lock()
            .approvals
            .iter()
            .find(|approval| approval.id == approval_id)
            .cloned();
        let Some(approval) = found else {
            return Ok(());
        };
        let app = self.app()?;
        let allow = !matches!(verdict, Verdict::Deny);
        let answered = match (&approval.asked, verdict) {
            (Asked::Call, _) => {
                let option = if allow { "allow-once" } else { "reject-once" };
                app.tasks.respond(&approval.request_id, Some(option))
            }
            (Asked::CodexCall, _) => {
                let decision = if allow { "accept" } else { "decline" };
                app.gp
                    .runner
                    .respond_permission(&approval.task_id, &approval.request_id, decision)
            }
            (Asked::Question(_), Verdict::Allow) => {
                bail!("質問には、子の画面で答えるか、リーダーが回答を送ってください")
            }
            (Asked::Question(_), verdict) => {
                // Without answers Codex goes on as when the user closes the question.
                let answers = match verdict {
                    Verdict::Answer(answers) => answers,
                    _ => json!({}),
                };
                app.gp
                    .runner
                    .respond_user_input(&approval.task_id, &approval.request_id, &answers)
            }
        };
        if let Err(error) = answered {
            let waiting = approval.asked != Asked::Call
                && app
                    .gp
                    .runner
                    .pending_permissions(&approval.task_id)
                    .iter()
                    .any(|request| request["requestId"] == approval.request_id.as_str());
            if waiting {
                return Err(error);
            }
            tracing::debug!("a child's approval had already ended: {error:#}");
        }
        {
            let mut state = self.lock();
            state.approvals.retain(|a| a.id != approval_id);
            if let Some(team) = state.team_mut(&approval.team_id) {
                team.queue
                    .retain(|item| item.approval_id.as_deref() != Some(approval_id));
            }
        }
        self.cancel_timer(&format!("approval:{approval_id}"));
        self.changed(&approval.team_id).await;
        Ok(())
    }

    /// Takes back the approvals of a task that no longer wait: answered in its own view,
    /// or its turn ended.
    async fn drop_approvals(&self, task_id: &str, open: &[String]) {
        let dropped: Vec<Approval> = {
            let mut state = self.lock();
            let (dropped, kept): (Vec<Approval>, Vec<Approval>) =
                std::mem::take(&mut state.approvals)
                    .into_iter()
                    .partition(|approval| {
                        approval.task_id == task_id && !open.contains(&approval.request_id)
                    });
            state.approvals = kept;
            for approval in &dropped {
                if let Some(team) = state.team_mut(&approval.team_id) {
                    team.queue
                        .retain(|item| item.approval_id.as_deref() != Some(approval.id.as_str()));
                }
            }
            dropped
        };
        for approval in &dropped {
            self.cancel_timer(&format!("approval:{}", approval.id));
        }
        let team = self.lock().by_task(task_id).map(|(team, _)| team);
        match team {
            Some(team) if !dropped.is_empty() => self.changed(&team).await,
            Some(team) => self.emit(&team),
            None => {}
        }
    }

    /// A notice that the leader needs the user (`ask_user`), or that a child's approval
    /// waited too long for the leader.
    pub(super) fn tell_user(&self, team_id: &str, kind: &str, title: &str) {
        let (Ok(app), Some(team)) = (self.app(), self.team(team_id)) else {
            return;
        };
        let codex = team.leader_kind == LeaderKind::Codex;
        let mut notice = json!({
            "kind": kind, "codex": codex,
            "terminal": team.leader_kind == LeaderKind::Terminal,
            "threadId": team.leader_id, "title": title,
        });
        if codex {
            notice["taskId"] = team.leader_id.as_str().into();
            notice["status"] = "approval".into();
        }
        app.hub.broadcast("notify", notice);
    }

    // ------------------------------------------------------------- removal

    pub(super) async fn on_task_removed(self: &Arc<Self>, task_id: &str) {
        let Some((team_id, child_id)) = self.lock().by_task(task_id) else {
            return;
        };
        let Some(child_id) = child_id else {
            if let Err(error) = self.remove_team(&team_id).await {
                tracing::warn!("removing a team whose leader was removed: {error:#}");
            }
            return;
        };
        self.forget_child(&team_id, &child_id);
        self.changed(&team_id).await;
        if !self.lock().removing_children.contains(&child_id) {
            self.pump(&team_id);
        }
    }

    pub(super) fn forget_child(&self, team_id: &str, child_id: &str) {
        let approvals: Vec<String> = {
            let mut state = self.lock();
            let gone = state
                .approvals
                .iter()
                .filter(|approval| approval.child_id == child_id)
                .map(|approval| approval.id.clone())
                .collect();
            state
                .approvals
                .retain(|approval| approval.child_id != child_id);
            if let Some(team) = state.team_mut(team_id) {
                team.children.retain(|child| child.id != child_id);
                team.queue
                    .retain(|item| item.child_id.as_deref() != Some(child_id));
            }
            gone
        };
        for approval in approvals {
            self.cancel_timer(&format!("approval:{approval}"));
        }
        self.cancel_timer(&resume_key(child_id));
        let grant = self.lock().child_grants.remove(child_id);
        if let (Some(grant), Ok(app)) = (grant, self.app()) {
            app.builtin_mcp.http.revoke(&grant);
        }
    }

    // ------------------------------------------------------------- Codex and Claude

    pub(super) async fn on_codex(self: &Arc<Self>, event: CodexEvent) {
        match event {
            CodexEvent::Approval { task_id } => self.relay_codex(&task_id).await,
            // Answered in the child's own view, perhaps.
            CodexEvent::Task(task) => {
                if let Some(id) = task["id"].as_str() {
                    self.drop_codex_approvals(id).await;
                }
            }
            CodexEvent::Finished { task_id, status } => {
                self.drop_codex_approvals(&task_id).await;
                self.on_codex_finished(&task_id, status).await;
            }
            CodexEvent::Removed(task_id) => self.on_task_removed(&task_id).await,
            _ => {}
        }
    }

    /// A Codex child works with full access, so it seldom has anything to ask. What it
    /// asks anyway (a call to allow, or a question) goes to its leader, who answers.
    async fn relay_codex(self: &Arc<Self>, task_id: &str) {
        if !self.is_codex_child(task_id) {
            return;
        }
        let Ok(app) = self.app() else { return };
        for request in app.gp.runner.pending_permissions(task_id) {
            let Some(request_id) = request["requestId"].as_str() else {
                continue;
            };
            let (what, body, asked) = if request["kind"] == "user-input" {
                let questions = request["questions"].as_array().cloned().unwrap_or_default();
                let heads: Vec<&str> = questions
                    .iter()
                    .filter_map(|question| question["question"].as_str())
                    .collect();
                let what = format!("質問: {}", prompts::one_line(&heads.join(" ／ ")));
                let body = question_text(&questions);
                (what, body, Asked::Question(questions))
            } else {
                let what = [&request["title"], &request["details"]]
                    .iter()
                    .filter_map(|part| part.as_str())
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(": ");
                let what = prompts::one_line(&what);
                (what.clone(), what, Asked::CodexCall)
            };
            let what = prompts::clip(&what, 400);
            self.open_approval(task_id, request_id.to_string(), what, body, asked);
        }
        // Answered while this was read: nothing stays that no longer waits.
        self.drop_codex_approvals(task_id).await;
    }

    async fn drop_codex_approvals(&self, task_id: &str) {
        if !self.has_approvals(task_id) {
            return;
        }
        let Ok(app) = self.app() else { return };
        let open: Vec<String> = app
            .gp
            .runner
            .pending_permissions(task_id)
            .iter()
            .filter_map(|request| request["requestId"].as_str().map(str::to_string))
            .collect();
        self.drop_approvals(task_id, &open).await;
    }

    async fn on_codex_finished(self: &Arc<Self>, task_id: &str, status: &str) {
        if status == "stopped" && self.closing() {
            return;
        }
        let Some((team_id, child_id)) = self.lock().by_task(task_id) else {
            return;
        };
        let Ok(app) = self.app() else { return };
        let turns = app.gp.runner.turns(task_id).unwrap_or_default();
        let last = turns.last();
        let answer = last
            .and_then(|turn| turn["items"].as_array())
            .and_then(|items| items.iter().rev().find(|item| item["type"] == "agent"))
            .and_then(|item| item["text"].as_str())
            .unwrap_or_default()
            .to_string();
        let error = last
            .and_then(|turn| turn["error"]["message"].as_str())
            .map(str::to_string);
        let Some(child_id) = child_id else {
            let Some(team) = self.team(&team_id) else {
                return;
            };
            if team.leader_kind != LeaderKind::Codex {
                return;
            }
            if status == "error"
                && error.as_deref().is_some_and(fallback::is_usage_limit)
                && (!team.settings().leader_fallback.is_empty()
                    || team
                        .usage_fallback_routes
                        .as_ref()
                        .is_some_and(|routes| !routes.is_empty()))
                && let Some(team) = self.lock().team_mut(&team_id)
            {
                team.leader_fallback_error = Some(
                    "Codexリーダーのフォールバックはまだ利用できません。モデルと作業状態を確認してください。"
                        .into(),
                );
            }
            self.on_leader_finished(&team_id).await;
            return;
        };
        let status = match status {
            "stopped" => "cancelled",
            "error" => "error",
            _ => "done",
        };
        self.on_cli_finished(&team_id, &child_id, status, &answer, error, &[])
            .await;
    }

    /// A turn of a Claude or Codex child.
    async fn on_cli_finished(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        status: &str,
        answer: &str,
        error: Option<String>,
        denied: &[String],
    ) {
        let by_user = self.lock().user_stopped.remove(child_id);
        if self.lock().removing_children.contains(child_id) {
            return;
        }
        // What would have asked for an approval was denied (nobody is there to answer):
        // the leader decides what to do.
        let note = if denied.is_empty() {
            String::new()
        } else {
            let lines: Vec<String> = denied.iter().map(|line| format!("- {line}")).collect();
            format!(
                "（承認が必要なため実行されなかった操作）\n{}",
                lines.join("\n")
            )
        };
        let failure = Failure {
            transient_text: error.clone(),
            shown: error,
        };
        self.on_child_finished(team_id, child_id, status, answer, failure, &note, by_user)
            .await;
    }

    pub(super) async fn on_claude(self: &Arc<Self>, event: RunnerEvent) {
        match event {
            RunnerEvent::Session(session) => {
                let team = self.lock().by_task(&session.id).map(|(team, _)| team);
                if let Some(team) = team {
                    self.capture_scores(&team);
                    self.emit(&team);
                }
            }
            RunnerEvent::Turn { id, turn } => {
                if let Ok(app) = self.app() {
                    app.hub
                        .broadcast("agentTurn", json!({ "id": id, "turn": turn }));
                }
            }
            RunnerEvent::Finished { id, report, score } => {
                let Some((team_id, Some(child_id))) = self.lock().by_task(&id) else {
                    return;
                };
                // A record being removed reports nothing: it is gone before its turn ends.
                if self.claude.get(&id).is_none() {
                    return;
                }
                if let Ok(score) = serde_json::to_value(score)
                    && let Some(team) = self.lock().team_mut(&team_id)
                {
                    team.score_members.insert(id.clone(), score);
                }
                let status = match report.status {
                    ClaudeStatus::Error => "error",
                    ClaudeStatus::Cancelled => "cancelled",
                    _ => "done",
                };
                if status == "cancelled" && self.closing() {
                    return;
                }
                let denied: Vec<String> = report
                    .denials
                    .iter()
                    .map(|entry| match entry.as_str() {
                        Some(text) => text.to_string(),
                        None => describe_tool(
                            entry["tool_name"].as_str().unwrap_or_default(),
                            entry.get("tool_input"),
                        ),
                    })
                    .collect();
                self.on_cli_finished(
                    &team_id,
                    &child_id,
                    status,
                    &report.text,
                    report.error,
                    &denied,
                )
                .await;
            }
            RunnerEvent::Removed { id } => self.on_task_removed(&id).await,
            RunnerEvent::RateLimits(limits) => {
                if let Ok(app) = self.app() {
                    app.ops.usage.claude_limits_reading(&limits);
                }
            }
            // Only ordinary tasks tell their speed while they run, as in the old app; a
            // child's turn carries the rate it ends with.
            RunnerEvent::Speed { .. } => {}
        }
    }
}

struct Failure {
    /// The raw text, to tell passing failures from lasting ones.
    transient_text: Option<String>,
    shown: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_passing_failures_get_an_automatic_resume() {
        for passing in [
            "529 Overloaded",
            "stream disconnected before completion",
            "request timed out",
            "the server had an error (server_error)",
            "HTTP 503 Service Unavailable",
        ] {
            assert!(transient(passing), "{passing}");
        }
        for lasting in [
            "429 rate limit exceeded",
            "usage limit reached",
            "401 unauthorized",
            "context window exceeded: timeout",
            "invalid request",
            "model not found",
        ] {
            assert!(!transient(lasting), "{lasting}");
        }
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
