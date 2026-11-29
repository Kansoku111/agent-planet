//! Agent teams (the team part of the old server/rpc-handlers-terminals.js). The work is
//! in [`crate::teams`]; these read the requests.
//!
//! As in the old app, none of them is limited to this PC (docs/spec/protocol.md §1.4): a
//! phone may start and steer a team. Claude's sign-in must be confirmed all the same.

use std::path::PathBuf;

use ad_claude::auth::{AUTH_REQUIRED, Confirmation};
use ad_codex::Image;
use anyhow::{anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

use super::{Ctx, Reply, Router, parse};
use crate::teams::{CreateRequest, LeaderChange};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Params {
    team_id: String,
    child_id: String,
    followup_id: String,
    approval_id: String,
    ask_id: Option<String>,
    task_id: String,
    workspace: String,
    choices: Value,
    patch: Value,
    model: String,
    effort: Option<String>,
    allow: bool,
    text: String,
    images: Value,
    auth_confirmation: Value,
}

/// A confirmation the window sent along, if it did.
pub(super) fn confirmation(value: &Value) -> anyhow::Result<Option<Confirmation>> {
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|_| anyhow!(AUTH_REQUIRED))
}

/// The folder a question about Claude's sign-in outside a team is about.
pub(super) fn folder(workspace: &str) -> anyhow::Result<PathBuf> {
    let folder = PathBuf::from(workspace);
    if !folder.is_absolute() || !folder.is_dir() {
        bail!("作業フォルダが見つかりません");
    }
    Ok(folder)
}

/// `team.claudeAuth`: of a team (`teamId`) or of a folder before there is one.
async fn inspect_auth(ctx: Ctx, params: Value) -> Reply {
    let request: Params = parse(params)?;
    let team = Some(request.team_id.as_str()).filter(|id| !id.is_empty());
    ctx.app
        .teams
        .inspect_claude_auth(&request.workspace, team)
        .await
}

async fn create(ctx: Ctx, params: Value) -> Reply {
    let request: Params = parse(params)?;
    let request = CreateRequest {
        workspace: request.workspace,
        choices: request.choices,
        auth: confirmation(&request.auth_confirmation)?,
    };
    ctx.app.teams.create(request).await
}

async fn update(ctx: Ctx, params: Value) -> Reply {
    let request: Params = parse(params)?;
    let auth = confirmation(&request.auth_confirmation)?;
    ctx.app
        .teams
        .update_config(&request.team_id, &request.patch, auth)
        .await
}

async fn change_leader(ctx: Ctx, params: Value) -> Reply {
    let request: Params = parse(params)?;
    let change = LeaderChange {
        model: request.model,
        effort: request.effort,
        auth: confirmation(&request.auth_confirmation)?,
    };
    ctx.app.teams.change_leader(&request.team_id, change).await
}

/// The user writes to a child, from the team's view of it.
async fn message(ctx: Ctx, params: Value) -> Reply {
    let request: Params = parse(params)?;
    let images: Vec<Image> =
        super::codex::check_images(&ctx.app.paths.attachments, &request.images)?;
    ctx.app
        .teams
        .message_child(&request.team_id, &request.child_id, &request.text, images)
        .await
}

pub fn register(router: &mut Router) {
    router.add("team.claudeAuth", inspect_auth);
    router.add("team.create", create);
    router.add("team.update", update);
    router.add("team.changeLeader", change_leader);
    router.add("team.message", message);
    router.add("team.childTurns", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        Ok(ctx.app.teams.child_turns(&request.task_id))
    });
    router.add("team.approve", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let teams = &ctx.app.teams;
        teams
            .approve(&request.team_id, &request.approval_id, request.allow)
            .await
    });
    router.add("team.dismissAsk", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let ask = request.ask_id.as_deref();
        ctx.app.teams.dismiss_ask(&request.team_id, ask).await
    });
    router.add("team.deliver", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        ctx.app.teams.retry_delivery(&request.team_id).await
    });
    router.add("team.steerFollowup", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let teams = &ctx.app.teams;
        teams
            .steer_followup(&request.team_id, &request.child_id, &request.followup_id)
            .await
    });
    router.add("team.dropFollowup", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let teams = &ctx.app.teams;
        teams
            .drop_followup(&request.team_id, &request.child_id, &request.followup_id)
            .await
    });
    router.add("team.removeChild", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let teams = &ctx.app.teams;
        teams
            .remove_child(&request.team_id, &request.child_id)
            .await
    });
    router.add("team.stopChild", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        let teams = &ctx.app.teams;
        teams.stop_child(&request.team_id, &request.child_id).await
    });
    router.add("team.stopAll", |ctx: Ctx, params| async move {
        let request: Params = parse(params)?;
        ctx.app.teams.stop_all(&request.team_id).await
    });
}
