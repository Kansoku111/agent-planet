//! Shared types for the Agent Planet agent core.
//!
//! The model follows pi's agent-core: a conversation is a list of user,
//! assistant and tool-result messages; providers turn a [`Context`] into a
//! stream of [`StreamEvent`]s; the agent loop runs tools and emits
//! [`AgentEvent`]s for the server and UI. Every crate depends on this one, so
//! changes here are coordinated by the lead (see docs/plan.md).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use tokio_util::sync::CancellationToken;

pub mod attachments;
pub mod fs;
pub mod handoff;

/// Milliseconds since the Unix epoch.
pub type Timestamp = i64;

pub fn now_ms() -> Timestamp {
    chrono::Utc::now().timestamp_millis()
}

/// The first `max` characters of `text`, ending in `…` when something was cut.
pub fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

// ---------------------------------------------------------------- messages

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    /// Base64 image data.
    Image {
        media_type: String,
        data: String,
    },
    /// Model reasoning. `signature` carries provider data needed to send it
    /// back (Anthropic signature, OpenAI encrypted reasoning item, ...).
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
}

impl ContentBlock {
    pub fn text(s: impl Into<String>) -> Self {
        ContentBlock::Text { text: s.into() }
    }
}

/// Token counts of one model request.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    /// Uncached input tokens only. Providers whose APIs report a total that
    /// includes cached tokens (OpenAI, Chat Completions) subtract
    /// `cache_read` and `cache_write` first, so the four input fields add up
    /// to the whole prompt without double counting.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Stop,
    Length,
    ToolUse,
    Aborted,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct UserMessage {
    pub content: Vec<ContentBlock>,
    pub timestamp: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AssistantMessage {
    pub content: Vec<ContentBlock>,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Provider-private state to replay on the next request (response ids,
    /// item ids). Opaque to everything except the provider that wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<Value>,
    pub timestamp: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolResultMessage {
    /// Local session metadata, stripped from provider requests. Older histories have no archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<ToolArchive>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    pub timestamp: Timestamp,
}

/// Local only. The timestamp and estimated reduction let a restarted agent adjust
/// pre-eviction context usage without changing the provider's billing record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolArchive {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evicted_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evicted_tokens: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
}

/// Time breakdown of one agent turn (for Rpi, one model request with its tools).
/// Milliseconds. An engine that cannot measure a part leaves it zero; an engine
/// that measures nothing leaves `timing` off the turn altogether.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TurnTiming {
    /// Waiting for the first output (text, thinking or tool call) of the model
    /// requests. Provider-internal retries are in `retry_ms`, not here.
    pub ttft_ms: u64,
    /// From the first output to the end of the stream.
    pub generation_ms: u64,
    /// Tool execution time: the union of parallel calls' spans. Approval waits
    /// and hooks are not included.
    pub tools_ms: u64,
    /// Failed, discarded attempts and the waits before sending again (outer
    /// retries and provider-internal ones).
    pub retry_ms: u64,
    /// Model requests sent, retries included.
    pub requests: u32,
    /// Requests that were sent again.
    pub retries: u32,
}

// ---------------------------------------------------------------- models

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelRef {
    /// Provider id, e.g. "openai-codex" (ChatGPT subscription), "anthropic",
    /// "deepseek", "openai-compatible:<name>".
    pub provider: String,
    pub id: String,
    /// Reasoning effort as the provider names it ("low", "high", ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    pub context_window: u64,
    pub max_output: u64,
    #[serde(default)]
    pub supports_images: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Context {
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StreamOptions {
    pub max_tokens: Option<u64>,
    pub temperature: Option<f32>,
    /// Stable id for prompt caching / sticky routing.
    pub session_id: Option<String>,
    /// Provider-specific extras.
    #[serde(default)]
    pub extra: Value,
}

/// Incremental output of one model request. `index` is the content block index
/// in the final [`AssistantMessage`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    Start,
    /// The provider failed an attempt before any output and will send it again
    /// after `delay_ms`. Not part of the reply: the agent counts the wait as a
    /// retry and ignores the event otherwise.
    Retry {
        delay_ms: u64,
    },
    /// Cumulative decode rate reported by the engine, not a content delta.
    DecodeSpeed {
        tokens_per_second: f64,
    },
    TextDelta {
        index: usize,
        delta: String,
    },
    ThinkingDelta {
        index: usize,
        delta: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallDelta {
        index: usize,
        delta: String,
    },
    ToolCallEnd {
        index: usize,
    },
    /// Always the last event of a successful stream.
    Done {
        message: AssistantMessage,
    },
    /// Always the last event of a failed or aborted stream; `message` holds
    /// what arrived so far with stop_reason Error or Aborted.
    Error {
        message: AssistantMessage,
    },
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    /// Starts one request. Errors before the request is sent may be returned
    /// directly; everything after that is reported through the stream, which
    /// ends with exactly one Done or Error event. Cancelling `cancel` must end
    /// the stream promptly with an Error event whose stop_reason is Aborted.
    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>>;
}

// ---------------------------------------------------------------- tools

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    ReadOnly,
    WorkspaceWrite,
    /// The UI and the old protocol call this mode "danger-full-access".
    #[serde(rename = "danger-full-access")]
    FullAccess,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommandRequest {
    /// Command line run through the platform shell.
    pub command: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    pub timeout_ms: Option<u64>,
    /// Extra writable roots besides `cwd` under WorkspaceWrite.
    #[serde(default)]
    pub writable_roots: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommandResult {
    pub exit_code: Option<i32>,
    pub output: String,
    pub timed_out: bool,
    pub aborted: bool,
    pub truncated: bool,
}

/// Receives command output as it arrives. A named alias on purpose: written
/// inline in the trait, `async_trait` would tie the `&str` to one lifetime
/// that outlives the call, and runners could not pass strings they build.
pub type OutputCallback = Box<dyn Fn(&str) + Send + Sync>;

/// A program that keeps running and talks over its standard streams (the PTC engine), started
/// with the same limits as a command in the same mode.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProcessRequest {
    /// The executable itself; no shell is involved.
    pub program: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Extra writable roots besides `cwd` under WorkspaceWrite.
    #[serde(default)]
    pub writable_roots: Vec<PathBuf>,
}

/// Ends or waits for a [`SpawnedProcess`]. Both work from any thread at the same time.
pub trait ProcessControl: Send + Sync {
    /// Ends the process and everything it started. Safe to call more than once.
    fn kill(&self);
    /// Blocks until the process itself exits, and returns its exit code.
    fn wait(&self) -> anyhow::Result<i32>;
}

/// A started [`ProcessRequest`]: the host's ends of its three pipes. Its tree is killed when
/// the last `control` is dropped, but a thread blocked in `wait` holds one, so owners call
/// [`ProcessControl::kill`] when they are done.
pub struct SpawnedProcess {
    pub stdin: Box<dyn std::io::Write + Send>,
    pub stdout: Box<dyn std::io::Read + Send>,
    pub stderr: Box<dyn std::io::Read + Send>,
    pub control: Arc<dyn ProcessControl>,
}

/// Runs shell commands under a permission mode (OS sandbox where available).
#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(
        &self,
        request: CommandRequest,
        mode: PermissionMode,
        cancel: CancellationToken,
        on_output: Option<OutputCallback>,
    ) -> anyhow::Result<CommandResult>;

    /// Starts a long-running program under `mode`. Runners that only run commands (test
    /// doubles) keep this default, which refuses.
    async fn spawn(
        &self,
        request: ProcessRequest,
        mode: PermissionMode,
    ) -> anyhow::Result<SpawnedProcess> {
        let _ = (request, mode);
        anyhow::bail!("this command runner cannot start long-running programs")
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub mode: PermissionMode,
    pub runner: Arc<dyn CommandRunner>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    /// Structured data for the UI (diffs, file lists); not sent to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ToolOutput {
    pub fn text(s: impl Into<String>) -> Self {
        ToolOutput {
            content: vec![ContentBlock::text(s)],
            is_error: false,
            details: None,
        }
    }
    pub fn error(s: impl Into<String>) -> Self {
        ToolOutput {
            content: vec![ContentBlock::text(s)],
            is_error: true,
            details: None,
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    /// Whether the tool changes files or runs commands; used by permission
    /// checks before the call.
    fn mutates(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput;
}

// ---------------------------------------------------------------- agent events

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    AgentStart,
    TurnStart,
    MessageStart {
        message: Message,
    },
    MessageUpdate {
        event: StreamEvent,
    },
    MessageEnd {
        message: Message,
    },
    ToolExecutionStart {
        call_id: String,
        name: String,
        arguments: Value,
    },
    ToolExecutionUpdate {
        call_id: String,
        partial: ToolOutput,
    },
    ToolExecutionEnd {
        call_id: String,
        result: ToolOutput,
    },
    TurnEnd {
        message: Message,
        tool_results: Vec<Message>,
        /// The turn's time breakdown, when the engine measures it (Rpi does).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing: Option<TurnTiming>,
    },
    AgentEnd {
        messages: Vec<Message>,
    },
}
