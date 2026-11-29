//! Light API-key checks (the old server/key-check.js), so that the settings screen can tell a
//! typo from a working key before the first turn fails. A check lists models with the key; the
//! key goes only to its own service and into no message or log.

use std::time::Duration;

use anyhow::Context as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use serde::Serialize;
use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(8);
const MESSAGE_MAX: usize = 500;

/// Where keys are checked. Only the official addresses, or a fake server on this machine for
/// tests: a key goes nowhere else.
#[derive(Clone, Debug)]
pub struct KeyEndpoints {
    /// The Claude API's origin.
    anthropic: String,
    openai_models: String,
    deepseek_models: String,
    opencode_go_models: String,
}

impl Default for KeyEndpoints {
    fn default() -> Self {
        KeyEndpoints {
            anthropic: "https://api.anthropic.com".into(),
            openai_models: "https://api.openai.com/v1/models".into(),
            deepseek_models: "https://api.deepseek.com/models".into(),
            opencode_go_models: "https://opencode.ai/inference/go/v1/models".into(),
        }
    }
}

impl KeyEndpoints {
    /// `http://127.0.0.1:<port>` serving `/anthropic/v1/...`, `/openai/models`,
    /// `/deepseek/models` and `/opencode-go/models`.
    pub fn loopback(base: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            base.starts_with("http://127.0.0.1:"),
            "only a server on this machine"
        );
        let base = base.trim_end_matches('/');
        Ok(KeyEndpoints {
            anthropic: format!("{base}/anthropic"),
            openai_models: format!("{base}/openai/models"),
            deepseek_models: format!("{base}/deepseek/models"),
            opencode_go_models: format!("{base}/opencode-go/models"),
        })
    }
}

/// What a check found (`KeyCheck` in web/src/components/settings/AccountsSettings.tsx).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Valid,
    Invalid,
    /// An answer that says neither.
    Unknown,
    Unreachable,
    /// A Claude key not scoped to one workspace: the user chooses one.
    NeedsWorkspace,
    WorkspaceInvalid,
    /// This service has no request that tells.
    Unverified,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// With `needs-workspace`; null when the key may not list them, so the user types one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<Option<Vec<Workspace>>>,
}

impl Check {
    pub fn new(status: Status) -> Self {
        Check {
            status,
            http_status: None,
            message: None,
            workspaces: None,
        }
    }
}

/// Why a string is clearly not a Claude API key, before any request. The Console lists each key
/// by an `apikey_…` id; only the `sk-ant-api…` secret shown once at creation authenticates.
pub fn anthropic_key_problem(key: &str) -> Option<&'static str> {
    let starts = |prefix: &str| {
        key.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    if starts("apikey_") {
        Some(
            "これは API キーの ID（apikey_…）で、キー本体ではありません。Claude Console でキーを作成したときに一度だけ表示される「sk-ant-api…」で始まる文字列を貼り付けてください。表示を閉じてしまった場合は、新しいキーを作成してください。",
        )
    } else if starts("wrkspc_") {
        Some("これはワークスペース ID です。API キー（sk-ant-api…）を貼り付けてください。")
    } else if starts("sk-ant-oat") {
        Some(
            "これは Claude のサブスクリプション用の OAuth トークンです。Claude Console で発行した API キー（sk-ant-api…）を使ってください。",
        )
    } else if starts("sk-ant-admin") {
        Some(
            "これは Admin API キーで、モデルの呼び出しには使えません。通常の API キー（sk-ant-api…）を使ってください。",
        )
    } else if key.contains(char::is_whitespace) {
        Some("キーに空白や改行が含まれています。キーだけを貼り付けてください。")
    } else {
        None
    }
}

pub struct KeyChecker {
    client: reqwest::Client,
    endpoints: KeyEndpoints,
}

/// A key's header, which no debug output shows.
fn secret(value: &str) -> Option<HeaderValue> {
    let mut value = HeaderValue::from_str(value).ok()?;
    value.set_sensitive(true);
    Some(value)
}

