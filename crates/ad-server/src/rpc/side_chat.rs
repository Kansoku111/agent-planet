//! Side chats beside a task, addressed by the task's kind and ID
//! (docs/spec/protocol.md §5.7). Changes arrive as `sideChat` and `sideChatTurn` frames.
//!
//! The requests name the task `taskId`. The old app named it `id`, which a frame uses for the
//! request's own number, so the old window's side chat requests arrived without a task.

use serde::Deserialize;

use super::{Router, parse};
use crate::tasks::SideChoice;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Of {
    kind: String,
    task_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Question {
    kind: String,
    task_id: String,
    text: String,
    /// Absent: the side chat keeps what it runs on, or starts on the task's.
    #[serde(default)]
    choice: Option<SideChoice>,
}

pub fn register(router: &mut Router) {
    router.add("sideChat.get", |ctx, params| async move {
        let Of { kind, task_id } = parse(params)?;
        ctx.app.tasks.side_chat(&kind, &task_id).await
    });
    router.add("sideChat.send", |ctx, params| async move {
        let Question {
            kind,
            task_id,
            text,
            choice,
        } = parse(params)?;
        ctx.app
            .tasks
            .side_chat_send(&kind, &task_id, &text, choice)
            .await
    });
    router.add("sideChat.stop", |ctx, params| async move {
        let Of { kind, task_id } = parse(params)?;
        ctx.app.tasks.side_chat_stop(&kind, &task_id).await
    });
    router.add("sideChat.reset", |ctx, params| async move {
        let Of { kind, task_id } = parse(params)?;
        ctx.app.tasks.side_chat_reset(&kind, &task_id).await
    });
}
