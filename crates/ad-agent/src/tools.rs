//! 1 回の応答にあるツール呼び出しの実行。段取り (開始の通知、権限確認は呼び出し順、
//! 実行は並列、結果は呼び出し順) は pi の agent-core と同じ。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ad_core::{AgentEvent, CancellationToken, ContentBlock, Tool, ToolContext, ToolOutput};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::agent::Shared;
use crate::events::Event;
use crate::hooks::{ToolCallInfo, ToolDecision};
use crate::repetition::{RepetitionTracker, canonical};
use crate::settings::ToolExecution;

pub const ABORTED_TEXT: &str = "Operation aborted";

#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

enum Slot {
    Ready(ToolOutput),
    /// 結果と、ツールの実行区間（開始・終了）。
    Running(JoinHandle<(ToolOutput, Instant, Instant)>),
}

pub(crate) fn emit_start(shared: &Shared, call: &Call) {
    let mut state = shared.lock();
    state.pending_tool_calls.push(call.id.clone());
    state.emit_agent(AgentEvent::ToolExecutionStart {
        call_id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
    });
}

pub(crate) fn emit_end(shared: &Shared, call_id: &str, output: &ToolOutput) {
    let mut state = shared.lock();
    if let Some(at) = state.pending_tool_calls.iter().position(|id| id == call_id) {
        state.pending_tool_calls.remove(at);
    }
    // The spill copy and source hints are solely for the history hook, not the transcript
    // or event subscribers. Don't clone a second large string for each subscriber.
    const PRIVATE: [&str; 3] = ["archiveText", "archiveIncomplete", "archiveSources"];
    let details = output.details.as_ref().map(|value| match value {
        serde_json::Value::Object(map) if PRIVATE.iter().any(|key| map.contains_key(*key)) => {
            serde_json::Value::Object(
                map.iter()
                    .filter(|(key, _)| !PRIVATE.contains(&key.as_str()))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            )
        }
        value => value.clone(),
    });
    let result = ToolOutput {
        content: output.content.clone(),
        is_error: output.is_error,
        details,
    };
    state.emit_agent(AgentEvent::ToolExecutionEnd {
        call_id: call_id.to_string(),
        result,
    });
}

/// 実行せずに、全部の呼び出しへ同じエラー結果を返す。
pub(crate) fn reject_all(shared: &Shared, calls: &[Call], reason: &str) -> Vec<ToolOutput> {
    calls
        .iter()
        .map(|call| {
            let output = ToolOutput::error(reason);
            emit_start(shared, call);
            emit_end(shared, &call.id, &output);
            output
        })
        .collect()
}

/// 結果を呼び出し順に返す。中断しても、呼び出しの数だけ結果がある。
/// あわせて、実行したツールの区間の和集合（並列の重なりを二重に数えない）を返す。
pub(crate) async fn execute_batch(
    shared: &Arc<Shared>,
    cancel: &CancellationToken,
    tools: &[Arc<dyn Tool>],
    context: &ToolContext,
    calls: &[Call],
    repetition: &RepetitionTracker,
) -> (Vec<ToolOutput>, Duration) {
    let mut slots: Vec<Slot> = Vec::with_capacity(calls.len());
    // 各ツールの実行区間。開始と終了の 2 回だけ記録する。
    let spans: Arc<Mutex<Vec<(Instant, Instant)>>> = Arc::default();
    let mut scheduled: Vec<(String, String)> = Vec::new();
    for call in calls {
        emit_start(shared, call);
        let key = (call.name.clone(), canonical(&call.arguments));
        let repeated = repetition.exceeds_hard_stop(&shared.settings.repetition, &scheduled, &key);
        scheduled.push(key);
        let prepared = if repeated {
            Err(ToolOutput::error(format!(
                "Not executed: `{}` was requested with identical arguments too many times in a row.",
                call.name
            )))
        } else {
            prepare(shared, cancel, tools, context, call).await
        };
        let (tool, arguments) = match prepared {
            Ok(prepared) => prepared,
            Err(output) => {
                emit_end(shared, &call.id, &output);
                slots.push(Slot::Ready(output));
                continue;
            }
        };
        let exclusive = match shared.settings.tool_execution {
            ToolExecution::Sequential => true,
            ToolExecution::Parallel => false,
            ToolExecution::ParallelReadOnly => tool.mutates(),
        };
        if exclusive {
            join_running(shared, calls, &mut slots, &spans).await;
        }
        // 権限確認や前の実行を待つ間に中断されたら、始めない。
        if cancel.is_cancelled() {
            let output = ToolOutput::error(ABORTED_TEXT);
            emit_end(shared, &call.id, &output);
            slots.push(Slot::Ready(output));
            continue;
        }
        slots.push(Slot::Running(tokio::spawn(run_one(
            shared.clone(),
            cancel.clone(),
            tool,
            context.clone(),
            call.id.clone(),
            call.name.clone(),
            arguments,
        ))));
        if exclusive {
            join_running(shared, calls, &mut slots, &spans).await;
        }
    }
    join_running(shared, calls, &mut slots, &spans).await;
    let spans = spans.lock().unwrap_or_else(|p| p.into_inner());
    let time = union_duration(&spans);
    (
        slots
            .into_iter()
            .map(|slot| match slot {
                Slot::Ready(output) => output,
                Slot::Running(_) => unreachable!("every task was joined"),
            })
            .collect(),
        time,
    )
}

