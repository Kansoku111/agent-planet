//! Claude Code tasks and their terminals (the old server/rpc-handlers-terminals.js), and the
//! consent to how Claude Code is paid when it runs without one.
//!
//! Handlers do their work before the first await where they can, so that keys typed into a
//! terminal keep the order the window sent them in.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use ad_claude::launch::clamp_size;
use ad_claude::manager::{
    Answer, Manager, NewTask, Reply as DialogReply, RunState, Summary, Viewer,
};
use anyhow::{anyhow, bail};
use serde_json::{Value, json};

use super::{AfterReply, Ctx, Reply, Router};
use crate::app::App;
use crate::attachments;
use crate::claude::fallback;
use crate::hub::Client;

const BAD_TEXT: &str = "回答は制御文字を含まない8000文字以内のテキストにしてください";

fn text<'a>(params: &'a Value, name: &str) -> &'a str {
    params[name].as_str().unwrap_or("")
}

fn id(params: &Value) -> &str {
    text(params, "terminalId")
}

fn task(terminal: Summary) -> Reply {
    Ok(json!({ "terminal": terminal }))
}

fn claude(ctx: &Ctx) -> &Manager {
    &ctx.app.claude
}

/// A preset run may hold the folder of the task something is being sent into.
fn preset_guard(app: &App, id: &str) -> anyhow::Result<()> {
    // An unknown task is refused by what comes after.
    let Ok(task) = app.claude.summary(id) else {
        return Ok(());
    };
    app.presets
        .guard_terminal(id, &task.workspace, !task.team.is_null())
}

/// A model or level: left out keeps the current one, `null` is Claude Code's default.
fn choice(params: &Value, name: &str, wrong: &str) -> anyhow::Result<Option<Option<String>>> {
    match params.get(name) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(value)) => Ok(Some(Some(value.clone()))),
        Some(_) => Err(anyhow!("{wrong}")),
    }
}

/// A window to send a terminal's output to.
fn viewer(client: &Client) -> Viewer {
    let to = client.clone();
    Viewer::new(client.id, move |frame| to.send_terminal(frame))
}

/// As [`viewer`], but output is held back until the request is answered: the window clears
/// its screen and writes the snapshot when the answer arrives, so output sent before it would
/// be lost. (The old server ran on one thread, which ordered them by itself.)
fn viewer_after_reply(client: &Client, after_reply: &AfterReply) -> Viewer {
    let held: Arc<Mutex<Option<Vec<Value>>>> = Arc::new(Mutex::new(Some(Vec::new())));
    let (gate, to) = (held.clone(), client.clone());
    let viewer = Viewer::new(client.id, move |frame| {
        let mut gate = gate.lock().unwrap_or_else(PoisonError::into_inner);
        match gate.as_mut() {
            Some(waiting) => waiting.push(frame.clone()),
            None => to.send_terminal(frame),
        }
    });
    let to = client.clone();
    after_reply.add(move || {
        let mut gate = held.lock().unwrap_or_else(PoisonError::into_inner);
        for frame in gate.take().into_iter().flatten() {
            to.send_terminal(&frame);
        }
    });
    viewer
}

fn create(ctx: &Ctx, params: &Value) -> Reply {
    let terminal = claude(ctx).create(NewTask {
        workspace: text(params, "workspace").to_string(),
        size: Some(clamp_size(params.get("size"))),
        custom: params["custom"].as_str().map(str::to_string),
        ..NewTask::default()
    })?;
    let app = &ctx.app;
    if Path::new(&terminal.workspace) != app.backend.my_pc() {
        let before = app.config_view();
        app.backend.settings.mutate(|settings| {
            if !settings.workspaces.contains(&terminal.workspace) {
                settings.workspaces.insert(0, terminal.workspace.clone());
            }
            Ok(())
        })?;
        app.publish_config(&before);
    }
    task(terminal)
}

/// One explicit action on the dialog the window showed.
fn respond(ctx: &Ctx, params: &Value) -> Reply {
    let reply = match (params.get("key"), params.get("text")) {
        (Some(key), None) => DialogReply::Key(key.as_str().unwrap_or("")),
        (None, Some(text)) => DialogReply::Text(text.as_str().ok_or_else(|| anyhow!(BAD_TEXT))?),
        _ => bail!("回答の操作を一つ指定してください"),
    };
    claude(ctx).respond(id(params), text(params, "dialogId"), reply)?;
    Ok(json!({ "sent": true }))
}

