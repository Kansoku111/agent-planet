//! API keys and the ChatGPT sign-in, in `credentials.json` in the data folder,
//! readable by the current user only (see `fsio`). Every read goes to the file,
//! so a change made elsewhere takes effect at once. Error messages never quote
//! the file's content.
//!
//! The old app kept these in `dsh-home/.credentials.yaml`. They are brought over
//! only when the user asks ([`crate::legacy`]).

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ad_provider_chat::local::normalize_base_url;
use ad_provider_openai::auth::{
    ApiKeySource, ChatGptCredential, ClientRegistration, CredentialStore, StoreLock,
};
use anyhow::Context as _;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::fsio::{self, Access};

pub const CREDENTIALS_FILE: &str = "credentials.json";
/// Held while the file is read and rewritten.
const WRITE_LOCK: &str = "credentials.lock";
/// Held by the ChatGPT sign-in around a token refresh, across processes.
const SESSION_LOCK: &str = "chatgpt-session.lock";
const VERSION: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ApiKeyKind {
    /// OpenAI, billed per token (not the ChatGPT subscription).
    OpenAi,
    Anthropic,
    /// Only for reading the organization's usage; never used for models.
    AnthropicAdmin,
    DeepSeek,
    OpencodeGo,
    CommandCode,
    LocalLlm,
}

impl ApiKeyKind {
    pub const ALL: [ApiKeyKind; 7] = [
        ApiKeyKind::OpenAi,
        ApiKeyKind::Anthropic,
        ApiKeyKind::AnthropicAdmin,
        ApiKeyKind::DeepSeek,
        ApiKeyKind::OpencodeGo,
        ApiKeyKind::CommandCode,
        ApiKeyKind::LocalLlm,
    ];

    fn field(self) -> &'static str {
        match self {
            ApiKeyKind::OpenAi => "openai",
            ApiKeyKind::Anthropic => "anthropic",
            ApiKeyKind::AnthropicAdmin => "anthropicAdmin",
            ApiKeyKind::DeepSeek => "deepseek",
            ApiKeyKind::OpencodeGo => "opencodeGo",
            ApiKeyKind::CommandCode => "commandCode",
            ApiKeyKind::LocalLlm => "localLlm",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ApiKeyKind::OpenAi => "OpenAI",
            ApiKeyKind::Anthropic => "Claude（API）",
            ApiKeyKind::AnthropicAdmin => "Claude の Admin API",
            ApiKeyKind::DeepSeek => "DeepSeek",
            ApiKeyKind::OpencodeGo => "OpenCode Go",
            ApiKeyKind::CommandCode => "Command Code",
            ApiKeyKind::LocalLlm => "ローカル LLM",
        }
    }

    /// The key a model provider uses; `None` for providers without one.
    pub fn for_provider(provider: &str) -> Option<ApiKeyKind> {
        Some(match crate::model_value::current_provider_id(provider) {
            "openai" => ApiKeyKind::OpenAi,
            "anthropic" => ApiKeyKind::Anthropic,
            "deepseek" => ApiKeyKind::DeepSeek,
            "opencode-go" => ApiKeyKind::OpencodeGo,
            "command-code" | "command-code-claude" => ApiKeyKind::CommandCode,
            "local-llm" => ApiKeyKind::LocalLlm,
            _ => return None,
        })
    }
}

/// Why a typed key cannot be right, before anything is sent (the old app's
/// `anthropicKeyProblem` and the other checks of 設定 → アカウント).
pub fn key_problem(kind: ApiKeyKind, key: &str) -> Option<&'static str> {
    let lower = key.to_ascii_lowercase();
    let anthropic = matches!(kind, ApiKeyKind::Anthropic);
    if anthropic && lower.starts_with("apikey_") {
        return Some(
            "これは API キーの ID（apikey_…）で、キー本体ではありません。Claude Console でキーを作成したときに一度だけ表示される「sk-ant-api…」で始まる文字列を貼り付けてください。表示を閉じてしまった場合は、新しいキーを作成してください。",
        );
    }
    if anthropic && lower.starts_with("wrkspc_") {
        return Some("これはワークスペース ID です。API キー（sk-ant-api…）を貼り付けてください。");
    }
    if anthropic && lower.starts_with("sk-ant-oat") {
        return Some(
            "これは Claude のサブスクリプション用の OAuth トークンです。Claude Console で発行した API キー（sk-ant-api…）を使ってください。",
        );
    }
    if anthropic && lower.starts_with("sk-ant-admin") {
        return Some(
            "これは Admin API キーで、モデルの呼び出しには使えません。通常の API キー（sk-ant-api…）を使ってください。",
        );
    }
    if matches!(kind, ApiKeyKind::AnthropicAdmin)
        && (lower.starts_with("apikey_") || lower.starts_with("wrkspc_"))
    {
        return Some(
            "これはキー本体ではなく ID です。Admin API キーを作成したときに一度だけ表示される「sk-ant-admin…」を貼り付けてください。",
        );
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Some("キーに空白や改行が含まれています。キーだけを貼り付けてください。");
    }
    None
}

