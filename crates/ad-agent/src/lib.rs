//! Agent Planet のエージェントループ。構造は pi の agent-core
//! (MIT, Earendil Inc.) が元で、要約・再試行・繰り返し対策は旧版の挙動に
//! 合わせている。出典は `NOTICE.md`。
//!
//! # 使い方
//!
//! [`Agent::builder`] で作り、[`Agent::subscribe`] でイベントを受け、
//! [`Agent::prompt`] で実行を始める。実行中は別のタスクから [`Agent::steer`]、
//! [`Agent::follow_up`]、[`Agent::abort`] を呼べる。保存は呼び出し側が行い、
//! 保存した履歴を [`AgentBuilder::messages`] に渡すと再開できる。
//!
//! # イベントの順序と保存
//!
//! 実行は `AgentStart`、ターンの繰り返し (`TurnStart` … `TurnEnd`)、`AgentEnd`
//! の順に配る。要求の前に中断・失敗した最後のターンには `TurnEnd` がない。
//! `AgentEnd` を受け取った時点で `Agent` は待機状態になっている。
//!
//! 保存側は次の 3 つを適用すれば、常に [`Agent::messages`] と同じ履歴になる。
//!
//! 1. `MessageEnd` のメッセージを末尾に足す。
//! 2. [`Event::Compacted`] では、先頭の `replaced` 件を `summary` に置き換える。
//! 3. [`Event::ToolResultsPruned`] では、`replaced` の各位置のメッセージを置き換える。
//!
//! `MessageEnd` を配るのは履歴に入れたメッセージだけで、送り直しのために捨てた
//! 応答は [`Event::Retrying`] で終わる。
//!
//! # プロジェクトの指示ファイル
//!
//! ループは指示ファイルを読まない。呼び出し側が [`ProjectInstructions::load`]
//! で集め、[`ProjectInstructions::system_prompt`] の結果を [`Agent`] に渡す。
//! 深いフォルダの指示は、`after_tool_call` で [`touched_file`] が返すパスを
//! [`ProjectInstructions::additions_for`] に渡し、結果の末尾に足す。
//! [`Event::Compacted`] と、従来の省略（[`Event::ToolResultsPruned`] で
//! `tokens_after` が `None`）では [`ProjectInstructions::forget_additions`] を呼ぶ。
//! [`ToolHistory`] を使う一括退避は、追加の指示自体を残す。

mod agent;
mod argument_guard;
mod compaction;
mod events;
mod evict;
mod history;
mod hooks;
mod instructions;
mod prune;
mod repetition;
mod request;
mod retry;
mod run;
mod settings;
mod tools;

pub use agent::{
    Agent, AgentBuilder, AgentError, CompactionHandle, NotRunning, RunHandle, RunOutcome,
    RunStatus, Snapshot, user_message,
};
pub use argument_guard::{ARGUMENT_REPEAT_ERROR, ARGUMENT_RUNAWAY_ERROR};
pub use compaction::{
    CompactionBudget, CompactionPolicy, CompactionReason, CompactionRecord, ContextBreakdown,
    SummaryReasoning, context_breakdown, context_tokens, estimate_message_tokens,
    estimate_text_tokens, is_summary_message,
};
pub use events::{Event, RetryReason};
pub use history::{MISSING_RESULT_TEXT, sanitize_for_request, tool_calls};
pub use hooks::{
    ContextPurpose, EndDecision, EndInfo, Hooks, NoHooks, ToolCallInfo, ToolDecision, ToolHistory,
    TurnDecision, TurnInfo,
};
pub use instructions::{InstructionSettings, ProjectInstructions, touched_file};
pub use prune::{PRUNE_MARKER, PrunePolicy, PrunedResult};
pub use repetition::RepetitionPolicy;
pub use retry::{
    EMPTY_RESPONSE_ERROR, ErrorKind, IDLE_TIMEOUT_ERROR, RetryPolicy, TRUNCATED_STREAM_ERROR,
    classify_error, classify_error_text,
};
pub use settings::{AgentSettings, QueueMode, ToolExecution};
pub use tools::ABORTED_TEXT;
