//! GP tasks, the Codex sign-in and its usage limits (the old server/rpc-handlers-codex.js and
//! the Codex part of rpc-handlers-accounts.js). GP tasks have an API of their own, which keeps
//! them out of the rules of ordinary tasks.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ad_codex::store::Meta;
use ad_codex::{Image, NewTask, Patch};
use ad_config::Settings;
use ad_config::settings::CodexDefaults;
use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Reply, Router, parse};
use crate::app::App;
use crate::attachments;
use crate::bridge::{self, route::Kind};
use crate::tasks::model::{mode_name, parse_mode};

const NOT_FOUND: &str = "Codex タスクが見つかりません";
/// For tasks the old app's teams left behind.
const USE_TEAM_VIEW: &str = "この担当はチームの画面から操作してください";
const MAX_IMAGES: usize = 20;
const MAX_IMAGE_NAME: usize = 200;
const USAGE_MAX_AGE_MS: u64 = 60_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskId {
    #[serde(default)]
    task_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Create {
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    permission_mode: Option<String>,
    /// A custom model whose orchestrator is Codex.
    #[serde(default)]
    custom: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    #[serde(default)]
    task_id: String,
    title: Option<String>,
    archived: Option<bool>,
    pinned: Option<bool>,
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
    custom: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Decision {
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    request_id: String,
    #[serde(default)]
    decision: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Answers {
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    request_id: String,
    #[serde(default)]
    answers: Value,
}

#[derive(Deserialize)]
struct Method {
    #[serde(default)]
    method: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MaxAge {
    #[serde(default)]
    max_age_ms: Option<u64>,
}

fn task(app: &App, id: &str) -> anyhow::Result<(Meta, Value)> {
    let runner = &app.gp.runner;
    runner.meta(id).zip(runner.get(id)).context(NOT_FOUND)
}

/// A member a team's leader directs, or an old app's AB worker or team member the app
/// only keeps.
fn belongs_to_others(app: &App, meta: &Meta) -> bool {
    meta.is_ab()
        || meta.is_team_child()
        || (meta.is_team() && meta.team_role() != Some("leader"))
        || app.teams.is_codex_child(&meta.id)
}

async fn send(app: &App, message: Message) -> anyhow::Result<()> {
    let (meta, _) = task(app, &message.task_id)?;
    if belongs_to_others(app, &meta) {
        bail!(USE_TEAM_VIEW);
    }
    let images = check_images(&app.paths.attachments, &message.images)?;
    // A preset run may hold the task's folder.
    let member = meta.team.is_some() || app.teams.codex_team(&message.task_id).is_some();
    app.presets.guard_codex(&meta, member)?;
    // A leader needs its team's tools before the turn starts.
    app.teams.prepare_codex(&message.task_id).await?;
    // The turn it starts gets the subagent tool as the settings say now. A team's task
    // gets none, as in the old app: a leader hands work to its children.
    if meta.team.is_none() && app.teams.codex_team(&message.task_id).is_none() {
        app.bridge.mount_codex(&message.task_id).await?;
    }
    let runner = &app.gp.runner;
    runner.send(&message.task_id, &message.text, images).await?;
    app.teams.user_wrote(&message.task_id).await;
    Ok(())
}

/// `codex.task.send` of `text` without a window: for a task the app's restart cut off.
pub(crate) async fn continue_with(app: &App, id: &str, text: &str) -> anyhow::Result<()> {
    let message = Message {
        task_id: id.to_string(),
        text: text.to_string(),
        images: Value::Null,
    };
    send(app, message).await
}

/// A task summary with the team that owns it.
fn decorated(app: &App, mut task: Value) -> Value {
    app.teams.decorate_codex(&mut task);
    task
}

/// What the next GP task starts with: `task`'s model and level, or its permission mode, when
/// the user chose them. What was never chosen keeps its saved value.
fn remember(settings: &mut Settings, task: &Value, model: bool, mode: bool) {
    let text = |key: &str| task[key].as_str().map(str::to_string);
    let Some(permission_mode) = task["permissionMode"].as_str().and_then(parse_mode) else {
        return;
    };
    let mut next = settings
        .codex_defaults
        .clone()
        .unwrap_or_else(|| CodexDefaults {
            custom: text("custom"),
            model: text("model"),
            effort: text("effort"),
            permission_mode,
        });
    if model {
        next.model = text("model");
        next.effort = text("effort");
        next.custom = text("custom");
    }
    if mode {
        next.permission_mode = permission_mode;
    }
    settings.codex_defaults = Some(next);
}

/// The Codex model a custom model runs on.
fn orchestrator_model(app: &App, custom: &str) -> anyhow::Result<String> {
    bridge::orchestrator(&app.backend.settings.get(), Kind::Codex, custom)
        .map(|(model, _)| model)
        .context("このカスタムモデルは Codex タスクで使えません")
}

async fn create(app: Arc<App>, request: Create) -> Reply {
    let defaults = app.backend.settings.get().codex_defaults.clone();
    let chose_model =
        request.model.is_some() || request.effort.is_some() || request.custom.is_some();
    let chose_mode = request.permission_mode.is_some();
    let saved = |pick: fn(&CodexDefaults) -> Option<String>| defaults.as_ref().and_then(pick);
    let effort = request
        .effort
        .or_else(|| super::custom_effort(&app, request.custom.as_deref()));
    // The last choice is kept only while that custom model still runs on Codex.
    let custom = request.custom.or_else(|| {
        (request.model.is_none())
            .then(|| saved(|saved| saved.custom.clone()))
            .flatten()
            .filter(|custom| orchestrator_model(&app, custom).is_ok())
    });
    let model = match &custom {
        Some(custom) => Some(orchestrator_model(&app, custom)?),
        None => request.model,
    };
    // The saved level belongs to the saved model.
    let same_model = model.is_none() || model == saved(|saved| saved.model.clone());
    let new = NewTask {
        workspace: request.workspace,
        custom,
        model: model.or_else(|| saved(|saved| saved.model.clone())),
        effort: effort.or_else(|| {
            same_model
                .then(|| saved(|saved| saved.effort.clone()))
                .flatten()
        }),
        permission_mode: request
            .permission_mode
            .or_else(|| saved(|saved| Some(mode_name(saved.permission_mode).to_string()))),
        ..NewTask::default()
    };
    let task = app.gp.runner.create(new).await?;
    let before = app.config_view();
    app.backend.settings.mutate(|settings| {
        remember(settings, &task, chose_model, chose_mode);
        if let Some(workspace) = task["workspace"].as_str()
            && Path::new(workspace) != app.backend.my_pc()
            && !settings.workspaces.iter().any(|entry| entry == workspace)
        {
            settings.workspaces.insert(0, workspace.to_string());
        }
        Ok(())
    })?;
    app.publish_config(&before);
    Ok(json!({ "task": decorated(&app, task) }))
}

/// The images of a message, each one of the app's own attachments.
pub(super) fn check_images(dir: &Path, images: &Value) -> anyhow::Result<Vec<Image>> {
    let images = match images {
        Value::Null => return Ok(Vec::new()),
        Value::Array(images) if images.len() <= MAX_IMAGES => images,
        _ => bail!("画像は20件以内で指定してください"),
    };
    images
        .iter()
        .map(|image| {
            let file = image["file"]
                .as_str()
                .filter(|file| attachments::is_image_file(file))
                .context("添付画像の参照が不正です")?;
            // A link could point anywhere, and its target would go to the model.
            let usable = std::fs::symlink_metadata(dir.join(file)).is_ok_and(|found| {
                found.is_file() && (1..=attachments::MAX_BYTES as u64).contains(&found.len())
            });
            if !usable {
                bail!("添付画像が見つからないか、サイズが不正です");
            }
            let mime_type = match file.rsplit_once('.').map(|(_, extension)| extension) {
                Some("jpg") => "image/jpeg",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                _ => "image/png",
            };
            let name = image["name"].as_str().unwrap_or_default();
            Ok(Image {
                file: file.to_string(),
                mime_type: mime_type.to_string(),
                name: name.chars().take(MAX_IMAGE_NAME).collect(),
            })
        })
        .collect()
}

async fn update(app: Arc<App>, request: Update) -> Reply {
    let (meta, _) = task(&app, &request.task_id)?;
    if belongs_to_others(&app, &meta) {
        bail!("チームの担当設定はここでは変更できません");
    }
    let chose_model =
        request.model.is_some() || request.effort.is_some() || request.custom.is_some();
    let chose_mode = request.permission_mode.is_some();
    let leads = app.teams.codex_team(&meta.id).is_some();
    if (meta.is_team() || leads) && (chose_model || chose_mode) {
        bail!("チームの実行設定はチーム設定から変更してください");
    }
    let effort = request
        .effort
        .or_else(|| super::custom_effort(&app, request.custom.as_deref()));
    // A model chosen on its own ends the custom model; a custom model brings its own.
    let (model, custom) = match request.custom {
        Some(custom) => (Some(orchestrator_model(&app, &custom)?), Some(Some(custom))),
        None => {
            let ended = request.model.is_some().then_some(None);
            (request.model, ended)
        }
    };
    let patch = Patch {
        title: request.title,
        archived: request.archived,
        pinned: request.pinned,
        custom,
        model,
        effort,
        permission_mode: request.permission_mode,
        ..Patch::default()
    };
    let task = app.gp.runner.update(&request.task_id, patch).await?;
    if chose_model || chose_mode {
        let before = app.config_view();
        app.backend.settings.mutate(|settings| {
            remember(settings, &task, chose_model, chose_mode);
            Ok(())
        })?;
        app.publish_config(&before);
    }
    Ok(json!({ "task": decorated(&app, task) }))
}

fn register_tasks(router: &mut Router) {
    router.add("codex.models", |ctx: Ctx, _| async move {
        Ok(json!({ "models": ctx.app.gp.runner.models(true).await? }))
    });
    router.add("codex.skills", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        let (meta, _) = task(&ctx.app, &task_id)?;
        Ok(json!({ "skills": ctx.app.gp.runner.skills(&meta.workspace).await? }))
    });
    router.add("codex.task.create", |ctx: Ctx, params| async move {
        create(ctx.app, parse(params)?).await
    });
    router.add("codex.task.get", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        let (_, summary) = task(&ctx.app, &task_id)?;
        let runner = &ctx.app.gp.runner;
        Ok(json!({
            "task": decorated(&ctx.app, summary),
            "turns": runner.turns(&task_id)?,
            "permissions": runner.pending_permissions(&task_id),
        }))
    });
    router.add("codex.task.send", |ctx: Ctx, params| async move {
        send(&ctx.app, parse(params)?).await?;
        Ok(json!({ "sent": true }))
    });
    router.add("codex.task.stop", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        let (meta, _) = task(&ctx.app, &task_id)?;
        if meta.is_ab() || meta.is_team_child() || ctx.app.teams.is_codex_child(&task_id) {
            bail!("この担当はチームの画面から停止してください");
        }
        let stopped = ctx.app.gp.runner.stop(&task_id).await?;
        let stopped = stopped.map(|task| decorated(&ctx.app, task));
        Ok(json!({ "task": stopped }))
    });
    router.add("codex.task.update", |ctx: Ctx, params| async move {
        update(ctx.app, parse(params)?).await
    });
    router.add("codex.task.remove", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        let (meta, _) = task(&ctx.app, &task_id)?;
        if belongs_to_others(&ctx.app, &meta) {
            bail!(USE_TEAM_VIEW);
        }
        // A leader goes with its whole team.
        match ctx.app.teams.team_led_by(&task_id) {
            Some(team_id) => {
                ctx.app.teams.remove_team(&team_id).await?;
            }
            None => ctx.app.gp.runner.remove(&task_id).await?,
        }
        Ok(json!({ "removed": true }))
    });
    router.add("codex.task.permissions", |ctx: Ctx, params| async move {
        let TaskId { task_id } = parse(params)?;
        task(&ctx.app, &task_id)?;
        let pending = ctx.app.gp.runner.pending_permissions(&task_id);
        Ok(json!({ "permissions": pending }))
    });
    router.add("codex.task.respond", |ctx: Ctx, params| async move {
        let answer: Decision = parse(params)?;
        task(&ctx.app, &answer.task_id)?;
        ctx.app.gp.runner.respond_permission(
            &answer.task_id,
            &answer.request_id,
            &answer.decision,
        )?;
        Ok(json!({ "accepted": true }))
    });
    router.add("codex.task.answer", |ctx: Ctx, params| async move {
        let answer: Answers = parse(params)?;
        task(&ctx.app, &answer.task_id)?;
        ctx.app.gp.runner.respond_user_input(
            &answer.task_id,
            &answer.request_id,
            &answer.answers,
        )?;
        Ok(json!({ "accepted": true }))
    });
}

fn register_account(router: &mut Router) {
    router.add("codex.login", |ctx: Ctx, params| async move {
        let Method { method } = parse(params)?;
        let state = ctx
            .app
            .gp
            .login(method.as_deref() == Some("device"))
            .await?;
        Ok(json!({ "codexLogin": state.to_json() }))
    });
    router.add("codex.cancel", |ctx: Ctx, _| async move {
        ctx.app.gp.account.cancel_login().await;
        Ok(Value::Null)
    });
    router.add("codex.logout", |ctx: Ctx, _| async move {
        ctx.app.gp.logout().await?;
        Ok(json!({ "accounts": ctx.app.accounts_json() }))
    });
    // The allowance of the Codex account, which GP and image generation use.
    router.add("chatgpt.usage", |ctx: Ctx, params| async move {
        let MaxAge { max_age_ms } = parse(params)?;
        let max_age = Duration::from_millis(max_age_ms.unwrap_or(USAGE_MAX_AGE_MS));
        Ok(json!({ "usage": ctx.app.gp.usage_within(max_age).await }))
    });
}

pub fn register(router: &mut Router) {
    register_tasks(router);
    register_account(router);
}
