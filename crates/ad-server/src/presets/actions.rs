//! What the user does to a run after it started: stop, message, resume, and reading it.

use std::io::Read as _;
use std::sync::Arc;

use anyhow::{Context as _, bail};
use serde_json::{Map, Value, json};

use super::lifecycle::{units, validate_model};
use super::model::{Phase, Replying, Run, SourceKind};
use super::protocol;
use super::{CLOSING, Presets, lock};

const NOT_STARTED: &str = "担当の開始前です。元タスクで条件を確認し、新しく開始してください。";
const RESUMING: &str = "担当を再開中です。再開後にメッセージを送ってください。";
const SENDING: &str = "結果を送信中です。送信完了後に再開してください。";
const NO_EVIDENCE: &str = "資料が見つかりません";
const BAD_MESSAGE: &str = "メッセージが不正です";
const MESSAGE_MAX: usize = 20_000;
const EVIDENCE_BYTES: u64 = 128_000;
impl Presets {
    /// `preset.stop`.
    pub async fn stop(&self, id: &str) -> anyhow::Result<Value> {
        let (preparing, worker, source) = {
            let mut state = self.lock();
            let run = state.run_mut(id).context(super::NOT_FOUND)?;
            if !run.phase.active() || run.phase == Phase::Stopping {
                return Ok(json!({ "run": run.summary() }));
            }
            let preparing = run.phase == Phase::Preparing;
            run.cancelled = true;
            run.phase = Phase::Stopping;
            let stopping = (preparing, run.worker.clone(), run.source.clone());
            if let Some(cancel) = state.verifying.get(id) {
                cancel.cancel();
            }
            stopping
        };
        // The worker is stopped even when this cannot be saved: returning here would leave it
        // running with the run marked as stopping, which no later stop goes past. The save
        // after it says the same and more.
        if let Err(error) = self.save(Some(id)).await {
            tracing::warn!("cannot save a preset run that is stopping: {error:#}");
        }
        if let Some(worker) = &worker {
            self.stop_worker(worker).await;
        }
        if preparing && let Err(error) = self.stop_parent(&source).await {
            tracing::warn!("cannot stop the parent of a preset run: {error:#}");
        }
        // The step under way ends first.
        drop(self.lane(id).lock().await);
        self.edit(id, |run| run.phase = Phase::Stopped);
        self.save(Some(id)).await?;
        Ok(json!({ "run": self.require(id)?.summary() }))
    }

    /// `preset.message`: into the worker's running turn, or as a reply once it stopped.
    pub async fn message(self: &Arc<Self>, id: &str, text: &str) -> anyhow::Result<Value> {
        let body = text.trim();
        if body.is_empty() || units(body) > MESSAGE_MAX {
            bail!(BAD_MESSAGE);
        }
        let run = self.require(id)?;
        if run.worker.is_some() && run.phase == Phase::Running {
            if run.cancelled {
                bail!(super::STOPPED);
            }
            self.steer_worker(&run, body).await?;
            return Ok(json!({ "run": self.require(id)?.summary() }));
        }
        self.resume_with(id, Some(body.to_string())).await
    }

    /// `preset.resume`.
    pub async fn resume(self: &Arc<Self>, id: &str) -> anyhow::Result<Value> {
        self.resume_with(id, None).await
    }

    /// Whether a stopped worker may go on: to continue its work, or with the user's reply.
    fn may_resume(&self, run: &Run, replying: bool) -> anyhow::Result<()> {
        if run.phase == Phase::Running {
            bail!(RESUMING);
        }
        // Only a reply may follow a finished result.
        let allowed = matches!(run.phase, Phase::NeedsAttention | Phase::Stopped)
            || replying && run.phase == Phase::Completed;
        if !allowed || run.worker.is_none() {
            bail!(NOT_STARTED);
        }
        Ok(())
    }

