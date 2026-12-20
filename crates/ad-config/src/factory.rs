//! Building the provider for a model from the settings and credentials.
//!
//! A model only ever goes to the route its provider id names, with that
//! route's own key: a missing key or an unknown model is an error, never a
//! switch to another model, account or billing route.
//!
//! The agent loop retries failed turns itself. A provider sends a request again
//! only when it was refused before any reply began and the service said how long
//! to wait (`retry-after`), at most [`PROVIDER_RETRIES`] times, so that the two
//! counts multiply only then.

mod routes;

use std::sync::{Arc, Mutex, PoisonError};

use ad_core::{ModelRef, Provider};
use ad_provider_anthropic::AnthropicConfig;
use ad_provider_chat::local::is_model_id;
use ad_provider_chat::{ApiKey, ChatConfig, ChatProvider, CompatOverride, ThinkingParam, presets};
use ad_provider_openai::auth::{AuthEndpoints, ChatGptAuth, CredentialStore};
use ad_provider_openai::{CodexProvider, OpenAiProvider, Transport};

use crate::catalog::{Api, Catalog, EFFORT_ORDER};
use crate::credentials::{ApiKeyKind, CredentialError, CredentialFile};
use crate::model_value::{LEGACY_DEEPSEEK, current_provider_id};
use crate::settings::{LocalLlmThinking, Settings};

use routes::{AnthropicRoute, ChatGptRoute, Relabeled};

/// Retries inside a provider (`retry-after` is honored; longer than a minute
/// fails at once).
pub const PROVIDER_RETRIES: u32 = 2;

const OPENCODE_ANTHROPIC_URL: &str = "https://opencode.ai/inference/go/anthropic";
const COMMAND_CODE_CHAT_URL: &str = "https://api.commandcode.ai/provider/v1";
const COMMAND_CODE_MESSAGES_URL: &str = "https://api.commandcode.ai/provider";

/// Where the providers connect: the official addresses, or a fake server on
/// this machine for tests (keys and tokens go nowhere else).
#[derive(Clone, Debug)]
pub struct ProviderEndpoints {
    /// `None`: the crate's official address.
    openai: Option<String>,
    anthropic: Option<String>,
    deepseek: String,
    /// `None`: the preset's official address (Chat and Responses models).
    opencode_openai: Option<String>,
    opencode_anthropic: String,
    command_code_chat: String,
    command_code_messages: String,
    /// The ChatGPT Responses endpoint and sign-in issuer.
    chatgpt: Option<(String, String)>,
}

impl Default for ProviderEndpoints {
    fn default() -> Self {
        ProviderEndpoints {
            openai: None,
            anthropic: None,
            deepseek: presets::DEEPSEEK_BASE_URL.into(),
            opencode_openai: None,
            opencode_anthropic: OPENCODE_ANTHROPIC_URL.into(),
            command_code_chat: COMMAND_CODE_CHAT_URL.into(),
            command_code_messages: COMMAND_CODE_MESSAGES_URL.into(),
            chatgpt: None,
        }
    }
}

