//! Settings, workspaces and projects (the old server/rpc-handlers-workspaces.js; the folder
//! dialogs are in [`super::files`]).

use std::path::Path;

use ad_config::Settings;
use ad_config::settings::{PROJECT_COLOR_COUNT, SettingsError};
use anyhow::bail;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Reply, Router, parse};
use crate::app::App;
use crate::tasks::resolve_workspace;

/// The old app kept this many recent folders.
const WORKSPACES_MAX: usize = 30;
const NAME_MAX: usize = 80;

#[derive(Deserialize)]
struct Patch {
    patch: Value,
}

#[derive(Deserialize)]
struct Folder {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct Color {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    color: Option<Value>,
}

/// Saves a change of the settings and tells every window.
fn change(
    app: &App,
    work: impl FnOnce(&mut Settings) -> Result<(), SettingsError>,
) -> anyhow::Result<()> {
    let before = app.config_view();
    app.backend.settings.mutate(work)?;
    app.publish_config(&before);
    Ok(())
}

fn settings_reply(app: &App) -> Reply {
    Ok(json!({ "settings": app.backend.settings_json() }))
}

/// The display name of a project: kept only when it differs from the folder's own name.
fn rename(settings: &mut Settings, dir: &str, name: &str) {
    // The old app cut at 80 UTF-16 units; this counts characters, never splitting one.
    let label: String = name.trim().chars().take(NAME_MAX).collect();
    let folder = Path::new(dir)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    if !label.is_empty() && Some(&label) != folder.as_ref() {
        settings.project_names.insert(dir.to_string(), label);
    } else {
        settings.project_names.remove(dir);
    }
}

fn forget_last(settings: &mut Settings, dir: &str) {
    if settings.last_workspace.as_deref() == Some(dir) {
        settings.last_workspace = settings.workspaces.first().cloned();
    }
}

/// Adds a folder to the recent workspaces; with `project`, as a project of that name.
pub(super) async fn add_workspace(
    app: &App,
    dir: Option<&str>,
    project: Option<&str>,
) -> anyhow::Result<String> {
    // Resolving '' would give the server's own folder, so an empty path is refused. A path
    // copied from Explorer comes with quotes.
    let text = dir.unwrap_or_default().trim();
    let text = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(text)
        .trim();
    if text.is_empty() {
        bail!("フォルダを指定してください");
    }
    // Fails unless it is a folder that exists.
    let folder = resolve_workspace(text).await?;
    let resolved = folder.to_string_lossy().into_owned();
    if folder == app.backend.my_pc() {
        if project.is_some() {
            bail!("My PC のフォルダはプロジェクトにできません");
        }
        return Ok(resolved);
    }
    let added = resolved.clone();
    change(app, move |settings| {
        settings.workspaces.retain(|entry| *entry != added);
        settings.workspaces.insert(0, added.clone());
        settings.workspaces.truncate(WORKSPACES_MAX);
        // Another project may have taken the color while this one was hidden.
        if settings.hidden_projects.contains(&added)
            && let Some(&color) = settings.project_colors.get(&added)
            && color >= 0
            && settings.project_color_uses(&added, color) > 0
        {
            settings.project_colors.remove(&added);
        }
        settings.hidden_projects.retain(|entry| *entry != added);
        settings.last_workspace = Some(added.clone());
        if let Some(name) = project {
            rename(settings, &added, name);
        }
        Ok(())
    })?;
    Ok(resolved)
}

fn project_path(app: &App, path: Option<String>) -> anyhow::Result<String> {
    path.filter(|path| !path.trim().is_empty() && Path::new(path) != app.backend.my_pc())
        .ok_or_else(|| anyhow::anyhow!("プロジェクトが見つかりません"))
}

pub fn register(router: &mut Router) {
    router.add("settings.update", |ctx: Ctx, params| async move {
        let Patch { patch } = parse(params)?;
        let before = ctx.app.config_view();
        ctx.app.backend.settings.update(&patch)?;
        ctx.app.publish_config(&before);
        settings_reply(&ctx.app)
    });
    router.add("workspace.add", |ctx: Ctx, params| async move {
        let folder: Folder = parse(params)?;
        let path = add_workspace(&ctx.app, folder.path.as_deref(), None).await?;
        Ok(json!({ "path": path }))
    });
    router.add("project.create", |ctx: Ctx, params| async move {
        let folder: Folder = parse(params)?;
        let name = folder.name.unwrap_or_default();
        let path = add_workspace(&ctx.app, folder.path.as_deref(), Some(&name)).await?;
        Ok(json!({ "path": path }))
    });
    router.add("project.rename", |ctx: Ctx, params| async move {
        let folder: Folder = parse(params)?;
        let Some(path) = folder.path.filter(|path| !path.is_empty()) else {
            bail!("プロジェクトが見つかりません");
        };
        let name = folder.name.unwrap_or_default();
        change(&ctx.app, move |settings| {
            rename(settings, &path, &name);
            Ok(())
        })?;
        settings_reply(&ctx.app)
    });
    router.add("project.color", |ctx: Ctx, params| async move {
        let request: Color = parse(params)?;
        let Some(path) = request.path.filter(|path| !path.is_empty()) else {
            bail!("プロジェクトが見つかりません");
        };
        let Some(color) = request
            .color
            .as_ref()
            .and_then(Value::as_i64)
            .filter(|color| (-1..PROJECT_COLOR_COUNT).contains(color))
        else {
            bail!("この色は選べません");
        };
        change(&ctx.app, move |settings| {
            settings.project_colors.insert(path, color);
            Ok(())
        })?;
        settings_reply(&ctx.app)
    });
    router.add("project.hide", |ctx: Ctx, params| async move {
        let folder: Folder = parse(params)?;
        let path = project_path(&ctx.app, folder.path)?;
        change(&ctx.app, move |settings| {
            if !settings.hidden_projects.contains(&path) {
                settings.hidden_projects.push(path.clone());
            }
            settings.workspaces.retain(|entry| *entry != path);
            forget_last(settings, &path);
            Ok(())
        })?;
        settings_reply(&ctx.app)
    });
    router.add("workspace.remove", |ctx: Ctx, params| async move {
        let folder: Folder = parse(params)?;
        let Some(path) = folder.path else {
            bail!("プロジェクトが見つかりません");
        };
        change(&ctx.app, move |settings| {
            settings.workspaces.retain(|entry| *entry != path);
            settings.project_names.remove(&path);
            settings.project_colors.remove(&path);
            forget_last(settings, &path);
            Ok(())
        })?;
        settings_reply(&ctx.app)
    });
}
