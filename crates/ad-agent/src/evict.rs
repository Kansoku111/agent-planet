//! Free an old batch in one prefix rewrite, rather than invalidating the prompt cache
//! after every tool call. Only durable, still readable snapshots are eligible.

use ad_core::{CancellationToken, ContentBlock, Message, ToolResultMessage, now_ms};

use crate::agent::Shared;
use crate::compaction::{CompactionReason, context_tokens, estimate_message_tokens};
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

fn candidates(messages: &[Message], threshold: u64) -> Vec<(usize, String, u64)> {
    let end = observed_end(messages);
    let mut recent = 0;
    let mut images = 0;
    let mut kept = 0;
    let mut candidates = Vec::new();
    for (index, message) in messages.iter().enumerate().rev() {
        let Message::ToolResult(result) = message else {
            continue;
        };
        let count = result
            .content
            .iter()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count();
        let size = estimate_message_tokens(message);
        // Normally keep the last five results. On small windows two very large results
        // can already use the budget. Count images independently of intervening text.
        let protected =
            (count > 0 && images < 2) || recent < 2 || (recent < 5 && kept < threshold / 5);
        recent += 1;
        images += count;
        kept += size;
        if index >= end
            || protected
            || size < 128
            || (result.is_error && (recent <= 5 || size <= 1024))
        {
            continue;
        }
        if let Some(archive) = &result.archive
            && archive.evicted_at.is_none()
        {
            candidates.push((index, archive.id.clone(), size));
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

pub(crate) async fn evict(
    shared: &Shared,
    setup: &crate::run::RequestSetup,
    threshold: u64,
    tokens: u64,
    cancel: &CancellationToken,
) -> Option<u64> {
    let history = shared.hooks.tool_history()?;
    let minimum = (threshold / 10).clamp(256, 16_384);
    let mut batch = candidates(&setup.history, threshold);
    let target = tokens.saturating_sub(threshold / 2).max(minimum);
    // Avoid touching the archive at all if the batch would be too small. Allow for
    // the marker when deciding how many records to verify on disk.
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
    let at = setup
        .history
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
        let Message::ToolResult(result) = &setup.history[index] else {
            continue;
        };
        let message = replacement(result, marker, at);
        let reduced = size.saturating_sub(estimate_message_tokens(&message));
        if reduced == 0 {
            continue;
        }
        saved += reduced;
        replaced.push(PrunedResult { index, message });
        if saved >= target {
            break;
        }
    }
    if saved < minimum || cancel.is_cancelled() {
        return None;
    }
    let mut state = shared.lock();
    if replaced
        .iter()
        .any(|r| state.messages.get(r.index) != setup.history.get(r.index))
    {
        return None;
    }
    for change in &replaced {
        state.messages[change.index] = change.message.clone();
    }
    let after = context_tokens(&setup.system_prompt, &setup.specs, &state.messages);
    tracing::debug!(target: "ad_agent::context", count = replaced.len(), saved, after, "evicted tool results");
    state.emit(Event::ToolResultsPruned {
        reason: CompactionReason::Threshold,
        replaced,
        tokens_saved: saved,
        tokens_after: Some(after),
    });
    Some(after)
}
