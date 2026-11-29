//! Accounts: API keys, the local server and the ChatGPT sign-in (docs/spec/protocol.md §5).
//!
//! Unlike the old app, a key is saved without a test request, so every check answers
//! "unverified" (the UI says the key is checked at its first use) or null. A key itself never
//! goes back to a window: `accounts` has only masked forms.

use std::sync::{Arc, PoisonError};

use ad_config::settings::anthropic_workspace_id;
use ad_config::{ApiKeyKind, local_llm};
use ad_provider_openai::auth::LoginOptions;
use anyhow::bail;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Router, parse};
use crate::app::App;
use crate::backend::{Attempt, Lists, codex_account};
use crate::hello;

const SIGN_IN_FAILED: &str =
    "ChatGPT sign-in failed. Retry Continue with ChatGPT; previous credentials were preserved.";

#[derive(Deserialize)]
struct Provider {
    provider: String,
}

#[derive(Deserialize)]
struct SetKey {
    provider: String,
    #[serde(default)]
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Workspace {
    #[serde(default)]
    workspace_id: Option<String>,
}

#[derive(Deserialize)]
struct LocalServer {
    #[serde(default, rename = "baseURL")]
    base_url: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

/// The UI's provider names of the keys set in 設定 → アカウント.
fn key_kind(provider: &str) -> anyhow::Result<ApiKeyKind> {
    Ok(match provider {
        "openai" => ApiKeyKind::OpenAi,
        "anthropic" => ApiKeyKind::Anthropic,
        "deepseek" => ApiKeyKind::DeepSeek,
        "opencodeGo" => ApiKeyKind::OpencodeGo,
        "commandCode" => ApiKeyKind::CommandCode,
        _ => bail!("不明なプロバイダーです"),
    })
}

/// Reads one service's model list again and tells the windows when it changed.
async fn refresh_list(app: &App, provider: &'static str) {
    let before = app.config_view();
    if app.backend.refresh_lists(Lists::Of(provider)).await {
        app.publish_config(&before);
    }
}

fn accounts_reply(app: &App) -> Value {
    json!({ "accounts": app.backend.accounts_json() })
}

async fn set_key(app: Arc<App>, request: SetKey) -> super::Reply {
    let kind = key_kind(&request.provider)?;
    let key = request.key.unwrap_or_default();
    if key.trim().is_empty() {
        bail!("API キーを入力してください");
    }
    let before = app.config_view();
    app.backend.credentials.set_api_key(kind, &key)?;
    app.publish_config(&before);
    match kind {
        ApiKeyKind::OpencodeGo => refresh_list(&app, "opencode-go").await,
        ApiKeyKind::CommandCode => refresh_list(&app, "command-code").await,
        _ => {}
    }
    Ok(json!({ "check": { "status": "unverified" }, "accounts": app.backend.accounts_json() }))
}

fn set_workspace(app: &App, request: Workspace) -> super::Reply {
    let id = match request.workspace_id {
        Some(text) => anthropic_workspace_id(&text).map_err(anyhow::Error::msg)?,
        None => None,
    };
    let before = app.config_view();
    app.backend.settings.mutate(|settings| {
        settings.anthropic_workspace_id = id;
        Ok(())
    })?;
    app.publish_config(&before);
    Ok(json!({ "check": null, "accounts": app.backend.accounts_json() }))
}

async fn connect_local(app: Arc<App>, request: LocalServer) -> super::Reply {
    let before = app.config_view();
    let connected = local_llm::connect(
        &app.backend.settings,
        &app.backend.credentials,
        request.base_url.as_deref().unwrap_or_default(),
        request.key.as_deref(),
    )
    .await?;
    app.publish_config(&before);
    Ok(json!({
        "settings": app.backend.settings_json(),
        "models": connected.models,
        // A key saved for another server was deleted, which the window says (new here).
        "forgotKey": connected.forgot_key,
    }))
}

/// Shows the sign-in's progress in every window.
fn set_login(app: &App, state: Value) {
    // Only the running attempt changes the state; this orders its frames after older ones.
    // The sign-in lock is not held while sending: a connecting window's hello takes it.
    let _order = app
        .publishing
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    app.backend.login().state = Some(state.clone());
    app.hub.broadcast("login", json!({ "login": state }));
}

fn start_sign_in(app: Arc<App>) -> super::Reply {
    let attempt = Attempt::default();
    {
        let mut login = app.backend.login();
        if login.running.is_some() {
            bail!("ChatGPT sign-in already running");
        }
        login.running = Some(attempt.clone());
    }
    set_login(&app, json!({ "phase": "starting", "method": "browser" }));
    let state = app.backend.login_state();
    tokio::spawn(sign_in(app, attempt));
    Ok(json!({ "login": state }))
}

/// Waits for the browser, then reports how the attempt ended.
async fn sign_in(app: Arc<App>, attempt: Attempt) {
    // Also when this task is dropped, so that a sign-out never waits forever.
    let finished = attempt.finished.clone().drop_guard();
    let before = app.config_view();
    let state = match browser_sign_in(&app, &attempt).await {
        Ok(()) => {
            app.publish_config(&before);
            json!({ "phase": "done" })
        }
        Err(_) if attempt.cancel.is_cancelled() => json!({ "phase": "idle" }),
        Err(error) => {
            tracing::warn!("ChatGPT sign-in failed: {error:#}");
            json!({ "phase": "error", "message": SIGN_IN_FAILED })
        }
    };
    set_login(&app, state);
    app.backend.login().running = None;
    drop(finished);
    if !attempt.cancel.is_cancelled() {
        refresh_list(&app, "openai-codex").await;
    }
}

async fn browser_sign_in(app: &App, attempt: &Attempt) -> anyhow::Result<()> {
    let auth = app.backend.factory.chatgpt_auth();
    let session = tokio::select! {
        session = auth.start_login(LoginOptions::default()) => session?,
        _ = attempt.cancel.cancelled() => bail!("cancelled"),
    };
    set_login(app, json!({ "phase": "browser", "method": "browser" }));
    // The address can carry an ID token hint: it goes to the browser and nowhere else.
    (app.backend.open_url)(session.authorize_url())?;
    session.finish(attempt.cancel.clone()).await?;
    Ok(())
}

async fn sign_out(app: Arc<App>) -> super::Reply {
    let running = app.backend.login().running.clone();
    if let Some(attempt) = running {
        attempt.cancel.cancel();
        attempt.finished.cancelled().await;
    }
    let before = app.config_view();
    app.backend.factory.chatgpt_auth().logout().await?;
    app.backend.factory.close_connections();
    app.publish_config(&before);
    Ok(accounts_reply(&app))
}

pub fn register(router: &mut Router) {
    router.add("account.setKey", |ctx: Ctx, params| async move {
        set_key(ctx.app, parse(params)?).await
    });
    router.add("account.verify", |_, params| async move {
        let Provider { provider } = parse(params)?;
        key_kind(&provider)?;
        // Nothing is sent to check a key; null hides the check's line.
        Ok(json!({ "check": null }))
    });
    router.add("account.setWorkspace", |ctx: Ctx, params| async move {
        set_workspace(&ctx.app, parse(params)?)
    });
    router.add("account.removeKey", |ctx: Ctx, params| async move {
        let Provider { provider } = parse(params)?;
        let kind = key_kind(&provider)?;
        let before = ctx.app.config_view();
        ctx.app.backend.credentials.remove_api_key(kind)?;
        ctx.app.publish_config(&before);
        Ok(accounts_reply(&ctx.app))
    });
    router.add("commandCode.refresh", |ctx: Ctx, _| async move {
        refresh_list(&ctx.app, "command-code").await;
        Ok(accounts_reply(&ctx.app))
    });
    router.add("localLlm.set", |ctx: Ctx, params| async move {
        connect_local(ctx.app, parse(params)?).await
    });
    router.add("localLlm.remove", |ctx: Ctx, _| async move {
        let before = ctx.app.config_view();
        local_llm::remove(&ctx.app.backend.settings, &ctx.app.backend.credentials)?;
        ctx.app.publish_config(&before);
        Ok(json!({ "settings": ctx.app.backend.settings_json() }))
    });
    router.add("chatgpt.login", |ctx: Ctx, _| async move {
        start_sign_in(ctx.app)
    });
    router.add("chatgpt.cancel", |ctx: Ctx, _| async move {
        if let Some(attempt) = &ctx.app.backend.login().running {
            attempt.cancel.cancel();
        }
        Ok(Value::Null)
    });
    router.add("chatgpt.logout", |ctx: Ctx, _| async move {
        sign_out(ctx.app).await
    });
    router.add("chatgpt.usage", |ctx: Ctx, _| async move {
        let accounts = ctx.app.backend.accounts_json();
        Ok(json!({ "usage": hello::chatgpt_usage(&accounts) }))
    });
    router.add("codex.account", |_, _| async move {
        Ok(json!({ "account": codex_account() }))
    });
}
