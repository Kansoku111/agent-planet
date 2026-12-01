//! Updates (設定 → 情報) and the restart button.

use serde_json::{Value, json};

use super::{Ctx, Router};
use crate::ops::update::Cli;

pub fn register(router: &mut Router) {
    router.add("updates.check", |ctx: Ctx, _| async move {
        let app = &ctx.app;
        let (updates, ()) = tokio::join!(app.ops.update.check(), app.agy.refresh(&app.hub));
        Ok(json!({ "updates": updates }))
    });
    router.add("updates.updateClaude", |ctx: Ctx, _| async move {
        Ok(json!({ "updates": ctx.app.ops.update.update_cli(Cli::Claude).await }))
    });
    router.add("updates.updateAgy", |ctx: Ctx, _| async move {
        let app = &ctx.app;
        let updates = app.ops.update.update_cli(Cli::Agy).await;
        // A new agy may offer other models.
        app.agy.refresh(&app.hub).await;
        Ok(json!({ "updates": updates }))
    });
    // Replaces this PC's program: refused to phones (src/ws.rs).
    router.add("updates.installApp", |ctx: Ctx, _| async move {
        let updates = ctx.app.ops.update.install_app(&ctx.app).await?;
        Ok(json!({ "updates": updates }))
    });
    router.add("app.restart", |ctx: Ctx, _| async move {
        ctx.app.ops.update.restart(&ctx.app).await?;
        Ok(Value::Null)
    });
}