/// The key as it would be saved (surrounding spaces removed).
fn checked_key(kind: ApiKeyKind, key: &str) -> Result<&str, CredentialError> {
    let key = key.trim();
    if key.is_empty() {
        return Err(CredentialError::Empty);
    }
    match key_problem(kind, key) {
        Some(problem) => Err(CredentialError::InvalidKey(problem)),
        None => Ok(key),
    }
}

/// Which server a base URL names: its scheme, host and port.
fn server_origin(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(&normalize_base_url(base_url).ok()?).ok()?;
    Some(url.origin().ascii_serialization())
}

/// What the UI shows of a saved key.
pub fn mask_secret(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 12 {
        return "••••".into();
    }
    let head: String = chars[..7].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// Syntax errors have a position; a value of the wrong type has none (0).
fn near_line(line: usize) -> String {
    if line == 0 {
        String::new()
    } else {
        format!("（{line} 行目付近）")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("認証情報ファイル（{}）を読み書きできません: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    /// Never replaced automatically: the user's keys may still be recoverable.
    #[error("認証情報ファイル（{}）の内容が壊れています{}。上書きはしていません。内容を直すか、退避して設定し直してください。", path.display(), near_line(*line))]
    Corrupt { path: PathBuf, line: usize },
    #[error("認証情報ファイル（{}）はこのバージョンより新しい形式です。書き換えません。", path.display())]
    Newer { path: PathBuf },
    #[error("API キーを入力してください")]
    Empty,
    #[error("{0}")]
    InvalidKey(&'static str),
    /// The local server's key is saved for one server, so it needs its URL.
    #[error(
        "ローカル LLM のキーは接続先の URL と一緒に保存します（設定 → アカウント → ローカル LLM）"
    )]
    NeedsServer,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    #[serde(default)]
    version: u64,
    #[serde(default)]
    api_keys: BTreeMap<String, String>,
    /// The server (scheme, host and port) the local key was typed for: the only
    /// one it is sent to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_llm_key_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chatgpt: Option<ChatGptCredential>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chatgpt_registration: Option<ClientRegistration>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

/// The ChatGPT part of the accounts view (docs/spec/protocol.md).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatGptAccount {
    pub signed_in: bool,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub official: bool,
    pub plan_enabled: bool,
    /// Milliseconds since the epoch.
    pub expires_at: Option<i64>,
    /// An import found a sign-in of the old kind that cannot be used.
    pub needs_official_login: bool,
}

/// The credential file of one data folder.
pub struct CredentialFile {
    path: PathBuf,
    folder: PathBuf,
    /// Serializes writers in this process; the lock file does across processes.
    writes: Mutex<()>,
}

impl fmt::Debug for CredentialFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl CredentialFile {
    pub fn new(home: &Path) -> Self {
        CredentialFile {
            path: home.join(CREDENTIALS_FILE),
            folder: home.to_path_buf(),
            writes: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn io(&self, source: io::Error) -> CredentialError {
        CredentialError::Io {
            path: self.path.clone(),
            source,
        }
    }

    fn read(&self) -> Result<Data, CredentialError> {
        let Some(bytes) = fsio::read_optional(&self.path).map_err(|e| self.io(e))? else {
            return Ok(Data::default());
        };
        // The parse error's text may quote a value, so only its position is kept.
        let corrupt = |error: serde_json::Error| CredentialError::Corrupt {
            path: self.path.clone(),
            line: error.line(),
        };
        let value: Value = serde_json::from_slice(fsio::without_bom(&bytes)).map_err(corrupt)?;
        if value
            .get("version")
            .and_then(Value::as_u64)
            .is_some_and(|v| v > VERSION)
        {
            return Err(CredentialError::Newer {
                path: self.path.clone(),
            });
        }
        serde_json::from_value(value).map_err(corrupt)
    }

    fn lock_file(&self, name: &str) -> io::Result<std::fs::File> {
        std::fs::create_dir_all(&self.folder)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.folder.join(name))?;
        file.lock()?;
        Ok(file)
    }

    /// Reads, changes and saves as one step. `change` returns whether to save.
    fn change(&self, change: impl FnOnce(&mut Data) -> bool) -> Result<(), CredentialError> {
        let _writers = self
            .writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _process_lock = self.lock_file(WRITE_LOCK).map_err(|e| self.io(e))?;
        let mut data = self.read()?;
        if !change(&mut data) {
            return Ok(());
        }
        data.version = VERSION;
        fsio::write_json_atomic(&self.path, &data, Access::OwnerOnly).map_err(|e| self.io(e))
    }

    /// `None` for [`ApiKeyKind::LocalLlm`] even when one is saved: that key
    /// is only given out for its server ([`Self::local_llm_key`]).
    pub fn api_key(&self, kind: ApiKeyKind) -> Result<Option<String>, CredentialError> {
        if kind == ApiKeyKind::LocalLlm {
            return Ok(None);
        }
        Ok(self
            .read()?
            .api_keys
            .remove(kind.field())
            .filter(|key| !key.is_empty()))
    }

    pub fn has_api_key(&self, kind: ApiKeyKind) -> Result<bool, CredentialError> {
        let data = self.read()?;
        Ok(data
            .api_keys
            .get(kind.field())
            .is_some_and(|key| !key.is_empty()))
    }

    /// The local server's key, only if it was saved for the server at
    /// `base_url` (the same scheme, host and port; the path may differ).
    pub fn local_llm_key(&self, base_url: &str) -> Result<Option<String>, CredentialError> {
        let mut data = self.read()?;
        let same = data
            .local_llm_key_origin
            .as_ref()
            .is_some_and(|saved| server_origin(base_url).as_ref() == Some(saved));
        Ok(data
            .api_keys
            .remove(ApiKeyKind::LocalLlm.field())
            .filter(|key| same && !key.is_empty()))
    }

    /// Saves the local server's key for the server at `base_url`.
    pub fn set_local_llm_key(&self, base_url: &str, key: &str) -> Result<(), CredentialError> {
        let key = checked_key(ApiKeyKind::LocalLlm, key)?;
        let origin = server_origin(base_url).ok_or(CredentialError::NeedsServer)?;
        self.change(|data| {
            let field = ApiKeyKind::LocalLlm.field().to_owned();
            data.api_keys.insert(field, key.to_owned());
            data.local_llm_key_origin = Some(origin);
            true
        })
    }

    /// The masked form of every saved key.
    pub fn masked_keys(&self) -> Result<BTreeMap<ApiKeyKind, String>, CredentialError> {
        let data = self.read()?;
        Ok(ApiKeyKind::ALL
            .into_iter()
            .filter_map(|kind| {
                let key = data
                    .api_keys
                    .get(kind.field())
                    .filter(|key| !key.is_empty())?;
                Some((kind, mask_secret(key)))
            })
            .collect())
    }

    /// Saves a key the user typed (surrounding spaces removed). The local
    /// server's key is saved with [`Self::set_local_llm_key`] instead.
    pub fn set_api_key(&self, kind: ApiKeyKind, key: &str) -> Result<(), CredentialError> {
        if kind == ApiKeyKind::LocalLlm {
            return Err(CredentialError::NeedsServer);
        }
        let key = checked_key(kind, key)?;
        self.change(|data| {
            data.api_keys
                .insert(kind.field().to_owned(), key.to_owned());
            true
        })
    }

    /// [`Self::set_local_llm_key`] unless a key is already there (for an
    /// import); true when it was saved.
    pub(crate) fn add_missing_local_llm_key(
        &self,
        base_url: &str,
        key: &str,
    ) -> Result<bool, CredentialError> {
        let origin = server_origin(base_url).ok_or(CredentialError::NeedsServer)?;
        let mut added = false;
        self.change(|data| {
            let field = ApiKeyKind::LocalLlm.field();
            if !data.api_keys.contains_key(field) {
                data.api_keys.insert(field.to_owned(), key.to_owned());
                data.local_llm_key_origin = Some(origin);
                added = true;
            }
            added
        })?;
        Ok(added)
    }

    /// Saves keys that are not there yet and returns which were saved (for an
    /// import, which must not overwrite what the user set here). Not for the
    /// local server's key.
    pub(crate) fn add_missing_api_keys(
        &self,
        keys: &[(ApiKeyKind, String)],
    ) -> Result<Vec<ApiKeyKind>, CredentialError> {
        let mut added = Vec::new();
        self.change(|data| {
            for (kind, key) in keys {
                if !data.api_keys.contains_key(kind.field()) {
                    data.api_keys.insert(kind.field().to_owned(), key.clone());
                    added.push(*kind);
                }
            }
            !added.is_empty()
        })?;
        Ok(added)
    }

    pub fn remove_api_key(&self, kind: ApiKeyKind) -> Result<(), CredentialError> {
        self.change(|data| {
            let forgot_server =
                kind == ApiKeyKind::LocalLlm && data.local_llm_key_origin.take().is_some();
            data.api_keys.remove(kind.field()).is_some() || forgot_server
        })
    }

    pub fn chatgpt(&self) -> Result<Option<ChatGptCredential>, CredentialError> {
        Ok(self.read()?.chatgpt)
    }

    pub fn chatgpt_account(&self) -> Result<ChatGptAccount, CredentialError> {
        let credential = self.chatgpt()?;
        let credential = credential.as_ref();
        Ok(ChatGptAccount {
            signed_in: credential.is_some_and(|c| {
                c.access_token.as_deref().is_some_and(|t| !t.is_empty()) && !c.subject.is_empty()
            }),
            email: credential.and_then(|c| c.email.clone()),
            plan: None,
            official: true,
            plan_enabled: credential.is_some_and(ChatGptCredential::plan_enabled),
            expires_at: credential.and_then(ChatGptCredential::expires_at_ms),
            needs_official_login: false,
        })
    }

    /// An [`ApiKeySource`] that reads the saved key before every request.
    pub fn api_key_source(self: &Arc<Self>, kind: ApiKeyKind) -> Arc<StoredApiKey> {
        Arc::new(StoredApiKey {
            file: self.clone(),
            kind,
        })
    }

    /// Moves a damaged file out of the way, on the user's request, so that keys
    /// can be set again. `None` when there is no damaged file.
    pub fn set_aside_corrupt(&self) -> Result<Option<PathBuf>, CredentialError> {
        let _writers = self
            .writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _process_lock = self.lock_file(WRITE_LOCK).map_err(|e| self.io(e))?;
        match self.read() {
            Err(CredentialError::Corrupt { .. }) => fsio::set_aside(&self.path)
                .map(Some)
                .map_err(|e| self.io(e)),
            Err(error) => Err(error),
            Ok(_) => Ok(None),
        }
    }
}

#[async_trait]
impl CredentialStore for CredentialFile {
    async fn load(&self) -> anyhow::Result<Option<ChatGptCredential>> {
        Ok(self.chatgpt()?)
    }

    async fn save(&self, credential: &ChatGptCredential) -> anyhow::Result<()> {
        self.change(|data| {
            data.chatgpt = Some(credential.clone());
            true
        })?;
        Ok(())
    }

    async fn load_registration(&self) -> anyhow::Result<ClientRegistration> {
        Ok(self.read()?.chatgpt_registration.unwrap_or_default())
    }

    async fn save_registration(&self, registration: &ClientRegistration) -> anyhow::Result<()> {
        self.change(|data| {
            data.chatgpt_registration = Some(registration.clone());
            true
        })?;
        Ok(())
    }

    /// The issuer rotates the refresh token, so two processes using this folder
    /// must not refresh at once. Waiting happens off the async threads.
    async fn lock(&self) -> anyhow::Result<StoreLock> {
        let folder = self.folder.clone();
        let file = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&folder)?;
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(folder.join(SESSION_LOCK))?;
            file.lock()?;
            Ok::<_, io::Error>(file)
        })
        .await
        .context("the sign-in lock task failed")?
        .context("cannot lock the ChatGPT sign-in")?;
        Ok(Box::new(file))
    }
}

