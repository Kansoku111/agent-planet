//! モデル要求 1 回分を最後まで受け取る。中断・無通信・引数の暴走・
//! プロバイダーの失敗は、どれも「そこまで届いた内容を持つ応答」にして返す。
//! あわせて、初回出力までの待ち・生成時間・プロバイダー内部の再試行時間を測る。

use std::time::{Duration, Instant as Clock};

use ad_core::{
    AssistantMessage, CancellationToken, Context, ModelRef, Provider, StopReason, StreamEvent,
    StreamOptions,
};
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::time::{Instant, timeout, timeout_at};

use crate::argument_guard::ArgumentGuard;
use crate::history::PartialResponse;
use crate::retry::{IDLE_TIMEOUT_ERROR, TRUNCATED_STREAM_ERROR};

pub(crate) struct StreamLimits {
    pub idle: Option<Duration>,
    /// 中断後にプロバイダーの終端イベントを待つ時間。
    pub abort_grace: Duration,
    pub argument_guard: bool,
}

/// 1 回のモデル要求（プロバイダー内の再試行を含む）の時間。時刻は単調時計で、
/// デルタごとではなく区切り（再試行・最初の出力・終わり）でだけ読む。
#[derive(Clone, Debug, Default)]
pub(crate) struct StreamTiming {
    /// 要求を送ってから最初の出力（本文・思考・ツール呼び出し）まで。プロバイダー
    /// 内部の再試行と待ちは含めない。
    pub first_output: Option<Duration>,
    /// 最初の出力からストリームの終わりまで。
    pub generation: Duration,
    /// プロバイダーが内部で送り直した失敗分と待ち。
    pub internal_retry: Duration,
    pub internal_retries: u32,
}

/// 次の出力を待ち始めた時刻。再試行のたびに、待ちの分だけ後ろへずらす。
struct Timing {
    started: Clock,
    first_at: Option<Clock>,
    first_output: Option<Duration>,
    internal_retry: Duration,
    internal_retries: u32,
}

impl Timing {
    fn new(start: Clock) -> Self {
        Timing {
            started: start,
            first_at: None,
            first_output: None,
            internal_retry: Duration::ZERO,
            internal_retries: 0,
        }
    }

    /// 最初の出力が届いた。
    fn output(&mut self, at: Clock) {
        if self.first_at.is_none() {
            self.first_at = Some(at);
            self.first_output = Some(at.saturating_duration_since(self.started));
        }
    }

    /// プロバイダーが出力を出さずに失敗し、`delay_ms` 待って送り直す。
    fn retry(&mut self, at: Clock, delay_ms: u64) {
        let delay = Duration::from_millis(delay_ms);
        self.internal_retry += at.saturating_duration_since(self.started) + delay;
        self.internal_retries += 1;
        self.started = at + delay;
    }

    fn finish(self, end: Clock) -> StreamTiming {
        StreamTiming {
            first_output: self.first_output,
            generation: self
                .first_at
                .map(|first| end.saturating_duration_since(first))
                .unwrap_or_default(),
            internal_retry: self.internal_retry,
            internal_retries: self.internal_retries,
        }
    }
}

fn is_output(event: &StreamEvent) -> bool {
    matches!(
        event,
        StreamEvent::TextDelta { .. }
            | StreamEvent::ThinkingDelta { .. }
            | StreamEvent::ToolCallStart { .. }
            | StreamEvent::ToolCallDelta { .. }
    )
}

