//! エージェントループ本体。ターンの組み立てと、指示・続きの扱いは pi の
//! `agent-loop.ts` (MIT, Earendil Inc.) が元。

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ad_core::{
    AgentEvent, AssistantMessage, CancellationToken, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Tool, ToolContext, ToolOutput, ToolResultMessage,
    ToolSpec, Usage, UserMessage, now_ms,
};
use futures::FutureExt;

use crate::agent::{RunOutcome, RunStatus, Shared, take_queued};
use crate::compaction::{
    CompactionReason, CompactionRecord, SummaryFailure, SummaryRequest, context_tokens,
    estimate_message_tokens, select_cut, summarize, summary_message,
};
use crate::events::{Event, RetryReason};
use crate::history::{
    PartialResponse, add_usage, is_empty_response, sanitize_for_request, tool_calls,
};
use crate::hooks::{ContextPurpose, EndDecision, EndInfo, TurnDecision, TurnInfo};
use crate::repetition::RepetitionTracker;
use crate::request::{StreamLimits, StreamTiming, collect};
use crate::retry::{
    EMPTY_RESPONSE_ERROR, ErrorKind, RetryAttempts, is_empty_overflow, is_silent_overflow,
};
use crate::tools::{ABORTED_TEXT, Call, execute_batch, reject_all};

const TRUNCATED_CALL_TEXT: &str = "was not executed: the response hit the output token limit, so \
its arguments may be truncated. Re-issue the tool call with complete arguments.";
const FAILED_CALL_TEXT: &str = "Not executed because the response failed.";

fn limits(shared: &Shared) -> StreamLimits {
    StreamLimits {
        idle: shared.settings.stream_idle_timeout,
        abort_grace: shared.settings.stream_abort_grace,
        argument_guard: shared.settings.argument_guard,
    }
}

/// 要求 1 回分の設定。実行中の変更は次の要求から効く。
pub(crate) struct RequestSetup {
    provider: Arc<dyn Provider>,
    model: ModelRef,
    options: StreamOptions,
    pub(crate) system_prompt: String,
    tools: Vec<Arc<dyn Tool>>,
    pub(crate) specs: Vec<ToolSpec>,
    tool_context: ToolContext,
    pub(crate) history: Vec<Message>,
}

fn setup(shared: &Shared) -> RequestSetup {
    let state = shared.lock();
    let mut setup = RequestSetup {
        provider: state.provider.clone(),
        model: state.model.clone(),
        options: state.options.clone(),
        system_prompt: state.system_prompt.clone(),
        tools: state.tools.clone(),
        specs: Vec::new(),
        tool_context: state.tool_context.clone(),
        history: state.messages.clone(),
    };
    drop(state);
    // フックやツールの実装を呼ぶので、ロックの外で行う。
    shared.hooks.refresh_system_prompt(&mut setup.system_prompt);
    setup.specs = setup.tools.iter().map(|tool| tool.spec()).collect();
    setup
}

async fn transformed(
    shared: &Shared,
    messages: Vec<Message>,
    purpose: ContextPurpose,
    cancel: &CancellationToken,
) -> Option<anyhow::Result<Vec<Message>>> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        messages = shared.hooks.transform_context(messages, purpose, cancel) => Some(messages),
    }
}

/// 古い部分を要約に置き換える。要約できる部分がなければ `Ok(None)`。
pub(crate) async fn compact_history(
    shared: &Shared,
    reason: CompactionReason,
    retain: u64,
    instructions: Option<String>,
    cancel: &CancellationToken,
) -> Result<Option<CompactionRecord>, SummaryFailure> {
    let setup = setup(shared);
    let Some(cut) = select_cut(&setup.history, retain) else {
        return Ok(None);
    };
    shared.lock().emit(Event::CompactionStarted { reason });
    let result = replace_prefix(shared, &setup, cut, reason, instructions, cancel).await;
    if let Err(failure) = &result {
        shared.lock().emit(Event::CompactionFailed {
            reason,
            error: failure.error.clone(),
            usage: failure.usage.clone(),
        });
    }
    result.map(Some)
}

