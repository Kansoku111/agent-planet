//! Removing a task and its files.

use super::*;

impl Tasks {
    /// `thread.remove`: stops the turn, then deletes the task and its files.
    pub async fn remove(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let Some(thread) = self.thread(id) else {
            return Ok(());
        };
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        lock(&self.removing).insert(id.to_string());
        let result = self.delete(&thread).await;
        lock(&self.removing).remove(id);
        if result.is_ok() && thread.side_chat_of.is_none() {
            self.side_chat_source_removed(side_chat::THREAD, id).await;
        }
        result
    }

    /// Removes the hidden task of a side chat.
    pub(super) async fn remove_hidden(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let Some(thread) = self
            .thread(id)
            .filter(|thread| thread.side_chat_of.is_some())
        else {
            return Ok(());
        };
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        lock(&self.removing).insert(id.to_string());
        let result = self.delete(&thread).await;
        lock(&self.removing).remove(id);
        result
    }

    pub(super) async fn delete(self: &Arc<Self>, thread: &Thread) -> anyhow::Result<()> {
        let id = &thread.id;
        if let Some(live) = self.live_task(id) {
            live.cancel.cancel();
            live.finished().await;
        }
        if let Some(host) = self.builtin_mcp.get() {
            host.close_browser(id).await;
        }
        self.ptc.forget(id);
        // Read before deleting, to find the attachments. A damaged conversation can still be
        // deleted; its attachments stay.
        let files = match self.transcript_of(id).await {
            Ok(transcript) => attachment_files(&transcript),
            Err(error) => {
                tracing::warn!("cannot read the conversation to delete: {error:#}");
                Vec::new()
            }
        };
        let removing = id.clone();
        // A task may have acquired its session while remove() was waiting for the first turn.
        let session = self
            .thread(id)
            .and_then(|current| current.session_id)
            .or_else(|| thread.session_id.clone());
        self.change_and_save_index(
            move |index| {
                let position = index.threads.iter().position(|entry| entry.id == removing);
                let entry = position.map(|position| (position, index.threads.remove(position)));
                (entry, mark_deleted(&mut index.create_receipts, &removing))
            },
            |index, (entry, marked)| {
                if let Some((position, entry)) = entry {
                    let position = position.min(index.threads.len());
                    index.threads.insert(position, entry);
                }
                unmark_deleted(&mut index.create_receipts, &marked);
            },
        )
        .await
        .map_err(|error| error.context("削除を保存できませんでした"))?;
        let (store, dir) = (self.store.clone(), self.paths.attachments.clone());
        let saved_session = session.clone();
        let id_owned = id.clone();
        blocking(move || {
            subagents::record::delete(&store, &id_owned)?;
            store.delete(&id_owned, saved_session.as_deref())?;
            attachments::remove(&dir, &files);
            Ok(())
        })
        .await
        .unwrap_or_else(|error| tracing::warn!("cannot delete the task files: {error:#}"));
        if let Some(session) = &session {
            self.setup.close_session(session);
        }
        lock(&self.instructions).remove(id);
        lock(&self.operations).remove(id);
        if thread.side_chat_of.is_none() {
            let _order = lock(&self.publishing);
            self.hub.broadcast("removed", json!({ "threadId": id }));
        }
        self.tell_owner(owner::Heard::Removed {
            thread_id: id.to_string(),
        });
        Ok(())
    }
}
