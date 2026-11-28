//! Connecting and removing the user's own server (設定 → アカウント), as the old
//! app's `localLlm.set` / `localLlm.remove` did: the model list is read first,
//! and only a server that answered is saved, with the key typed for it.
//!
//! As before, a key saved earlier is used when none is typed, also when the URL
//! changed. There is one local server, so the key goes with whatever server is
//! set up; [`remove`] forgets it.

use serde_json::json;

pub use ad_provider_chat::local::{LocalModel, discover_models, normalize_base_url};

use crate::credentials::{ApiKeyKind, CredentialError, CredentialFile, key_problem};
use crate::settings::{SettingsChange, SettingsError, SettingsStore};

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
        None => credentials.api_key(ApiKeyKind::LocalLlm)?,
    };
    let models = discover_models(&url, typed.or(saved.as_deref()))
        .await
        .map_err(server)?;
    if let Some(key) = typed {
        credentials.set_api_key(ApiKeyKind::LocalLlm, key)?;
    }
    let change = settings.update(&json!({ "localLlm": { "baseURL": url, "models": models } }))?;
    Ok(Connected {
        models,
        settings: change,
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
