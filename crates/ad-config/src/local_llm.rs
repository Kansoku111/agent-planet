//! Named local servers can be registered while stopped. The original single-server
//! RPC keeps its connect-before-save behavior for older windows.

use serde_json::json;

pub use ad_provider_chat::local::{LocalModel, discover_models, normalize_base_url, split_model};

use crate::credentials::{ApiKeyKind, CredentialError, CredentialFile, key_problem};
use crate::settings::{LocalLlmSettings, Settings, SettingsChange, SettingsError, SettingsStore};

impl Settings {
    pub fn local_connection(&self, id: &str) -> Option<&LocalLlmSettings> {
        if id == "main" {
            Some(&self.local_llm)
        } else {
            self.local_connections.get(id)
        }
    }

    pub fn local_servers(&self) -> impl Iterator<Item = (&str, &LocalLlmSettings)> {
        std::iter::once(("main", &self.local_llm))
            .chain(
                self.local_connections
                    .iter()
                    .map(|(id, local)| (id.as_str(), local)),
            )
            .filter(|(_, local)| local.base_url.is_some())
    }
}

impl LocalLlmSettings {
    pub fn label(&self) -> &str {
        if !self.name.is_empty() {
            return &self.name;
        }
        let url = self.base_url.as_deref().unwrap_or_default();
        if url == "http://127.0.0.1:47831/v1" {
            return "Strata";
        }
        url.split_once("://")
            .map_or(url, |(_, rest)| rest)
            .trim_end_matches("/v1")
    }
}

/// A saved route never inherits a different server, even after deletion and re-add.
pub fn save_connection(
    settings: &SettingsStore,
    credentials: &CredentialFile,
    id: Option<&str>,
    name: &str,
    url: &str,
    key: Option<&str>,
) -> anyhow::Result<String> {
    let url = normalize_base_url(url)?;
    let name = name.trim();
    anyhow::ensure!(
        name.chars().count() <= 48 && !name.chars().any(char::is_control),
        "接続名は48文字以内で入力してください"
    );
    let saved = settings.get();
    let id = if let Some(id) = id {
        anyhow::ensure!(
            saved.local_connection(id).and_then(|s| s.base_url.as_ref()) == Some(&url),
            "接続先が変更または削除されています"
        );
        id.to_owned()
    } else {
        anyhow::ensure!(saved.local_servers().count() < 16, "接続先は16件までです");
        if !saved.local_main_retired && saved.local_llm.base_url.is_none() {
            "main".to_owned()
        } else {
            uuid::Uuid::new_v4().simple().to_string()
        }
    };
    let profile = LocalLlmSettings {
        base_url: Some(url.clone()),
        name: name.into(),
        ..Default::default()
    };
    for (_, entry) in saved.local_servers().filter(|(other, _)| *other != id) {
        anyhow::ensure!(
            entry.base_url.as_ref() != Some(&url),
            "この URL は登録済みです"
        );
        anyhow::ensure!(
            entry.label() != profile.label(),
            "別の接続名を指定してください"
        );
    }
    let old = credentials.connection_key(&id, &url)?;
    if let Some(key) = key {
        credentials.set_connection_key(&id, &url, Some(key.trim()).filter(|s| !s.is_empty()))?;
    }
    let change = settings.mutate(|settings| {
        let target = if id == "main" {
            &mut settings.local_llm
        } else {
            settings.local_connections.entry(id.clone()).or_default()
        };
        target.base_url = Some(url.clone());
        target.name = name.to_owned();
        Ok(())
    });
    if change.is_err() && key.is_some() {
        credentials.set_connection_key(&id, &url, old.as_deref())?;
    }
    change?;
    Ok(id)
}

/// Probe only configured URLs, never start an engine. A stopped server loses
/// its selectable models, not its settings or the identity used by conversations.
pub async fn refresh(
    settings: &SettingsStore,
    credentials: &CredentialFile,
) -> Result<(), SettingsError> {
    let saved = settings.get();
    let probes = saved.local_servers().map(|(id, profile)| async move {
        let url = profile.base_url.as_deref().unwrap_or_default();
        let models = async {
            let key = credentials.connection_key(id, url).ok()?;
            discover_models(url, key.as_deref()).await.ok()
        };
        let models = tokio::time::timeout(std::time::Duration::from_secs(2), models)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        (id, url, models)
    });
    let results = futures::future::join_all(probes).await;
    settings.mutate(|state| {
        for (id, url, models) in results {
            let target = if id == "main" {
                Some(&mut state.local_llm)
            } else {
                state.local_connections.get_mut(id)
            };
            if let Some(profile) = target
                && profile.base_url.as_deref() == Some(url)
            {
                profile.models = models;
            }
        }
        Ok(())
    })?;
    Ok(())
}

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
    Ok(settings.mutate(|state| {
        state.local_main_retired |= state.local_llm.base_url.is_some();
        state.local_llm.base_url = None;
        state.local_llm.models.clear();
        state.local_llm.name.clear();
        Ok(())
    })?)
}
