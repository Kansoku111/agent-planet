//! Connecting and removing the user's own server (設定 → アカウント), as the old
//! app's `localLlm.set` / `localLlm.remove` did: the model list is read first,
//! and only a server that answered is saved, with the key typed for it.
//!
//! Unlike the old app, a key goes only to the server it was typed for (the same
//! scheme, host and port). Connecting to another one without typing a key sends
//! none, and deletes the saved key when that server is saved.

use serde_json::json;

pub use ad_provider_chat::local::{LocalModel, discover_models, normalize_base_url};

use crate::credentials::{ApiKeyKind, CredentialError, CredentialFile, key_problem};
use crate::settings::{SettingsChange, SettingsError, SettingsStore};

/// Added to a failed connection when a key for another server was held back.
const KEY_HELD_BACK: &str = "（保存済みのキーは別の接続先のものなので送っていません。この接続先にキーが必要なら入力してください）";

#[derive(Debug, thiserror::Error)]
pub enum LocalLlmError {
    /// A bad URL, or what the server answered; shown on the settings screen.
    #[error("{0}")]
    Server(String),
    #[error(transparent)]
    Credentials(#[from] CredentialError),
    #[error(transparent)]
    Settings(#[from] SettingsError),
}

/// The result of [`connect`].
#[derive(Debug)]
pub struct Connected {
    pub models: Vec<LocalModel>,
    pub settings: SettingsChange,
    /// A key saved for another server was deleted: tell the user, who types a
    /// key if this server needs one.
    pub forgot_key: bool,
}

/// Reads the server's models and saves the server, the list and a typed key.
/// Nothing is saved when the server does not answer with a list.
pub async fn connect(
    settings: &SettingsStore,
    credentials: &CredentialFile,
    base_url: &str,
    key: Option<&str>,
) -> Result<Connected, LocalLlmError> {
    let server = |error: anyhow::Error| LocalLlmError::Server(error.to_string());
    let url = normalize_base_url(base_url).map_err(server)?;
    let typed = key.map(str::trim).filter(|key| !key.is_empty());
    if let Some(problem) = typed.and_then(|key| key_problem(ApiKeyKind::LocalLlm, key)) {
        return Err(CredentialError::InvalidKey(problem).into());
    }
    let saved = match typed {
        Some(_) => None,
        None => credentials.local_llm_key(&url)?,
    };
    let another_servers_key =
        typed.is_none() && saved.is_none() && credentials.has_api_key(ApiKeyKind::LocalLlm)?;
    let models = discover_models(&url, typed.or(saved.as_deref()))
        .await
        .map_err(|error| {
            let held_back = if another_servers_key {
                KEY_HELD_BACK
            } else {
                ""
            };
            LocalLlmError::Server(format!("{error}{held_back}"))
        })?;
    if let Some(key) = typed {
        credentials.set_local_llm_key(&url, key)?;
    } else if another_servers_key {
        credentials.remove_api_key(ApiKeyKind::LocalLlm)?;
    }
    let change = settings.update(&json!({ "localLlm": { "baseURL": url, "models": models } }))?;
    Ok(Connected {
        models,
        settings: change,
        forgot_key: another_servers_key,
    })
}

/// Forgets the server and its key.
pub fn remove(
    settings: &SettingsStore,
    credentials: &CredentialFile,
) -> Result<SettingsChange, LocalLlmError> {
    credentials.remove_api_key(ApiKeyKind::LocalLlm)?;
    Ok(settings.update(&json!({ "localLlm": { "baseURL": null, "models": [] } }))?)
}
