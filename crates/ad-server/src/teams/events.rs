//! What the teams hear from their members' tasks: ended turns, the user writing to a member,
//! removed tasks, and the events of Codex and Claude Code tasks.

use std::sync::Arc;

use ad_claude::headless::RunnerEvent;
use ad_claude::transcript::TurnStatus as ClaudeStatus;
use ad_codex::runner::Event as CodexEvent;
use serde_json::json;

use super::children::resume_key;
use super::deliver::Extra;
use super::model::LeaderKind;
use super::prompts::{self, describe_tool};
use super::{Asked, Teams, add_member_score, fallback};
use crate::tasks::model::TurnStatus;
use crate::tasks::owner::{Heard, TurnEnded};

impl Teams {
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
                let call = prompts::call_text(&tool, input.as_ref());
                self.open_approval(&thread_id, request_id, what, call, Asked::Call);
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
                "（一時的なエラーのあと、Agent Planet が自動で 1 回再開しましたが、また止まりました）"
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
                    // 全停止 can find a child that had answered: its report still goes.
                    extra.by_user = by_user;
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
        let grants = {
            let mut state = self.lock();
            [
                state.child_grants.remove(child_id),
                state.worker_grants.remove(child_id),
            ]
        };
        if let Ok(app) = self.app() {
            for grant in grants.into_iter().flatten() {
                app.builtin_mcp.http.revoke(&grant);
            }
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

    /// A Codex child works with full access, so it seldom has anything to ask. A call
    /// it asks to be allowed anyway goes to its leader, who answers.
    async fn relay_codex(self: &Arc<Self>, task_id: &str) {
        if !self.is_codex_child(task_id) {
            return;
        }
        let Ok(app) = self.app() else { return };
        for request in app.gp.runner.pending_permissions(task_id) {
            let Some(request_id) = request["requestId"].as_str() else {
                continue;
            };
            // A child is asked no questions (ad-codex turns the tool off and answers
            // for it): one that waits all the same is closed, never left waiting.
            if request["kind"] == "user-input" {
                let none = json!({});
                if let Err(error) = app.gp.runner.respond_user_input(task_id, request_id, &none) {
                    tracing::warn!("cannot close a Codex child's question: {error:#}");
                }
                continue;
            }
            let call = [&request["title"], &request["details"]]
                .iter()
                .filter_map(|part| part.as_str())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(": ");
            let what = prompts::clip(&prompts::one_line(&call), 400);
            self.open_approval(
                task_id,
                request_id.to_string(),
                what,
                call,
                Asked::CodexCall,
            );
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

    /// An AGY leader's turn ended, or its task went.
    pub(super) async fn on_agy(self: &Arc<Self>, event: ad_claude::agy_tasks::Event) {
        use ad_claude::agy_tasks::Event as AgyEvent;
        match event {
            AgyEvent::Finished { task_id, status } => {
                if status == "stopped" && self.closing() {
                    return;
                }
                let Some((team_id, None)) = self.lock().by_task(&task_id) else {
                    return;
                };
                if !self
                    .team(&team_id)
                    .is_some_and(|team| team.leader_kind == LeaderKind::Agy)
                {
                    return;
                }
                if status == "error" {
                    let error = self
                        .app()
                        .ok()
                        .and_then(|app| app.agy_tasks.turns(&task_id).ok())
                        .and_then(|turns| {
                            let message = turns.last()?["error"]["message"].as_str()?;
                            Some(message.to_string())
                        })
                        .unwrap_or_default();
                    if self.start_replacing_fallback(&team_id, &error) {
                        self.lock().working_leaders.remove(&team_id);
                        self.save().await;
                        return;
                    }
                    self.note_fallback_failed(&team_id, &error, None);
                }
                self.on_leader_finished(&team_id).await;
            }
            AgyEvent::Removed(id) => self.on_task_removed(&id).await,
            _ => {}
        }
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
                let found = self.lock().by_task(&session.id);
                if let Some((team, child)) = found {
                    if child.is_some_and(|child| self.give_followups(&team, &child)) {
                        self.save().await;
                    }
                    self.capture_scores(&team);
                    self.emit(&team);
                }
            }
            RunnerEvent::Turn { id, turn } => {
                if let Some(app) = self.app().ok().filter(|app| app.hub.watched(&id)) {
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
