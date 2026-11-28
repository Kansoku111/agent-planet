//! The two ways a response arrives: server-sent events over HTTP, or JSON
//! frames over a kept WebSocket (ChatGPT only). Both end the request when
//! nothing arrives for the idle limit.

mod http;
mod socket;
mod sse;

use std::time::Duration;

use serde_json::Value;

pub(crate) use http::{HttpEvents, post};
pub use socket::SocketTimings;
pub(crate) use socket::{Opened, SocketEvents, SocketPool, SocketRequest};

use crate::error::{ErrorKind, ProviderError};

/// A response the service stops feeding stays open with no error and no close.
/// Silence this long, twice the longest gap seen in real GPT replies, ends the
/// request as a timeout, which is retried.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) fn idle_error(label: &str, idle: Duration) -> ProviderError {
    let seconds = (idle.as_millis() as u64).div_ceil(1000);
    ProviderError::new(
        ErrorKind::Timeout,
        format!("{label} stream timed out: no data for {seconds} s"),
    )
}

pub(crate) enum Events {
    Http(HttpEvents),
    Socket(SocketEvents),
}

impl Events {
    /// The next event, or `None` when the stream is over.
    pub async fn next(&mut self) -> Result<Option<Value>, ProviderError> {
        match self {
            Events::Http(events) => events.next().await,
            Events::Socket(events) => events.next().await,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Events::Http(_) => "http",
            Events::Socket(_) => "websocket",
        }
    }
}
