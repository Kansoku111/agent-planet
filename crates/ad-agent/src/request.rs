//! モデル要求 1 回分を最後まで受け取る。中断・無通信・引数の暴走・
//! プロバイダーの失敗は、どれも「そこまで届いた内容を持つ応答」にして返す。

use std::time::Duration;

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

/// `on_event` には差分と `Start` だけを渡す。終端の内容は戻り値になる。
/// 戻り値の `stop_reason` は、中断なら `Aborted`、失敗なら `Error`。
pub(crate) async fn collect(
    provider: &dyn Provider,
    model: &ModelRef,
    context: &Context,
    options: &StreamOptions,
    cancel: &CancellationToken,
    limits: &StreamLimits,
    on_event: &mut (dyn FnMut(&StreamEvent) + Send),
) -> AssistantMessage {
    let mut partial = PartialResponse::new(model);
    if cancel.is_cancelled() {
        return partial.message(StopReason::Aborted, None);
    }
    // 無通信や暴走で打ち切るときは、利用者の中断とは別にこの要求だけを止める。
    // 成功した要求のトークンはキャンセルしない。接続をトークンに結び付けた
    // プロバイダーが、次の要求で使い回す接続まで閉じないようにするため。
    let request = cancel.child_token();

    let started = tokio::select! {
        biased;
        _ = cancel.cancelled() => return partial.message(StopReason::Aborted, None),
        started = within(limits.idle, provider.stream(model, context, options, request.clone())) => started,
    };
    let mut stream = match started {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            return partial.message(StopReason::Error, Some(format!("{error:#}")));
        }
        Err(idle) => {
            request.cancel();
            return partial.message(StopReason::Error, Some(idle_error(idle)));
        }
    };

    let mut guard = ArgumentGuard::default();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return drain_aborted(&mut stream, partial, limits.abort_grace, on_event).await;
            }
            next = within(limits.idle, stream.next()) => next,
        };
        let event = match next {
            Ok(Some(event)) => event,
            Ok(None) => {
                let error =
                    format!("{TRUNCATED_STREAM_ERROR}: stream ended without a terminal event");
                return partial.message(StopReason::Error, Some(error));
            }
            Err(idle) => {
                request.cancel();
                return partial.message(StopReason::Error, Some(idle_error(idle)));
            }
        };
        match event {
            StreamEvent::Done { message } if message.stop_reason != StopReason::Aborted => {
                return message;
            }
            StreamEvent::Done { message } | StreamEvent::Error { message } => {
                return failed(message, &partial);
            }
            event => {
                partial.apply(&event);
                on_event(&event);
                if !limits.argument_guard {
                    continue;
                }
                match &event {
                    StreamEvent::ToolCallDelta { index, delta } => {
                        if let Some(runaway) = guard.observe(*index, delta) {
                            request.cancel();
                            return partial.message(StopReason::Error, Some(runaway.error_text()));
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
) -> AssistantMessage {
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
                return message;
            }
            Ok(Some(event)) => {
                partial.apply(&event);
                on_event(&event);
            }
            Ok(None) | Err(_) => return partial.message(StopReason::Aborted, None),
        }
    }
}