impl ProviderEndpoints {
    /// Every route under `http://127.0.0.1:<port>`, each under its own prefix:
    /// `/openai/v1`, `/anthropic`, `/deepseek`, `/opencode/openai/v1`,
    /// `/opencode/anthropic`, `/command-code/provider/v1`,
    /// `/command-code/provider`, `/chatgpt` (and the sign-in issuer `/issuer`).
    pub fn loopback(base: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            base.starts_with("http://127.0.0.1:"),
            "only a server on this machine"
        );
        let base = base.trim_end_matches('/');
        let at = |path: &str| format!("{base}{path}");
        Ok(ProviderEndpoints {
            openai: Some(at("/openai/v1")),
            anthropic: Some(at("/anthropic")),
            deepseek: at("/deepseek"),
            opencode_openai: Some(at("/opencode/openai/v1")),
            opencode_anthropic: at("/opencode/anthropic"),
            command_code_chat: at("/command-code/provider/v1"),
            command_code_messages: at("/command-code/provider"),
            chatgpt: Some((at("/chatgpt"), at("/issuer"))),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("このアプリのエージェントでは使えないプロバイダーです: {0}")]
    UnknownProvider(String),
    #[error("{} の API キーが設定されていません（設定 → アカウント）", .0.label())]
    MissingKey(ApiKeyKind),
    #[error("モデル {id} は {provider} のモデル一覧にありません。モデルを選び直してください")]
    UnknownModel { provider: String, id: String },
    #[error("ローカル LLM の接続先が設定されていません（設定 → ローカル LLM）")]
    NoLocalServer,
    #[error(transparent)]
    Credentials(#[from] CredentialError),
    #[error("プロバイダーを準備できませんでした: {0}")]
    Setup(#[from] anyhow::Error),
}

/// Makes providers. Keep one per data folder: it owns the ChatGPT sign-in and
/// the ChatGPT connections that hold each session's prompt cache.
pub struct ProviderFactory {
    credentials: Arc<CredentialFile>,
    catalog: Arc<Catalog>,
    endpoints: ProviderEndpoints,
    chatgpt_auth: ChatGptAuth,
    codex: Mutex<Option<CodexProvider>>,
}

impl ProviderFactory {
    pub fn new(
        credentials: Arc<CredentialFile>,
        catalog: Arc<Catalog>,
    ) -> Result<Self, BuildError> {
        Self::with_endpoints(credentials, catalog, ProviderEndpoints::default())
    }

    pub fn with_endpoints(
        credentials: Arc<CredentialFile>,
        catalog: Arc<Catalog>,
        endpoints: ProviderEndpoints,
    ) -> Result<Self, BuildError> {
        let store: Arc<dyn CredentialStore> = credentials.clone();
        let chatgpt_auth = match &endpoints.chatgpt {
            Some((_, issuer)) => {
                ChatGptAuth::with_endpoints(store, AuthEndpoints::loopback(issuer.clone())?)?
            }
            None => ChatGptAuth::new(store)?,
        };
        Ok(ProviderFactory {
            credentials,
            catalog,
            endpoints,
            chatgpt_auth,
            codex: Mutex::new(None),
        })
    }

    /// The one ChatGPT sign-in of this data folder (sign in and out with it).
    pub fn chatgpt_auth(&self) -> &ChatGptAuth {
        &self.chatgpt_auth
    }

    /// The shared ChatGPT provider (also used to read the account's models).
    pub fn chatgpt_provider(&self) -> Result<CodexProvider, BuildError> {
        let mut codex = self.codex.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(provider) = codex.as_ref() {
            return Ok(provider.clone());
        }
        let mut provider =
            CodexProvider::new(self.chatgpt_auth.clone())?.with_retry(openai_retry());
        if let Some((base, _)) = &self.endpoints.chatgpt {
            // The WebSocket is only for the official endpoint.
            provider = provider
                .with_loopback_base_url(base)?
                .with_transport(Transport::Http);
        }
        *codex = Some(provider.clone());
        Ok(provider)
    }

    /// Closes what is kept for a session that is over.
    pub fn close_session(&self, session_id: &str) {
        if let Some(codex) = self
            .codex
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            codex.close_session(session_id);
        }
    }

    /// Closes every kept connection (sign-out, shutdown).
    pub fn close_connections(&self) {
        if let Some(codex) = self
            .codex
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            codex.close_connections();
        }
    }

    fn require_key(&self, kind: ApiKeyKind) -> Result<(), BuildError> {
        match self.credentials.api_key(kind)? {
            Some(_) => Ok(()),
            None => Err(BuildError::MissingKey(kind)),
        }
    }

    /// A key read from the credential file for each request.
    fn chat_key(&self, kind: ApiKeyKind) -> ApiKey {
        let credentials = self.credentials.clone();
        ApiKey::resolver(move || match credentials.api_key(kind) {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!("{error}");
                None
            }
        })
    }

    /// The local server's key, if it was saved for the server at `base_url`.
    fn local_key(&self, profile: String, base_url: String) -> ApiKey {
        let credentials = self.credentials.clone();
        ApiKey::resolver(
            move || match credentials.connection_key(&profile, &base_url) {
                Ok(key) => key,
                Err(error) => {
                    tracing::warn!("{error}");
                    None
                }
            },
        )
    }

