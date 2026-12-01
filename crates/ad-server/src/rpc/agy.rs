//! AGY tasks (`agy.task.*`): Antigravity's own agent, run by the user's agy over ACP. Their
//! questions are answered with `permission.respond`, as an ordinary task's.

use std::path::Path;

use ad_claude::agy_tasks::{Image, MODES, Meta, NewTask, Patch};
use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Reply, Router, parse};
use crate::app::App;

const NOT_FOUND: &str = "AGY タスクが見つかりません";
const TEAM_SETTINGS: &str = "チームの実行設定はチーム設定から変更してください";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Create {
    workspace: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskId {
    task_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    task_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    task_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

fn task(app: &App, id: &str) -> anyhow::Result<(Meta, Value)> {
    let runner = &app.agy_tasks;
    runner.meta(id).zip(runner.get(id)).context(NOT_FOUND)
}

fn decorated(app: &App, mut task: Value) -> Value {
    app.teams.decorate_agy(&mut task);
    task
}

/// Why a model cannot run now; an empty one is AGY's own choice.
fn check_model(app: &App, model: Option<&str>) -> anyhow::Result<()> {
    match model.filter(|model| !model.is_empty()) {
        Some(model) => match app.agy.unusable(model) {
            Some(reason) => bail!(reason),
            None => Ok(()),
        },
        None => Ok(()),
    }
}

async fn create(app: &App, request: Create) -> Reply {
    if let Some(mode) = &request.mode
        && !MODES.contains(&mode.as_str())
    {
        bail!("AGY のモードが不正です");
    }
    check_model(app, request.model.as_deref())?;
    let workspace = crate::tasks::resolve_workspace(&request.workspace)
        .await?
        .to_string_lossy()
        .into_owned();
    let task = app.agy_tasks.create(NewTask {
        workspace: workspace.clone(),
        model: request.model,
        mode: request.mode,
        ..NewTask::default()
    })?;
    let before = app.config_view();
    app.backend.settings.mutate(|settings| {
        if Path::new(&workspace) != app.backend.my_pc()
            && !settings.workspaces.iter().any(|entry| *entry == workspace)
        {
            settings.workspaces.insert(0, workspace.clone());
        }
        Ok(())
    })?;
    app.publish_config(&before);
    Ok(json!({ "task": decorated(app, task) }))
}

async fn send(ctx: Ctx, message: Message) -> Reply {
    let app = &ctx.app;
    let (meta, _) = task(app, &message.task_id)?;
    check_model(app, meta.model.as_deref())?;
    let images: Vec<Image> = super::codex::check_images(&app.paths.attachments, &message.images)?
        .into_iter()
        .map(|image| Image {
            file: image.file,
            mime_type: image.mime_type,
            name: image.name,
        })
        .collect();
    // A leader needs its team's tools before the turn starts.
    app.teams.prepare_agy(&message.task_id).await?;
    app.agy_tasks
        .send(&message.task_id, &message.text, images, "")?;
    app.teams.user_wrote(&message.task_id).await;
    Ok(json!({ "sent": true }))
}

async fn update(app: &App, request: Update) -> Reply {
    let (meta, _) = task(app, &request.task_id)?;
    let leads = app.teams.agy_team(&meta.id).is_some();
    if leads && (request.model.is_some() || request.mode.is_some()) {
        bail!(TEAM_SETTINGS);
    }
    check_model(app, request.model.as_deref())?;
    let patch = Patch {
        title: request.title,
        archived: request.archived,
        pinned: request.pinned,
        model: request.model,
        mode: request.mode,
        ..Patch::default()
    };
    let task = app.agy_tasks.update(&request.task_id, patch).await?;
    Ok(json!({ "task": decorated(app, task) }))
}

pub fn register(router: &mut Router) {
    router.add("agy.task.create", |ctx: Ctx, params| async move {
        create(&ctx.app, parse(params)?).await
    });
    router.add("agy.task.get", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        let (_, summary) = task(&ctx.app, &task_id)?;
        Ok(json!({
            "task": decorated(&ctx.app, summary),
            "turns": ctx.app.agy_tasks.turns(&task_id)?,
        }))
    });
    router.add("agy.task.send", |ctx: Ctx, params| async move {
        send(ctx.clone(), parse(params)?).await
    });
    router.add("agy.task.stop", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        task(&ctx.app, &task_id)?;
        let stopped = ctx.app.agy_tasks.stop(&task_id).await?;
        Ok(json!({ "task": stopped.map(|task| decorated(&ctx.app, task)) }))
    });
    router.add("agy.task.update", |ctx: Ctx, params| async move {
        update(&ctx.app, parse(params)?).await
    });
    router.add("agy.task.remove", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        task(&ctx.app, &task_id)?;
        // A leader goes with its whole team.
        match ctx.app.teams.team_led_by(&task_id) {
            Some(team_id) => {
                ctx.app.teams.remove_team(&team_id).await?;
            }
            None => ctx.app.agy_tasks.remove(&task_id).await?,
        }
        Ok(json!({ "removed": true }))
    });
}
