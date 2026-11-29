//! 状態を持つ [`Agent`]。構造は pi の `Agent` (MIT, Earendil Inc.) が元。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use ad_core::{
    AgentEvent, AssistantMessage, CancellationToken, ContentBlock, Message, ModelRef, Provider,
    StopReason, StreamOptions, Tool, ToolContext, Usage, UserMessage, now_ms,
};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::compaction::{CompactionReason, CompactionRecord};
use crate::events::Event;
use crate::history::{PartialResponse, sanitize_for_request};
use crate::hooks::{Hooks, NoHooks};
use crate::run;
use crate::settings::{AgentSettings, QueueMode};

/// テキストだけの利用者メッセージ。
pub fn user_message(text: impl Into<String>) -> UserMessage {
    UserMessage {
        content: vec![ContentBlock::text(text)],
        timestamp: now_ms(),
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AgentError {
    #[error("the agent is already running")]
    AlreadyRunning,
    #[error("the conversation has nothing to continue from")]
    NothingToContinue,
    #[error("a prompt needs at least one message")]
    EmptyPrompt,
    #[error("compaction failed: {0}")]
    Compaction(String),
    #[error("compaction was aborted")]
    Aborted,
}

/// 実行中でないので指示を受け付けなかった。呼び出し側は `prompt` で送り直せる。
#[derive(Debug, thiserror::Error)]
#[error("the agent is not running")]
pub struct NotRunning(pub UserMessage);

#[derive(Clone, Debug, PartialEq)]
pub enum RunStatus {
    Completed,
    Aborted,
    Failed(String),
    /// `Hooks::should_continue` が止めた。
    StoppedByHook,
    /// 同じツール呼び出しが続いたので止めた。
    RepetitionStopped {
        tool_name: String,
        count: u32,
    },
}

#[derive(Clone, Debug)]
pub struct RunOutcome {
    pub status: RunStatus,
    /// この実行で履歴に足したメッセージ (後で要約に置き換わったものも含む)。
    pub new_messages: Vec<Message>,
    /// この実行の全モデル要求の使用量 (捨てた応答と要約を含む)。
    pub usage: Usage,
    /// 渡せなかった指示。キューからは取り除いてある。
    pub undelivered_steering: Vec<UserMessage>,
    pub undelivered_follow_ups: Vec<UserMessage>,
}

/// 開始した手動の要約。捨てても要約は止まらない (止めるのは [`Agent::abort`])。
pub struct CompactionHandle {
    task: JoinHandle<Result<Option<CompactionRecord>, AgentError>>,
}

impl CompactionHandle {
    pub async fn wait(self) -> Result<Option<CompactionRecord>, AgentError> {
        self.task
            .await
            .unwrap_or_else(|error| Err(AgentError::Compaction(error.to_string())))
    }
}

/// 開始した実行。捨てても実行は止まらない (止めるのは [`Agent::abort`])。
pub struct RunHandle {
    task: JoinHandle<RunOutcome>,
}

impl RunHandle {
    pub async fn wait(self) -> RunOutcome {
        self.task.await.unwrap_or_else(|error| RunOutcome {
            status: RunStatus::Failed(format!("the agent task ended unexpectedly: {error}")),
            new_messages: Vec::new(),
            usage: Usage::default(),
            undelivered_steering: Vec::new(),
            undelivered_follow_ups: Vec::new(),
        })
    }
}

/// ある時点の状態。画面の再接続などに使う。
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub messages: Vec<Message>,
    /// 受信中の応答。まだ履歴に入っていない。
    pub streaming: Option<AssistantMessage>,
    pub running: bool,
    pub pending_tool_calls: Vec<String>,
    pub queued_steering: Vec<UserMessage>,
    pub queued_follow_ups: Vec<UserMessage>,
}

pub(crate) struct ActiveRun {
    pub cancel: CancellationToken,
    /// 手動の要約の間は指示を受け付けない。
    pub accepts_messages: bool,
}

pub(crate) struct State {
    pub messages: Vec<Message>,
    pub system_prompt: String,
    pub provider: Arc<dyn Provider>,
    pub model: ModelRef,
    pub options: StreamOptions,
    pub tools: Vec<Arc<dyn Tool>>,
    pub tool_context: ToolContext,
    pub steering: VecDeque<UserMessage>,
    pub follow_ups: VecDeque<UserMessage>,
    pub active: Option<ActiveRun>,
    pub streaming: Option<PartialResponse>,
    pub pending_tool_calls: Vec<String>,
    subscribers: Vec<mpsc::UnboundedSender<Event>>,
}

impl State {
    /// 状態の変更と同じロックの中で配る。購読と同時に取ったスナップショットの
    /// あとに届くイベントが、抜けも重なりもしないようにするため。
    pub fn emit(&mut self, event: Event) {
        self.subscribers
            .retain(|subscriber| !subscriber.is_closed());
        if let Some((last, rest)) = self.subscribers.split_last() {
            for subscriber in rest {
                let _ = subscriber.send(event.clone());
            }
            let _ = last.send(event);
        }
    }

    pub fn emit_agent(&mut self, event: AgentEvent) {
        self.emit(Event::Agent(event));
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            messages: self.messages.clone(),
            streaming: self
                .streaming
                .as_ref()
                .map(|p| p.message(StopReason::Stop, None)),
            running: self.active.is_some(),
            pending_tool_calls: self.pending_tool_calls.clone(),
            queued_steering: self.steering.iter().cloned().collect(),
            queued_follow_ups: self.follow_ups.iter().cloned().collect(),
        }
    }
}