    /// The provider for `model`. Pass the same `ModelRef` (or one from the same
    /// provider and model) to [`Provider::stream`].
    ///
    /// The old `deepseek-official` id means `deepseek`; replies carry the new id.
    pub fn build(
        &self,
        model: &ModelRef,
        settings: &Settings,
    ) -> Result<Arc<dyn Provider>, BuildError> {
        let provider_id = current_provider_id(&model.provider);
        let provider = self.build_current(provider_id, &model.id, settings)?;
        Ok(if model.provider == LEGACY_DEEPSEEK {
            Arc::new(Relabeled::input_only(provider, LEGACY_DEEPSEEK, "deepseek"))
        } else {
            provider
        })
    }

    fn build_current(
        &self,
        provider_id: &str,
        model_id: &str,
        settings: &Settings,
    ) -> Result<Arc<dyn Provider>, BuildError> {
        let unknown = || BuildError::UnknownModel {
            provider: provider_id.to_owned(),
            id: model_id.to_owned(),
        };
        Ok(match provider_id {
            "openai-codex" => Arc::new(ChatGptRoute::new(
                self.chatgpt_provider()?,
                self.catalog.clone(),
            )),
            "openai" => {
                self.require_key(ApiKeyKind::OpenAi)?;
                Arc::new(self.openai_api(ApiKeyKind::OpenAi, self.endpoints.openai.as_deref())?)
            }
            "anthropic" => {
                self.require_key(ApiKeyKind::Anthropic)?;
                let mut config = AnthropicConfig::new("");
                if let Some(base) = &self.endpoints.anthropic {
                    config.base_url = base.clone();
                }
                config.workspace_id = settings.anthropic_workspace_id.clone();
                Arc::new(self.anthropic_route(config, ApiKeyKind::Anthropic))
            }
            "deepseek" => {
                self.require_key(ApiKeyKind::DeepSeek)?;
                let mut config = presets::deepseek();
                config.base_url = self.endpoints.deepseek.clone();
                self.chat(config, self.chat_key(ApiKeyKind::DeepSeek))?
            }
            "opencode-go" => {
                self.require_key(ApiKeyKind::OpencodeGo)?;
                let definition = self
                    .catalog
                    .opencode_definition(model_id)
                    .ok_or_else(unknown)?;
                match definition.api {
                    Api::Chat => {
                        let mut config = presets::opencode_go();
                        if let Some(base) = &self.endpoints.opencode_openai {
                            config.base_url = base.clone();
                        }
                        // Models newer than the preset get their levels from the catalog.
                        if let Some(map) = &definition.thinking_level_map {
                            config
                                .models
                                .entry(definition.id.clone())
                                .or_insert_with(|| CompatOverride {
                                    effort_map: Some(
                                        map.iter()
                                            .filter(|(level, _)| {
                                                EFFORT_ORDER.contains(&level.as_str())
                                            })
                                            .map(|(level, wire)| (level.clone(), wire.clone()))
                                            .collect(),
                                    ),
                                    ..CompatOverride::default()
                                });
                        }
                        self.chat(config, self.chat_key(ApiKeyKind::OpencodeGo))?
                    }
                    Api::Messages => {
                        let mut config = AnthropicConfig::new("");
                        config.provider_id = "opencode-go".into();
                        config.base_url = self.endpoints.opencode_anthropic.clone();
                        config.allow_empty_signature = definition.allow_empty_signature;
                        let mut route = self.anthropic_route(config, ApiKeyKind::OpencodeGo);
                        // OpenCode routes a conversation by this header.
                        route.session_header = Some("x-opencode-session");
                        Arc::new(route)
                    }
                    Api::Responses => {
                        // The OpenAI crate serves `openai`; the replies are relabeled.
                        let base = self.endpoints.opencode_openai.as_deref();
                        let inner = self
                            .openai_api(
                                ApiKeyKind::OpencodeGo,
                                Some(base.unwrap_or(presets::OPENCODE_GO_BASE_URL)),
                            )?
                            // As the old app: OpenCode routes a conversation by its
                            // own header, and gets no OpenAI `session_id`.
                            .with_session_headers(&["x-opencode-session", "x-client-request-id"])?;
                        Arc::new(Relabeled::new(Arc::new(inner), "opencode-go", "openai"))
                    }
                }
            }
            "command-code" | "command-code-claude" => {
                self.require_key(ApiKeyKind::CommandCode)?;
                let messages = provider_id == "command-code-claude";
                // The list says which models speak which protocol.
                if !self.catalog.command_code_serves(provider_id, model_id) {
                    return Err(unknown());
                }
                if messages {
                    let mut config = AnthropicConfig::new("");
                    config.provider_id = "command-code-claude".into();
                    config.base_url = self.endpoints.command_code_messages.clone();
                    if settings.command_code_zdr {
                        config.headers.push(("x-cmd-zdr".into(), "1".into()));
                    }
                    let mut route = self.anthropic_route(config, ApiKeyKind::CommandCode);
                    // Every Claude model there takes adaptive thinking.
                    route.adaptive_thinking = true;
                    Arc::new(route)
                } else {
                    let mut config = presets::command_code(settings.command_code_zdr);
                    config.base_url = self.endpoints.command_code_chat.clone();
                    self.chat(config, self.chat_key(ApiKeyKind::CommandCode))?
                }
            }
            "local-llm" => {
                let (profile, model_id) = ad_provider_chat::local::split_model(model_id);
                let local = settings.local_connection(profile).ok_or_else(unknown)?;
                let base_url = local.base_url.as_deref().ok_or(BuildError::NoLocalServer)?;
                if !is_model_id(model_id) || !local.models.iter().any(|m| m.id == model_id) {
                    return Err(unknown());
                }
                let mut config = presets::local_llm(base_url);
                config.compat.images = local.supports_images;
                config.compat.reasoning_replay_chars = local.thinking_replay_chars;
                match local.thinking {
                    LocalLlmThinking::None => {}
                    LocalLlmThinking::ReasoningEffort => {
                        config.compat.thinking = ThinkingParam::None;
                        config.compat.reasoning_effort = true;
                        config
                            .compat
                            .effort_map
                            .insert("off".into(), Some("none".into()));
                    }
                    LocalLlmThinking::Qwen => {
                        config.compat.thinking = ThinkingParam::Qwen;
                        config.compat.reasoning_effort = false;
                    }
                    LocalLlmThinking::QwenChatTemplate => {
                        config.compat.thinking = ThinkingParam::QwenChatTemplate;
                        config.compat.reasoning_effort = false;
                    }
                    LocalLlmThinking::Deepseek => {
                        config.compat.thinking = ThinkingParam::Deepseek;
                        config.compat.reasoning_effort = false;
                        config.compat.require_reasoning_content = true;
                    }
                }
                self.chat(
                    config,
                    self.local_key(profile.to_owned(), base_url.to_owned()),
                )?
            }
            other => return Err(BuildError::UnknownProvider(other.to_owned())),
        })
    }

