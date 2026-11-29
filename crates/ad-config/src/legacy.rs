//! Bringing the old app's credentials and settings over.
//!
//! **Call these only when the user explicitly asks to import.** Never call them
//! at startup or on a missing key: copying a credential silently would move an
//! account into this app without the user knowing (docs/spec/data-formats.md
//! 4.2). The old data folder is only read: nothing in it is written, renamed or
//! locked, even when it is damaged. Errors never quote its content.

use std::io;
use std::path::{Path, PathBuf};

use ad_provider_chat::local::normalize_base_url;
use serde_json::{Map, Value};
use yaml_rust2::{Yaml, YamlLoader};

use crate::credentials::{ApiKeyKind, CredentialError, CredentialFile, key_problem};
use crate::fsio;
use crate::settings::{Settings, settings_from_json};

const OLD_REFERENCES: [(&str, ApiKeyKind); 6] = [
    ("ANTHROPIC_API_KEY", ApiKeyKind::Anthropic),
    ("ANTHROPIC_ADMIN_KEY", ApiKeyKind::AnthropicAdmin),
    ("DEEPSEEK_API_KEY", ApiKeyKind::DeepSeek),
    ("OPENCODE_API_KEY", ApiKeyKind::OpencodeGo),
    ("COMMAND_CODE_API_KEY", ApiKeyKind::CommandCode),
    ("LOCAL_LLM_API_KEY", ApiKeyKind::LocalLlm),
];

/// ChatGPT sign-ins of the old app: the official grant and the older form.
const OLD_CHATGPT_RECORDS: [&str; 2] = ["agent-desk/chatgpt-siwc", "llm-pi-ai/openai-codex"];

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("旧版のファイル（{}）を読めません: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("旧版のファイル（{}）の内容を読めません。旧版のデータは変更していません。", path.display())]
    Unreadable { path: PathBuf },
    #[error(transparent)]
    Credentials(#[from] CredentialError),
}

/// What a credential import did. Holds no secrets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CredentialImport {
    /// Keys copied into this app.
    pub imported: Vec<ApiKeyKind>,
    /// Keys already set here, which were left as they are.
    pub kept: Vec<ApiKeyKind>,
    /// Keys that were not usable.
    pub rejected: Vec<ApiKeyKind>,
    /// The old app had a key for a local server, but its settings do not say
    /// which server: not copied, because a local key goes to one server only.
    pub local_llm_server_unknown: bool,
    /// The old app was signed in to ChatGPT. It is not copied: the sign-in's
    /// refresh token is replaced on every refresh, so two apps sharing it would
    /// sign each other out. The user signs in here again.
    pub chatgpt_needs_sign_in: bool,
}

impl CredentialImport {
    /// Lines to show the user.
    pub fn summary(&self) -> Vec<String> {
        let names = |kinds: &[ApiKeyKind]| {
            kinds
                .iter()
                .map(|k| k.label())
                .collect::<Vec<_>>()
                .join("、")
        };
        let mut lines = Vec::new();
        if !self.imported.is_empty() {
            lines.push(format!(
                "API キーを取り込みました: {}",
                names(&self.imported)
            ));
        }
        if !self.kept.is_empty() {
            lines.push(format!(
                "このアプリに設定済みのキーはそのままにしました: {}",
                names(&self.kept)
            ));
        }
        if !self.rejected.is_empty() {
            lines.push(format!(
                "使えない形のキーは取り込みませんでした: {}",
                names(&self.rejected)
            ));
        }
        if self.local_llm_server_unknown {
            lines.push(
                "ローカル LLM のキーは、旧版の設定から接続先がわからないため取り込みませんでした。接続し直すときに入力してください。"
                    .to_owned(),
            );
        }
        if self.chatgpt_needs_sign_in {
            lines.push(
                "ChatGPT のログインは取り込みません。このアプリでログインし直してください。"
                    .to_owned(),
            );
        }
        if lines.is_empty() {
            lines.push("取り込める API キーはありませんでした。".to_owned());
        }
        lines
    }
}

