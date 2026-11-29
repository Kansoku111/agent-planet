//! Importing the old app's data (設定 → 取り込み; crates/ad-import, src/importing.rs). These
//! read and copy files anywhere on the PC: when phones can connect, they must not be offered
//! to them.

use std::path::PathBuf;

use ad_import::{Options, default_old_home, looks_like_old_home};
use serde::Deserialize;
use serde_json::json;

use super::{Ctx, Router, parse};
use crate::importing;
use crate::tasks::user_home;

#[derive(Deserialize)]
struct Source {
    #[serde(default)]
    source: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    #[serde(default)]
    source: String,
    /// Copy the API keys not set here yet. Only when the user ticked it.
    #[serde(default)]
    api_keys: bool,
}

/// The old app's usual folder, when there is one. Only offered in the screen: nothing is
/// imported until the user asks.
fn suggested() -> Option<PathBuf> {
    default_old_home(&|name| std::env::var(name).ok()).filter(|path| looks_like_old_home(path))
}

pub fn register(router: &mut Router) {
    router.add("import.defaultSource", |ctx: Ctx, _| async move {
        let found = tokio::task::spawn_blocking(suggested).await?;
        let path = found.filter(|path| *path != ctx.app.paths.home);
        Ok(json!({ "path": path }))
    });
    router.add("import.pickSource", |ctx: Ctx, _| async move {
        let found = tokio::task::spawn_blocking(suggested).await?;
        let initial = found.or_else(user_home).unwrap_or_default();
        let title = "旧版の Agent Desk のデータフォルダーを選択";
        let path = ctx.app.desktop.pick_folder(title, &initial).await;
        Ok(json!({ "path": path }))
    });
    router.add("import.preview", |ctx: Ctx, params| async move {
        let Source { source } = parse(params)?;
        let preview = importing::preview(ctx.app, source).await?;
        Ok(json!({ "preview": preview }))
    });
    router.add("import.run", |ctx: Ctx, params| async move {
        let Run { source, api_keys } = parse(params)?;
        let report = importing::run(ctx.app, source, Options { api_keys }).await?;
        Ok(json!({ "report": report }))
    });
    router.add("import.status", |ctx: Ctx, _| async move {
        Ok(ctx.app.import.status())
    });
}
