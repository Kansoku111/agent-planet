//! Tasks brought from the old app (src/importing.rs). The list is kept in memory, so an
//! import adds them here: `threads.json` written behind its back would be undone by the next
//! save.

use ad_core::Message;
use anyhow::bail;

use super::model::{Thread, Transcript};
use super::{CLOSING, Tasks, lock};

const TAKEN: &str = "同じ ID のタスクがあります";

impl Tasks {
    pub fn has_task(&self, id: &str) -> bool {
        self.thread(id).is_some()
    }

    /// Whether files of a task of this ID or of this session are there.
    pub fn has_task_files(&self, id: &str, session: &str) -> bool {
        self.store.has_files(id, session)
    }

    /// Writes an imported task's files, then adds it to the list; `history` is the model
    /// history of its session. A failure leaves the list as it was. Blocks.
    pub fn add_imported(
        &self,
        thread: Thread,
        transcript: &Transcript,
        history: &[Message],
    ) -> anyhow::Result<()> {
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        let id = thread.id.clone();
        if self.has_task(&id) {
            bail!(TAKEN);
        }
        self.store.save_transcript(&id, transcript)?;
        if let Some(session) = &thread.session_id {
            self.store.rewrite_session(session, history)?;
        }
        {
            let _order = lock(&self.writing_index);
            let index = {
                let mut index = lock(&self.index);
                if index.threads.iter().any(|known| known.id == id) {
                    bail!(TAKEN);
                }
                index.threads.push(thread);
                index.clone()
            };
            if let Err(error) = self.store.save_index(&index) {
                lock(&self.index).threads.retain(|known| known.id != id);
                return Err(error);
            }
        }
        self.publish_thread(&id);
        Ok(())
    }
}