/// Copies the API keys of the old data folder that are not set here yet.
/// Only on the user's explicit request (see the module's note).
pub fn import_credentials(
    old_home: &Path,
    credentials: &CredentialFile,
) -> Result<CredentialImport, ImportError> {
    let path = old_home.join("dsh-home").join(".credentials.yaml");
    let mut report = CredentialImport::default();
    let Some(text) = read_text(&path)? else {
        return Ok(report);
    };
    if text.trim().is_empty() {
        return Ok(report);
    }
    let unreadable = || ImportError::Unreadable { path: path.clone() };
    let documents = YamlLoader::load_from_str(&text).map_err(|_| unreadable())?;
    let root = documents.first().ok_or_else(unreadable)?;
    if root.as_hash().is_none() {
        return Err(unreadable());
    }
    report.chatgpt_needs_sign_in = OLD_CHATGPT_RECORDS
        .iter()
        .any(|record| !matches!(root["records"][*record], Yaml::BadValue | Yaml::Null));
    let mut candidates = Vec::new();
    let mut local_key = None;
    for (reference, kind) in OLD_REFERENCES {
        let Some(key) = root["refs"][reference]
            .as_str()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            continue;
        };
        if key_problem(kind, key).is_some() {
            report.rejected.push(kind);
        } else if kind == ApiKeyKind::LocalLlm {
            local_key = Some(key.to_owned());
        } else {
            candidates.push((kind, key.to_owned()));
        }
    }
    report.imported = credentials.add_missing_api_keys(&candidates)?;
    report.kept = candidates
        .iter()
        .map(|(kind, _)| *kind)
        .filter(|kind| !report.imported.contains(kind))
        .collect();
    if let Some(key) = local_key {
        if credentials.has_api_key(ApiKeyKind::LocalLlm)? {
            report.kept.push(ApiKeyKind::LocalLlm);
        } else if let Some(server) = old_local_server(old_home) {
            if credentials.add_missing_local_llm_key(&server, &key)? {
                report.imported.push(ApiKeyKind::LocalLlm);
            }
        } else {
            report.local_llm_server_unknown = true;
        }
    }
    Ok(report)
}

/// The server the old app's local key was for, from its settings.
fn old_local_server(old_home: &Path) -> Option<String> {
    let bytes = fsio::read_optional(&old_home.join("settings.json")).ok()??;
    let saved: Value = serde_json::from_slice(fsio::without_bom(&bytes)).ok()?;
    normalize_base_url(saved["localLlm"]["baseURL"].as_str()?).ok()
}

/// The old settings, read for an import.
#[derive(Clone, Debug)]
pub struct LegacySettings {
    pub settings: Settings,
    /// Keys whose values could not be used.
    pub unusable_keys: Vec<String>,
}

/// The old app's settings in this app's shape, with paths into its "My PC"
/// folder moved under `new_home` (otherwise tasks would work inside the old data
/// folder; the caller copies the folder's files). Nothing is saved. Only on the
/// user's explicit request (see the module's note).
pub fn read_settings(
    old_home: &Path,
    new_home: &Path,
    defaults: &Settings,
) -> Result<Option<LegacySettings>, ImportError> {
    let path = old_home.join("settings.json");
    let Some(bytes) = fsio::read_optional(&path).map_err(|source| ImportError::Io {
        path: path.clone(),
        source,
    })?
    else {
        return Ok(None);
    };
    let Ok(Value::Object(mut saved)) = serde_json::from_slice(fsio::without_bom(&bytes)) else {
        return Err(ImportError::Unreadable { path });
    };
    move_my_pc(&mut saved, &old_home.join("my-pc"), &new_home.join("my-pc"));
    let (settings, unusable_keys) = settings_from_json(saved, defaults);
    Ok(Some(LegacySettings {
        settings,
        unusable_keys,
    }))
}

fn move_my_pc(saved: &mut Map<String, Value>, old: &Path, new: &Path) {
    let new = new.to_string_lossy().into_owned();
    let is_old = |text: &str| same_path(text, old);
    for key in ["workspaces", "hiddenProjects"] {
        for entry in saved
            .get_mut(key)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if entry.as_str().is_some_and(is_old) {
                *entry = Value::String(new.clone());
            }
        }
    }
    if let Some(last) = saved.get_mut("lastWorkspace")
        && last.as_str().is_some_and(is_old)
    {
        *last = Value::String(new.clone());
    }
    for key in ["projectNames", "projectColors"] {
        if let Some(Value::Object(map)) = saved.get_mut(key) {
            let moved: Vec<String> = map.keys().filter(|k| is_old(k)).cloned().collect();
            for old_key in moved {
                if let Some(value) = map.remove(&old_key) {
                    map.insert(new.clone(), value);
                }
            }
        }
    }
}

/// Whether a saved path is `path`; Windows paths ignore case and either slash.
fn same_path(text: &str, path: &Path) -> bool {
    let normal = |text: &str| {
        let text = text.trim_end_matches(['/', '\\']);
        if cfg!(windows) {
            text.replace('/', "\\").to_lowercase()
        } else {
            text.to_owned()
        }
    };
    normal(text) == normal(&path.to_string_lossy())
}

/// Text the old app saved for Claude Code. If its settings were once damaged,
/// the standing instructions may survive only here: show it to the user, do not
/// import it by itself.
pub fn claude_instructions_file(old_home: &Path) -> Result<Option<String>, ImportError> {
    read_text(&old_home.join("claude-instructions.md"))
}

fn read_text(path: &Path) -> Result<Option<String>, ImportError> {
    let bytes = fsio::read_optional(path).map_err(|source| ImportError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    bytes
        .map(|bytes| {
            String::from_utf8(fsio::without_bom(&bytes).to_vec()).map_err(|_| {
                ImportError::Unreadable {
                    path: path.to_path_buf(),
                }
            })
        })
        .transpose()
}
