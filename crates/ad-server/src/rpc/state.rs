//! App-wide requests.

use super::Router;
use crate::hello;

pub fn register(router: &mut Router) {
    router.add("state.get", |ctx, _| async move {
        Ok(hello::full_state(&ctx.app))
    });
}
