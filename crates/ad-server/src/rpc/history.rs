//! Browser-initiated history search. Unlike the history MCP, this may include AG transcripts:
//! results go only to the calling window, never into an agent's model context.

use serde::Deserialize;
use serde_json::json;

use super::{Router, parse};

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
}
