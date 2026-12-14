//! Free an old batch in one prefix rewrite, rather than invalidating the prompt cache
//! after every tool call. Only durable, still readable snapshots are eligible.

use ad_core::{CancellationToken, ContentBlock, Message, ToolResultMessage, now_ms};

use crate::agent::Shared;
use crate::compaction::{CompactionReason, estimate_message_tokens};
use crate::events::Event;
use crate::prune::PrunedResult;

/// No model response yet after these results, including when a steer or a restart put
/// another user message after them. A failed or cancelled request proves nothing.
pub(crate) fn observed_end(messages: &[Message]) -> usize {
    messages
        .iter()
        .rposition(|m| {
            matches!(m, Message::Assistant(reply) if !matches!(
                reply.stop_reason, ad_core::StopReason::Aborted | ad_core::StopReason::Error
            ))
        })
        .unwrap_or(0)
}

const RECENT: usize = 10;

// A summary already has a protected tail outside the prefix being summarized.
// Only replace substantial results there: a tiny edit can invalidate the entire cache.
fn candidates(messages: &[Message], summary: bool) -> Vec<(usize, String, u64)> {
    let end = if summary {
        messages.len()
    } else {
        observed_end(messages)
    };
    let min_size = if summary { 1024 } else { 128 };
    let mut recent = 0;
    let mut images = 0;
    let mut candidates = Vec::new();
    for (index, message) in messages.iter().enumerate().rev() {
        let Message::ToolResult(result) = message else {
            continue;
        };
        let count = result
            .content
            .iter()
            .filter(|b| matches!(b, ContentBlock::Image { .. }))
            .count();
        let protected = index >= end || recent < RECENT || (count > 0 && images < 2);
        recent += 1;
        images += count;
        if (!summary && protected) || result.is_error {
            continue;
        }
        if let Some(archive) = &result.archive
            && archive.evicted_at.is_none()
        {
            let size = estimate_message_tokens(message);
            if size >= min_size {
                candidates.push((index, archive.id.clone(), size));
            }
        }
    }
    candidates.reverse();
    candidates
}

fn replacement(result: &ToolResultMessage, marker: String, at: i64) -> Message {
    let mut content = vec![ContentBlock::text(marker)];
    // Project rules are appended to a successful result by the server, not captured
    // in the archive. Keep them in place, independently of the tool's text or image.
    for block in &result.content {
        if let ContentBlock::Text { text } = block
            && text.starts_with("<system-reminder>")
        {
            content.push(block.clone());
        }
    }
    let mut archive = result.archive.clone();
    if let Some(reference) = &mut archive {
        reference.evicted_at = Some(at);
    }
    Message::ToolResult(ToolResultMessage {
        archive,
        content,
        tool_call_id: result.tool_call_id.clone(),
        tool_name: result.tool_name.clone(),
        timestamp: result.timestamp,
        is_error: result.is_error,
    })
}

/// Prepare on copies only. Missing files, longer markers, or cancellation must not
/// leave a half-rewritten prefix before a fallback summary.
async fn plan(
    shared: &Shared,
    messages: &[Message],
    target: Option<u64>,
    minimum: u64,
    cancel: &CancellationToken,
) -> Option<(Vec<PrunedResult>, u64)> {
    let history = shared.hooks.tool_history()?;
    let mut batch = candidates(messages, target.is_none());
    let target = target.unwrap_or(u64::MAX);
    let mut potential = 0;
    let count = batch
        .iter()
        .take_while(|(_, _, size)| {
            if potential >= target {
                return false;
            }
            potential += size.saturating_sub(64);
            true
        })
        .count();
    if potential < minimum {
        return None;
    }
    batch.truncate(count);
    let ids = batch.iter().map(|(_, id, _)| id.clone()).collect();
    let mut markers = tokio::select! {
        _ = cancel.cancelled() => return None,
        markers = history.markers(ids) => markers,
    };
    let mut replaced = Vec::new();
    let at = messages
        .iter()
        .filter_map(|m| match m {
            Message::Assistant(reply) => Some(reply.timestamp),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .max(now_ms());
    let mut saved = 0;
    for (index, id, size) in batch {
        let Some(marker) = markers.remove(&id) else {
            continue;
        };
        let Message::ToolResult(result) = &messages[index] else {
            continue;
        };
        let mut message = replacement(result, marker, at);
        let reduced = size.saturating_sub(estimate_message_tokens(&message));
        if reduced == 0 {
            continue;
        }
        if let Message::ToolResult(result) = &mut message
            && let Some(archive) = &mut result.archive
        {
            archive.evicted_tokens = Some(reduced);
        }
        saved += reduced;
        replaced.push(PrunedResult { index, message });
        if saved >= target {
            break;
        }
    }
    (saved >= minimum && !cancel.is_cancelled()).then_some((replaced, saved))
}

pub(crate) async fn shorten_summary(
    shared: &Shared,
    prefix: &mut [Message],
    cancel: &CancellationToken,
) {
    if let Some((changes, _)) = plan(shared, prefix, None, 1024, cancel).await {
        for change in changes {
            prefix[change.index] = change.message;
        }
    }
}

pub(crate) async fn evict(
    shared: &Shared,
    setup: &crate::run::RequestSetup,
    threshold: u64,
    tokens: u64,
    cancel: &CancellationToken,
) -> Option<()> {
    // Even after an oversized last result, leave enough space not to rewrite again
    // on the next request. Aim to pay the cache miss only once per half window.
    let reserve = (threshold / 10).clamp(256, 16_384);
    let minimum = tokens.saturating_sub(threshold).saturating_add(reserve);
    let target = tokens.saturating_sub(threshold / 2).max(minimum);
    let (replaced, saved) = plan(shared, &setup.history, Some(target), minimum, cancel).await?;
    let after = tokens.checked_sub(saved)?;
    let mut state = shared.lock();
    if cancel.is_cancelled() || state.messages != setup.history {
        return None;
    }
    for change in &replaced {
        state.messages[change.index] = change.message.clone();
    }
    tracing::debug!(target: "ad_agent::context", count = replaced.len(), saved, after, "evicted tool results");
    state.emit(Event::ToolResultsPruned {
        reason: CompactionReason::Threshold,
        replaced,
        tokens_saved: saved,
        tokens_after: Some(after),
    });
    Some(())
}
