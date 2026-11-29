//! The skills of a workspace, for the composer's `/` list and 設定 → スキル.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Reply, Router, parse};
use crate::skills::translate::Engine;
use crate::skills::{self, Skill};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Place {
    thread_id: Option<String>,
    workspace: Option<String>,
    /// For `skills.delete`: the row the user confirmed.
    file: Option<String>,
    target: Option<String>,
    /// For `skills.translate`: the model the user picked.
    engine: Option<String>,
}

pub fn register(router: &mut Router) {
    router.add("skills.list", |ctx, params| async move {
        let found = discover(&ctx, &parse::<Place>(params)?).await?;
        Ok(json!({ "skills": skills::list(&found) }))
    });
    router.add("skills.overview", |ctx, params| async move {
        let found = discover(&ctx, &parse::<Place>(params)?).await?;
        let mut rows = skills::overview(&found);
        ctx.app.translator.annotate(&mut rows);
        Ok(json!({ "skills": rows }))
    });
    // Billed model calls, made only for this request (skills/translate.rs).
    router.add("skills.translate", |ctx, params| async move {
        translate(ctx, parse::<Place>(params)?).await
    });
    router.add("skills.delete", |ctx, params| async move {
        delete(ctx, parse::<Place>(params)?).await
    });
}

/// The task's folder, or the folder the window named.
async fn discover(ctx: &Ctx, place: &Place) -> anyhow::Result<Vec<Skill>> {
    let workspace = match place.thread_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => ctx.app.tasks.workspace_of(id),
        None => place.workspace.clone(),
    };
    let workspace = workspace
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("ワークスペースがありません")?;
    ctx.app.tasks.skills(&workspace).await
}

/// The descriptions of the skills the overview lists, so that no other text can be sent.
async fn translate(ctx: Ctx, place: Place) -> Reply {
    let engine = Engine::parse(place.engine.as_deref())?;
    let descriptions = discover(&ctx, &place)
        .await?
        .into_iter()
        .map(|skill| skill.description)
        .collect();
    let app = &ctx.app;
    let run = app
        .translator
        .translate(descriptions, engine, &app.claude_auth, &app.gp.account);
    tokio::select! {
        translated = run => Ok(json!({ "translated": translated? })),
        // Dropping the run ends claude; GP's own shutdown ends Codex.
        () = app.shutdown.cancelled() => bail!("アプリを終了しています"),
    }
}

/// Only a listed skill can be deleted, so that no other path can be named.
async fn delete(ctx: Ctx, place: Place) -> Reply {
    let found = discover(&ctx, &place).await?;
    let skill = found
        .iter()
        .find(|skill| Some(&*skill.file.to_string_lossy()) == place.file.as_deref())
        .context("この skill は見つかりません")?;
    if Some(&*skill.target.to_string_lossy()) != place.target.as_deref() {
        bail!("削除対象が変わりました。一覧を確認してください");
    }
    let target = skill.target.clone();
    let shown = target.to_string_lossy().into_owned();
    tokio::task::spawn_blocking(move || remove(&target))
        .await
        .context("a file task stopped")?
        .with_context(|| format!("{shown} を削除できません"))?;
    Ok::<Value, anyhow::Error>(json!({ "deleted": shown }))
}

/// A link is removed itself; what it points to stays.
fn remove(target: &Path) -> std::io::Result<()> {
    let kind = std::fs::symlink_metadata(target)?.file_type();
    if kind.is_symlink() {
        // On Windows a link to a folder is removed as a folder.
        return std::fs::remove_file(target).or_else(|_| std::fs::remove_dir(target));
    }
    if kind.is_dir() {
        std::fs::remove_dir_all(target)
    } else {
        std::fs::remove_file(target)
    }
}
