//! Follow-ups the server keeps while a turn runs.
//!
//! A message sent from a window with `queue: true` while a turn is running waits in the task's
//! `queued` list (saved in `threads.json`) instead of staying only in the window's outbox. The
//! server starts it as the next turn when the running one ends, so the queue goes on when the
//! window is closed, another device is used, or the app restarts.

use super::*;

impl Tasks {
    /// `thread.send` from a window. With `queue`, a message for a running task waits on the
    /// server; without it the old refusal (`Busy`) stands.
    pub async fn send_from_window(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
        queue: bool,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        if queue && self.live_task(id).is_some() {
            return self.enqueue_locked(id, payload, message_id).await;
        }
        self.send_locked(id, payload, message_id, Origin::User)
            .await
    }

    /// The caller holds the task's operation lock and the task has a running turn.
    async fn enqueue_locked(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
    ) -> anyhow::Result<Value> {
        let thread = self.check_open(id)?;
        if let Some(owner) = self.owner() {
            owner.guard(&thread)?;
        }
        if let Some(live) = self.live_task(id)
            && let Some(receipt) = live.lock().transcript.receipt(&message_id)
        {
            return replay(receipt, &payload);
        }
        check_not_empty(&payload)?;
        let before = thread.queued();
        if let Some(existing) = before.iter().find(|entry| entry.id == message_id) {
            if existing.payload != payload {
                bail!(MISMATCH);
            }
            return Ok(queued_reply(&message_id));
        }
        let mut queued = before.clone();
        queued.push(QueuedMessage {
            id: message_id.clone(),
            payload,
            error: None,
            at: now_ms(),
        });
        self.edit(id, |thread| thread.set_queued(&queued));
        if let Err(error) = self.save_index().await {
            self.edit(id, |thread| thread.set_queued(&before));
            return Err(error.context("送信待ちを保存できませんでした"));
        }
        self.publish_thread(id);
        Ok(queued_reply(&message_id))
    }

    /// `thread.retryQueued`: tries a follow-up whose turn could not be started once more.
    pub async fn retry_queued(
        self: &Arc<Self>,
        id: &str,
        message_id: &str,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        self.check_open(id)?;
        let Some(before) = self.thread(id).map(|thread| thread.queued()) else {
            bail!(NOT_FOUND);
        };
        let mut queued = before.clone();
        let Some(entry) = queued.iter_mut().find(|entry| entry.id == message_id) else {
            return Ok(json!({ "retrying": false }));
        };
        entry.error = None;
        self.edit(id, |thread| thread.set_queued(&queued));
        if let Err(error) = self.save_index().await {
            self.edit(id, |thread| thread.set_queued(&before));
            return Err(error.context("送信待ちを保存できませんでした"));
        }
        self.publish_thread(id);
        self.drain_queued_locked(id).await;
        Ok(json!({ "retrying": true }))
    }

    /// `thread.dropQueued`: removes a waiting follow-up. Removing the head lets the next one
    /// start when no turn is running.
    pub async fn drop_queued(
        self: &Arc<Self>,
        id: &str,
        message_id: &str,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        self.check_open(id)?;
        let removed = self.remove_queued(id, message_id).await;
        if removed {
            self.drain_queued_locked(id).await;
        }
        Ok(json!({ "removed": removed }))
    }

    /// Asks the queue worker to start the next queued follow-up (from a turn's ending).
    pub(super) fn schedule_drain(&self, id: &str) {
        let _ = self.drain_wakeup.send(id.to_string());
    }

    /// Starts the next queued follow-up if no turn is running.
    pub(crate) async fn drain_queued(self: &Arc<Self>, id: &str) {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        self.drain_queued_locked(id).await;
    }

    /// The caller holds the task's operation lock.
    async fn drain_queued_locked(self: &Arc<Self>, id: &str) {
        loop {
            if self.closing.is_cancelled() || self.live_task(id).is_some() {
                return;
            }
            let Some(head) = self
                .thread(id)
                .and_then(|thread| thread.queued().into_iter().next())
            else {
                return;
            };
            if head.error.is_some() {
                // Waits for the user to drop it.
                return;
            }
            match self
                .send_locked(id, head.payload.clone(), head.id.clone(), Origin::User)
                .await
            {
                Ok(_) => {
                    // When the message already had a receipt (the app stopped between starting
                    // the turn and removing it here), send_locked only replayed it.
                    let started = self.live_task(id).is_some();
                    self.remove_queued(id, &head.id).await;
                    if started {
                        return;
                    }
                }
                Err(error) if self.closing.is_cancelled() => {
                    tracing::info!("queued message left for the next start: {error:#}");
                    return;
                }
                Err(error) => {
                    tracing::warn!("cannot start the queued message of task {id}: {error:#}");
                    self.set_queued_error(id, &head.id, &format!("{error:#}"))
                        .await;
                    return;
                }
            }
        }
    }

    /// Removes one entry from the task's `queued` list and saves the list.
    pub(super) async fn remove_queued(self: &Arc<Self>, id: &str, message_id: &str) -> bool {
        let Some(before) = self.thread(id).map(|thread| thread.queued()) else {
            return false;
        };
        let mut queued = before.clone();
        let len = queued.len();
        queued.retain(|entry| entry.id != message_id);
        if queued.len() == len {
            return false;
        }
        self.edit(id, |thread| thread.set_queued(&queued));
        if let Err(error) = self.save_index().await {
            tracing::warn!("cannot save the follow-up queue: {error:#}");
            self.edit(id, |thread| thread.set_queued(&before));
            return false;
        }
        self.publish_thread(id);
        true
    }

    async fn set_queued_error(self: &Arc<Self>, id: &str, message_id: &str, error: &str) {
        let Some(before) = self.thread(id).map(|thread| thread.queued()) else {
            return;
        };
        let mut queued = before.clone();
        let Some(entry) = queued.iter_mut().find(|entry| entry.id == message_id) else {
            return;
        };
        entry.error = Some(error.to_string());
        self.edit(id, |thread| thread.set_queued(&queued));
        if let Err(error) = self.save_index().await {
            tracing::warn!("cannot save the follow-up queue: {error:#}");
            self.edit(id, |thread| thread.set_queued(&before));
            return;
        }
        self.publish_thread(id);
    }

    /// Starts the queues saved with the tasks at startup: the app may have stopped while
    /// windows were closed and follow-ups were still waiting.
    pub fn resume_queued(self: &Arc<Self>) {
        let ids: Vec<String> = lock(&self.index)
            .threads
            .iter()
            .filter(|thread| thread.side_chat_of.is_none() && !thread.queued().is_empty())
            .map(|thread| thread.id.clone())
            .collect();
        for id in ids {
            self.schedule_drain(&id);
        }
    }

    /// Whether any task has a follow-up the server will start on its own (one marked with an
    /// error waits for the user).
    pub fn has_queued(&self) -> bool {
        lock(&self.index).threads.iter().any(|thread| {
            thread
                .queued()
                .first()
                .is_some_and(|head| head.error.is_none())
        })
    }
}

pub(super) fn queued_reply(message_id: &str) -> Value {
    json!({ "status": "queued", "messageId": message_id })
}
