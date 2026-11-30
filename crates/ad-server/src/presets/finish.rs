//! A worker's turn that ended: the check, the diff and the run's outcome.

use ad_core::CancellationToken;
use anyhow::{Context as _, anyhow, bail};

use super::Presets;
use super::lifecycle::{WorkerEnd, score_value};
use super::model::{Phase, Run};
use super::protocol::{self, Status};
use super::verify::{self, Verification};

const WORKER_FAILED: &str = "担当が正常に完了していないか、権限不足です。";
const ONLY_CHECKS_LEFT: &str =
    "登録コマンドだけの検証待ちではありません。担当の報告を確認してください。";
const CHECK_FAILED: &str = "検証に失敗しました。結果を確認して「続ける」で同じ担当へ戻せます。";
const CHANGED_AFTER_CHECK: &str = "検証後にソースが変更されました。再確認が必要です。";
pub(super) const NO_REPORT: &str =
    "担当からの報告はまだありません。結果画面で開始状況を確認してください。";
impl Presets {
    /// Whether the folder is as the user's reply found it.
    async fn unchanged(&self, run: &Run) -> bool {
        let before = run
            .replying
            .as_ref()
            .and_then(|reply| reply.source_hash.as_ref());
        match before {
            Some(before) if run.snapshot_unavailable.is_none() => {
                self.folder_hash(run).await.is_ok_and(|now| now == *before)
            }
            _ => false,
        }
    }

    async fn write_record(&self, run: &Run, text: &str) -> anyhow::Result<()> {
        let file = run.record.as_ref().context(NO_REPORT)?;
        tokio::fs::write(file, text).await?;
        Ok(())
    }

    pub(super) async fn worker_finished(&self, id: &str, end: WorkerEnd) -> anyhow::Result<()> {
        let Some(before) = self.get_run(id) else {
            return Ok(());
        };
        if before.phase != Phase::Running || before.cancelled {
            return Ok(());
        }
        self.edit(id, |run| {
            if let Some(score) = end.score {
                run.score = Some(score_value(run.score.as_ref(), score));
            }
            run.report = end.text.clone();
        });
        self.write_record(&before, &end.text).await?;
        if !end.done || end.denied {
            bail!(
                "{}",
                end.error
                    .filter(|error| !error.is_empty())
                    .unwrap_or_else(|| WORKER_FAILED.into())
            );
        }
        let run = self.require(id)?;
        let result = match protocol::parse_result(&end.text, &run) {
            Ok(result) => result,
            Err(error) => {
                // A reply that changed nothing is only talk: the result or the unfinished
                // state before it stands.
                if let Some(earlier) = run.replying.clone()
                    && self.unchanged(&run).await
                {
                    self.advance(id, |run| {
                        run.replying = None;
                        run.phase = earlier.phase;
                        run.error = earlier.error;
                        run.report = before.report.clone();
                    })?;
                    self.write_record(&run, &before.report).await?;
                    self.save(Some(id)).await?;
                    // The parent may have become free while the worker answered.
                    if run.delivery_waiting && earlier.phase == Phase::Completed {
                        self.auto_deliver(id).await?;
                    }
                    return Ok(());
                }
                return self
                    .retry_work(id, "invalid-result", &error.to_string())
                    .await;
            }
        };
        self.edit(id, |run| {
            // The reply gave a new result, which can be delivered once more.
            if run.replying.take().is_some() {
                run.forget_delivery();
            }
            run.result = Some(result.clone());
        });
        match result.status {
            Status::Blocked => {
                let remaining = match result.remaining.is_empty() {
                    true => String::new(),
                    false => format!("\n{}", result.remaining),
                };
                bail!("{}{remaining}", result.blocker);
            }
            Status::Continue => {
                let reason = match result.remaining.is_empty() {
                    true => "未完了の修正と検証を続けてください",
                    false => &result.remaining,
                };
                return self.retry_work(id, "unfinished", reason).await;
            }
            Status::Verify if run.checks.is_empty() || !result.blocker.is_empty() => {
                bail!(ONLY_CHECKS_LEFT)
            }
            Status::Verify | Status::Complete => {}
        }
        let verification = self.verify(id).await?;
        self.assert_live(id)?;
        self.edit(id, |run| run.verification = Some(verification.clone()));
        if verification.status == "failed" {
            let failed = verification
                .checks
                .iter()
                .find(|check| check.status != "passed");
            return match failed {
                Some(failed) if failed.check.auto_repair => {
                    let exit = failed.exit_code.map(|code| code.to_string());
                    let code = format!(
                        "check:{}:{}",
                        failed.check.id,
                        exit.unwrap_or_else(|| "null".into())
                    );
                    let reason = format!(
                        "アプリの検証が失敗しました。結果: {}\nログ: {}",
                        verification.record, failed.log
                    );
                    self.retry_work(id, &code, &reason).await
                }
                _ => Err(anyhow!(CHECK_FAILED)),
            };
        }
        if !["passed", "unverified"].contains(&verification.status.as_str()) {
            let why = verification
                .error
                .map(|error| format!("\n{error}"))
                .unwrap_or_default();
            bail!("検証を確定できません: {}{why}", verification.status);
        }
        self.complete(id, verification.end_hash).await
    }

