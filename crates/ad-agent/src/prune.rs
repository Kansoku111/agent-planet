//! 大きなツール結果の中ほどを省く。要約の前に行う、モデルを使わない削減。
//! しきい値と残し方は、旧版が使っていた dsh-compaction-tool-result-pruner
//! (MIT, DeepSeek) に合わせた。

use ad_core::{ContentBlock, Message};
use serde::{Deserialize, Serialize};

use crate::compaction::estimate_message_tokens;

/// 省いた中ほどの代わりに入れる文。
pub const PRUNE_MARKER: &str = "\n\n[... tool result middle pruned ...]\n\n";

/// 文字数は Unicode のコードポイントで、テキストのブロックの合計。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrunePolicy {
    /// これより長い結果を削る。
    pub threshold_chars: usize,
    /// 先頭に残す文字数。
    pub head_chars: usize,
    /// 末尾に残す文字数。
    pub tail_chars: usize,
}

impl Default for PrunePolicy {
    fn default() -> Self {
        PrunePolicy {
            threshold_chars: 8192,
            head_chars: 4096,
            tail_chars: 1024,
        }
    }
}

/// 削ったツール結果。保存側は、`index` の位置のメッセージを `message` に置き換える。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PrunedResult {
    pub index: usize,
    pub message: Message,
}

fn text_chars(blocks: &[ContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.chars().count(),
            _ => 0,
        })
        .sum()
}

/// 文字単位で切り出した部分。`from..to` は文字の位置。
fn chars_between(text: &str, from: usize, to: usize) -> &str {
    let at = |position: usize| {
        text.char_indices()
            .nth(position)
            .map_or(text.len(), |(index, _)| index)
    };
    &text[at(from)..at(to.max(from))]
}

impl PrunePolicy {
    /// 削った中身。削らなくてよいか、削っても短くならないときは `None`。
    /// テキスト以外のブロックは順番どおりに残す。
    pub(crate) fn prune(&self, blocks: &[ContentBlock]) -> Option<Vec<ContentBlock>> {
        let total = text_chars(blocks);
        let kept = self.head_chars + PRUNE_MARKER.chars().count() + self.tail_chars;
        if total <= self.threshold_chars || kept >= total {
            return None;
        }
        // 省く範囲 (テキストを通して数えた位置)。
        let removed = self.head_chars..total - self.tail_chars;
        let mut consumed = 0;
        let mut marked = false;
        let mut pruned = Vec::new();
        for block in blocks {
            let ContentBlock::Text { text } = block else {
                pruned.push(block.clone());
                continue;
            };
            let length = text.chars().count();
            let head = removed.start.saturating_sub(consumed).min(length);
            let tail = removed.end.saturating_sub(consumed).min(length);
            let overlaps = consumed < removed.end && consumed + length > removed.start;
            let mut kept = chars_between(text, 0, head).to_string();
            if overlaps && !marked {
                kept.push_str(PRUNE_MARKER);
                marked = true;
            }
            kept.push_str(chars_between(text, tail, length));
            if !kept.is_empty() {
                pruned.push(ContentBlock::text(kept));
            }
            consumed += length;
        }
        Some(pruned)
    }

    /// 長いツール結果をすべて削る。削った結果と、減ったおおよそのトークン数。
    pub(crate) fn prune_results(&self, messages: &mut [Message]) -> (Vec<PrunedResult>, u64) {
        let mut replaced = Vec::new();
        let mut saved = 0;
        let end = crate::evict::observed_end(messages);
        for (index, message) in messages[..end].iter_mut().enumerate() {
            let Message::ToolResult(result) = message else {
                continue;
            };
            // Never cut away a recovery marker, or bypass the batch's recency protection.
            if result.archive.is_some() {
                continue;
            }
            let Some(content) = self.prune(&result.content) else {
                continue;
            };
            let before = estimate_message_tokens(message);
            if let Message::ToolResult(result) = message {
                result.content = content;
            }
            saved += before.saturating_sub(estimate_message_tokens(message));
            replaced.push(PrunedResult {
                index,
                message: message.clone(),
            });
        }
        (replaced, saved)
    }

    pub(crate) fn applies_to(&self, messages: &[Message]) -> bool {
        messages[..crate::evict::observed_end(messages)].iter().any(|message| {
            matches!(message, Message::ToolResult(result) if result.archive.is_none() && self.prune(&result.content).is_some())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(blocks: &[ContentBlock]) -> Vec<String> {
        blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text.clone(),
                ContentBlock::Image { .. } => "<image>".into(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    const SMALL: PrunePolicy = PrunePolicy {
        threshold_chars: 60,
        head_chars: 5,
        tail_chars: 3,
    };

    #[test]
    fn only_the_middle_of_long_text_is_removed() {
        assert_eq!(SMALL.prune(&[ContentBlock::text("a".repeat(60))]), None);
        let long = format!("head-{}end", "x".repeat(60));
        let pruned = SMALL.prune(&[ContentBlock::text(long)]).unwrap();
        assert_eq!(texts(&pruned), [format!("head-{PRUNE_MARKER}end")]);
    }

    #[test]
    fn blocks_keep_their_order_and_characters_stay_whole() {
        let image = ContentBlock::Image {
            data: "AA".into(),
            media_type: "image/png".into(),
        };
        let blocks = [
            ContentBlock::text("あいう"),
            image,
            ContentBlock::text("😀".repeat(70)),
            ContentBlock::text("tail!"),
        ];
        let pruned = SMALL.prune(&blocks).unwrap();
        assert_eq!(
            texts(&pruned),
            [
                "あいう".to_string(),
                "<image>".into(),
                format!("😀😀{PRUNE_MARKER}"),
                "il!".into(),
            ]
        );
    }

    #[test]
    fn the_default_budget_matches_the_old_app() {
        let policy = PrunePolicy::default();
        let pruned = policy
            .prune(&[ContentBlock::text("x".repeat(8193))])
            .unwrap();
        assert_eq!(
            text_chars(&pruned),
            4096 + PRUNE_MARKER.chars().count() + 1024
        );
        assert_eq!(policy.prune(&pruned), None, "pruned once only");
    }
}
