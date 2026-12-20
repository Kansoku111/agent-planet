//! The `accounts` object the UI reads (docs/spec/protocol.md): which accounts
//! are set up, with masked keys. The `codex` part belongs to the Codex runtime,
//! not to this crate.

use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::credentials::{ApiKeyKind, ChatGptAccount, CredentialFile, mask_secret};
use crate::settings::Settings;

/// When the credential file cannot be read, everything shows as not set up and
/// `error` says why (the file is left as it is).
pub fn accounts_view(
    credentials: &CredentialFile,
    settings: &Settings,
    catalog: &Catalog,
) -> Value {
    let mut error = Value::Null;
    let keys = credentials.masked_keys().unwrap_or_else(|cause| {
        error = Value::String(cause.to_string());
        Default::default()
    });
    let chatgpt = credentials.chatgpt_account().unwrap_or(ChatGptAccount {
        signed_in: false,
        email: None,
        plan: None,
        official: true,
        plan_enabled: false,
        expires_at: None,
        needs_official_login: false,
    });
    let key = |kind: ApiKeyKind| json!({"configured": keys.contains_key(&kind), "masked": keys.get(&kind)});
    let with = |mut value: Value, extra: Value| {
        if let (Some(value), Value::Object(extra)) = (value.as_object_mut(), extra) {
            value.extend(extra);
        }
        value
    };
    let command_code = catalog.command_code_status();
    let local = &settings.local_llm;
    // A key saved for another server is not used, so it does not show.
    let local_key = local
        .base_url
        .as_deref()
        .and_then(|url| credentials.local_llm_key(url).ok().flatten());
    let keyed: Vec<_> = settings
        .local_servers()
        .filter(|(id, _)| *id != "main")
        .filter_map(|(id, profile)| {
            credentials
                .connection_key(id, profile.base_url.as_deref()?)
                .ok()
                .flatten()
                .map(|_| id)
        })
        .collect();
    json!({
        "chatgpt": chatgpt,
        "openai": key(ApiKeyKind::OpenAi),
        "claude": with(key(ApiKeyKind::Anthropic), json!({"workspaceId": settings.anthropic_workspace_id})),
        "claudeAdmin": key(ApiKeyKind::AnthropicAdmin),
        "deepseek": key(ApiKeyKind::DeepSeek),
        "opencodeGo": key(ApiKeyKind::OpencodeGo),
        "commandCode": with(key(ApiKeyKind::CommandCode), json!({
            "modelsCheckedAt": command_code.checked_at,
            "modelsFailed": command_code.failed,
            "modelsSkipped": command_code.skipped,
        })),
        "localLlm": with(json!({
            "configured": settings.local_servers().next().is_some(),
            "keyed": local_key.is_some(),
            "masked": local_key.as_deref().map(mask_secret),
        }), if keyed.is_empty() { Value::Null } else { json!({"keyedConnections":keyed}) }),
        "error": error,
    })
}