/// `on_event` には差分・生成速度と `Start` を渡す。終端の内容は戻り値になる。
/// 戻り値の `stop_reason` は、中断なら `Aborted`、失敗なら `Error`。
/// 時刻はこの関数に入ったとき（要求を送る直前）から測る。
pub(crate) async fn collect(
    provider: &dyn Provider,
    model: &ModelRef,
    context: &Context,
    options: &StreamOptions,
    cancel: &CancellationToken,
    limits: &StreamLimits,
    on_event: &mut (dyn FnMut(&StreamEvent) + Send),
) -> (AssistantMessage, StreamTiming) {
    let mut partial = PartialResponse::new(model);
    let mut timing = Timing::new(Clock::now());
    if cancel.is_cancelled() {
        return (
            partial.message(StopReason::Aborted, None),
            timing.finish(Clock::now()),
        );
    }
    // 無通信や暴走で打ち切るときは、利用者の中断とは別にこの要求だけを止める。
    // 成功した要求のトークンはキャンセルしない。接続をトークンに結び付けた
    // プロバイダーが、次の要求で使い回す接続まで閉じないようにするため。
    let request = cancel.child_token();

    let started = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return (
                partial.message(StopReason::Aborted, None),
                timing.finish(Clock::now()),
            );
        }
        started = within(limits.idle, provider.stream(model, context, options, request.clone())) => started,
    };
    let mut stream = match started {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            return (
                partial.message(StopReason::Error, Some(format!("{error:#}"))),
                timing.finish(Clock::now()),
            );
        }
        Err(idle) => {
            request.cancel();
            return (
                partial.message(StopReason::Error, Some(idle_error(idle))),
                timing.finish(Clock::now()),
            );
        }
    };

    let mut guard = ArgumentGuard::default();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return drain_aborted(&mut stream, partial, limits.abort_grace, on_event, timing).await;
            }
            next = within(limits.idle, stream.next()) => next,
        };
        let event = match next {
            Ok(Some(event)) => event,
            Ok(None) => {
                let error =
                    format!("{TRUNCATED_STREAM_ERROR}: stream ended without a terminal event");
                return (
                    partial.message(StopReason::Error, Some(error)),
                    timing.finish(Clock::now()),
                );
            }
            Err(idle) => {
                request.cancel();
                return (
                    partial.message(StopReason::Error, Some(idle_error(idle))),
                    timing.finish(Clock::now()),
                );
            }
        };
        match event {
            // 出力のない失敗の送り直し。返事の一部ではないので外には配らない。
            StreamEvent::Retry { delay_ms } => timing.retry(Clock::now(), delay_ms),
            StreamEvent::Done { message } if message.stop_reason != StopReason::Aborted => {
                return (message, timing.finish(Clock::now()));
            }
            StreamEvent::Done { message } | StreamEvent::Error { message } => {
                return (failed(message, &partial), timing.finish(Clock::now()));
            }
            event => {
                if is_output(&event) {
                    timing.output(Clock::now());
                }
                partial.apply(&event);
                on_event(&event);
                if !limits.argument_guard {
                    continue;
                }
                match &event {
                    StreamEvent::ToolCallDelta { index, delta } => {
                        if let Some(runaway) = guard.observe(*index, delta) {
                            request.cancel();
                            return (
                                partial.message(StopReason::Error, Some(runaway.error_text())),
                                timing.finish(Clock::now()),
                            );
                        }
                    }
                    StreamEvent::ToolCallEnd { index } => guard.finish(*index),
                    _ => {}
                }
            }
        }
    }
}

async fn within<T>(
    limit: Option<Duration>,
    future: impl Future<Output = T>,
) -> Result<T, Duration> {
    match limit {
        Some(limit) => timeout(limit, future).await.map_err(|_| limit),
        None => Ok(future.await),
    }
}

fn idle_error(limit: Duration) -> String {
    format!(
        "{IDLE_TIMEOUT_ERROR}: stream idle timeout, no data for {} ms",
        limit.as_millis()
    )
}

fn failed(mut message: AssistantMessage, partial: &PartialResponse) -> AssistantMessage {
    if message.content.is_empty() {
        message.content = partial.content();
    }
    // こちらが中断していないのに Aborted が来た場合も失敗として扱う。
    message.stop_reason = StopReason::Error;
    if message.error.as_deref().is_none_or(str::is_empty) {
        message.error = Some("the provider reported an error without details".to_string());
    }
    message
}

/// 中断はすぐ返すが、終端イベントには使用量などが入るので少しだけ待つ。
async fn drain_aborted(
    stream: &mut BoxStream<'static, StreamEvent>,
    mut partial: PartialResponse,
    grace: Duration,
    on_event: &mut (dyn FnMut(&StreamEvent) + Send),
    mut timing: Timing,
) -> (AssistantMessage, StreamTiming) {
    let deadline = Instant::now() + grace;
    loop {
        match timeout_at(deadline, stream.next()).await {
            Ok(Some(StreamEvent::Done { message } | StreamEvent::Error { message })) => {
                let mut message = message;
                if message.content.is_empty() {
                    message.content = partial.content();
                }
                message.stop_reason = StopReason::Aborted;
                message.error = None;
                return (message, timing.finish(Clock::now()));
            }
            Ok(Some(event)) => {
                if is_output(&event) {
                    timing.output(Clock::now());
                }
                partial.apply(&event);
                on_event(&event);
            }
            Ok(None) | Err(_) => {
                return (
                    partial.message(StopReason::Aborted, None),
                    timing.finish(Clock::now()),
                );
            }
        }
    }
}