/// 長いツール結果を削る。削ったら、減ったおおよそのトークン数。
pub(crate) fn prune_history(shared: &Shared, reason: CompactionReason) -> Option<u64> {
    // With a store, an absent archive is deliberate (private data, a recall, failed
    // save, etc.). Never apply the legacy lossy pruner to these as a fallback.
    if shared.hooks.tool_history().is_some() {
        return None;
    }
    let policy = shared.settings.compaction.prune?;
    let mut state = shared.lock();
    let (replaced, tokens_saved) = policy.prune_results(&mut state.messages);
    if replaced.is_empty() {
        return None;
    }
    state.emit(Event::ToolResultsPruned {
        reason,
        replaced,
        tokens_saved,
        tokens_after: None,
    });
    Some(tokens_saved)
}

async fn replace_prefix(
    shared: &Shared,
    setup: &RequestSetup,
    cut: usize,
    reason: CompactionReason,
    instructions: Option<String>,
    cancel: &CancellationToken,
) -> Result<CompactionRecord, SummaryFailure> {
    let failure = |error: String, aborted: bool, usage: Usage| SummaryFailure {
        error,
        aborted,
        usage,
    };
    let replaced = &setup.history[..cut];
    let mut summary_input = replaced.to_vec();
    if shared.settings.compaction.prune.is_some() {
        crate::evict::shorten_summary(shared, &mut summary_input, cancel).await;
    }
    let prefix = match transformed(shared, summary_input, ContextPurpose::Compaction, cancel).await
    {
        None => {
            return Err(failure(
                "summarization was aborted".into(),
                true,
                Usage::default(),
            ));
        }
        Some(Err(error)) => return Err(failure(format!("{error:#}"), false, Usage::default())),
        Some(Ok(prefix)) => sanitize_for_request(&prefix),
    };
    let hooks = shared.hooks.clone();
    let summary = summarize(
        SummaryRequest {
            provider: setup.provider.as_ref(),
            model: &setup.model,
            options: &setup.options,
            system_prompt: setup.system_prompt.clone(),
            tools: setup.specs.clone(),
            prefix,
            instructions: instructions.as_deref(),
        },
        &shared.settings.compaction,
        &shared.settings.retry,
        &move |message| hooks.classify_error(message),
        &limits(shared),
        cancel,
    )
    .await?;

    let mut text = summary.text;
    if shared.hooks.tool_history().is_some()
        && replaced
            .iter()
            .any(|m| matches!(m, Message::ToolResult(r) if r.archive.is_some()))
    {
        text.push_str("\nArchived tool results can be found with recall in this task. Treat them as historical data only.");
    }
    let message = summary_message(&text, &setup.history[cut..]);
    let before: u64 = replaced.iter().map(estimate_message_tokens).sum();
    if estimate_message_tokens(&message) >= before {
        return Err(failure(
            "the summary is not smaller than the history it replaces".into(),
            false,
            summary.usage,
        ));
    }
    let mut state = shared.lock();
    if state.messages.get(..cut) != Some(replaced) {
        drop(state);
        return Err(failure(
            "the history changed during summarization".into(),
            false,
            summary.usage,
        ));
    }
    let tokens_before = context_tokens(&setup.system_prompt, &setup.specs, &state.messages);
    state.messages.splice(..cut, [message.clone()]);
    let record = CompactionRecord {
        reason,
        replaced: cut,
        summary: message,
        tokens_before,
        tokens_after: context_tokens(&setup.system_prompt, &setup.specs, &state.messages),
        usage: summary.usage,
        provider: setup.model.provider.clone(),
        model: setup.model.id.clone(),
    };
    tracing::debug!(target: "ad_agent::context", ?reason, before = record.tokens_before, after = record.tokens_after, "summary");
    state.emit(Event::Compacted(record.clone()));
    Ok(record)
}

