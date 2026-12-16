use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_agent::{Agent, AgentBuilder, AgentSettings, Event, RetryPolicy};
use ad_core::{
    AgentEvent, AssistantMessage, CancellationToken, CommandRequest, CommandResult, CommandRunner,
    ContentBlock, Context, Message, ModelRef, PermissionMode, Provider, StopReason, StreamEvent,
    StreamOptions, Tool, ToolContext, ToolOutput, ToolSpec, Usage, now_ms,
};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::{self, BoxStream};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};

// ---------------------------------------------------------------- provider

pub enum Step {
    Event(StreamEvent),
    /// このミリ秒だけ待つ（仮想時間ではなく実時間）。
    Sleep(u64),
    /// テストが許可を足すまで止まる。
    Wait(Arc<Semaphore>),
    /// 中断されるまで止まる。
    AwaitCancel,
    /// 中断も無視して黙り込む。
    Hang,
}

pub enum Script {
    Steps(Vec<Step>),
    /// `stream()` 自体が失敗する。
    Refuse(String),
    /// `stream()` が返らない。
    NeverStarts,
}

#[derive(Clone)]
pub struct Request {
    pub model: ModelRef,
    pub context: Context,
    pub options: StreamOptions,
    pub cancel: CancellationToken,
}

#[derive(Default)]
pub struct FakeProvider {
    scripts: Mutex<VecDeque<Script>>,
    requests: Mutex<Vec<Request>>,
}

impl FakeProvider {
    pub fn new(scripts: impl IntoIterator<Item = Script>) -> Arc<Self> {
        Arc::new(FakeProvider {
            scripts: Mutex::new(scripts.into_iter().collect()),
            requests: Mutex::default(),
        })
    }

    pub fn push(&self, script: Script) {
        self.scripts.lock().unwrap().push_back(script);
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    /// n 番目の要求で送ったメッセージ。
    pub fn sent(&self, n: usize) -> Vec<String> {
        briefs(&self.requests()[n].context.messages)
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        self.requests.lock().unwrap().push(Request {
            model: model.clone(),
            context: context.clone(),
            options: options.clone(),
            cancel: cancel.clone(),
        });
        let script = self.scripts.lock().unwrap().pop_front();
        match script {
            None => anyhow::bail!("fake provider: no script left"),
            Some(Script::Refuse(error)) => anyhow::bail!(error),
            Some(Script::NeverStarts) => std::future::pending().await,
            Some(Script::Steps(steps)) => Ok(play(steps.into(), cancel)),
        }
    }
}

/// 契約どおり、中断されたら届いた本文を持つ Error(Aborted) で終わる。
fn play(steps: VecDeque<Step>, cancel: CancellationToken) -> BoxStream<'static, StreamEvent> {
    let state = (steps, cancel, String::new(), false);
    stream::unfold(
        state,
        |(mut steps, cancel, mut text, finished)| async move {
            if finished {
                return None;
            }
            loop {
                let aborted = |text: &str| {
                    let content = if text.is_empty() {
                        vec![]
                    } else {
                        vec![ContentBlock::text(text)]
                    };
                    let mut message = reply(content, StopReason::Aborted);
                    message.usage = Usage {
                        input: 7,
                        ..Default::default()
                    };
                    StreamEvent::Error { message }
                };
                match steps.pop_front()? {
                    Step::Event(mut event) => {
                        if let StreamEvent::TextDelta { delta, .. } = &event {
                            text.push_str(delta);
                        }
                        let mut last = false;
                        if let StreamEvent::Done { message } | StreamEvent::Error { message } =
                            &mut event
                        {
                            message.timestamp = now_ms();
                            last = true;
                        }
                        // 利用者の中断とは別のタスクへ順番を譲る。
                        tokio::task::yield_now().await;
                        if cancel.is_cancelled() {
                            return Some((aborted(&text), (steps, cancel, text, true)));
                        }
                        return Some((event, (steps, cancel, text, last)));
                    }
                    Step::Sleep(ms) => {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(ms)) => continue,
                            _ = cancel.cancelled() => {
                                return Some((aborted(&text), (steps, cancel, text, true)));
                            }
                        }
                    }
                    Step::Wait(gate) => {
                        tokio::select! {
                            permit = gate.acquire() => permit.unwrap().forget(),
                            _ = cancel.cancelled() => {
                                return Some((aborted(&text), (steps, cancel, text, true)));
                            }
                        }
                    }
                    Step::AwaitCancel => {
                        cancel.cancelled().await;
                        return Some((aborted(&text), (steps, cancel, text, true)));
                    }
                    Step::Hang => std::future::pending::<()>().await,
                }
            }
        },
    )
    .boxed()
}

pub fn reply(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        content,
        provider: "fake".into(),
        model: "fake-model".into(),
        usage: Usage::default(),
        stop_reason,
        error: None,
        provider_state: None,
        timestamp: now_ms(),
    }
}

/// 本文を 1 つの差分で届ける応答の手順。
pub fn text_steps(text: &str) -> Vec<Step> {
    vec![
        Step::Event(StreamEvent::Start),
        Step::Event(StreamEvent::TextDelta {
            index: 0,
            delta: text.into(),
        }),
        Step::Event(StreamEvent::Done {
            message: reply(vec![ContentBlock::text(text)], StopReason::Stop),
        }),
    ]
}