/// A task a usage limit's switch made runs Claude Code without the user having started it,
/// so each start of it needs their consent to how Claude Code is paid (the old
/// fallbackPreflight). `starts`: whether this request would start it in that state.
async fn consented(
    app: &App,
    id: &str,
    starts: impl FnOnce(RunState) -> bool,
) -> anyhow::Result<()> {
    let Ok(task) = app.claude.summary(id) else {
        return Ok(());
    };
    if task.usage_fallback_from.is_some() && starts(task.state) {
        fallback::check_consent(app, &task.workspace).await?;
    }
    Ok(())
}

/// Sends `prompt` to a task the app's restart cut off: Claude Code starts again with it, as
/// `terminal.restart` and `terminal.send` would one after the other.
pub(crate) async fn continue_with(app: &App, id: &str, prompt: &str) -> anyhow::Result<()> {
    consented(app, id, |_| true).await?;
    preset_guard(app, id)?;
    // A reconnected window showing the task starts it (`terminal.attach`) without a prompt.
    if app.claude.summary(id)?.state == RunState::Running {
        return app.claude.send_message(id, prompt.to_string()).await;
    }
    let cleared = app.claude.clear_start(id).await?;
    app.claude
        .restart_cleared(id, None, None, Some(prompt), cleared)?;
    Ok(())
}

/// The user's consent outside a team (the shared fallback list).
async fn confirm_auth(ctx: Ctx, params: Value) -> Reply {
    let folder = super::teams::folder(text(&params, "workspace"))?;
    if let Some(confirmation) = super::teams::confirmation(&params["confirmation"])? {
        // What was shown for a team is good only for that team.
        let teams = &ctx.app.teams;
        teams.confirm_claude(&folder, &confirmation, None).await?;
    }
    if let Some(problem) = ctx.app.claude_auth.problem(&folder).await {
        bail!(problem);
    }
    Ok(json!({ "confirmed": true }))
}

