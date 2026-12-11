//! Browser-initiated history search. Unlike the history MCP, this may include AG transcripts:
//! results go only to the calling window, never into an agent's model context.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context as _;
use serde::Deserialize;
use serde_json::json;

use super::{Router, parse};
use crate::session_data;

/// `taskId`, since `id` is the frame's own.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    kind: String,
    task_id: String,
}

#[derive(Deserialize)]
struct Query {
    query: String,
    #[serde(default)]
    offset: usize,
}

pub fn register(router: &mut Router) {
    router.add("history.search", |ctx, params| async move {
        let Query { query, offset } = parse(params)?;
        let history = ctx.app.history.clone();
        tokio::task::spawn_blocking(move || {
            history.search(
                &json!({ "query": query, "all_workspaces": true, "limit": 20, "offset": offset }),
            )
        })
        .await?
    });
    // 「セッションのデータ」: reads the task's saved conversation; asks no model.
    router.add("session.data", |ctx, params| async move {
        let Task { kind, task_id: id } = parse(params)?;
        let task_kind = session_data::task_kind(&kind).context("不明な種類のタスクです")?;
        let app = ctx.app.clone();
        let session = tokio::task::spawn_blocking(move || {
            app.history.task_turns(&kind, &id, &app.session_turns)
        })
        .await??;
        let Some(session) = session else {
            return Ok(session_data::summarize(task_kind, &[], &HashSet::new()));
        };
        let workspace = Path::new(&session.workspace);
        // Without the folder's skills only a skill tool's calls are known.
        let found = match workspace.is_absolute() {
            true => ctx.app.tasks.skills(workspace).await.unwrap_or_default(),
            false => Vec::new(),
        };
        let known: HashSet<&str> = found.iter().map(|skill| skill.name.as_str()).collect();
        Ok(session_data::summarize(task_kind, &session.turns, &known))
    });
}