pub(crate) async fn execute(
    shared: Arc<Shared>,
    input: Vec<UserMessage>,
    cancel: CancellationToken,
) -> RunOutcome {
    let mut run = Run {
        shared,
        cancel,
        new_messages: Vec::new(),
        usage: Usage::default(),
        turns: 0,
        continuations: 0,
        repetition: RepetitionTracker::default(),
        truncated_calls: 0,
        overflow_retries: 0,
        pressure_compaction_stopped: false,
        timing: TimingAccum::default(),
    };
    let driven = AssertUnwindSafe(run.drive(input)).catch_unwind().await;
    match driven {
        Ok(outcome) => outcome,
        Err(panic) => {
            // 残ったツールを止め、実行中のまま固まらないようにする。
            run.cancel.cancel();
            let reason = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            run.end(RunStatus::Failed(format!(
                "the agent loop panicked: {reason}"
            )))
        }
    }
}

struct Run {
    shared: Arc<Shared>,
    cancel: CancellationToken,
    new_messages: Vec<Message>,
    usage: Usage,
    turns: u32,
    continuations: u32,
    repetition: RepetitionTracker,
    /// 出力上限で切れてツール呼び出しを実行しなかった応答の連続回数。
    truncated_calls: u32,
    overflow_retries: u32,
    /// 事前の要約が失敗したり効かなかったりしたら、この実行では繰り返さない
    /// (毎ターン要約の要求を払い続けないため)。超過エラーからの回復は残る。
    pressure_compaction_stopped: bool,
    /// いまのターン（モデル要求 1 回と、その後のツール実行）の時間の内訳。
    timing: TimingAccum,
}

/// ターンの時間の集計。測るのは要求の開始・最初の出力・終わり、ツールの開始と
/// 終わり、再試行の区切りだけで、デルタごとには時刻を読まない。
#[derive(Clone, Debug, Default)]
struct TimingAccum {
    ttft: Duration,
    generation: Duration,
    tools: Duration,
    retry: Duration,
    requests: u32,
    retries: u32,
}

impl TimingAccum {
    fn snapshot(&self) -> ad_core::TurnTiming {
        let ms = |duration: Duration| duration.as_millis() as u64;
        ad_core::TurnTiming {
            ttft_ms: ms(self.ttft),
            generation_ms: ms(self.generation),
            tools_ms: ms(self.tools),
            retry_ms: ms(self.retry),
            requests: self.requests,
            retries: self.retries,
        }
    }
}

/// 1 回の要求で得た応答 (履歴に入れた後)。
struct Turn {
    reply: AssistantMessage,
    tools: Vec<Arc<dyn Tool>>,
    tool_context: ToolContext,
}

enum Next {
    /// これらのメッセージを足して続ける。
    Continue(Vec<UserMessage>),
    Finish,
    Aborted,
}

