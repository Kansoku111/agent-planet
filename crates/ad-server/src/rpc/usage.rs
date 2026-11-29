//! 設定 → 使用量 (the old server/rpc-handlers-accounts.js).

use std::sync::Arc;
use std::time::Duration;

use ad_config::{ApiKeyKind, credentials::key_problem};
use anyhow::bail;
use serde::Deserialize;
use serde_json::json;

use super::{Ctx, Router, parse};
use crate::app::App;
use crate::ops::usage::claude_cost::Status;

/// What the screen accepts as recent when it opens.
const SHOWN_WITHIN_MS: u64 = 10 * 60 * 1000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Get {
    #[serde(default)]
    max_age_ms: Option<u64>,
}

#[derive(Deserialize)]
struct SetAdminKey {
    #[serde(default)]
    key: Option<String>,
}

fn usage_reply(app: &App) -> serde_json::Value {
    json!({ "usage": app.ops.usage.state() })
}

/// Reads one day of costs with the key before saving it.
async fn set_admin_key(app: Arc<App>, request: SetAdminKey) -> super::Reply {
    let key = request.key.unwrap_or_default();
    let key = key.trim();
    if key.is_empty() {
        bail!("Admin API キーを入力してください");
    }
    if let Some(problem) = key_problem(ApiKeyKind::AnthropicAdmin, key) {
        bail!("{problem}");
    }
    let day_ago = ad_core::now_ms() - 86_400_000;
    // A service that cannot be reached says nothing about the key: it is saved.
    let check = match app.ops.usage.cost.fetch(key, day_ago).await {
        Ok(_) => "ok",
        Err(refused) => match refused.status {
            Status::Invalid => bail!("このキーは認証に失敗しました。キーを確認してください。"),
            Status::Forbidden => bail!(
                "このキーでは組織の使用量を読めません（{}）。Admin API キーを使ってください。",
                refused.message
            ),
            _ => "error",
        },
    };
    let before = app.config_view();
    app.backend
        .credentials
        .set_api_key(ApiKeyKind::AnthropicAdmin, key)?;
    app.publish_config(&before);
    app.ops.usage.refresh_cost(None).await;
    let mut reply = usage_reply(&app);
    reply["check"] = check.into();
    Ok(reply)
}

pub fn register(router: &mut Router) {
    router.add("usage.get", |ctx: Ctx, params| async move {
        let Get { max_age_ms } = parse(params)?;
        let max_age = Duration::from_millis(max_age_ms.unwrap_or(SHOWN_WITHIN_MS));
        ctx.app.ops.usage.refresh_cost(Some(max_age)).await;
        Ok(usage_reply(&ctx.app))
    });
    router.add("usage.setAdminKey", |ctx: Ctx, params| async move {
        set_admin_key(ctx.app, parse(params)?).await
    });
    router.add("usage.removeAdminKey", |ctx: Ctx, _| async move {
        let before = ctx.app.config_view();
        ctx.app
            .backend
            .credentials
            .remove_api_key(ApiKeyKind::AnthropicAdmin)?;
        ctx.app.publish_config(&before);
        ctx.app.ops.usage.refresh_cost(None).await;
        Ok(usage_reply(&ctx.app))
    });
}
