//! [`ad_core::Provider`] for OpenAI-compatible Chat Completions endpoints:
//! DeepSeek, a local or self-hosted server, OpenCode Go, Command Code and
//! others. One [`ChatProvider`] serves one endpoint; see [`ChatConfig`] for
//! what can differ and `README.md` for the behaviour callers rely on.

mod accumulate;
mod config;
mod error;
mod failure;
pub mod local;
pub mod presets;
mod raw_calls;
mod request;
mod sse;
mod transport;

pub use config::{
    ApiKey, ChatConfig, Compat, CompatOverride, MaxTokensField, ReasoningReplay, RetryPolicy, ThinkingParam, Timeouts,
};
pub use error::{CONTEXT_OVERFLOW_MARKER, ErrorKind, classify_error, is_context_overflow, is_retryable, kind_of};
pub use transport::ChatProvider;
