//! 配るイベント。ad-core の [`AgentEvent`] に加え、ad-core にまだ型がない
//! 出来事 (要約、再試行など) を同じ順序の流れで届ける。

use ad_core::{AgentEvent, AssistantMessage, Usage, UserMessage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compaction::{CompactionReason, CompactionRecord};
use crate::prune::PrunedResult;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RetryReason {
    Transient,
    ContextOverflow,
}

#[derive(Clone, Debug)]
pub enum Event {
    Agent(AgentEvent),
    CompactionStarted {
        reason: CompactionReason,
    },
    /// 履歴の先頭を要約に置き換えた。
    Compacted(CompactionRecord),
    /// 古いツール結果を退避した、または従来どおり長い結果の中ほどを省いた。
    /// 保存側は `replaced` の各位置のメッセージを置き換える。
    ToolResultsPruned {
        reason: CompactionReason,
        replaced: Vec<PrunedResult>,
        /// 減ったおおよそのトークン数。
        tokens_saved: u64,
        /// 一括退避の後は直近の使用量が古くなるため、更新した見積もりを渡す。
        tokens_after: Option<u64>,
    },
    CompactionFailed {
        reason: CompactionReason,
        error: String,
        /// 失敗した要約の要求が使った分。
        usage: Usage,
    },
    /// 失敗した応答を捨てて送り直す。`message` は履歴に入らない。直前に
    /// `MessageStart` を配っていた場合、そのメッセージはここで終わる。
    Retrying {
        reason: RetryReason,
        /// この理由で何回目の送り直しか (1 始まり)。
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        message: Box<AssistantMessage>,
    },
    /// `before_tool_call` が引数を差し替えた。
    ToolCallRewritten {
        call_id: String,
        arguments: Value,
    },
    /// 同じツール呼び出しが続いたので注意を足した、または実行を止めた。
    RepetitionDetected {
        tool_name: String,
        count: u32,
        stopped: bool,
    },
    /// 実行が終わるまでに渡せなかった指示。`AgentEnd` の直前に配る。
    Undelivered {
        steering: Vec<UserMessage>,
        follow_ups: Vec<UserMessage>,
    },
}
