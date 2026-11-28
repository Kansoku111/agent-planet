//! Small providers in front of the provider crates, for what depends on the
//! credential file, the catalog or the app's own provider ids.

use std::sync::{Arc, Mutex, PoisonError};

use ad_core::{
    AssistantMessage, CancellationToken, Context, Message, ModelRef, Provider, StreamEvent,
    StreamOptions,
};
use ad_provider_anthropic::{AnthropicConfig, AnthropicProvider};
use ad_provider_openai::CodexProvider;
use anyhow::bail;
use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::credentials::{ApiKeyKind, CredentialFile};

type EventStream = BoxStream<'static, StreamEvent>;

/// `options` with `extra[key]` set to `value`, unless the caller already set it.
fn with_extra(options: &StreamOptions, key: &str, value: Value) -> StreamOptions {
    let mut options = options.clone();
    if options.extra.is_null() {
        options.extra = json!({});
    }
    if let Some(extra) = options.extra.as_object_mut() {
        extra.entry(key).or_insert(value);
    }
    options
}

/// The ChatGPT subscription. It tells the provider which reasoning levels the
/// model has, so that a level it lacks becomes the nearest lighter one.
pub(super) struct ChatGptRoute {
    codex: CodexProvider,
    catalog: Arc<Catalog>,
}

impl ChatGptRoute {
    pub fn new(codex: CodexProvider, catalog: Arc<Catalog>) -> Self {
        ChatGptRoute { codex, catalog }
    }
}

#[async_trait]
impl Provider for ChatGptRoute {
    fn id(&self) -> &str {
        self.codex.id()
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let options = match self.catalog.chatgpt_efforts(&model.id) {
            Some(efforts) => with_extra(options, "reasoning_efforts", json!(efforts)),
            None => options.clone(),
        };
        self.codex.stream(model, context, &options, cancel).await
    }
}

/// The provider of the last request, with the key and session it was made for.
struct Built {
    key: String,
    session: Option<String>,
    provider: Arc<AnthropicProvider>,
}

/// A Messages API route. The key is read for every request, so a changed key
/// applies at once; the HTTP client is reused while nothing changes.
pub(super) struct AnthropicRoute {
    config: AnthropicConfig,
    credentials: Arc<CredentialFile>,
    key: ApiKeyKind,
    /// Sent with the session id.
    pub session_header: Option<&'static str>,
    pub adaptive_thinking: bool,
    last: Mutex<Option<Built>>,
}

impl AnthropicRoute {
    pub fn new(config: AnthropicConfig, credentials: Arc<CredentialFile>, key: ApiKeyKind) -> Self {
        AnthropicRoute {
            config,
            credentials,
            key,
            session_header: None,
            adaptive_thinking: false,
            last: Mutex::new(None),
        }
    }

    fn provider(
        &self,
        key: String,
        session: Option<String>,
    ) -> anyhow::Result<Arc<AnthropicProvider>> {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(built) = last.as_ref()
            && built.key == key
            && built.session == session
        {
            return Ok(built.provider.clone());
        }
        let mut config = self.config.clone();
        config.api_key = key.clone();
        if let (Some(header), Some(session)) = (self.session_header, &session) {
            config.headers.push((header.into(), session.clone()));
        }
        let provider = Arc::new(AnthropicProvider::new(config)?);
        *last = Some(Built {
            key,
            session,
            provider: provider.clone(),
        });
        Ok(provider)
    }
}

#[async_trait]
impl Provider for AnthropicRoute {
    fn id(&self) -> &str {
        &self.config.provider_id
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        let Some(key) = self.credentials.api_key(self.key)? else {
            bail!(
                "{} の API キーが設定されていません（設定 → アカウント）",
                self.key.label()
            );
        };
        let session = self
            .session_header
            .and_then(|_| options.session_id.clone())
            .filter(|s| !s.is_empty());
        let provider = self.provider(key, session)?;
        let options = if self.adaptive_thinking && model.reasoning.is_some() {
            with_extra(options, "thinking_style", json!("adaptive"))
        } else {
            options.clone()
        };
        provider.stream(model, context, &options, cancel).await
    }
}

/// A provider that knows itself by another id (`inner`) than the app does
/// (`outer`). Earlier replies of `outer` are handed over as `inner`'s, so their
/// reasoning is sent back as the provider expects.
pub(super) struct Relabeled {
    provider: Arc<dyn Provider>,
    outer: &'static str,
    inner: &'static str,
    /// Whether replies are labeled `outer` again.
    restore: bool,
}

impl Relabeled {
    pub fn new(provider: Arc<dyn Provider>, outer: &'static str, inner: &'static str) -> Self {
        Relabeled {
            provider,
            outer,
            inner,
            restore: true,
        }
    }

    /// For a renamed provider: old input is accepted, replies carry the new id.
    pub fn input_only(
        provider: Arc<dyn Provider>,
        outer: &'static str,
        inner: &'static str,
    ) -> Self {
        Relabeled {
            restore: false,
            ..Relabeled::new(provider, outer, inner)
        }
    }
}

fn relabel(message: &mut AssistantMessage, from: &str, to: &str) {
    if message.provider == from {
        message.provider = to.to_owned();
    }
}

#[async_trait]
impl Provider for Relabeled {
    fn id(&self) -> &str {
        self.outer
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<EventStream> {
        if model.provider != self.outer {
            bail!(
                "model {} belongs to provider {}, not {}",
                model.id,
                model.provider,
                self.outer
            );
        }
        let mut model = model.clone();
        model.provider = self.inner.to_owned();
        let mut context = context.clone();
        for message in &mut context.messages {
            if let Message::Assistant(message) = message {
                relabel(message, self.outer, self.inner);
            }
        }
        let events = self
            .provider
            .stream(&model, &context, options, cancel)
            .await?;
        if !self.restore {
            return Ok(events);
        }
        let (outer, inner) = (self.outer, self.inner);
        Ok(events
            .map(move |mut event| {
                if let StreamEvent::Done { message } | StreamEvent::Error { message } = &mut event {
                    relabel(message, inner, outer);
                }
                event
            })
            .boxed())
    }
}
