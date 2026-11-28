use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// The version the old app's SDK sent, and the one Anthropic-compatible
/// gateways accept. `2026-10-21` rejects sampling parameters on every model, so
/// moving to it is a separate, deliberate change.
pub const DEFAULT_API_VERSION: &str = "2023-06-01";

/// Silence on the wire (no bytes at all, `ping` events included) that ends a
/// request. Same value as the old app's Claude API route.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Connection settings for one Anthropic Messages API route.
///
/// Only API key authentication is supported: Claude subscription (OAuth) tokens
/// belong to Claude Code and must not be reused here.
#[derive(Clone)]
pub struct AnthropicConfig {
    /// Value of [`ad_core::Provider::id`]. Requests whose `ModelRef.provider`
    /// differs are refused, so a model is never billed to the wrong key.
    pub provider_id: String,
    pub api_key: String,
    /// With or without a trailing `/v1`.
    pub base_url: String,
    pub api_version: String,
    /// Sent as `anthropic-workspace-id`; needed by keys that are not scoped to
    /// one workspace.
    pub workspace_id: Option<String>,
    /// Extra request headers. `anthropic-beta` values given here are appended
    /// to the ones the request needs.
    pub headers: Vec<(String, String)>,
    /// Whether the endpoint accepts fields only Anthropic's own API is known to
    /// take (eager tool input streaming, per-message effort, thinking block
    /// binding). `None` means "yes only for api.anthropic.com".
    pub first_party: Option<bool>,
    /// Replay thinking blocks with an empty signature as thinking blocks
    /// instead of plain text, for compatible endpoints that issue them.
    pub allow_empty_signature: bool,
    pub cache_retention: CacheRetention,
    pub retry: RetryPolicy,
    pub idle_timeout: Duration,
}

impl AnthropicConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        AnthropicConfig {
            provider_id: "anthropic".into(),
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.into(),
            api_version: DEFAULT_API_VERSION.into(),
            workspace_id: None,
            headers: Vec::new(),
            first_party: None,
            allow_empty_signature: false,
            cache_retention: CacheRetention::default(),
            retry: RetryPolicy::default(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }

    pub(crate) fn is_first_party(&self) -> bool {
        self.first_party.unwrap_or_else(|| {
            reqwest::Url::parse(&self.base_url)
                .ok()
                .is_some_and(|url| url.host_str() == Some("api.anthropic.com"))
        })
    }

    pub(crate) fn messages_url(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }
}

// Written by hand so that neither the key nor header values can reach a log.
impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("AnthropicConfig")
            .field("provider_id", &self.provider_id)
            .field("api_key", &"[redacted]")
            .field("base_url", &self.base_url)
            .field("api_version", &self.api_version)
            .field("header_names", &header_names)
            .field("first_party", &self.first_party)
            .field("cache_retention", &self.cache_retention)
            .field("retry", &self.retry)
            .field("idle_timeout", &self.idle_timeout)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetention {
    /// No `cache_control` markers.
    None,
    /// The 5 minute cache.
    #[default]
    Short,
    /// The 1 hour cache (writes cost more).
    Long,
}

/// Retries of one request. They happen only while nothing of the reply has been
/// handed to the caller; a later failure ends the stream with an error and the
/// caller decides whether to run the turn again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_delay: Duration,
    /// Cap of the exponential backoff.
    pub max_delay: Duration,
    /// A `retry-after` longer than this fails at once instead of leaving the
    /// turn silently waiting.
    pub max_server_delay: Duration,
    /// Retry only a failure that says how long to wait (`retry-after` or
    /// `retry-after-ms`); every other one is the caller's. For a caller with its
    /// own retry loop, so that the two counts do not multiply. The one resend
    /// without rejected thinking blocks is not affected: it changes the request.
    pub require_retry_after: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 5,
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(10),
            max_server_delay: Duration::from_secs(60),
            require_retry_after: false,
        }
    }
}
