//! App-wide requests.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;

use super::{Router, parse};
use crate::hello;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Watch {
    /// Task IDs whose detailed turn/subagent frames this client wants; omit to receive all.
    #[serde(default)]
    ids: Option<Vec<String>>,
    /// False while the page's subagent panel is closed: `subagent` frames come without items.
    #[serde(default)]
    subagent_items: Option<bool>,
    /// The page's data saver (a phone's choice): running turns come less often.
    #[serde(default)]
    saver: Option<bool>,
}

pub fn register(router: &mut Router) {
    router.add("state.get", |ctx, _| async move {
        Ok(hello::state_for(&ctx.app, ctx.client.remote))
    });
    router.add("state.ping", |_, _| async { Ok(Value::Null) });
    router.add("state.watch", |ctx, params| async move {
        let watch: Watch = parse(params)?;
        ctx.client
            .set_watch(watch.ids.map(|ids| ids.into_iter().collect::<HashSet<_>>()));
        ctx.client
            .set_subagent_items(watch.subagent_items.unwrap_or(true));
        ctx.client.set_saver(watch.saver.unwrap_or(false));
        Ok(Value::Null)
    });
}
