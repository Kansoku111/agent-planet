//! OpenAI Responses API providers for `ad-core`.
//!
//! - [`OpenAiProvider`] (`openai`): an API key at api.openai.com, over SSE.
//! - [`CodexProvider`] (`openai-codex`): the ChatGPT subscription through the
//!   official Sign in with ChatGPT route ([`auth::ChatGptAuth`]), over a kept
//!   WebSocket per session with HTTP as the fallback.
//!
//! Credentials are stored by the caller ([`auth::CredentialStore`],
//! [`auth::ApiKeySource`]). See the crate's README for what the caller has to
//! know about retries, errors and replay.

pub mod auth;
pub mod error;
mod events;
mod models;
mod provider;
mod request;
mod state;
mod transport;
mod url_policy;
mod web_search;

pub use error::{ErrorInfo, ErrorKind, ProviderError, classify_text, error_info};
pub use models::CodexModel;
pub use provider::{
    API_KEY_PROVIDER_ID, CHATGPT_PROVIDER_ID, CodexProvider, OpenAiProvider, RetryPolicy,
    TRANSPORT_ENV, Transport,
};
pub use request::{PERSISTENT, PERSISTENT_MODEL, TOOL_NAMESPACE};
pub use transport::{IDLE_TIMEOUT, SocketTimings};
pub use url_policy::OFFICIAL_RESOURCE;
pub use web_search::{
    SEARCH_MODEL, WebSearchResult, WebSource, clean_url, search_from_items, search_model,
    search_request,
};
