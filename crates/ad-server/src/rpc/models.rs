//! 設定 → 情報 の「更新を確認」 for the model lists.

use serde_json::json;

use super::{Ctx, Router};
use crate::backend::Lists;

pub fn register(router: &mut Router) {
    router.add("modelUpdate.check", |ctx: Ctx, _| async move {
        ctx.app.ops.models.check(&ctx.app, Lists::All).await;
        // Nothing here waits for running tasks: a new list applies at once.
        Ok(json!({ "modelUpdate": ctx.app.ops.models.view(), "busy": false }))
    });
}
