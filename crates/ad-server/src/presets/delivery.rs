//! The report going back to the parent, by hand or on its own once the parent is idle.

use std::sync::Arc;

use anyhow::bail;
use serde_json::{Value, json};

use super::Presets;
use super::finish::NO_REPORT;
use super::model::{Phase, Run, SourceKind};
use super::protocol;
use super::source::{Busy, Unsent};

const STILL_WORKING: &str = "担当が終了してから送信してください";
const SESSION_CHANGED_REPORT: &str = "元セッションが変更されました。結果を確認してください。";
const DELIVERY_UNKNOWN: &str =
    "前回の送信状態が不明です。元の会話を確認してください。自動では再送しません。";
const WAITING_FOR_PARENT: &str = "元タスクの作業が終わりしだい、自動で返送します";
impl Presets {
    /// An opinion goes back by itself. A busy parent only postpones that, until its turn
    /// ends; anything else is left to the user.
    pub(super) async fn auto_deliver(&self, id: &str) -> anyhow::Result<()> {
        let Err(error) = self.deliver_to_parent(id, true).await else {
            return Ok(());
        };
        let waiting = error.downcast_ref::<Busy>().is_some();
        let note = match waiting {
            true => WAITING_FOR_PARENT.to_string(),
            false => format!("自動返送できませんでした: {error:#}"),
        };
        let changed = self.edit(id, |run| {
            let new = run.delivery_error.as_ref() != Some(&note);
            if new {
                run.delivery_waiting = waiting;
                run.delivery_error = Some(note);
            }
            new
        });
        match changed {
            Some(true) => self.save(Some(id)).await,
            _ => Ok(()),
        }
    }

    /// The parent may be free again.
    pub(super) fn retry_delivery(self: &Arc<Self>, kind: SourceKind, task: &str) {
        let waiting = self.runs_where(|run| {
            run.delivery_waiting && run.source.kind == kind && run.source.id == task
        });
        for id in waiting {
            self.step(&id, |presets, id| async move {
                let due = presets
                    .get_run(&id)
                    .is_some_and(|run| run.delivery_waiting && run.phase == Phase::Completed);
                match due {
                    true => presets.auto_deliver(&id).await,
                    false => Ok(()),
                }
            });
        }
    }

