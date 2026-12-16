//! A run that ends, a stopped app-server, and stopping tasks or the whole runner.

use super::*;

impl Runner {
    // ------------------------------------------------------------- ending

    /// Ends a run: marks it, answers what is pending and records the outcome in memory. The
    /// rest (saving, telling the windows) is `complete`. Nothing may change the turn after
    /// this.
    pub(super) fn begin_finish(
        &self,
        state: &mut State,
        id: &str,
        run: u64,
        status: Status,
        message: Option<String>,
    ) -> Option<Completion> {
        let live = state.live_run(id, run).filter(|live| !live.ended)?;
        live.ended = true;
        let ended = now();
        let message = message.filter(|message| !message.is_empty());
        let failure = message.clone();
        live.ready.send_if_modified(|ready| {
            let first = ready.is_none();
            if first {
                *ready =
                    Some(Err(failure.unwrap_or_else(|| {
                        "Codex への送信を確認できませんでした".into()
                    })));
            }
            first
        });
        let usage = live.usage.take();
        let priced = live.baseline_known && live.refusal.is_none();
        let rejected = live.accounting.latest_rejected;
        let (dismissed, kept): (Vec<Permission>, Vec<Permission>) =
            std::mem::take(&mut state.permissions)
                .into_iter()
                .partition(|permission| permission.task == id);
        state.permissions = kept;
        for permission in dismissed {
            // Waiting until the turn ended is still approval wait, not tool time.
            if let Some(live) = state.live.get_mut(id) {
                live.timing.approval(permission.since, ended);
            }
            // The process may be gone already.
            let _ = self.server.respond(&permission.raw, permission.dismissal());
        }
        let mut timing = {
            let live = state.live.get_mut(id)?;
            let responses = live.accounting.responses();
            live.timing.snapshot(ended, responses)
        };
        let entry = state.entries.get_mut(id)?;
        let model = entry.meta.model.clone().unwrap_or_default();
        entry.meta.status = status.name().into();
        entry.meta.updated_at = ended;
        let accounting = &state.live.get(id)?.accounting;
        let turns = entry.turns.get_or_insert_default();
        let (turn, earlier) = turns.split_last_mut()?;
        turn["status"] = match status {
            Status::Done => "done",
            Status::Stopped => "cancelled",
            Status::Error => "error",
        }
        .into();
        turn["stopReason"] = status.name().into();
        turn["error"] = match &message {
            Some(message) => json!({ "message": message }),
            None => Value::Null,
        };
        turn["endedAt"] = ended.into();
        // Old estimates stay as they were; totals that include them are marked.
        if earlier.iter().any(|turn| usage::is_legacy(&turn["usage"])) {
            turn["previousLegacyEstimate"] = true.into();
        }
        let mut score = Score::UNKNOWN;
        if priced
            && usage
                .as_ref()
                .is_some_and(|usage| !usage["total"].is_null())
        {
            let started = turn["startedAt"].as_i64().unwrap_or(ended);
            if let Some((summary, counted)) = accounting.summarize(&self.price, &model, started) {
                // The turn's request count is the same number the usage shows, plus the
                // retried attempts that never produced a response.
                if let Some(requests) = summary["requests"].as_u64() {
                    timing.requests = (requests as u32).saturating_add(timing.retries);
                }
                turn["usage"] = summary;
                score = counted;
            }
        }
        // A rejected last total cannot be the next turn's baseline.
        entry.meta.token_total = match &usage {
            Some(usage) if !rejected => usage["total"].clone(),
            _ => Value::Null,
        };
        if let Some(context) = usage.as_ref().and_then(usage::context) {
            entry.meta.usage = Some(context);
        }
        let total = entry.meta.score.unwrap_or_default().plus(score);
        entry.meta.score = Some(total);
        turn["totalScore"] = json!(total);
        if timing != ad_core::TurnTiming::default() {
            turn["timing"] = json!(timing);
        }
        entry.changed();
        Some(Completion {
            id: id.to_string(),
            run,
            status,
        })
    }

    pub(super) fn finish(&self, id: &str, run: u64, status: Status, message: Option<String>) {
        let completion =
            self.publish(|state, _| self.begin_finish(state, id, run, status, message));
        if let Some(completion) = completion {
            self.spawn_completion(completion);
        }
    }

    pub(super) fn spawn_completion(&self, completion: Completion) {
        let runner = self.arc();
        tokio::spawn(async move { runner.complete(completion).await });
    }

