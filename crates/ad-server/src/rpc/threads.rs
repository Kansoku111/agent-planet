//! Ordinary tasks, approvals and attachments (docs/spec/protocol.md §5.1).

use ad_config::settings::ToolMode;
use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Router, parse};
use crate::attachments;
use crate::tasks::model::{FileRef, PTC, Payload, parse_mode};
use crate::tasks::{Changes, NewTask};

const PLAN_REMOVED: &str = "「相談のみ」は廃止しました。通常のメッセージとして送り直してください";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadId {
    thread_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageRef {
    thread_id: String,
    message_id: String,
}

/// A message as the UI sends it, checked as the old normalizeMessage did.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    #[serde(default)]
    text: Option<Value>,
    #[serde(default)]
    images: Option<Value>,
    #[serde(default)]
    message_id: Option<Value>,
    #[serde(default)]
    plan: Option<Value>,
}

impl Message {
    fn payload(&self) -> anyhow::Result<Payload> {
        let invalid = || anyhow::anyhow!("メッセージの形式が不正です");
        let text = match &self.text {
            None => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => return Err(invalid()),
        };
        let images: Vec<FileRef> = match &self.images {
            None => Vec::new(),
            Some(value @ Value::Array(_)) => {
                serde_json::from_value(value.clone()).map_err(|_| invalid())?
            }
            Some(_) => return Err(invalid()),
        };
        // Sent as an ordinary request, a consultation could edit files.
        let planned = !matches!(
            self.plan,
            None | Some(Value::Null) | Some(Value::Bool(false))
        );
        if planned {
            bail!(PLAN_REMOVED);
        }
        Ok(Payload { text, images })
    }
}

