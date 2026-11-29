//! App-wide requests.

use serde_json::json;

use super::Router;
use crate::hello;

pub fn register(router: &mut Router) {
    router.add("state.get", |ctx, _| async move {
        Ok(hello::full_state(&ctx.app))
    });
    // The reply replaces what the window knows, so it must say what is really connected.
    router.add("catalog.refresh", |ctx, _| async move {
        Ok(json!({ "catalog": ctx.app.setup.catalog() }))
    });
}
