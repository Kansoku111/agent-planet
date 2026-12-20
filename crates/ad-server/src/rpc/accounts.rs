//! Accounts: API keys, the local server and the ChatGPT sign-in (docs/spec/protocol.md §5, the
//! old server/rpc-handlers-accounts.js). A key is checked with its service before it is saved
//! (crate::key_check). A key itself never goes back to a window: `accounts` has only masked
//! forms.

use std::sync::{Arc, PoisonError};

use ad_config::settings::anthropic_workspace_id;
use ad_config::{ApiKeyKind, local_llm};
use ad_provider_openai::auth::LoginOptions;
use anyhow::bail;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Router, parse};
use crate::app::App;
use crate::backend::{Attempt, Lists};
use crate::key_check::{Check, Status, anthropic_key_problem};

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
    /// Save the key even though its service refused it.
    #[serde(default)]
    force: bool,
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

#[derive(Deserialize)]
struct Connection {
    #[serde(default, rename = "connectionId")]
    connection_id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(flatten)]
    server: LocalServer,
}

pub(crate) async fn refresh_local(app: &App) -> anyhow::Result<()> {
    let backend = &app.backend;
    let Ok(_guard) = backend.local_sync.try_lock() else {
        return Ok(());
    };
    if backend.settings.get().local_servers().next().is_none() {
        return Ok(());
    }
    let before = app.config_view();
    local_llm::refresh(&backend.settings, &backend.credentials).await?;
    app.publish_config(&before);
    Ok(())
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

/// Reads one service's model list again and tells the windows what changed.
async fn refresh_list(app: &App, provider: &'static str) {
    app.ops.models.check(app, Lists::Of(provider)).await;
}

fn accounts_reply(app: &App) -> Value {
    json!({ "accounts": app.accounts_json() })
}

/// The Claude key can read the bill when no Admin key is saved: read it again with the new one.
fn read_claude_cost(app: Arc<App>) {
    tokio::spawn(async move { app.ops.usage.refresh_cost(None).await });
}

/// The check of a Claude key before it is saved.
async fn check_new_claude_key(app: &App, key: &str) -> anyhow::Result<Check> {
    if let Some(problem) = anthropic_key_problem(key) {
        bail!("{problem}");
    }
    let stored = app.backend.settings.get().anthropic_workspace_id.clone();
    let check = app
        .backend
        .key_checks
        .anthropic(key, stored.as_deref())
        .await;
    if stored.is_none() || check.status != Status::WorkspaceInvalid {
        return Ok(check);
    }
    // A workspace id kept from an earlier key may not fit this one.
    let check = app.backend.key_checks.anthropic(key, None).await;
    if check.status != Status::Invalid {
        save_workspace(app, None)?;
    }
    Ok(check)
}

async fn set_key(app: Arc<App>, request: SetKey) -> super::Reply {
    let kind = key_kind(&request.provider)?;
    let key = request.key.unwrap_or_default();
    let key = key.trim();
    if key.is_empty() {
        bail!("API キーを入力してください");
    }
    let checks = &app.backend.key_checks;
    let check = match kind {
        ApiKeyKind::Anthropic => check_new_claude_key(&app, key).await?,
        ApiKeyKind::OpenAi => checks.openai(key).await,
        ApiKeyKind::DeepSeek => checks.deepseek(key).await,
        ApiKeyKind::OpencodeGo => checks.opencode_go(key).await,
        ApiKeyKind::CommandCode => {
            if key.contains(char::is_whitespace) {
                bail!("キーに空白や改行が含まれています。キーだけを貼り付けてください。");
            }
            // Its model list answers without a key; only a request to a model checks one.
            Check::new(Status::Unverified)
        }
        // Not keys of this screen (`key_kind` never names them).
        ApiKeyKind::AnthropicAdmin | ApiKeyKind::LocalLlm => bail!("不明なプロバイダーです"),
    };
    // The UI offers to save it anyway when the message says the check failed.
    if check.status == Status::Invalid && !request.force {
        bail!("この API キーは認証に失敗しました。キーを確認してください。");
    }
    let before = app.config_view();
    app.backend.credentials.set_api_key(kind, key)?;
    app.publish_config(&before);
    match kind {
        ApiKeyKind::Anthropic => read_claude_cost(app.clone()),
        ApiKeyKind::OpencodeGo => refresh_list(&app, "opencode-go").await,
        ApiKeyKind::CommandCode => refresh_list(&app, "command-code").await,
        _ => {}
    }
    Ok(json!({ "check": check, "accounts": app.accounts_json() }))
}

/// Checks a saved key again, e.g. when the settings screen opens; null with no key or no way to
/// tell.
async fn verify(app: Arc<App>, request: Provider) -> super::Reply {
    let kind = key_kind(&request.provider)?;
    let Some(key) = app.backend.credentials.api_key(kind)? else {
        return Ok(json!({ "check": null }));
    };
    let checks = &app.backend.key_checks;
    let check = match kind {
        ApiKeyKind::Anthropic => {
            let workspace = app.backend.settings.get().anthropic_workspace_id.clone();
            Some(checks.anthropic(&key, workspace.as_deref()).await)
        }
        ApiKeyKind::OpenAi => Some(checks.openai(&key).await),
        ApiKeyKind::DeepSeek => Some(checks.deepseek(&key).await),
        ApiKeyKind::OpencodeGo => Some(checks.opencode_go(&key).await),
        ApiKeyKind::CommandCode | ApiKeyKind::AnthropicAdmin | ApiKeyKind::LocalLlm => None,
    };
    Ok(json!({ "check": check }))
}

fn save_workspace(app: &App, id: Option<String>) -> anyhow::Result<()> {
    let before = app.config_view();
    app.backend.settings.mutate(|settings| {
        settings.anthropic_workspace_id = id;
        Ok(())
    })?;
    app.publish_config(&before);
    Ok(())
}

async fn set_workspace(app: Arc<App>, request: Workspace) -> super::Reply {
    let id = match request.workspace_id {
        Some(text) => anthropic_workspace_id(&text).map_err(anyhow::Error::msg)?,
        None => None,
    };
    let mut check = None;
    if let Some(workspace) = &id
        && let Some(key) = app.backend.credentials.api_key(ApiKeyKind::Anthropic)?
    {
        let found = app
            .backend
            .key_checks
            .anthropic(&key, Some(workspace))
            .await;
        match found.status {
            Status::WorkspaceInvalid => {
                bail!("このワークスペースは見つからないか、キーの持ち主に利用権限がありません")
            }
            Status::Invalid => bail!("API キーの認証に失敗しました。キーを確認してください。"),
            _ => check = Some(found),
        }
    }
    save_workspace(&app, id)?;
    Ok(json!({ "check": check, "accounts": app.accounts_json() }))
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
    router.add("account.verify", |ctx: Ctx, params| async move {
        verify(ctx.app, parse(params)?).await
    });
    router.add("account.setWorkspace", |ctx: Ctx, params| async move {
        set_workspace(ctx.app, parse(params)?).await
    });
    router.add("account.removeKey", |ctx: Ctx, params| async move {
        let Provider { provider } = parse(params)?;
        let kind = key_kind(&provider)?;
        let before = ctx.app.config_view();
        ctx.app.backend.credentials.remove_api_key(kind)?;
        ctx.app.publish_config(&before);
        if kind == ApiKeyKind::Anthropic {
            read_claude_cost(ctx.app.clone());
        }
        Ok(accounts_reply(&ctx.app))
    });
    router.add("commandCode.refresh", |ctx: Ctx, _| async move {
        refresh_list(&ctx.app, "command-code").await;
        Ok(accounts_reply(&ctx.app))
    });
    router.add("localLlm.set", |ctx: Ctx, params| async move {
        let _guard = ctx.app.backend.local_sync.lock().await;
        connect_local(ctx.app.clone(), parse(params)?).await
    });
    router.add("localLlm.refresh", |ctx: Ctx, _| async move {
        refresh_local(&ctx.app).await?;
        Ok(Value::Null)
    });
    router.add("localLlm.save", |ctx: Ctx, params| async move {
        let request: Connection = parse(params)?;
        let backend = &ctx.app.backend;
        let _guard = backend.local_sync.lock().await;
        let before = ctx.app.config_view();
        let id = local_llm::save_connection(
            &backend.settings,
            &backend.credentials,
            request.connection_id.as_deref(),
            &request.name,
            request.server.base_url.as_deref().unwrap_or_default(),
            request.server.key.as_deref(),
        )?;
        local_llm::refresh(&backend.settings, &backend.credentials).await?;
        ctx.app.publish_config(&before);
        let count = backend
            .settings
            .get()
            .local_connection(&id)
            .map_or(0, |local| local.models.len());
        Ok(json!({ "connectionId": id, "modelCount": count }))
    });
    router.add("localLlm.remove", |ctx: Ctx, params| async move {
        let request: Connection = parse(params)?;
        let backend = &ctx.app.backend;
        let _guard = backend.local_sync.lock().await;
        let before = ctx.app.config_view();
        let id = request.connection_id.as_deref().unwrap_or("main");
        if id == "main" {
            local_llm::remove(&backend.settings, &backend.credentials)?;
        } else {
            backend.settings.mutate(|settings| {
                settings.local_connections.remove(id);
                Ok(())
            })?;
            backend.credentials.set_connection_key(id, "", None)?;
        }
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
}