pub(crate) fn take_queued(queue: &mut VecDeque<UserMessage>, mode: QueueMode) -> Vec<UserMessage> {
    match mode {
        QueueMode::All => queue.drain(..).collect(),
        QueueMode::OneAtATime => queue.pop_front().into_iter().collect(),
    }
}

pub(crate) struct Shared {
    state: Mutex<State>,
    pub hooks: Arc<dyn Hooks>,
    pub settings: AgentSettings,
    /// 指示がキューに入ったことを知らせる。
    pub queued: Notify,
    pub busy: watch::Sender<bool>,
}

impl Shared {
    /// ロックは await をまたがない。
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct AgentBuilder {
    provider: Arc<dyn Provider>,
    model: ModelRef,
    tool_context: ToolContext,
    system_prompt: String,
    tools: Vec<Arc<dyn Tool>>,
    messages: Vec<Message>,
    options: StreamOptions,
    hooks: Arc<dyn Hooks>,
    settings: AgentSettings,
}

impl AgentBuilder {
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    pub fn tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        self.tools = tools;
        self
    }

    /// 保存した履歴から再開する。途中で終わった履歴もそのまま渡せる
    /// (送信時に整える)。
    pub fn messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages;
        self
    }

    pub fn options(mut self, options: StreamOptions) -> Self {
        self.options = options;
        self
    }

    pub fn hooks(mut self, hooks: Arc<dyn Hooks>) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn settings(mut self, settings: AgentSettings) -> Self {
        self.settings = settings;
        self
    }

    pub fn build(self) -> Agent {
        Agent {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    messages: self.messages,
                    system_prompt: self.system_prompt,
                    provider: self.provider,
                    model: self.model,
                    options: self.options,
                    tools: self.tools,
                    tool_context: self.tool_context,
                    steering: VecDeque::new(),
                    follow_ups: VecDeque::new(),
                    active: None,
                    streaming: None,
                    pending_tool_calls: Vec::new(),
                    subscribers: Vec::new(),
                }),
                hooks: self.hooks,
                settings: self.settings,
                queued: Notify::new(),
                busy: watch::Sender::new(false),
            }),
        }
    }
}

/// 会話 1 本分のエージェント。複製は同じ状態を指すので、実行中に別のタスクから
/// `steer` や `abort` を呼べる。実行を始めるメソッドは tokio の中で呼ぶ。
#[derive(Clone)]
pub struct Agent {
    shared: Arc<Shared>,
}

