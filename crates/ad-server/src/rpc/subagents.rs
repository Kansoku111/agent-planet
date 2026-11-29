//! A task's subagents, for the panel beside it. Changes arrive as `subagent` frames.

use serde::Deserialize;
use serde_json::json;

use super::{Router, parse};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct List {
    thread_id: String,
}

pub fn register(router: &mut Router) {
    router.add("subagents.list", |ctx, params| async move {
        let List { thread_id } = parse(params)?;
        Ok(json!({ "subagents": ctx.app.tasks.subagents(&thread_id).await? }))
    });
}