    /// Runs the check the user typed; without one, only the folder's fingerprint is noted.
    async fn verify(&self, id: &str) -> anyhow::Result<Verification> {
        let cancel = CancellationToken::new();
        {
            // Both under one lock: a stop either keeps this from starting or ends it.
            let mut state = self.lock();
            if state.closing || state.run(id).is_none_or(|run| run.cancelled) {
                bail!(super::STOPPED);
            }
            if let Some(run) = state.run_mut(id) {
                run.phase = Phase::Verifying;
            }
            state.verifying.insert(id.to_string(), cancel.clone());
        }
        let result = async {
            self.save(Some(id)).await?;
            let run = self.require(id)?;
            if !run.checks.is_empty() {
                let dir = self.dir.join("verification");
                return verify::verify(&dir, id, &run.workspace, &run.checks, &cancel).await;
            }
            // With nothing to run there is no result that others' edits in a shared
            // folder could spoil.
            let hash = match run.snapshot_unavailable {
                Some(_) => None,
                None => Some(self.folder_hash(&run).await?),
            };
            let mut unverified = Verification::new(id, &run.workspace, "unverified");
            unverified.source_hash = hash.clone();
            unverified.end_hash = hash;
            unverified.skipped_reason = run.snapshot_unavailable.clone();
            unverified.record = self
                .dir
                .join("runs")
                .join(id)
                .join("verification.json")
                .to_string_lossy()
                .into_owned();
            unverified.save().await?;
            Ok(unverified)
        }
        .await;
        self.lock().verifying.remove(id);
        result
    }

    /// What the folder looks like now against how it was, and the end of the run.
    async fn complete(&self, id: &str, verified: Option<String>) -> anyhow::Result<()> {
        let run = self.require(id)?;
        let after = match run.baseline {
            Some(_) => self.capture(id, "after").await?,
            None => None,
        };
        let mut warnings = Vec::new();
        let mut changed = None;
        if let (Some(baseline), Some(after)) = (&run.baseline, after) {
            let mut omitted = baseline.omitted.clone();
            omitted.extend(after.omitted.clone());
            let diff = self
                .checkpoints
                .diff(&run.workspace, &baseline.commit, &after.commit, &omitted)
                .await?;
            let patch = self.dir.join("runs").join(id).join("changes.patch");
            tokio::fs::write(&patch, &diff.patch).await?;
            warnings.extend(diff.warning);
            changed = Some((diff.files, patch.to_string_lossy().into_owned()));
        }
        self.edit(id, |run| {
            match changed {
                Some((files, patch)) => {
                    run.changed_files = Some(files);
                    run.patch = Some(patch);
                    run.diff_unavailable = None;
                }
                None => {
                    run.changed_files = None;
                    run.patch = None;
                }
            }
            warnings.insert(0, run.recording_warning());
            warnings.retain(|warning| !warning.is_empty());
            run.warning = Some(warnings.join("\n")).filter(|warning| !warning.is_empty());
        });
        let run = self.require(id)?;
        if !run.checks.is_empty() && Some(self.folder_hash(&run).await?) != verified {
            bail!(CHANGED_AFTER_CHECK);
        }
        self.advance(id, |run| {
            if let Some(result) = &mut run.result
                && result.status == Status::Verify
            {
                result.status = Status::Complete;
                result.remaining = String::new();
                result
                    .summary
                    .push_str("\n\n登録されたアプリの検証が成功しました。");
            }
            run.phase = Phase::Completed;
            run.error = None;
        })?;
        self.save(Some(id)).await?;
        if run.reads_only() && !run.source_gone {
            self.auto_deliver(id).await?;
        }
        Ok(())
    }
}