/// 区間の和集合の長さ。並列に走ったツールの重なりを二重に数えない。
fn union_duration(spans: &[(Instant, Instant)]) -> Duration {
    let mut sorted: Vec<(Instant, Instant)> = spans
        .iter()
        .copied()
        .filter(|(start, end)| end > start)
        .collect();
    sorted.sort_by_key(|(start, _)| *start);
    let mut total = Duration::ZERO;
    let mut current: Option<(Instant, Instant)> = None;
    for (start, end) in sorted {
        match &mut current {
            Some((_, current_end)) if start <= *current_end => {
                if end > *current_end {
                    *current_end = end;
                }
            }
            Some(_) => {
                let (current_start, current_end) = current.replace((start, end)).unwrap();
                total += current_end - current_start;
            }
            None => current = Some((start, end)),
        }
    }
    if let Some((start, end)) = current {
        total += end - start;
    }
    total
}

async fn join_running(
    shared: &Shared,
    calls: &[Call],
    slots: &mut [Slot],
    spans: &Mutex<Vec<(Instant, Instant)>>,
) {
    for (index, slot) in slots.iter_mut().enumerate() {
        if let Slot::Running(task) = slot {
            let output = match task.await {
                Ok((output, started, ended)) => {
                    spans
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push((started, ended));
                    output
                }
                Err(error) => {
                    // 差し込み口が panic した場合。終了の通知がまだなので配る。
                    let output = ToolOutput::error(format!("Tool execution failed: {error}"));
                    emit_end(shared, &calls[index].id, &output);
                    output
                }
            };
            *slot = Slot::Ready(output);
        }
    }
}

async fn prepare(
    shared: &Shared,
    cancel: &CancellationToken,
    tools: &[Arc<dyn Tool>],
    context: &ToolContext,
    call: &Call,
) -> Result<(Arc<dyn Tool>, Value), ToolOutput> {
    let aborted = || ToolOutput::error(ABORTED_TEXT);
    if cancel.is_cancelled() {
        return Err(aborted());
    }
    let Some(tool) = tools.iter().find(|tool| tool.spec().name == call.name) else {
        // The names let a model that guessed one (`powerShell` for `pwsh`) correct it.
        let names: Vec<String> = tools.iter().map(|tool| tool.spec().name.clone()).collect();
        return Err(ToolOutput::error(format!(
            "Tool {} not found. Available tools: {}",
            call.name,
            names.join(", ")
        )));
    };
    let arguments = match &call.arguments {
        Value::Object(_) => call.arguments.clone(),
        Value::Null => Value::Object(Default::default()),
        other => {
            let shown: String = other.to_string().chars().take(500).collect();
            return Err(ToolOutput::error(format!(
                "Invalid arguments for {}: expected a JSON object, got {shown}",
                call.name
            )));
        }
    };
    let info = ToolCallInfo {
        call_id: &call.id,
        name: &call.name,
        arguments: &arguments,
        mutates: tool.mutates(),
        mode: context.mode,
        cwd: &context.cwd,
    };
    let decision = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(aborted()),
        decision = shared.hooks.before_tool_call(&info, cancel) => decision,
    };
    if cancel.is_cancelled() {
        return Err(aborted());
    }
    match decision {
        ToolDecision::Allow => Ok((tool.clone(), arguments)),
        ToolDecision::Rewrite(rewritten) => {
            shared.lock().emit(Event::ToolCallRewritten {
                call_id: call.id.clone(),
                arguments: rewritten.clone(),
            });
            Ok((tool.clone(), rewritten))
        }
        ToolDecision::Deny { reason } => Err(ToolOutput::error(reason)),
    }
}