    pub(super) fn delivery_gate(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.lock()
            .deliveries
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    /// `preset.deliver`: the user's own button.
    pub async fn deliver(&self, id: &str) -> anyhow::Result<Value> {
        self.deliver_to_parent(id, false).await
    }

    async fn deliver_to_parent(&self, id: &str, automatic: bool) -> anyhow::Result<Value> {
        // A second click waits for the first and finds the report delivered.
        let gate = self.delivery_gate(id);
        let _one = gate.lock().await;
        let run = self.require(id)?;
        if run.phase.active() {
            bail!(STILL_WORKING);
        }
        let summary = run.result.as_ref().map(|result| result.summary.as_str());
        let reported = !run.report.trim().is_empty()
            || summary.is_some_and(|summary| !summary.trim().is_empty());
        if run.worker.is_none() || !reported {
            bail!(NO_REPORT);
        }
        if run.delivered_at.is_some() {
            return Ok(json!({ "sent": true }));
        }
        let parent = self.parent(&run.source)?;
        parent.assert_free()?;
        if automatic && run.source_session.is_some() && parent.session != run.source_session {
            bail!(SESSION_CHANGED_REPORT);
        }
        // A report is one more message to the parent: refused only where the user's own
        // would be, and before the attempt is noted.
        self.guard_parent(&run.source)?;
        if run.delivery_attempted && run.source.kind != SourceKind::Thread {
            bail!(DELIVERY_UNKNOWN);
        }
        let message_id = run
            .delivery_message_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        self.edit(id, |run| {
            run.delivery_attempted = true;
            run.delivery_message_id = Some(message_id.clone());
        });
        self.save(Some(id)).await?;
        let sent = self
            .send_report(&run.source, report_text(&run), &message_id, automatic)
            .await;
        if let Err(error) = sent {
            // Nothing reached the parent, so sending again cannot repeat it.
            if error.downcast_ref::<Unsent>().is_some() {
                self.edit(id, |run| run.delivery_attempted = false);
                self.save(Some(id)).await?;
            }
            return Err(error);
        }
        self.edit(id, |run| {
            run.delivered_at = Some(crate::teams::now_ms());
            run.delivery_error = None;
            run.delivery_waiting = false;
        });
        self.save(Some(id)).await?;
        Ok(json!({ "sent": true }))
    }
}

/// The message a run's report goes back to its parent as.
fn report_text(run: &Run) -> String {
    let opinion = run.reads_only();
    let opinion_report = match opinion {
        true => protocol::strip_blocks(&run.report).trim().to_string(),
        false => String::new(),
    };
    let report = [
        opinion_report.as_str(),
        run.result
            .as_ref()
            .map_or("", |result| result.summary.as_str()),
        &run.report,
    ]
    .into_iter()
    .find(|text| !text.is_empty())
    .unwrap_or_default();
    let limit = if opinion { 12_000 } else { 5000 };
    let shown: String = report.chars().take(limit).collect();
    let more = match shown.len() < report.len() {
        true => "\n（報告を省略。全文は資料を参照）",
        false => "",
    };
    let status = run
        .verification
        .as_ref()
        .map_or("未実行", |verification| &verification.status);
    let warning = match &run.warning {
        Some(warning) if !warning.is_empty() => format!("\n注意: {warning}"),
        _ => String::new(),
    };
    let unfinished = [
        run.error.as_deref(),
        run.result.as_ref().map(|result| result.remaining.as_str()),
    ]
    .into_iter()
    .flatten()
    .find(|text| !text.is_empty())
    .unwrap_or("なし");
    let patch = match &run.patch {
        Some(patch) if !opinion => format!("\n修正差分: {patch}"),
        _ => String::new(),
    };
    let closing = match opinion {
        true => {
            "\nこれは別担当の意見です。会話の文脈に沿って検討し、利用者の明示的な依頼なく実装・修正を始めないでください。"
        }
        false => {
            "\nこれは担当の報告です。未検証事項を成功とみなさず、必要に応じて確認してください。"
        }
    };
    format!(
        "[Agent Desk: {}の結果 / {}]\n状態: {}\n検証: {status}{warning}\n{shown}{more}\n未完了: {unfinished}\n資料: {}{patch}{closing}",
        run.kind.label(),
        run.id,
        run.phase.name(),
        run.record.as_deref().unwrap_or("担当開始前"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::model::Kind;
    use crate::presets::model::tests::run;
    use crate::presets::protocol::{Outcome, Status};

    #[test]
    fn a_report_says_what_it_is_and_is_cut_when_long() {
        let mut run = run(Kind::Delegate, None);
        run.phase = Phase::Completed;
        run.result = Some(Outcome {
            status: Status::Complete,
            summary: "あ".repeat(6000),
            remaining: String::new(),
            blocker: String::new(),
        });
        run.patch = Some("c.patch".into());
        let text = report_text(&run);
        assert!(text.starts_with(&format!(
            "[Agent Desk: 子に委託の結果 / {}]\n状態: completed\n検証: 未実行\n",
            run.id
        )));
        assert!(text.contains(&format!(
            "{}\n（報告を省略。全文は資料を参照）",
            "あ".repeat(5000)
        )));
        assert!(text.contains(
            "\n未完了: なし\n資料: 担当開始前\n修正差分: c.patch\nこれは担当の報告です。"
        ));

        let mut opinion = opinion();
        opinion.report = "見解です。\n```task-preset\n{\"a\":1}\n```".into();
        let text = report_text(&opinion);
        assert!(text.contains("\n見解です。\n未完了: なし"), "{text}");
        assert!(!text.contains("修正差分") && text.contains("これは別担当の意見です。"));
    }

    fn opinion() -> Run {
        let mut opinion = run(Kind::Review, Some("opinion"));
        opinion.patch = Some("c.patch".into());
        opinion
    }
}