/// A key read from the credential file for each request.
pub struct StoredApiKey {
    file: Arc<CredentialFile>,
    kind: ApiKeyKind,
}

#[async_trait]
impl ApiKeySource for StoredApiKey {
    async fn api_key(&self) -> anyhow::Result<Option<String>> {
        Ok(self.file.api_key(self.kind)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_credential_file_is_private() {
        let folder = tempfile::tempdir().unwrap();
        let file = CredentialFile::new(folder.path());
        file.set_api_key(ApiKeyKind::DeepSeek, "test-key-0000000000")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(file.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            use crate::fsio::windows_acl::{current_user_sid, dacl_sddl};
            // A rewrite through a new temporary file keeps the list.
            file.set_api_key(ApiKeyKind::OpenAi, "test-key-1111111111")
                .unwrap();
            let sddl = dacl_sddl(file.path()).unwrap();
            let entries: Vec<&str> = sddl
                .split('(')
                .skip(1)
                .map(|e| e.trim_end_matches(')'))
                .collect();
            assert!(sddl.starts_with("D:P"), "inheritance must be off: {sddl}");
            assert_eq!(entries.len(), 2, "{sddl}");
            assert!(entries.iter().all(|e| e.starts_with("A;;FA;;;")), "{sddl}");
            let users: Vec<&str> = entries.iter().map(|e| &e["A;;FA;;;".len()..]).collect();
            assert!(users.contains(&"SY"), "{sddl}");
            let sid = current_user_sid().unwrap();
            // SDDL may name well-known accounts by two letters (e.g. LA).
            assert!(
                users.iter().any(|u| *u == sid
                    || (*u != "SY" && u.len() == 2 && !["WD", "AU", "BU", "IU"].contains(u))),
                "{sddl} {sid}"
            );
        }
    }

    #[test]
    fn masking_shows_only_the_ends_of_long_keys() {
        assert_eq!(mask_secret("short"), "••••");
        assert_eq!(mask_secret("sk-ant-api03-abcdefgh"), "sk-ant-…efgh");
    }
}