impl Agent {
    pub fn builder(
        provider: Arc<dyn Provider>,
        model: ModelRef,
        tool_context: ToolContext,
    ) -> AgentBuilder {
        AgentBuilder {
            provider,
            model,
            tool_context,
            system_prompt: String::new(),
            tools: Vec::new(),
            messages: Vec::new(),
            options: StreamOptions::default(),
            hooks: Arc::new(NoHooks),
            settings: AgentSettings::default(),
        }
    }

    /// 以後のイベントを順に受け取る。保存に使えるよう取りこぼさないので、
    /// 使わなくなった受信側は捨てる。
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<Event> {
        self.subscribe_with_snapshot().1
    }

    /// 現在の状態と、その直後からのイベント。
    pub fn subscribe_with_snapshot(&self) -> (Snapshot, mpsc::UnboundedReceiver<Event>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut state = self.shared.lock();
        state.subscribers.push(sender);
        (state.snapshot(), receiver)
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared.lock().snapshot()
    }

    pub fn messages(&self) -> Vec<Message> {
        self.shared.lock().messages.clone()
    }

    pub fn is_running(&self) -> bool {
        self.shared.lock().active.is_some()
    }

    pub async fn wait_idle(&self) {
        let mut busy = self.shared.busy.subscribe();
        // 送信側は self が持っているので閉じない。
        let _ = busy.wait_for(|busy| !busy).await;
    }

    // ------------------------------------------------------------ running

    pub fn prompt(&self, message: UserMessage) -> Result<RunHandle, AgentError> {
        self.prompt_messages(vec![message])
    }

    pub fn prompt_messages(&self, messages: Vec<UserMessage>) -> Result<RunHandle, AgentError> {
        if messages.is_empty() {
            return Err(AgentError::EmptyPrompt);
        }
        let cancel = {
            let mut state = self.shared.lock();
            self.begin(&mut state, true)?
        };
        Ok(self.spawn(messages, cancel))
    }

    /// メッセージを足さずにモデルを呼び直す。再起動で途切れた実行の再開や、
    /// 失敗・中断の後の再試行に使う。
    pub fn continue_run(&self) -> Result<RunHandle, AgentError> {
        let cancel = {
            let mut state = self.shared.lock();
            if state.active.is_some() {
                return Err(AgentError::AlreadyRunning);
            }
            let sendable = sanitize_for_request(&state.messages);
            if !matches!(
                sendable.last(),
                Some(Message::User(_) | Message::ToolResult(_))
            ) {
                return Err(AgentError::NothingToContinue);
            }
            self.begin(&mut state, true)?
        };
        Ok(self.spawn(Vec::new(), cancel))
    }

    /// しきい値に関係なく、直近を残して今すぐ要約する。先に長いツール結果を削る
    /// ([`Event::ToolResultsPruned`])。要約できる部分がなければ `Ok(None)`。
    pub async fn compact(
        &self,
        instructions: Option<String>,
    ) -> Result<Option<CompactionRecord>, AgentError> {
        self.start_compaction(instructions)?.wait().await
    }

    /// [`Agent::compact`] を始める。戻った時点で実行中なので、`abort` で止められる。
    pub fn start_compaction(
        &self,
        instructions: Option<String>,
    ) -> Result<CompactionHandle, AgentError> {
        let cancel = {
            let mut state = self.shared.lock();
            self.begin(&mut state, false)?
        };
        let shared = self.shared.clone();
        // 呼び出し側が待つのをやめても、実行中の印が残らないように別タスクにする。
        let task = tokio::spawn(async move {
            let _idle = IdleGuard(shared.clone());
            run::prune_history(&shared, CompactionReason::Manual);
            let compacted =
                run::compact_history(&shared, CompactionReason::Manual, 0, instructions, &cancel);
            compacted.await.map_err(|failure| {
                if failure.aborted {
                    AgentError::Aborted
                } else {
                    AgentError::Compaction(failure.error)
                }
            })
        });
        Ok(CompactionHandle { task })
    }

