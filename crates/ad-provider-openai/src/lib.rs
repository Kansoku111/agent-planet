//! OpenAI Responses API providers for `ad-core`.

pub mod auth;
pub mod error;
mod events;
pub mod guard;
mod request;
mod state;
mod url_policy;

pub use error::{ErrorInfo, ErrorKind, ProviderError, classify_text};
pub use request::TOOL_NAMESPACE;
pub use url_policy::OFFICIAL_RESOURCE;
