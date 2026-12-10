//! Approvals a member asks for, passed to the leader to answer.

use std::sync::Arc;

use futures::FutureExt as _;
use serde_json::json;

use super::deliver::Extra;
use super::model::LeaderKind;
use super::{Approval, Asked, Teams, now_ms};

/// How much of a call the leader is shown; the team's panel shows all of it.
const CALL_SHOWN: usize = 8_000;

/// The call as the leader reads it: whole up to [`CALL_SHOWN`], and past that with how much
/// was left out, so that it does not decide on a part it takes for the whole.
fn call_for_leader(call: &str) -> String {
    let count = call.chars().count();
    if count <= CALL_SHOWN {
        return call.to_string();
    }
    let shown: String = call.chars().take(CALL_SHOWN).collect();
    format!(
        "{shown}\n（残り {} 文字は省略。全文はチームの画面で確認できます）",
        count - CALL_SHOWN
    )
}

impl Teams {
    // ------------------------------------------------------------- approvals

    /// A child asks for approval of a call (`what` in one line, `call` whole): the leader
    /// answers it with `approve`.
    pub(super) fn open_approval(
        self: &Arc<Self>,
        task_id: &str,
        request_id: String,
        what: String,
        call: String,
        asked: Asked,
    ) {
        let (team_id, child_id, approval_id) =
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
                    tool: what,
                    call: call.clone(),
                    at: now_ms(),
                    asked,
                });
                (team_id, child_id, id)
            };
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
            &call_for_leader(&call),
            Extra {
                approval_id: Some(approval_id),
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

    /// Answers a child's approval, for the leader or the user. An answer Codex does not
    /// take leaves the request waiting.
    pub(super) async fn settle(&self, approval_id: &str, allow: bool) -> anyhow::Result<()> {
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
        let answered = match approval.asked {
            Asked::Call => {
                let option = if allow { "allow-once" } else { "reject-once" };
                app.tasks.respond(&approval.request_id, Some(option))
            }
            Asked::CodexCall => {
                let decision = if allow { "accept" } else { "decline" };
                app.gp
                    .runner
                    .respond_permission(&approval.task_id, &approval.request_id, decision)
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
    pub(super) async fn drop_approvals(&self, task_id: &str, open: &[String]) {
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
            "kind": kind, "codex": codex, "agy": team.leader_kind == LeaderKind::Agy,
            "terminal": team.leader_kind == LeaderKind::Terminal,
            "threadId": team.leader_id, "title": title,
        });
        if codex || team.leader_kind == LeaderKind::Agy {
            notice["taskId"] = team.leader_id.as_str().into();
            notice["status"] = "approval".into();
        }
        app.hub.broadcast("notify", notice);
    }
}
