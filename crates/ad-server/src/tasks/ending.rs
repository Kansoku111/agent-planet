//! A turn's end: the ending recorded, saved and told to the windows and the task's owner.

use super::*;

impl Tasks {
    /// Closes a turn: records the ending, saves, then tells the windows.
    pub(super) async fn finish(self: &Arc<Self>, live: &Arc<LiveTask>, ending: Ending) {
        let _steering = live.steering.lock().await;
        let closing = self.closing.is_cancelled();
        let provider = self
            .thread(&live.thread_id)
            .and_then(|thread| thread.model)
            .and_then(|model| ad_config::model_value::parse_model_value(&model))
            .map(|(provider, _)| provider)
            .unwrap_or_default();
        let selected = self
            .thread(&live.thread_id)
            .map(|thread| (thread.model, thread.effort));
        let (status, context, planned) = {
            let mut state = live.lock();
            let waiting = match std::mem::replace(&mut state.agent, AgentSlot::Closing) {
                AgentSlot::Preparing(waiting) => waiting.len(),
                _ => 0,
            };
            state.approvals.clear();
            let (recorder, turn) = state.parts();
            // A turn the shutdown stopped was not stopped by the user.
            let (status, error) = if closing && ending.status == TurnStatus::Cancelled {
                (
                    TurnStatus::Error,
                    Some(model::TurnError {
                        message: CUT_OFF.into(),
                        detail: None,
                    }),
                )
            } else {
                let error = ending
                    .error
                    .as_ref()
                    .map(|raw| errors::describe(raw, &provider));
                (ending.status, error)
            };
            recorder.finish(turn, status);
            if ending.undelivered + waiting > 0 {
                turn.items.push(Item::notice(
                    "warning",
                    "追加の指示は、モデルに届く前に作業が止まりました。必要なら送り直してください。",
                ));
            }
            turn.status = status;
            turn.ended_at = Some(now_ms());
            turn.stop_reason = ending.stop_reason.map(str::to_string);
            turn.error = error;
            turn.drop_unsettled_speed();
            let planned = (status == TurnStatus::Error && live.side_chat.is_none() && !closing)
                .then(|| fallback::plan(turn, live, selected))
                .flatten();
            (status, state.recorder.context, planned)
        };
        // A stop, a failure or a cut-off answer ends the goal's own continuation.
        if status != TurnStatus::Done || ending.stop_reason == Some("max_tokens") {
            self.disarm_goal(&live.thread_id);
        }
        if let Err(error) = self.save_conversation(live).await {
            tracing::warn!("cannot save the conversation, trying again: {error:#}");
            tokio::time::sleep(Duration::from_millis(500)).await;
            if let Err(error) = self.save_conversation(live).await {
                tracing::error!("cannot save the conversation: {error:#}");
                live.notice(
                    "warning",
                    &format!("この会話を保存できませんでした: {error:#}"),
                );
            }
        }
        self.edit(&live.thread_id, |thread| {
            thread.updated_at = now_ms();
            thread.failed = status == TurnStatus::Error;
            if context.is_some() {
                thread.usage = context;
            }
        });
        if let Err(error) = self.save_index().await {
            tracing::warn!("cannot save the task list: {error:#}");
        }
        // Marked before the turn leaves `live`, so that the app never looks idle between
        // the two.
        let switch = planned.map(|planned| {
            let cancel = CancellationToken::new();
            lock(&self.switching).insert(live.thread_id.clone(), cancel.clone());
            (planned, cancel)
        });
        let ended = self
            .owner()
            .is_some()
            .then(|| ended_turn(live, status, ending.error, closing));
        // Removed before the windows hear of the ending, so they can send the next message.
        lock(&self.live).remove(&live.thread_id);
        self.publish_turn(live);
        self.publish_thread(&live.thread_id);
        let thread = self.thread(&live.thread_id);
        // A team's child reports to its leader.
        if live.side_chat.is_none()
            && !self.is_pending(&live.thread_id)
            && !thread.as_ref().is_some_and(owner::is_team_child)
        {
            let title = thread.map(|thread| thread.title).unwrap_or_default();
            self.hub.broadcast(
                "notify",
                json!({
                    "kind": "turn-finished", "threadId": live.thread_id,
                    "title": title, "status": status,
                }),
            );
        }
        if let Some(extensions) = self.extensions.get() {
            extensions.turn_ended();
        }
        if let Some(ended) = ended {
            self.tell_owner(owner::Heard::ApprovalsChanged {
                thread_id: live.thread_id.clone(),
                open: Vec::new(),
            });
            self.tell_owner(owner::Heard::Finished(Box::new(ended)));
        }
        live.done.send_replace(true);
        if let Some((planned, cancel)) = switch {
            self.spawn_switch(live.thread_id.clone(), planned, cancel);
        }
    }
}