    async fn resume_with(
        self: &Arc<Self>,
        id: &str,
        reply: Option<String>,
    ) -> anyhow::Result<Value> {
        let _claim = self.claiming.lock().await;
        let run = self.require(id)?;
        self.may_resume(&run, reply.is_some())?;
        // A writer shares the parent's files, so going on waits for the parent; a reader
        // does not, and a reply never does.
        let waits_for_parent = reply.is_none() && !run.reads_only();
        let parent_ready = || -> anyhow::Result<()> {
            let parent = self.parent(&run.source)?;
            match waits_for_parent {
                true => parent.assert_free(),
                false => Ok(()),
            }
        };
        parent_ready()?;
        self.room(&run.workspace, run.reads_only(), &run.source)?;
        validate_model(&*self.app()?, &run.model)?;
        self.authorize(&run.workspace, &run.model, None).await?;
        // That took a while: looked at again.
        parent_ready()?;
        if self.lock().closing {
            bail!(CLOSING);
        }
        let gate = self.delivery_gate(id);
        let Ok(_no_delivery) = gate.try_lock() else {
            bail!(SENDING);
        };
        self.room(&run.workspace, run.reads_only(), &run.source)?;
        let run = self.require(id)?;
        self.may_resume(&run, reply.is_some())?;
        self.edit(id, |run| {
            match &reply {
                Some(_) => {
                    run.replying = Some(Replying {
                        phase: run.phase,
                        error: run.error.clone(),
                        source_hash: None,
                    });
                }
                None => {
                    run.replying = None;
                    // A new attempt gives a new result, not the last delivery again.
                    run.forget_delivery();
                }
            }
            run.cancelled = false;
            run.error = None;
            run.last_retry_key = None;
            run.phase = Phase::Running;
        });
        self.save(Some(id)).await?;
        self.step(id, move |presets, id| async move {
            let run = presets.require(&id)?;
            // The first send failed before the worker had anything: it starts over from the
            // brief, which neither a reply nor "go on" would give it.
            if presets.unbriefed(&run) {
                let kind = run.worker.as_ref().context("担当がありません")?.kind;
                let first = super::lifecycle::first_message(&run, kind)?;
                match &reply {
                    Some(reply) => {
                        let text = format!("{}\n{first}\n\n{reply}", protocol::PROMPT_MARK);
                        presets.send_worker(&id, &text, true).await?;
                    }
                    None => presets.send_worker(&id, &first, false).await?,
                }
                return presets.handed_over(&id, kind).await;
            }
            if let Some(reply) = reply {
                return presets.send_worker(&id, &reply, true).await;
            }
            let go_on = match run.reads_only() {
                true => "依頼を途中から再開し、ファイルを変更せず意見の報告を完了してください。",
                false => "依頼を途中から再開し、未完了の修正・検証を完了してください。",
            };
            let mut state = Map::new();
            if let Some(result) = &run.result {
                state.insert("error".into(), result.blocker.clone().into());
                state.insert("remaining".into(), result.remaining.clone().into());
            }
            if let Some(verification) = &run.verification {
                state.insert("verification".into(), json!(verification));
            }
            let message = format!(
                "{}\n{go_on}前回の状態:\n{}",
                protocol::worker_instructions(&run),
                Value::Object(state)
            );
            presets.send_worker(&id, &message, false).await
        });
        Ok(json!({ "run": self.require(id)?.summary() }))
    }

    /// The parent is gone: its runs stop, and their results stay to be read.
    pub(super) fn source_removed(self: &Arc<Self>, kind: SourceKind, task: &str) {
        self.finish_handoff(kind, task, true);
        let found = self.runs_where(|run| run.source.kind == kind && run.source.id == task);
        for id in found {
            let active = self.edit(&id, |run| {
                run.source_gone = true;
                run.phase.active()
            });
            if active != Some(true) {
                self.save_soon(Some(id));
                continue;
            }
            let presets = self.clone();
            tokio::spawn(async move {
                if let Err(error) = presets.stop(&id).await {
                    tracing::warn!("cannot stop a preset run: {error:#}");
                }
            });
        }
    }

    /// `preset.get`.
    pub async fn get(&self, id: &str) -> anyhow::Result<Value> {
        let run = self.require(id)?;
        let turns = self.worker_turns(&run).await;
        Ok(json!({ "run": run.full(), "turns": turns }))
    }

    /// `preset.evidence`: the beginning of a run's report, diff or check log.
    pub async fn evidence(
        &self,
        id: &str,
        kind: &str,
        index: Option<u64>,
    ) -> anyhow::Result<Value> {
        let run = self.require(id)?;
        let file = match kind {
            "report" => run.record.clone(),
            "patch" => run.patch.clone(),
            "original" => run
                .extra
                .get("originalPatch")
                .and_then(Value::as_str)
                .map(str::to_string),
            "check" => run.verification.as_ref().and_then(|verification| {
                let at = usize::try_from(index?).ok()?;
                Some(verification.checks.get(at)?.log.clone())
            }),
            _ => None,
        };
        let file = file.filter(|file| !file.is_empty()).context(NO_EVIDENCE)?;
        tokio::task::spawn_blocking(move || {
            let open = std::fs::File::open(&file).context(NO_EVIDENCE)?;
            let size = open.metadata()?.len();
            let mut bytes = Vec::new();
            open.take(EVIDENCE_BYTES).read_to_end(&mut bytes)?;
            Ok(json!({
                "text": String::from_utf8_lossy(&bytes),
                "truncated": size > bytes.len() as u64,
                "file": file,
            }))
        })
        .await?
    }

    /// The runs of a test, as saved.
    #[doc(hidden)]
    pub fn saved_run(&self, id: &str) -> Option<Value> {
        lock(&self.state)
            .run(id)
            .and_then(|run| serde_json::to_value(run).ok())
    }
}