async fn run_one(
    shared: Arc<Shared>,
    cancel: CancellationToken,
    tool: Arc<dyn Tool>,
    context: ToolContext,
    call_id: String,
    name: String,
    arguments: Value,
) -> (ToolOutput, Instant, Instant) {
    // ツールの実行だけを測る。承認待ち（prepare）と後処理のフックは含めない。
    let started = Instant::now();
    let grace = shared.settings.tool_abort_grace;
    let mutates = tool.mutates();
    let accepting = Arc::new(AtomicBool::new(true));
    let latest: Arc<Mutex<Option<ToolOutput>>> = Arc::default();
    let on_update = {
        let shared = shared.clone();
        let accepting = accepting.clone();
        let latest = latest.clone();
        let call_id = call_id.clone();
        Box::new(move |partial: ToolOutput| {
            // 終了の通知より後に途中経過が出ないよう、同じロックの中で確かめる。
            let mut state = shared.lock();
            if accepting.load(Ordering::SeqCst) {
                *latest.lock().unwrap_or_else(|p| p.into_inner()) = Some(partial.clone());
                state.emit_agent(AgentEvent::ToolExecutionUpdate {
                    call_id: call_id.clone(),
                    partial,
                });
            }
        })
    };

    // 実行は別タスクにして、panic を結果に変え、中断に応じないツールは打ち切る。
    let mut execution = {
        let call_id = call_id.clone();
        let context = context.clone();
        let arguments = arguments.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tool.execute(&call_id, arguments, &context, cancel, Some(on_update))
                .await
        })
    };
    let finished = tokio::select! {
        finished = &mut execution => Some(finished),
        _ = cancel.cancelled() => timeout(grace, &mut execution).await.ok(),
    };
    let ended = Instant::now();
    {
        let _state = shared.lock();
        accepting.store(false, Ordering::SeqCst);
    }
    let output = match finished {
        Some(Ok(output)) => output,
        Some(Err(error)) => ToolOutput::error(format!("Tool {name} crashed: {error}")),
        None => {
            execution.abort();
            aborted_output(latest.lock().unwrap_or_else(|p| p.into_inner()).take())
        }
    };

    let info = ToolCallInfo {
        call_id: &call_id,
        name: &name,
        arguments: &arguments,
        mutates,
        mode: context.mode,
        cwd: &context.cwd,
    };
    let output = tokio::select! {
        biased;
        output = shared.hooks.after_tool_call(&info, output, &cancel) => output,
        // 加工 (秘密の伏せ字など) が終わらないまま、元の結果は残さない。
        _ = async { cancel.cancelled().await; sleep(grace).await } => ToolOutput::error(ABORTED_TEXT),
    };
    emit_end(&shared, &call_id, &output);
    (output, started, ended)
}

/// 打ち切ったツールは、最後の途中経過までを残す。
fn aborted_output(latest: Option<ToolOutput>) -> ToolOutput {
    let mut output = latest.unwrap_or_default();
    output.content.push(ContentBlock::text(ABORTED_TEXT));
    output.is_error = true;
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_tool_spans_are_counted_once() {
        let base = Instant::now();
        let ms = |n: u64| base + Duration::from_millis(n);
        // 0-100 と 50-150 は重なるので 150。150-200 は続き。300-310 は別。
        let spans = [
            (ms(0), ms(100)),
            (ms(50), ms(150)),
            (ms(150), ms(200)),
            (ms(300), ms(310)),
        ];
        assert_eq!(union_duration(&spans), Duration::from_millis(210));
        assert_eq!(union_duration(&[]), Duration::ZERO);
    }
}