    /// Saves an ended turn, then shows it as ended.
    async fn complete(&self, completion: Completion) {
        let Completion {
            id,
            run,
            mut status,
        } = completion;
        if let Err(error) = self.save(&id).await {
            tracing::warn!("Codex task: {error:#}");
            if let Some(entry) = self.state().entries.get_mut(&id) {
                if let Some(turn) = entry.live_turn() {
                    turn["error"] = json!({ "message": format!("Codex の実行記録を保存できませんでした: {error:#}") });
                    turn["status"] = "error".into();
                }
                entry.meta.status = "error".into();
                entry.changed();
            }
            status = Status::Error;
            self.schedule_save(&id, SAVE_DELAY);
        }
        let turn = {
            let state = self.state();
            state
                .entries
                .get(&id)
                .and_then(|entry| entry.turns.as_ref())
                .and_then(|turns| turns.last().cloned())
        };
        // Saving dropped nothing yet: the run was still live. Read the turn back if a later
        // write did.
        let turn = turn.or_else(|| self.turns(&id).ok().and_then(|mut turns| turns.pop()));
        let done = self.publish(|state, events| {
            let live = match state.live.get(&id) {
                Some(live) if live.run == run => state.live.remove(&id),
                _ => None,
            }?;
            if let Some(entry) = state.entries.get_mut(&id)
                && !entry.dirty
            {
                entry.turns = None;
            }
            state.task_event(&id, events);
            if let Some(turn) = turn {
                events.push(Event::Turn {
                    task_id: id.clone(),
                    turn,
                });
            }
            events.push(Event::Finished {
                task_id: id.clone(),
                status: status.name(),
            });
            Some(live.done)
        });
        if let Some(done) = done {
            done.cancel();
        }
    }

    pub(super) fn server_stopped(&self, error: &str, idle: bool) {
        let completions = self.publish(|state, events| {
            if idle {
                // Expected: the list stays for the windows, but reads in flight are void.
                state.model_generation += 1;
            } else {
                state.invalidate_models(events);
            }
            let running: Vec<(String, u64)> = state
                .live
                .iter()
                .map(|(id, live)| (id.clone(), live.run))
                .collect();
            running
                .into_iter()
                .filter_map(|(id, run)| {
                    self.begin_finish(state, &id, run, Status::Error, Some(error.to_string()))
                })
                .collect::<Vec<_>>()
        });
        for completion in completions {
            self.spawn_completion(completion);
        }
    }

    /// Stops a task's turn and waits until it has ended.
    pub async fn stop(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let (turn, done) = {
            let mut state = self.state();
            let thread = state
                .entries
                .get(id)
                .and_then(|entry| entry.meta.session_id.clone());
            let Some(live) = state.live.get_mut(id) else {
                return Ok(state.summary(id));
            };
            live.stopping = true;
            let turn = match (&live.codex_turn, thread) {
                (Some(turn), Some(thread)) if !live.ended => {
                    Some(json!({ "threadId": thread, "turnId": turn }))
                }
                _ => None,
            };
            (turn, live.done.clone())
        };
        if let Some(interrupt) = turn {
            self.server.request("turn/interrupt", interrupt).await?;
        }
        if tokio::time::timeout(self.stop_timeout, done.cancelled())
            .await
            .is_err()
        {
            bail!("Codex の停止完了を確認できませんでした");
        }
        Ok(self.get(id))
    }

    /// Stops every turn and the work server, and saves what is not saved.
    pub async fn shutdown(&self) {
        let running: Vec<String> = {
            let mut state = self.state();
            state.closing = true;
            state.live.keys().cloned().collect()
        };
        let mut stops = tokio::task::JoinSet::new();
        for id in running {
            let runner = self.arc();
            stops.spawn(async move {
                if let Err(error) = runner.stop(&id).await {
                    tracing::warn!("Codex shutdown: {error}");
                }
            });
        }
        stops.join_all().await;
        self.server.stop().await;
        let remaining: Vec<CancellationToken> = self
            .state()
            .live
            .values()
            .map(|live| live.done.clone())
            .collect();
        for done in remaining {
            let _ = tokio::time::timeout(self.stop_timeout, done.cancelled()).await;
        }
        let ids = self.state().order.clone();
        for id in ids {
            if let Err(error) = self.save(&id).await {
                tracing::warn!("Codex shutdown: {error:#}");
            }
        }
    }
}
