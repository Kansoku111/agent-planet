//! 設定 → スマホ. All of it is refused to phones (src/ws.rs).

use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use super::{Ctx, Router, parse};
use crate::app::App;

#[derive(Deserialize)]
struct Set {
    #[serde(default)]
    enabled: bool,
}

fn remote_reply(app: &App) -> serde_json::Value {
    json!({ "remoteAccess": app.ops.remote.view() })
}

/// Saved first, so that the next start of the app does the same.
async fn set(app: Arc<App>, request: Set) -> super::Reply {
    let before = app.config_view();
    app.backend.settings.mutate(|settings| {
        settings.remote_access = request.enabled;
        Ok(())
    })?;
    app.publish_config(&before);
    if request.enabled {
        app.ops.remote.start().await?;
    } else {
        app.ops.remote.stop().await;
    }
    Ok(remote_reply(&app))
}

pub fn register(router: &mut Router) {
    router.add("remote.set", |ctx: Ctx, params| async move {
        set(ctx.app, parse(params)?).await
    });
    router.add("remote.rotate", |ctx: Ctx, _| async move {
        ctx.app.ops.remote.rotate().await?;
        Ok(remote_reply(&ctx.app))
    });
    // Asks Tailscale again, e.g. after the user installed it or signed in.
    router.add("remote.recheck", |ctx: Ctx, _| async move {
        ctx.app.ops.remote.recheck().await;
        Ok(remote_reply(&ctx.app))
    });
    // Adds a Windows Firewall rule for the phone port; Windows asks for an admin's OK.
    router.add("remote.allowFirewall", |ctx: Ctx, _| async move {
        ctx.app.ops.remote.allow_firewall().await?;
        Ok(remote_reply(&ctx.app))
    });
}
