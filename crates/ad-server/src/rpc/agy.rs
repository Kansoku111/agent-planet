//! AGY tasks (`agy.task.*`): Antigravity's own agent, run by the user's agy over ACP. Their
//! questions are answered with `permission.respond`, as an ordinary task's.

use std::path::Path;

use ad_claude::agy_tasks::{Image, MODES, Meta, NewTask, Patch};
use ad_config::settings::Settings;
use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Reply, Router, parse};
use crate::app::App;
use crate::bridge::{self, route::Kind};
use crate::skills;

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
    /// A custom model whose orchestrator is Antigravity.
    #[serde(default)]
    custom: Option<String>,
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
    #[serde(default)]
    custom: Option<String>,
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

/// The AGY model a custom model runs on.
fn orchestrator_model(app: &App, custom: &str) -> anyhow::Result<String> {
    bridge::orchestrator(&app.backend.settings.get(), Kind::Agy, custom)
        .map(|(model, _)| model)
        .context("このカスタムモデルは AGY タスクで使えません")
}

/// What the next AG task starts with: `task`'s model (with its level) and its mode, each when
/// the user chose it. What was never chosen keeps its saved value.
fn remember(settings: &mut Settings, task: &Value, model: bool, mode: bool) {
    let mut next = settings.agy_defaults.clone().unwrap_or_default();
    if model {
        next.model = task["model"]
            .as_str()
            .filter(|model| !model.is_empty())
            .map(str::to_string);
        next.custom = task["custom"].as_str().map(str::to_string);
    }
    if mode {
        next.mode = task["mode"].as_str().map(str::to_string);
    }
    settings.agy_defaults = Some(next);
}

async fn create(app: &App, request: Create) -> Reply {
    if let Some(mode) = &request.mode
        && !MODES.contains(&mode.as_str())
    {
        bail!("AGY のモードが不正です");
    }
    check_model(app, request.model.as_deref())?;
    if let Some(custom) = &request.custom {
        check_model(app, Some(&orchestrator_model(app, custom)?))?;
    }
    let workspace = crate::tasks::resolve_workspace(&request.workspace)
        .await?
        .to_string_lossy()
        .into_owned();
    let chose_model = request.model.is_some() || request.custom.is_some();
    let chose_mode = request.mode.is_some();
    // A saved model AGY no longer lists stays as chosen: the task shows it, its first turn says
    // why it cannot run, and the user picks another (never switched to another model unasked).
    let saved = app
        .backend
        .settings
        .get()
        .agy_defaults
        .clone()
        .unwrap_or_default();
    // The last choice is kept only while that custom model still runs on Antigravity.
    let custom = request.custom.or_else(|| {
        (request.model.is_none())
            .then(|| saved.custom.clone())
            .flatten()
            .filter(|custom| orchestrator_model(app, custom).is_ok())
    });
    let model = match &custom {
        Some(custom) => Some(orchestrator_model(app, custom)?),
        None => request.model,
    };
    let task = app.agy_tasks.create(NewTask {
        workspace: workspace.clone(),
        custom,
        model: model.or(saved.model).filter(|model| !model.is_empty()),
        mode: request
            .mode
            .or(saved.mode.filter(|mode| MODES.contains(&mode.as_str()))),
        ..NewTask::default()
    })?;
    let before = app.config_view();
    app.backend.settings.mutate(|settings| {
        remember(settings, &task, chose_model, chose_mode);
        if Path::new(&workspace) != app.backend.my_pc() && !settings.workspaces.contains(&workspace)
        {
            settings.workspaces.insert(0, workspace.clone());
        }
        Ok(())
    })?;
    app.publish_config(&before);
    Ok(json!({ "task": decorated(app, task) }))
}

/// `agy.task.send` of `text` without a window: for a task the app's restart cut off.
pub(crate) async fn continue_with(app: &App, id: &str, text: &str) -> anyhow::Result<()> {
    let message = Message {
        task_id: id.to_string(),
        text: text.to_string(),
        images: Value::Null,
    };
    send(app, message).await.map(drop)
}

async fn send(app: &App, message: Message) -> Reply {
    let (meta, _) = task(app, &message.task_id)?;
    app.presets.guard_agy(&meta)?;
    check_model(app, meta.model.as_deref())?;
    let images: Vec<Image> = super::codex::check_images(&app.paths.attachments, &message.images)?
        .into_iter()
        .map(|image| Image {
            file: image.file,
            mime_type: image.mime_type,
            name: image.name,
        })
        .collect();
    let skill_context = match message
        .text
        .split_whitespace()
        .next()
        .and_then(|word| word.strip_prefix('/'))
    {
        Some(name) if skills::is_skill_name(name) => app
            .tasks
            .agy_skills(Path::new(&meta.workspace))
            .await?
            .shared_context(name),
        _ => String::new(),
    };
    // A leader needs its team's tools before the turn starts.
    app.teams.prepare_agy(&message.task_id).await?;
    // And a custom model's orchestrator its worker.
    app.bridge.mount_agy(&message.task_id).await?;
    app.agy_tasks
        .send(&message.task_id, &message.text, images, &skill_context)?;
    app.teams.user_wrote(&message.task_id).await;
    Ok(json!({ "sent": true }))
}

async fn update(app: &App, request: Update) -> Reply {
    let (meta, _) = task(app, &request.task_id)?;
    let leads = app.teams.agy_team(&meta.id).is_some();
    if leads && (request.model.is_some() || request.mode.is_some() || request.custom.is_some()) {
        bail!(TEAM_SETTINGS);
    }
    // A model chosen on its own ends the custom model; a custom model brings its own.
    let (model, custom) = match request.custom {
        Some(custom) => (Some(orchestrator_model(app, &custom)?), Some(Some(custom))),
        None => {
            let ended = request.model.is_some().then_some(None);
            (request.model, ended)
        }
    };
    check_model(app, model.as_deref())?;
    let patch = Patch {
        title: request.title,
        archived: request.archived,
        pinned: request.pinned,
        model,
        mode: request.mode,
        custom,
        ..Patch::default()
    };
    let chose_model = patch.model.is_some();
    let chose_mode = patch.mode.is_some();
    let task = app.agy_tasks.update(&request.task_id, patch).await?;
    if chose_model || chose_mode {
        let before = app.config_view();
        app.backend.settings.mutate(|settings| {
            remember(settings, &task, chose_model, chose_mode);
            Ok(())
        })?;
        app.publish_config(&before);
    }
    Ok(json!({ "task": decorated(app, task) }))
}

pub fn register(router: &mut Router) {
    router.add("agy.skills", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        let (meta, _) = task(&ctx.app, &task_id)?;
        let skills = ctx.app.tasks.agy_skills(Path::new(&meta.workspace)).await?;
        Ok(json!({ "skills": skills.list() }))
    });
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
        send(&ctx.app, parse(params)?).await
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