pub fn text(text: &str) -> Script {
    Script::Steps(text_steps(text))
}

pub fn done(message: AssistantMessage) -> Script {
    Script::Steps(vec![
        Step::Event(StreamEvent::Start),
        Step::Event(StreamEvent::Done { message }),
    ])
}

pub fn text_using(text: &str, usage: Usage) -> Script {
    let mut message = reply(vec![ContentBlock::text(text)], StopReason::Stop);
    message.usage = usage;
    done(message)
}

pub fn call_steps(calls: &[(&str, &str, Value)], stop_reason: StopReason) -> Vec<Step> {
    let mut steps = vec![Step::Event(StreamEvent::Start)];
    let mut content = Vec::new();
    for (index, (id, name, arguments)) in calls.iter().enumerate() {
        steps.push(Step::Event(StreamEvent::ToolCallStart {
            index,
            id: id.to_string(),
            name: name.to_string(),
        }));
        steps.push(Step::Event(StreamEvent::ToolCallDelta {
            index,
            delta: arguments.to_string(),
        }));
        steps.push(Step::Event(StreamEvent::ToolCallEnd { index }));
        content.push(ContentBlock::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.clone(),
        });
    }
    steps.push(Step::Event(StreamEvent::Done {
        message: reply(content, stop_reason),
    }));
    steps
}

pub fn calls(calls: &[(&str, &str, Value)]) -> Script {
    Script::Steps(call_steps(calls, StopReason::ToolUse))
}

/// ストリームの途中で失敗する応答。
pub fn failure(error: &str) -> Script {
    let mut message = reply(vec![], StopReason::Error);
    message.error = Some(error.into());
    Script::Steps(vec![
        Step::Event(StreamEvent::Start),
        Step::Event(StreamEvent::Error { message }),
    ])
}

// ---------------------------------------------------------------- tools

pub type Log = Arc<Mutex<Vec<String>>>;

pub fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

pub enum Behaviour {
    /// `delay_ms` だけ待って `reply` (なければ引数) を返す。
    Echo,
    /// 途中経過を出して、許可か中断を待つ。
    Gate(Arc<Semaphore>),
    /// 途中経過を出したあと、中断を無視して終わらない。
    Stubborn,
    /// 呼ばれるたびに違う結果を返す。
    Counter(AtomicU32),
    Panic,
}

pub struct FakeTool {
    name: &'static str,
    mutates: bool,
    behaviour: Behaviour,
    log: Log,
}

impl FakeTool {
    // エージェントに渡す形で作る。
    #[allow(clippy::new_ret_no_self)]
    pub fn new(name: &'static str, behaviour: Behaviour, log: &Log) -> Arc<dyn Tool> {
        Arc::new(FakeTool {
            name,
            mutates: false,
            behaviour,
            log: log.clone(),
        })
    }

    pub fn mutating(name: &'static str, behaviour: Behaviour, log: &Log) -> Arc<dyn Tool> {
        Arc::new(FakeTool {
            name,
            mutates: true,
            behaviour,
            log: log.clone(),
        })
    }
}

#[async_trait]
impl Tool for FakeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: format!("fake {}", self.name),
            parameters: json!({"type": "object"}),
        }
    }

    fn mutates(&self) -> bool {
        self.mutates
    }

    async fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let record = |what: &str| self.log.lock().unwrap().push(format!("{what}:{call_id}"));
        let progress = |text: &str| {
            if let Some(update) = &on_update {
                update(ToolOutput::text(text));
            }
        };
        record("start");
        let output = match &self.behaviour {
            Behaviour::Echo => {
                let delay = arguments["delay_ms"].as_u64().unwrap_or(0);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {
                        match arguments["reply"].as_str() {
                            Some(reply) => ToolOutput::text(reply),
                            None => ToolOutput::text(arguments.to_string()),
                        }
                    }
                    _ = cancel.cancelled() => ToolOutput::error("tool stopped itself"),
                }
            }
            Behaviour::Gate(gate) => {
                progress("working");
                tokio::select! {
                    permit = gate.acquire() => {
                        permit.unwrap().forget();
                        ToolOutput::text("gate opened")
                    }
                    _ = cancel.cancelled() => ToolOutput::error("tool stopped itself"),
                }
            }
            Behaviour::Stubborn => {
                progress("half done");
                std::future::pending().await
            }
            Behaviour::Counter(count) => {
                ToolOutput::text(format!("{}%", count.fetch_add(1, Ordering::SeqCst)))
            }
            Behaviour::Panic => panic!("boom"),
        };
        record("end");
        output
    }
}

struct NoRunner;

#[async_trait]
impl CommandRunner for NoRunner {
    async fn run(
        &self,
        _request: CommandRequest,
        _mode: PermissionMode,
        _cancel: CancellationToken,
        _on_output: Option<ad_core::OutputCallback>,
    ) -> anyhow::Result<CommandResult> {
        anyhow::bail!("commands are not available in these tests")
    }
}

