//! The one automatic resume of a member whose turn stopped on a passing failure.

use std::sync::Arc;

use anyhow::{Context as _, bail};
use futures::FutureExt as _;

use super::children::resume_key;
use super::deliver::Extra;
use super::model::ChildKind;
use super::{RETIRED, Teams, retired_message};

pub const RESUME_TEXT: &str = "[Agent Desk] 一時的なエラーで作業が止まったため、自動で再開しました。止まったところから続けてください。";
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

impl Teams {
    // ------------------------------------------------------------- the one resume

    /// The leader's work stopped on a passing failure: the child goes on by itself once,
    /// and the leader hears nothing unless that fails too. False when this is not such a
    /// case.
    pub(super) fn resume_later(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        message: &str,
    ) -> bool {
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
                    self.preset_guard(child.work_folder(&team), Some(&task))?;
                    self.send_codex(&team, child, &task, RESUME_TEXT, Vec::new())
                        .await?;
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
}