pub fn register(router: &mut Router) {
    router.add("fallback.confirmClaude", confirm_auth);
    router.add("terminal.create", |ctx, params| async move {
        create(&ctx, &params)
    });
    router.add("terminal.attach", |ctx, params| async move {
        // Only a task not started since the app started is started by showing it.
        consented(&ctx.app, id(&params), |state| state == RunState::Stopped).await?;
        // A team's leader passes its own check before such a start.
        let status = claude(&ctx).status(id(&params));
        let cleared = match status.is_some_and(|status| status.state == RunState::Stopped) {
            true => claude(&ctx).clear_start(id(&params)).await?,
            false => None,
        };
        let viewer = viewer_after_reply(&ctx.client, &ctx.after_reply);
        let size = clamp_size(params.get("size"));
        claude(&ctx).attach_cleared(id(&params), viewer, size, cleared)
    });
    router.add("terminal.detach", |ctx, params| async move {
        claude(&ctx).detach(id(&params), ctx.client.id);
        Ok(Value::Null)
    });
    router.add("terminal.input", |ctx, params| async move {
        let reply = params["reply"] == true;
        let data = text(&params, "data");
        // The terminal's own answers and the keys that stop it always go through.
        if !reply && data != "" && data != "" {
            preset_guard(&ctx.app, id(&params))?;
        }
        claude(&ctx).input(id(&params), ctx.client.id, data, reply);
        Ok(Value::Null)
    });
    router.add("terminal.interrupt", |ctx, params| async move {
        claude(&ctx).interrupt(id(&params), ctx.client.id);
        Ok(Value::Null)
    });
    router.add("terminal.resize", |ctx, params| async move {
        let size = clamp_size(params.get("size"));
        let claim = params["claim"] != false;
        claude(&ctx).resize(id(&params), ctx.client.id, size, claim);
        Ok(Value::Null)
    });
    // `watch`: the chat showing it, told when the conversation changes.
    router.add("terminal.conversation", |ctx, params| async move {
        let epoch = params["epoch"].as_str().map(str::to_string);
        let since = params["since"].as_u64().unwrap_or(0);
        let watching = (params["watch"] == true).then(|| viewer(&ctx.client));
        let (snapshot, file) = claude(&ctx)
            .conversation(id(&params), epoch, since, watching)
            .await?;
        let mut reply = serde_json::to_value(snapshot)?;
        reply["file"] = json!(file);
        Ok(reply)
    });
    router.add("terminal.dialog", |ctx, params| async move {
        Ok(json!({ "dialog": claude(&ctx).dialog(id(&params))? }))
    });
    router.add("terminal.choose", |ctx, params| async move {
        let key = text(&params, "key");
        // A dialog ID that is not text matches no dialog.
        let seen = params.get("dialogId").map(|id| id.as_str().unwrap_or(""));
        claude(&ctx).choose(id(&params), key, text(&params, "label"), seen)?;
        Ok(json!({ "chosen": key }))
    });
    router.add("terminal.respond", |ctx, params| async move {
        respond(&ctx, &params)
    });
    router.add("terminal.answer", |ctx, params| async move {
        let answer = Answer {
            answers: params["answers"].clone(),
            decline: params["decline"] == true,
        };
        claude(&ctx).answer_question(id(&params), text(&params, "dialogId"), answer)?;
        Ok(json!({ "answered": true }))
    });
    router.add("terminal.skills", |ctx, params| async move {
        let skills = claude(&ctx)
            .skills(id(&params))
            .map_err(|_| anyhow!("Claude Code タスクが見つかりません"))?;
        Ok(json!({ "skills": skills }))
    });
    // The replies are not null: the page takes null as a failure.
    router.add("terminal.send", |ctx, params| async move {
        let Some(message) = params["text"].as_str() else {
            bail!("送る文章がありません");
        };
        preset_guard(&ctx.app, id(&params))?;
        claude(&ctx)
            .send_message(id(&params), message.to_string())
            .await?;
        Ok(json!({ "sent": true }))
    });
    router.add("terminal.insertFile", |ctx, params| async move {
        let saved = attachments::path_of(&ctx.app.paths.attachments, text(&params, "file"))
            .ok_or_else(|| anyhow!("添付ファイルが見つかりません"))?;
        claude(&ctx)
            .insert_path(id(&params), &saved.to_string_lossy())
            .await?;
        Ok(json!({ "inserted": true }))
    });
    router.add("terminal.restart", |ctx, params| async move {
        let size = params
            .get("size")
            .filter(|size| !size.is_null())
            .map(|size| clamp_size(Some(size)));
        consented(&ctx.app, id(&params), |_| true).await?;
        let cleared = claude(&ctx).clear_start(id(&params)).await?;
        let viewer = Some(ctx.client.id);
        task(claude(&ctx).restart_cleared(id(&params), viewer, size, None, cleared)?)
    });
    router.add("terminal.configure", |ctx, params| async move {
        let model = choice(&params, "model", "このモデルは指定できません")?;
        let effort = choice(&params, "effort", "この推論レベルは指定できません")?;
        let custom = choice(&params, "custom", "このカスタムモデルは指定できません")?;
        consented(&ctx.app, id(&params), |_| true).await?;
        task(
            claude(&ctx)
                .configure(id(&params), Some(ctx.client.id), model, effort, custom)
                .await?,
        )
    });
    router.add("terminal.stop", |ctx, params| async move {
        task(claude(&ctx).stop(id(&params))?)
    });
    router.add("terminal.update", |ctx, params| async move {
        task(claude(&ctx).update(
            id(&params),
            params["title"].as_str(),
            params["archived"].as_bool(),
            params["pinned"].as_bool(),
        )?)
    });
    router.add("terminal.remove", |ctx, params| async move {
        claude(&ctx).remove(id(&params))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::Hub;

    #[test]
    fn output_for_an_attaching_window_follows_the_reply() {
        let hub = Hub::default();
        let (client, mut queue) = hub.connect(false, || json!({ "event": "hello" }));
        queue.try_recv().unwrap();
        let after_reply = AfterReply::default();
        let viewer = viewer_after_reply(&client, &after_reply);
        viewer.send(&json!({ "data": "early" }));
        assert!(queue.try_recv().is_err());
        client.send(&json!({ "id": 1 }));
        after_reply.run();
        viewer.send(&json!({ "data": "later" }));
        let sent: Vec<String> = std::iter::from_fn(|| queue.try_recv().ok()).collect();
        assert_eq!(
            sent,
            [r#"{"id":1}"#, r#"{"data":"early"}"#, r#"{"data":"later"}"#]
        );
    }
}