    fn begin(
        &self,
        state: &mut State,
        accepts_messages: bool,
    ) -> Result<CancellationToken, AgentError> {
        if state.active.is_some() {
            return Err(AgentError::AlreadyRunning);
        }
        let cancel = CancellationToken::new();
        state.active = Some(ActiveRun {
            cancel: cancel.clone(),
            accepts_messages,
        });
        self.shared.busy.send_replace(true);
        Ok(cancel)
    }

    fn spawn(&self, messages: Vec<UserMessage>, cancel: CancellationToken) -> RunHandle {
        let shared = self.shared.clone();
        RunHandle {
            task: tokio::spawn(run::execute(shared, messages, cancel)),
        }
    }

    // ------------------------------------------------------------ control

    /// 実行中に割り込む指示。今のツール実行のあと、次のモデル呼び出しの前に入る。
    pub fn steer(&self, message: UserMessage) -> Result<(), NotRunning> {
        self.enqueue(message, |state| &mut state.steering)
    }

    /// 今の作業が終わってから続ける指示。
    pub fn follow_up(&self, message: UserMessage) -> Result<(), NotRunning> {
        self.enqueue(message, |state| &mut state.follow_ups)
    }

    fn enqueue(
        &self,
        message: UserMessage,
        queue: fn(&mut State) -> &mut VecDeque<UserMessage>,
    ) -> Result<(), NotRunning> {
        let mut state = self.shared.lock();
        let accepting = state
            .active
            .as_ref()
            .is_some_and(|run| run.accepts_messages && !run.cancel.is_cancelled());
        if !accepting {
            return Err(NotRunning(message));
        }
        queue(&mut state).push_back(message);
        drop(state);
        self.shared.queued.notify_waiters();
        Ok(())
    }

    /// まだ渡していない指示を取り消して返す (steer, follow_up の順)。
    pub fn clear_queued(&self) -> (Vec<UserMessage>, Vec<UserMessage>) {
        let mut state = self.shared.lock();
        (
            state.steering.drain(..).collect(),
            state.follow_ups.drain(..).collect(),
        )
    }

    /// 実行を止める。モデルの受信とツールに中断を伝える。そこまでの内容は
    /// 履歴に残る。実行中でなければ `false`。
    pub fn abort(&self) -> bool {
        match &self.shared.lock().active {
            Some(run) => {
                run.cancel.cancel();
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------ configuration
    // 実行中に変えた設定は、次のモデル要求から使う。

    pub fn model(&self) -> ModelRef {
        self.shared.lock().model.clone()
    }

    pub fn set_model(&self, provider: Arc<dyn Provider>, model: ModelRef) {
        let mut state = self.shared.lock();
        state.provider = provider;
        state.model = model;
    }

    pub fn set_system_prompt(&self, prompt: impl Into<String>) {
        self.shared.lock().system_prompt = prompt.into();
    }

    pub fn set_options(&self, options: StreamOptions) {
        self.shared.lock().options = options;
    }

    pub fn set_tools(&self, tools: Vec<Arc<dyn Tool>>) {
        self.shared.lock().tools = tools;
    }

    pub fn set_tool_context(&self, context: ToolContext) {
        self.shared.lock().tool_context = context;
    }

    /// 履歴を差し替える。実行中はできない。
    pub fn set_messages(&self, messages: Vec<Message>) -> Result<(), AgentError> {
        let mut state = self.shared.lock();
        if state.active.is_some() {
            return Err(AgentError::AlreadyRunning);
        }
        state.messages = messages;
        Ok(())
    }
}

/// 手動の要約が終わったら (panic を含む) 待機状態に戻す。
struct IdleGuard(Arc<Shared>);

impl Drop for IdleGuard {
    fn drop(&mut self) {
        self.0.lock().active = None;
        self.0.busy.send_replace(false);
    }
}
