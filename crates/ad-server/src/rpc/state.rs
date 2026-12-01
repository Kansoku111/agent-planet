//! App-wide requests.

use serde_json::Value;

use super::Router;
use crate::hello;

pub fn register(router: &mut Router) {
    router.add("state.get", |ctx, _| async move {
        Ok(hello::state_for(&ctx.app, ctx.client.remote))
    });
    router.add("state.ping", |_, _| async { Ok(Value::Null) });
}