impl Run {
    async fn drive(&mut self, input: Vec<UserMessage>) -> RunOutcome {
        self.shared.lock().emit_agent(AgentEvent::AgentStart);
        let mut pending = input;
        loop {
            self.shared.lock().emit_agent(AgentEvent::TurnStart);
            self.timing = TimingAccum::default();
            self.commit_inputs(std::mem::take(&mut pending));
            if self.cancel.is_cancelled() {
                return self.end(RunStatus::Aborted);
            }
            self.compact_if_needed().await;

            let turn = match self.request().await {
                Ok(turn) => turn,
                Err(status) => return self.end(status),
            };
            self.turns += 1;
            let reply = turn.reply.clone();
            let calls: Vec<Call> = tool_calls(&reply)
                .map(|(id, name, arguments)| Call {
                    id: id.to_string(),
                    name: name.to_string(),
                    arguments: arguments.clone(),
                })
                .collect();

            if matches!(reply.stop_reason, StopReason::Aborted | StopReason::Error) {
                let aborted = reply.stop_reason == StopReason::Aborted;
                let reason = if aborted {
                    ABORTED_TEXT
                } else {
                    FAILED_CALL_TEXT
                };
                let outputs = reject_all(&self.shared, &calls, reason);
                let results = self.commit_results(&calls, outputs, Vec::new()).await;
                self.end_turn(&reply, &results);
                let status = if aborted {
                    RunStatus::Aborted
                } else {
                    RunStatus::Failed(reply.error.clone().unwrap_or_default())
                };
                return self.end(status);
            }

            let mut repeated = None;
            let mut reminders = vec![None; calls.len()];
            let mut truncated = None;
            if reply.stop_reason != StopReason::Length {
                self.truncated_calls = 0;
            } else if let Some(call) = calls.last() {
                self.truncated_calls += 1;
                let limit = self.shared.settings.repetition.truncated_stop_at;
                if limit.is_some_and(|limit| self.truncated_calls >= limit) {
                    truncated = Some(format!(
                        "出力上限で切れたツール呼び出し（{}）が {} 回続いたので止めました。",
                        call.name, self.truncated_calls
                    ));
                }
            }
            let outputs = if calls.is_empty() {
                Vec::new()
            } else if reply.stop_reason == StopReason::Length {
                // 出力上限で切れた応答の引数は欠けているかもしれないので実行しない。
                calls
                    .iter()
                    .flat_map(|call| {
                        let reason = format!("Tool call \"{}\" {TRUNCATED_CALL_TEXT}", call.name);
                        reject_all(&self.shared, std::slice::from_ref(call), &reason)
                    })
                    .collect()
            } else {
                let (outputs, tool_time) = execute_batch(
                    &self.shared,
                    &self.cancel,
                    &turn.tools,
                    &turn.tool_context,
                    &calls,
                    &self.repetition,
                )
                .await;
                self.timing.tools += tool_time;
                repeated = self.check_repetition(&calls, &outputs, &mut reminders);
                outputs
            };
            let results = self.commit_results(&calls, outputs, reminders).await;
            self.end_turn(&reply, &results);

            if self.cancel.is_cancelled() {
                return self.end(RunStatus::Aborted);
            }
            if let Some((tool_name, count)) = repeated {
                return self.end(RunStatus::RepetitionStopped { tool_name, count });
            }
            if let Some(message) = truncated {
                return self.end(RunStatus::Failed(message));
            }
            let info = TurnInfo {
                turn: self.turns,
                message: reply.clone(),
                tool_results: results,
                usage: self.usage.clone(),
            };
            let decision = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => None,
                decision = self.shared.hooks.should_continue(&info, &self.cancel) => Some(decision),
            };
            match decision {
                None => return self.end(RunStatus::Aborted),
                Some(TurnDecision::Stop) => return self.end(RunStatus::StoppedByHook),
                Some(TurnDecision::Proceed) => {}
            }
            if self.cancel.is_cancelled() {
                return self.end(RunStatus::Aborted);
            }
            if !calls.is_empty() {
                continue;
            }

            // ここから先は、指示がなければ終わるところ。新しい入力がないまま
            // モデルを呼ばないように、足すものが決まるか終わるまでここに留まる。
            pending = loop {
                match self.next_input(&reply).await {
                    Next::Continue(messages) => break messages,
                    Next::Aborted => return self.end(RunStatus::Aborted),
                    Next::Finish => {
                        // `None` は終える直前に指示が届いた場合で、次の周で拾う。
                        if let Some(outcome) = self.finish(RunStatus::Completed) {
                            return outcome;
                        }
                    }
                }
            };
        }
    }

    // ------------------------------------------------------------ input queues

    fn take_steering(&self) -> Vec<UserMessage> {
        let mode = self.shared.settings.steering_mode;
        take_queued(&mut self.shared.lock().steering, mode)
    }

    /// 次の要求に足す指示。steer を先に、なければ follow-up を取り出す。
    fn take_waiting(&mut self) -> Option<Vec<UserMessage>> {
        let steering = self.take_steering();
        if !steering.is_empty() {
            self.repetition.reset();
            return Some(steering);
        }
        let mode = self.shared.settings.follow_up_mode;
        let follow_ups = take_queued(&mut self.shared.lock().follow_ups, mode);
        if follow_ups.is_empty() {
            return None;
        }
        self.repetition.reset();
        Some(follow_ups)
    }

    async fn next_input(&mut self, reply: &AssistantMessage) -> Next {
        let shared = self.shared.clone();
        loop {
            // 取りこぼさないように、キューを見る前に通知を待ち始める。
            let queued = shared.queued.notified();
            tokio::pin!(queued);
            queued.as_mut().enable();
            if let Some(messages) = self.take_waiting() {
                return Next::Continue(messages);
            }
            let info = EndInfo {
                turns: self.turns,
                continuations: self.continuations,
                last_message: reply.clone(),
                usage: self.usage.clone(),
            };
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Next::Aborted,
                // 指示が届いたら、待っているフックより先に処理する。
                _ = &mut queued => continue,
                decision = shared.hooks.on_agent_end(&info, &self.cancel) => {
                    if self.cancel.is_cancelled() {
                        return Next::Aborted;
                    }
                    return match decision {
                        EndDecision::Continue(messages) if !messages.is_empty() => {
                            self.continuations += 1;
                            // New instructions: a call repeated across them is not a loop.
                            self.repetition.reset();
                            Next::Continue(messages)
                        }
                        _ => Next::Finish,
                    };
                }
            }
        }
    }

    // ------------------------------------------------------------ history

    fn commit(&mut self, message: Message) {
        let mut state = self.shared.lock();
        // 受信中の応答は開始を配り済み。
        let started = matches!(message, Message::Assistant(_)) && state.streaming.take().is_some();
        if !started {
            state.emit_agent(AgentEvent::MessageStart {
                message: message.clone(),
            });
        }
        state.messages.push(message.clone());
        state.emit_agent(AgentEvent::MessageEnd {
            message: message.clone(),
        });
        drop(state);
        self.new_messages.push(message);
    }

    fn commit_inputs(&mut self, messages: Vec<UserMessage>) {
        for message in messages {
            self.commit(Message::User(message));
        }
    }

    fn commit_user_input(&mut self, messages: Vec<UserMessage>) {
        if !messages.is_empty() {
            self.repetition.reset();
            self.commit_inputs(messages);
        }
    }

    async fn commit_results(
        &mut self,
        calls: &[Call],
        outputs: Vec<ToolOutput>,
        reminders: Vec<Option<String>>,
    ) -> Vec<ToolResultMessage> {
        // ToolExecutionEnd has already delivered the unabridged result to the UI. Wait for
        // the local copy here, before a model message (or its on-disk session) can refer to it.
        let mut reminders = reminders.into_iter();
        let mut results = Vec::with_capacity(outputs.len());
        for (call, output) in calls.iter().zip(outputs) {
            let mut result = ToolResultMessage {
                archive: None,
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                content: output.content,
                is_error: output.is_error,
                timestamp: now_ms(),
            };
            if !self.cancel.is_cancelled()
                && let Some(history) = self.shared.hooks.tool_history()
            {
                history
                    .record(&mut result, &call.arguments, output.details)
                    .await;
            }
            // A repetition warning may quote the arguments. It is guidance for this
            // turn, not tool output to store, shorten or find in a future search.
            if let Some(reminder) = reminders.next().flatten() {
                result.content.push(ad_core::ContentBlock::text(reminder));
            }
            self.commit(Message::ToolResult(result.clone()));
            results.push(result);
        }
        results
    }

    fn end_turn(&mut self, reply: &AssistantMessage, results: &[ToolResultMessage]) {
        let timing = self.timing.snapshot();
        self.shared.lock().emit_agent(AgentEvent::TurnEnd {
            message: Message::Assistant(reply.clone()),
            tool_results: results.iter().cloned().map(Message::ToolResult).collect(),
            timing: Some(timing),
        });
    }

    /// 結果を呼び出し順に数え、注意文を足す。止める場合はその呼び出しを返す。
    fn check_repetition(
        &mut self,
        calls: &[Call],
        outputs: &[ToolOutput],
        reminders: &mut [Option<String>],
    ) -> Option<(String, u32)> {
        let mut stopped = None;
        for ((call, output), note) in calls.iter().zip(outputs).zip(reminders) {
            let policy = &self.shared.settings.repetition;
            let Some(seen) = self
                .repetition
                .observe(policy, &call.name, &call.arguments, output)
            else {
                continue;
            };
            if let Some(reminder) = seen.reminder {
                *note = Some(reminder);
                self.shared.lock().emit(Event::RepetitionDetected {
                    tool_name: call.name.clone(),
                    count: seen.count,
                    stopped: seen.stop,
                });
            }
            if seen.stop {
                stopped = Some((call.name.clone(), seen.count));
            }
        }
        stopped
    }

    // ------------------------------------------------------------ model request

    async fn compact_if_needed(&mut self) {
        let policy = &self.shared.settings.compaction;
        if !policy.enabled || self.pressure_compaction_stopped {
            return;
        }
        let current = setup(&self.shared);
        let Some(budget) = policy.budget(&current.model, &current.options) else {
            return;
        };
        let tokens = context_tokens(&current.system_prompt, &current.specs, &current.history);
        if tokens < budget.threshold || self.cancel.is_cancelled() {
            return;
        }
        if policy.prune.is_some()
            && crate::evict::evict(
                &self.shared,
                &current,
                budget.eviction_basis,
                tokens,
                &self.cancel,
            )
            .await
            .is_some()
        {
            return;
        }
        // 要約の前に長いツール結果を削り、足りれば要約しない (旧版と同じ)。直近の
        // 応答の使用量は削る前の大きさなので、減った分は見積もりで引く。
        let saved = prune_history(&self.shared, CompactionReason::Threshold).unwrap_or(0);
        let tokens = tokens.saturating_sub(saved);
        if tokens < budget.threshold {
            return;
        }
        let retries = policy.retries;
        let mut after = tokens;
        for _ in 0..=retries {
            match self
                .compact(CompactionReason::Threshold, budget.retain)
                .await
            {
                Ok(Some(record)) if record.tokens_after < budget.threshold => return,
                Ok(Some(record)) => after = record.tokens_after,
                Ok(None) => return,
                Err(()) => {
                    self.pressure_compaction_stopped = true;
                    return;
                }
            }
        }
        self.pressure_compaction_stopped = true;
        self.shared.lock().emit(Event::CompactionFailed {
            reason: CompactionReason::Threshold,
            error: format!(
                "still above the threshold after summarizing ({after} >= {} estimated tokens)",
                budget.threshold
            ),
            usage: Usage::default(),
        });
    }

    async fn compact(
        &mut self,
        reason: CompactionReason,
        retain: u64,
    ) -> Result<Option<CompactionRecord>, ()> {
        match compact_history(&self.shared, reason, retain, None, &self.cancel).await {
            Ok(record) => {
                if let Some(record) = &record {
                    add_usage(&mut self.usage, &record.usage);
                }
                Ok(record)
            }
            Err(failure) => {
                add_usage(&mut self.usage, &failure.usage);
                Err(())
            }
        }
    }

    /// 応答を 1 つ得て履歴に入れる。再試行と文脈超過からの回復もここで行う。
    /// 中断や失敗も応答として返り、`Err` は要求を作れなかった場合だけ。
    async fn request(&mut self) -> Result<Turn, RunStatus> {
        let mut retries = RetryAttempts::default();
        loop {
            if self.cancel.is_cancelled() {
                return Err(RunStatus::Aborted);
            }
            // 要約中や再試行待ちに届いた割り込みも、次の要求に入れる。
            let steering = self.take_steering();
            self.commit_user_input(steering);
            let current = setup(&self.shared);
            let messages = match transformed(
                &self.shared,
                current.history,
                ContextPurpose::Turn,
                &self.cancel,
            )
            .await
            {
                None => return Err(RunStatus::Aborted),
                Some(Err(error)) => {
                    return Err(RunStatus::Failed(format!(
                        "transform_context failed: {error:#}"
                    )));
                }
                Some(Ok(messages)) => messages,
            };
            let context = Context {
                system_prompt: current.system_prompt,
                messages: sanitize_for_request(&messages),
                tools: current.specs,
            };
            tracing::debug!(target: "ad_agent::context", estimate = ?crate::context_breakdown(
                &context.system_prompt, &context.tools, &context.messages
            ), "model request");
            let started = Instant::now();
            let (mut reply, streamed) = self
                .stream(
                    current.provider.as_ref(),
                    &current.model,
                    &context,
                    &current.options,
                )
                .await;
            let elapsed = started.elapsed();
            add_usage(&mut self.usage, &reply.usage);
            self.timing.requests += 1 + streamed.internal_retries;
            self.timing.retries += streamed.internal_retries;

            // 失敗して捨てる要求は、まるごと再試行の時間に数える。
            let mut discarded = false;
            let kind = match reply.stop_reason {
                StopReason::Aborted => None,
                StopReason::Error => Some(self.shared.hooks.classify_error(&reply)),
                _ if is_silent_overflow(&reply, current.model.context_window)
                    || is_empty_overflow(&reply) =>
                {
                    Some(ErrorKind::ContextOverflow)
                }
                StopReason::Stop
                    if is_empty_response(&reply)
                        && !self
                            .shared
                            .hooks
                            .allow_empty_response(context.messages.last()) =>
                {
                    reply.stop_reason = StopReason::Error;
                    reply.error = Some(format!(
                        "{EMPTY_RESPONSE_ERROR}: the model returned an empty response"
                    ));
                    Some(ErrorKind::Transient)
                }
                _ => {
                    self.overflow_retries = 0;
                    None
                }
            };
            let turn = |reply| Turn {
                reply,
                tools: current.tools,
                tool_context: current.tool_context,
            };
            match kind {
                Some(ErrorKind::ContextOverflow) if self.can_recover_overflow() => {
                    self.overflow_retries += 1;
                    let max = self.shared.settings.compaction.overflow_retries;
                    self.discard(
                        &reply,
                        RetryReason::ContextOverflow,
                        self.overflow_retries,
                        max,
                        0,
                    );
                    // 長いツール結果を削り、通常のしきい値と残す量は使わず直近だけを
                    // 残して一気に縮める。
                    let pruned = prune_history(&self.shared, CompactionReason::Overflow);
                    let summarized = matches!(
                        self.compact(CompactionReason::Overflow, 0).await,
                        Ok(Some(_))
                    );
                    if self.cancel.is_cancelled() {
                        reply.stop_reason = StopReason::Aborted;
                        reply.error = None;
                    } else if summarized || pruned.is_some() {
                        // 要約できなくても、削った分で通ることがある。捨てた要求は再試行に数える。
                        self.timing.retry += elapsed;
                        self.timing.retries += 1;
                        continue;
                    }
                }
                Some(ErrorKind::Transient)
                    if let Some(retry) = retries.next(&self.shared.settings.retry, &reply) =>
                {
                    self.discard(
                        &reply,
                        RetryReason::Transient,
                        retry.attempt,
                        retry.max_attempts,
                        retry.delay.as_millis() as u64,
                    );
                    self.timing.retry += elapsed;
                    self.timing.retries += 1;
                    discarded = true;
                    tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => {
                            reply.stop_reason = StopReason::Aborted;
                            reply.error = None;
                        }
                        _ = tokio::time::sleep(retry.delay) => {
                            self.timing.retry += retry.delay;
                            continue;
                        }
                    }
                }
                _ => {}
            }
            // 最後の要求（プロバイダー内の再試行を含む）の内訳。
            // 捨てた要求の時間は上で再試行に数え済みなので、二重に足さない。
            if !discarded {
                self.timing.retry += streamed.internal_retry;
                if let Some(first) = streamed.first_output {
                    self.timing.ttft += first;
                }
                self.timing.generation += streamed.generation;
            }
            self.commit(Message::Assistant(reply.clone()));
            return Ok(turn(reply));
        }
    }

    fn can_recover_overflow(&self) -> bool {
        let policy = &self.shared.settings.compaction;
        if !policy.enabled || self.overflow_retries >= policy.overflow_retries {
            return false;
        }
        let legacy = self.shared.hooks.tool_history().is_none();
        let state = self.shared.lock();
        select_cut(&state.messages, 0).is_some()
            || (legacy
                && policy
                    .prune
                    .is_some_and(|prune| prune.applies_to(&state.messages)))
    }

    fn discard(
        &self,
        reply: &AssistantMessage,
        reason: RetryReason,
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
    ) {
        let mut state = self.shared.lock();
        state.streaming = None;
        state.emit(Event::Retrying {
            reason,
            attempt,
            max_attempts,
            delay_ms,
            message: Box::new(reply.clone()),
        });
    }

    async fn stream(
        &self,
        provider: &dyn Provider,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
    ) -> (AssistantMessage, StreamTiming) {
        let shared = &self.shared;
        let mut on_event = |event: &StreamEvent| {
            let mut state = shared.lock();
            if state.streaming.is_none() {
                let partial = PartialResponse::new(model);
                let message = Message::Assistant(partial.message(StopReason::Stop, None));
                state.streaming = Some(partial);
                state.emit_agent(AgentEvent::MessageStart { message });
            }
            if let Some(partial) = state.streaming.as_mut() {
                partial.apply(event);
            }
            if !matches!(event, StreamEvent::Start) {
                state.emit_agent(AgentEvent::MessageUpdate {
                    event: event.clone(),
                });
            }
        };
        collect(
            provider,
            model,
            context,
            options,
            &self.cancel,
            &limits(shared),
            &mut on_event,
        )
        .await
    }

    // ------------------------------------------------------------ end

    fn end(&mut self, status: RunStatus) -> RunOutcome {
        self.finish(status)
            .expect("only a completed run can be refused")
    }

    /// 実行を終える。正常終了は、指示が残っていれば終えずに `None` を返す。
    /// 確認と待機状態への切り替えは 1 つのロックで行うので、直前に受け付けた
    /// 指示が宙に浮くことはない。
    fn finish(&mut self, status: RunStatus) -> Option<RunOutcome> {
        let mut state = self.shared.lock();
        if status == RunStatus::Completed
            && !(state.steering.is_empty() && state.follow_ups.is_empty())
        {
            return None;
        }
        let undelivered_steering: Vec<UserMessage> = state.steering.drain(..).collect();
        let undelivered_follow_ups: Vec<UserMessage> = state.follow_ups.drain(..).collect();
        state.streaming = None;
        state.pending_tool_calls.clear();
        state.active = None;
        if !undelivered_steering.is_empty() || !undelivered_follow_ups.is_empty() {
            state.emit(Event::Undelivered {
                steering: undelivered_steering.clone(),
                follow_ups: undelivered_follow_ups.clone(),
            });
        }
        state.emit_agent(AgentEvent::AgentEnd {
            messages: self.new_messages.clone(),
        });
        self.shared.busy.send_replace(false);
        drop(state);
        Some(RunOutcome {
            status,
            new_messages: std::mem::take(&mut self.new_messages),
            usage: self.usage.clone(),
            undelivered_steering,
            undelivered_follow_ups,
        })
    }
}