// ---------------------------------------------------------------- agent

pub fn model() -> ModelRef {
    ModelRef {
        provider: "fake".into(),
        id: "fake-model".into(),
        reasoning: Some("low".into()),
        context_window: 1_000_000,
        max_output: 1000,
        supports_images: false,
    }
}

pub fn settings() -> AgentSettings {
    AgentSettings {
        retry: RetryPolicy {
            jitter: 0.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn builder(provider: &Arc<FakeProvider>) -> AgentBuilder {
    Agent::builder(
        provider.clone(),
        model(),
        ToolContext {
            cwd: PathBuf::from("."),
            mode: PermissionMode::FullAccess,
            runner: Arc::new(NoRunner),
        },
    )
    .system_prompt("system prompt")
    .settings(settings())
}

// ---------------------------------------------------------------- inspection

fn content_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.clone(),
            ContentBlock::ToolCall { id, .. } => format!("<call {id}>"),
            ContentBlock::Thinking { .. } => "<thinking>".into(),
            ContentBlock::Image { .. } => "<image>".into(),
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// `user:本文`、`assistant:本文|<call id>`、`result:id:本文` (エラーは `error:id:本文`)。
pub fn brief(message: &Message) -> String {
    match message {
        Message::User(m) => format!("user:{}", content_text(&m.content)),
        Message::Assistant(m) => format!("assistant:{}", content_text(&m.content)),
        Message::ToolResult(m) => format!(
            "{}:{}:{}",
            if m.is_error { "error" } else { "result" },
            m.tool_call_id,
            content_text(&m.content)
        ),
    }
}

pub fn briefs(messages: &[Message]) -> Vec<String> {
    messages.iter().map(brief).collect()
}

pub fn assistant(message: &Message) -> &AssistantMessage {
    match message {
        Message::Assistant(m) => m,
        other => panic!("expected an assistant message, got {}", brief(other)),
    }
}

pub fn label(event: &Event) -> String {
    let role = |message: &Message| match message {
        Message::User(_) => "user".to_string(),
        Message::Assistant(_) => "assistant".to_string(),
        Message::ToolResult(r) => format!("result {}", r.tool_call_id),
    };
    match event {
        Event::Agent(event) => match event {
            AgentEvent::AgentStart => "agent_start".into(),
            AgentEvent::TurnStart => "turn_start".into(),
            AgentEvent::MessageStart { message } => format!("start {}", role(message)),
            AgentEvent::MessageUpdate { .. } => "update".into(),
            AgentEvent::MessageEnd { message } => format!("end {}", role(message)),
            AgentEvent::ToolExecutionStart { call_id, .. } => format!("tool_start {call_id}"),
            AgentEvent::ToolExecutionUpdate { call_id, .. } => format!("tool_update {call_id}"),
            AgentEvent::ToolExecutionEnd { call_id, .. } => format!("tool_end {call_id}"),
            AgentEvent::TurnEnd { .. } => "turn_end".into(),
            AgentEvent::AgentEnd { .. } => "agent_end".into(),
        },
        Event::CompactionStarted { reason } => format!("compaction_start {reason:?}"),
        Event::Compacted(record) => format!("compacted {}", record.replaced),
        Event::ToolResultsPruned {
            reason, replaced, ..
        } => format!("pruned {reason:?} {}", replaced.len()),
        Event::CompactionFailed { .. } => "compaction_failed".into(),
        Event::Retrying {
            reason, attempt, ..
        } => format!("retry {reason:?} {attempt}"),
        Event::ToolCallRewritten { call_id, .. } => format!("rewritten {call_id}"),
        Event::RepetitionDetected { count, stopped, .. } => {
            format!("repetition {count} {stopped}")
        }
        Event::Undelivered { .. } => "undelivered".into(),
    }
}

pub fn labels(events: &[Event]) -> Vec<String> {
    events.iter().map(label).collect()
}

pub type Events = mpsc::UnboundedReceiver<Event>;

pub fn drain(events: &mut Events) -> Vec<Event> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

/// `wanted` の名前のイベントまで受け取って返す。
pub async fn until(events: &mut Events, wanted: &str) -> Vec<Event> {
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(3600), events.recv())
            .await
            .unwrap_or_else(|_| panic!("no `{wanted}` event; saw {:?}", labels(&seen)))
            .unwrap_or_else(|| panic!("events closed before `{wanted}`"));
        let found = label(&event) == wanted;
        seen.push(event);
        if found {
            return seen;
        }
    }
}

/// 保存側が行う手順でイベントから履歴を組み立てる。
pub fn replay(initial: Vec<Message>, events: &[Event]) -> Vec<Message> {
    let mut history = initial;
    for event in events {
        match event {
            Event::Agent(AgentEvent::MessageEnd { message }) => history.push(message.clone()),
            Event::Compacted(record) => {
                history.splice(..record.replaced, [record.summary.clone()]);
            }
            Event::ToolResultsPruned { replaced, .. } => {
                for pruned in replaced {
                    history[pruned.index] = pruned.message.clone();
                }
            }
            _ => {}
        }
    }
    history
}

pub fn gate() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(0))
}
