//! Folder dialogs, the files an answer mentions, a terminal in a workspace and its git state
//! (the old server/rpc-handlers-workspaces.js).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::settings::add_workspace;
use super::{Ctx, Router, parse};
use crate::app::App;
use crate::desktop::{self, OpenHow};
use crate::file_refs::{self, Resolved};
use crate::tasks::user_home;

/// The UI asks about at most this many references at once.
const REFS_MAX: usize = 100;

#[derive(Deserialize)]
struct Stat {
    #[serde(default)]
    refs: Vec<Value>,
    #[serde(default)]
    workspace: Option<String>,
}

#[derive(Deserialize)]
struct Open {
    #[serde(default, rename = "ref")]
    reference: String,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    how: String,
}

#[derive(Deserialize)]
struct Target {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    target: Option<String>,
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("処理を完了できませんでした")
}

/// The reference if it exists, and whether opening it would run a program.
fn find(reference: &str, workspace: Option<&str>) -> Option<(Resolved, bool)> {
    let home = user_home();
    let found = file_refs::resolve(reference, workspace.map(Path::new), home.as_deref())?;
    let runnable = !found.directory && file_refs::is_runnable(&found.file);
    Some((found, runnable))
}

/// Which of the references exist (the UI makes those clickable).
fn stat_all(refs: Vec<Value>, workspace: Option<String>) -> Map<String, Value> {
    let home = user_home();
    refs.iter()
        .take(REFS_MAX)
        .filter_map(Value::as_str)
        .map(|reference| {
            let workspace = workspace.as_deref().map(Path::new);
            let found = file_refs::resolve(reference, workspace, home.as_deref()).map(|found| {
                json!({
                    "file": found.file.to_string_lossy(),
                    "line": found.line,
                    "directory": found.directory,
                })
            });
            (reference.to_string(), found.unwrap_or(Value::Null))
        })
        .collect()
}

/// Where the folder dialog starts: beside the most recent project, else the home folder.
async fn suggested_parent(app: &App) -> anyhow::Result<PathBuf> {
    let recent = app.backend.settings.get().workspaces.clone();
    let my_pc = app.backend.my_pc().to_path_buf();
    blocking(move || {
        recent
            .iter()
            .map(Path::new)
            .find(|dir| *dir != my_pc && dir.exists())
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(user_home)
            .unwrap_or_default()
    })
    .await
}

async fn pick(app: &App, title: &str) -> anyhow::Result<Option<String>> {
    let initial = suggested_parent(app).await?;
    Ok(app.desktop.pick_folder(title, &initial).await)
}

pub fn register(router: &mut Router) {
    router.add("workspace.pick", |ctx: Ctx, _| async move {
        let path = match pick(&ctx.app, "ワークスペースにするフォルダーを選択").await?
        {
            Some(chosen) => Some(add_workspace(&ctx.app, Some(&chosen), None).await?),
            None => None,
        };
        Ok(json!({ "path": path }))
    });
    // Chooses a folder without adding it (the project dialog adds it when it creates).
    router.add("folder.pick", |ctx: Ctx, _| async move {
        let path = pick(&ctx.app, "ソースフォルダーを選択").await?;
        Ok(json!({ "path": path }))
    });
    router.add("file.stat", |_, params| async move {
        let Stat { refs, workspace } = parse(params)?;
        let files = blocking(move || stat_all(refs, workspace)).await?;
        Ok(json!({ "files": files }))
    });
    // Explorer can reuse one view for several requests: on Windows each opening and the check
    // of its selection run in turn, in the order they came.
    let order = Arc::new(tokio::sync::Mutex::new(()));
    router.add("file.open", move |ctx: Ctx, params| {
        let order = order.clone();
        async move {
            let request: Open = parse(params)?;
            let how = match request.how.as_str() {
                "open" => OpenHow::Open,
                "reveal" => OpenHow::Reveal,
                _ => bail!("不明な開き方です"),
            };
            let _turn = match cfg!(windows) {
                true => Some(order.lock().await),
                false => None,
            };
            let reference = request.reference.clone();
            let found = blocking(move || find(&reference, request.workspace.as_deref())).await?;
            let Some((found, runnable)) = found else {
                bail!("ファイルが見つかりません: {}", request.reference);
            };
            // Programs and scripts are shown, never started, by a click in an answer.
            let revealed = how == OpenHow::Open && runnable;
            let how = if revealed { OpenHow::Reveal } else { how };
            let background = ctx.app.desktop.open_file(&found.file, how).await?;
            let mut reply = json!({ "file": found.file.to_string_lossy(), "revealed": revealed });
            if background {
                reply["background"] = true.into();
            }
            Ok(reply)
        }
    });
    router.add("workspace.open", |ctx: Ctx, params| async move {
        let Target { path, target } = parse(params)?;
        if target.as_deref() != Some("terminal") || !desktop::has_terminal() {
            bail!("この環境では開けません");
        }
        let path = path.unwrap_or_default();
        let dir = PathBuf::from(&path);
        let check = dir.clone();
        if !blocking(move || check.is_absolute() && check.is_dir()).await? {
            bail!("フォルダが見つかりません: {path}");
        }
        ctx.app.desktop.open_terminal(&dir).await?;
        Ok(Value::Null)
    });
    router.add("workspace.git", |_, params| async move {
        let Target { path, .. } = parse(params)?;
        let git = match path {
            Some(path) => desktop::git_info(Path::new(&path)).await,
            None => None,
        };
        Ok(json!({ "git": git }))
    });
}