impl KeyChecker {
    pub fn new(endpoints: KeyEndpoints) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            // A redirect could take the key elsewhere.
            .redirect(Policy::none())
            .timeout(TIMEOUT)
            .build()
            .context("cannot set up the key checks")?;
        Ok(KeyChecker { client, endpoints })
    }

    /// One request: the check, and the answer's body when the key was accepted.
    async fn probe(&self, url: &str, headers: Option<HeaderMap>, key: &str) -> (Check, Value) {
        // A key with characters no header can carry would be refused by any service.
        let Some(headers) = headers else {
            return (Check::new(Status::Invalid), Value::Null);
        };
        let response = match self.client.get(url).headers(headers).send().await {
            Ok(response) if !response.status().is_redirection() => response,
            outcome => {
                let message = match outcome {
                    Ok(_) => "別の場所への転送が返されました".to_string(),
                    Err(error) => error.without_url().to_string(),
                };
                let check = Check {
                    message: Some(message),
                    ..Check::new(Status::Unreachable)
                };
                return (check, Value::Null);
            }
        };
        let status = response.status();
        let body = response.bytes().await.unwrap_or_default();
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if status.is_success() {
            return (Check::new(Status::Valid), body);
        }
        // A service's message might quote the key.
        let message = body["error"]["message"].as_str().unwrap_or("");
        let message = message
            .replace(key, "…")
            .chars()
            .take(MESSAGE_MAX)
            .collect();
        let check = Check {
            http_status: Some(status.as_u16()),
            message: Some(message),
            ..Check::new(match status.as_u16() {
                401 | 403 => Status::Invalid,
                _ => Status::Unknown,
            })
        };
        (check, Value::Null)
    }

    async fn probe_bearer(&self, url: &str, key: &str) -> Check {
        let headers = secret(&format!("Bearer {key}"))
            .map(|value| HeaderMap::from_iter([(reqwest::header::AUTHORIZATION, value)]));
        self.probe(url, headers, key).await.0
    }

    fn anthropic_headers(key: &str, workspace: Option<&str>) -> Option<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(HeaderName::from_static("x-api-key"), secret(key)?);
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static("2023-06-01"),
        );
        if let Some(workspace) = workspace {
            headers.insert(
                HeaderName::from_static("anthropic-workspace-id"),
                HeaderValue::from_str(workspace).ok()?,
            );
        }
        Some(headers)
    }

    /// Identity-linked keys (personal and service account keys) not scoped to one workspace
    /// need `anthropic-workspace-id` on every request: that is `needs-workspace`.
    pub async fn anthropic(&self, key: &str, workspace: Option<&str>) -> Check {
        let url = format!("{}/v1/models?limit=1", self.endpoints.anthropic);
        let headers = Self::anthropic_headers(key, workspace);
        let (mut check, _) = self.probe(&url, headers, key).await;
        if check.status != Status::Unknown {
            return check;
        }
        let message = check.message.as_deref().unwrap_or("").to_ascii_lowercase();
        if message.contains("anthropic-workspace-id") || message.contains("scoped to a workspace") {
            if workspace.is_some() {
                check.status = Status::WorkspaceInvalid;
            } else {
                check.status = Status::NeedsWorkspace;
                check.workspaces = Some(self.anthropic_workspaces(key).await);
            }
        } else if check.http_status == Some(404)
            && workspace.is_some()
            && message.contains("workspace")
        {
            check.status = Status::WorkspaceInvalid;
        }
        check
    }

    /// The workspaces an unscoped key can see, for the picker; None when its role may not.
    async fn anthropic_workspaces(&self, key: &str) -> Option<Vec<Workspace>> {
        let url = format!(
            "{}/v1/organizations/workspaces?include_default=true&limit=100",
            self.endpoints.anthropic
        );
        let headers = Self::anthropic_headers(key, None);
        let (check, body) = self.probe(&url, headers, key).await;
        if check.status != Status::Valid {
            return None;
        }
        let entries = match &body["data"] {
            Value::Array(entries) => entries.as_slice(),
            Value::Null => &[],
            _ => return None,
        };
        let workspaces = entries
            .iter()
            .filter(|entry| entry["archived_at"].is_null())
            .filter_map(|entry| {
                let id = entry["id"].as_str()?.to_string();
                let name = entry["name"].as_str().unwrap_or(&id).to_string();
                Some(Workspace { id, name })
            })
            .collect();
        Some(workspaces)
    }

    /// New in this app: a restricted key may be refused the model list (403) and still work.
    pub async fn openai(&self, key: &str) -> Check {
        let mut check = self.probe_bearer(&self.endpoints.openai_models, key).await;
        if check.http_status == Some(403) {
            check.status = Status::Unknown;
        }
        check
    }

    pub async fn deepseek(&self, key: &str) -> Check {
        self.probe_bearer(&self.endpoints.deepseek_models, key)
            .await
    }

    pub async fn opencode_go(&self, key: &str) -> Check {
        self.probe_bearer(&self.endpoints.opencode_go_models, key)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_credentials_are_named_before_any_request() {
        for (key, said) in [
            ("apikey_01ABC", "API キーの ID"),
            ("WRKSPC_1", "ワークスペース ID"),
            ("sk-ant-oat01-x", "OAuth トークン"),
            ("sk-ant-admin01-x", "Admin API キー"),
            ("sk-ant-api03-a b", "空白や改行"),
        ] {
            assert!(anthropic_key_problem(key).unwrap().contains(said), "{key}");
        }
        assert_eq!(anthropic_key_problem("sk-ant-api03-abc"), None);
    }

    #[test]
    fn only_a_server_on_this_machine_replaces_a_service() {
        assert!(KeyEndpoints::loopback("http://127.0.0.1:1234").is_ok());
        for base in [
            "https://example.com",
            "http://localhost:1",
            "http://127.0.0.2:1",
        ] {
            assert!(KeyEndpoints::loopback(base).is_err(), "{base}");
        }
    }
}