fn message_id(value: Option<&Value>) -> anyhow::Result<Option<String>> {
    let Some(value) = value else { return Ok(None) };
    value
        .as_str()
        .filter(|text| text.len() == 36)
        .and_then(|text| uuid::Uuid::parse_str(text).ok())
        .map(|id| Some(id.hyphenated().to_string()))
        .context("messageId は UUID 文字列で指定してください")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Send {
    thread_id: String,
    #[serde(default)]
    defer_if_busy: bool,
    /// Keep the message as a follow-up on the server while this task is running.
    #[serde(default)]
    queue: bool,
    #[serde(flatten)]
    message: Message,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Create {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    tool_mode: Option<String>,
    #[serde(default)]
    create_id: Option<Value>,
    #[serde(flatten)]
    message: Message,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    thread_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    tool_mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Respond {
    request_id: String,
    option_id: Option<String>,
}

/// A requested `toolMode` as the settings save it. Only for names the tasks have accepted.
fn saved_tool_mode(name: &str) -> ToolMode {
    if name == PTC {
        ToolMode::Ptc
    } else {
        ToolMode::Native
    }
}

pub fn register(router: &mut Router) {
    router.add("thread.get", |ctx: Ctx, params| async move {
        let ThreadId { thread_id } = parse(params)?;
        ctx.app.tasks.get(&thread_id).await
    });
    router.add("thread.create", |ctx: Ctx, params| async move {
        let mut request: Create = parse(params)?;
        request.effort = request
            .effort
            .or_else(|| super::custom_effort(&ctx.app, request.model.as_deref()));
        let mode = request.permission_mode.as_deref().and_then(parse_mode);
        let tool_mode = request.tool_mode.as_deref().map(saved_tool_mode);
        let new = NewTask {
            workspace: request.workspace.unwrap_or_default(),
            model: request.model.clone(),
            effort: request.effort.clone(),
            permission_mode: request.permission_mode,
            tool_mode: request.tool_mode,
            payload: request.message.payload()?,
            create_id: message_id(request.create_id.as_ref())?,
        };
        let reply = ctx.app.tasks.create(new).await?;
        // The next new task starts the same way (the old app saved the same).
        if let Some(workspace) = reply["thread"]["workspace"].as_str() {
            let before = ctx.app.config_view();
            let remembered = ctx.app.backend.remember_task(
                workspace,
                request.model.as_deref(),
                request.effort.as_deref(),
                mode,
                tool_mode,
            );
            if let Err(error) = remembered {
                tracing::warn!("cannot remember the new task's choices: {error:#}");
            }
            ctx.app.publish_config(&before);
        }
        Ok(reply)
    });
    router.add("thread.send", |ctx: Ctx, params| async move {
        let Send {
            thread_id,
            message,
            defer_if_busy,
            queue,
        } = parse(params)?;
        let payload = message.payload()?;
        let id = message_id(message.message_id.as_ref())?
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        match ctx
            .app
            .tasks
            .send_from_window(&thread_id, payload, id, queue)
            .await
        {
            Err(error) if defer_if_busy && error.is::<crate::tasks::Busy>() => {
                Ok(json!({ "status": "busy" }))
            }
            result => result,
        }
    });
    router.add("thread.steer", |ctx: Ctx, params| async move {
        let Send {
            thread_id, message, ..
        } = parse(params)?;
        let payload = message.payload()?;
        let id = message_id(message.message_id.as_ref())?
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        ctx.app.tasks.steer(&thread_id, payload, id).await
    });
    router.add("thread.steerQueued", |ctx: Ctx, params| async move {
        let request: MessageRef = parse(params)?;
        let id = message_id(Some(&Value::String(request.message_id)))?.unwrap_or_default();
        ctx.app.tasks.steer_queued(&request.thread_id, &id).await
    });
    router.add("thread.retryQueued", |ctx: Ctx, params| async move {
        let request: MessageRef = parse(params)?;
        let id = message_id(Some(&Value::String(request.message_id)))?.unwrap_or_default();
        ctx.app.tasks.retry_queued(&request.thread_id, &id).await
    });
    router.add("thread.dropQueued", |ctx: Ctx, params| async move {
        let request: MessageRef = parse(params)?;
        let id = message_id(Some(&Value::String(request.message_id)))?.unwrap_or_default();
        ctx.app.tasks.drop_queued(&request.thread_id, &id).await
    });
    router.add("thread.messageStatus", |ctx: Ctx, params| async move {
        let request: MessageRef = parse(params)?;
        let id = message_id(Some(&Value::String(request.message_id)))?.unwrap_or_default();
        ctx.app.tasks.message_status(&request.thread_id, &id).await
    });
    router.add("thread.cancel", |ctx: Ctx, params| async move {
        let ThreadId { thread_id } = parse(params)?;
        ctx.app.tasks.cancel(&thread_id);
        Ok(Value::Null)
    });
    router.add("thread.update", |ctx: Ctx, params| async move {
        let mut request: Update = parse(params)?;
        request.effort = request
            .effort
            .or_else(|| super::custom_effort(&ctx.app, request.model.as_deref()));
        let permission_mode = match request.permission_mode.as_deref() {
            Some(name) => Some(parse_mode(name).context("不明な権限モードです")?),
            None => None,
        };
        let tool_mode = request.tool_mode.as_deref().map(saved_tool_mode);
        let changes = Changes {
            title: request.title,
            archived: request.archived,
            pinned: request.pinned,
            model: request.model.clone(),
            effort: request.effort.clone(),
            permission_mode,
            tool_mode: request.tool_mode,
        };
        let reply = ctx.app.tasks.update(&request.thread_id, changes).await?;
        // New tasks start with the latest choices. As the old app did, without telling the
        // windows now.
        let remembered = ctx.app.backend.remember_choices(
            request.model.as_deref(),
            request.effort.as_deref(),
            permission_mode,
            tool_mode,
        );
        if let Err(error) = remembered {
            tracing::warn!("cannot remember the task's choices: {error:#}");
        }
        Ok(reply)
    });
    router.add("thread.remove", |ctx: Ctx, params| async move {
        let ThreadId { thread_id } = parse(params)?;
        // The project stays listed after its last task is gone. If that cannot be saved,
        // nothing is deleted.
        if let Some(workspace) = ctx.app.tasks.workspace_of(&thread_id) {
            let before = ctx.app.config_view();
            ctx.app.backend.keep_project(&workspace)?;
            ctx.app.publish_config(&before);
        }
        ctx.app.tasks.remove(&thread_id).await?;
        ctx.app.bridge.forget(&thread_id);
        Ok(Value::Null)
    });
    router.add("permission.respond", |ctx: Ctx, params| async move {
        let request: Respond = parse(params)?;
        // An AGY task's question: the same card in its view.
        if ctx
            .app
            .agy_tasks
            .respond(&request.request_id, request.option_id.as_deref())?
        {
            return Ok(Value::Null);
        }
        ctx.app
            .tasks
            .respond(&request.request_id, request.option_id.as_deref())?;
        Ok(Value::Null)
    });
    router.add("attachment.add", |ctx: Ctx, params| async move {
        let upload: attachments::Upload = parse(params)?;
        let dir = ctx.app.paths.attachments.clone();
        let saved = tokio::task::spawn_blocking(move || attachments::add(&dir, upload))
            .await
            .context("a file task stopped")??;
        Ok(json!(saved))
    });
}