    fn chat(&self, mut config: ChatConfig, key: ApiKey) -> Result<Arc<dyn Provider>, BuildError> {
        config.retry.max_retries = PROVIDER_RETRIES;
        config.retry.require_retry_after = true;
        Ok(Arc::new(ChatProvider::new(config, key)?))
    }

    fn openai_api(
        &self,
        kind: ApiKeyKind,
        base_url: Option<&str>,
    ) -> Result<OpenAiProvider, BuildError> {
        let mut provider =
            OpenAiProvider::new(self.credentials.api_key_source(kind))?.with_retry(openai_retry());
        if let Some(base) = base_url {
            provider = provider.with_base_url(base)?;
        }
        Ok(provider)
    }

    fn anthropic_route(&self, mut config: AnthropicConfig, kind: ApiKeyKind) -> AnthropicRoute {
        config.retry.max_retries = PROVIDER_RETRIES;
        config.retry.require_retry_after = true;
        AnthropicRoute::new(config, self.credentials.clone(), kind)
    }
}

// Set by field so that a new field of the provider's policy keeps its default.
#[allow(clippy::field_reassign_with_default)]
fn openai_retry() -> ad_provider_openai::RetryPolicy {
    let mut retry = ad_provider_openai::RetryPolicy::default();
    retry.max_retries = PROVIDER_RETRIES;
    retry
}
