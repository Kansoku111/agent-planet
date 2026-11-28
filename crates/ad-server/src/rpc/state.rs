//! App-wide requests.

use serde_json::json;

use super::Router;
use crate::hello;

pub fn register(router: &mut Router) {
    router.add("state.get", |ctx, _| async move {
        Ok(hello::full_state(&ctx.app))
    });
    // Both replies replace what the window knows, so they must say what is really connected.
    router.add("catalog.refresh", |ctx, _| async move {
        Ok(json!({ "catalog": ctx.app.setup.catalog() }))
    });
    router.add("commandCode.refresh", |ctx, _| async move {
        Ok(json!({ "accounts": hello::connected_accounts(&ctx.app) }))
    });
}
